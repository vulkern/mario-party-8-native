#define NOMINMAX
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <commdlg.h>
#include <shellapi.h>

#include <SDL3/SDL.h>
#include <imgui.h>
#include <backends/imgui_impl_sdl3.h>
#include <backends/imgui_impl_sdlrenderer3.h>
#include <nlohmann/json.hpp>
#include "launcher/ui_kit.h"
#include "launcher/ui_metrics.h"

#include <algorithm>
#include <array>
#include <deque>
#include <filesystem>
#include <fstream>
#include <string>
#include <vector>

namespace fs = std::filesystem;
namespace ui = mscharged::launcher;
using json = nlohmann::json;
using ui::Icon;
using ui::Dp;

namespace {
constexpr std::array scaleValues{"1", "3/2", "2", "5/2", "3", "4"};
constexpr std::array scaleLabels{"1x (Wii)", "1.5x", "2x", "2.5x", "3x", "4x"};
constexpr std::array pointerValues{"configured", "mouse", "gyro", "stick"};
constexpr std::array pointerLabels{"Controller settings", "Mouse", "Controller gyro", "Right stick"};
constexpr std::array attachments{"configured", "none", "nunchuk", "classic"};
constexpr std::array attachmentLabels{"Controller settings", "Wii Remote", "Nunchuk", "Classic Controller"};
constexpr std::array presentModes{"configured", "fifo", "mailbox", "immediate"};
constexpr std::array presentLabels{"Automatic", "VSync", "Mailbox", "Immediate"};
constexpr std::array windowFilters{"linear", "nearest"};
constexpr std::array windowFilterLabels{"Smooth", "Nearest-neighbor"};
constexpr std::array windowAspects{"original", "stretch"};
constexpr std::array windowAspectLabels{"Original Wii aspect", "Stretch to fill"};
constexpr std::array buildSteps{
    "Check the build tools", "Verify and extract the Wii disc", "Build the Windows runtime",
    "Translate PowerPC code", "Compile the native game", "Pack the translated game and data",
    "Install the local files",
};

struct Child {
    HANDLE process{};
    bool building{};
    ~Child() { if (process) CloseHandle(process); }
};

std::wstring quoted(const fs::path& path) { return L"\"" + path.native() + L"\""; }

std::string utf8(const fs::path& path) {
    const auto text = path.u8string();
    return std::string(text.begin(), text.end());
}

fs::path utf8Path(std::string_view text) { return fs::path(std::u8string(text.begin(), text.end())); }

template <std::size_t N>
void choice(const char* id, const char* key, json& settings, const std::array<const char*, N>& values,
            const std::array<const char*, N>& labels, int fallback = 0) {
    const auto found = std::find(values.begin(), values.end(), settings.value(key, values[fallback]));
    const int current = found == values.end() ? fallback : static_cast<int>(found - values.begin());
    ImGui::SetNextItemWidth(Dp(245));
    if (ImGui::BeginCombo(id, labels[current])) {
        for (int i = 0; i < static_cast<int>(N); ++i) {
            if (ImGui::Selectable(labels[i], i == current)) settings[key] = values[i];
            if (i == current) ImGui::SetItemDefaultFocus();
        }
        ImGui::EndCombo();
    }
}

void toggle(const char* key, json& settings) {
    bool value = settings.value(key, false);
    if (ui::Toggle(key, &value)) settings[key] = value;
}

void fullscreenChoice(json& settings, const std::vector<std::string>& modes) {
    const auto current = settings.value("fullscreenMode", "desktop");
    const auto label = current == "desktop" ? "Desktop resolution" : current;
    ImGui::SetNextItemWidth(Dp(245));
    if (!ImGui::BeginCombo("##fullscreen-mode", label.c_str())) return;
    if (ImGui::Selectable("Desktop resolution", current == "desktop")) settings["fullscreenMode"] = "desktop";
    for (const auto& mode : modes) {
        if (ImGui::Selectable(mode.c_str(), current == mode)) settings["fullscreenMode"] = mode;
    }
    ImGui::EndCombo();
}

std::vector<std::string> fullscreenModes() {
    int count{};
    SDL_DisplayMode** modes = SDL_GetFullscreenDisplayModes(SDL_GetPrimaryDisplay(), &count);
    std::vector<std::string> result;
    for (int i = 0; i < count; ++i) {
        const auto& mode = *modes[i];
        const int hz = static_cast<int>(mode.refresh_rate + 0.5f);
        if (mode.w < 320 || mode.h < 240 || mode.w > 9999 || mode.h > 9999 || hz < 10 || hz > 999) continue;
        const auto name = std::to_string(mode.w) + 'x' + std::to_string(mode.h) + '@' + std::to_string(hz);
        if (std::find(result.begin(), result.end(), name) == result.end()) result.push_back(name);
    }
    SDL_free(modes);
    return result;
}

fs::path pickDisc(HWND owner) {
    wchar_t file[32768]{};
    OPENFILENAMEW picker{};
    picker.lStructSize = sizeof picker;
    picker.hwndOwner = owner;
    picker.lpstrFile = file;
    picker.nMaxFile = static_cast<DWORD>(std::size(file));
    picker.lpstrFilter = L"Wii disc images\0*.rvz;*.iso;*.wbfs;*.wia;*.gcz;*.ciso\0\0";
    picker.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    picker.lpstrTitle = L"Select Mario Party 8 PAL Rev 1";
    return GetOpenFileNameW(&picker) ? fs::path(file) : fs::path{};
}

bool start(const fs::path& root, std::wstring args, DWORD flags, Child& child, const fs::path& log = {}) {
    STARTUPINFOW startup{};
    startup.cb = sizeof startup;
    PROCESS_INFORMATION info{};
    HANDLE output = INVALID_HANDLE_VALUE;
    HANDLE input = INVALID_HANDLE_VALUE;
    if (!log.empty()) {
        SECURITY_ATTRIBUTES inheritable{sizeof inheritable, nullptr, TRUE};
        output = CreateFileW(log.c_str(), GENERIC_WRITE, FILE_SHARE_READ, &inheritable, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
        input = CreateFileW(L"NUL", GENERIC_READ, FILE_SHARE_READ, &inheritable, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
        if (output == INVALID_HANDLE_VALUE || input == INVALID_HANDLE_VALUE) {
            if (output != INVALID_HANDLE_VALUE) CloseHandle(output);
            if (input != INVALID_HANDLE_VALUE) CloseHandle(input);
            return false;
        }
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdInput = input;
        startup.hStdOutput = startup.hStdError = output;
    }
    std::wstring command = L"powershell.exe -NoProfile -ExecutionPolicy Bypass " + args;
    const bool launched = CreateProcessW(nullptr, command.data(), nullptr, nullptr, !log.empty(), flags, nullptr,
                                          root.c_str(), &startup, &info);
    if (output != INVALID_HANDLE_VALUE) CloseHandle(output);
    if (input != INVALID_HANDLE_VALUE) CloseHandle(input);
    if (!launched) return false;
    CloseHandle(info.hThread);
    child.process = info.hProcess;
    return true;
}

void open(const fs::path& path) { ShellExecuteW(nullptr, L"open", path.c_str(), nullptr, nullptr, SW_SHOWNORMAL); }

bool logInUse(const fs::path& path) {
    const auto probe = CreateFileW(path.c_str(), FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                   nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (probe == INVALID_HANDLE_VALUE) return GetLastError() == ERROR_SHARING_VIOLATION;
    CloseHandle(probe);
    return false;
}

bool shortcut(const char* id, Icon icon, const char* title, const char* detail, float width) {
    const ImVec2 start = ImGui::GetCursorScreenPos();
    const float height = Dp(102);
    const bool pressed = ImGui::InvisibleButton(id, {width, height});
    auto* draw = ImGui::GetWindowDrawList();
    const ImVec2 end{start.x + width, start.y + height};
    draw->AddRectFilled(start, end, ui::Col(ImGui::IsItemHovered() ? ui::color::card_hover : ui::color::card), Dp(14));
    draw->AddRect(start, end, ui::Col(ui::color::border), Dp(14));
    ui::DrawIcon(draw, icon, {start.x + Dp(24), start.y + Dp(27)}, Dp(17), ui::Col(ui::color::accent));
    ui::DrawLabel(draw, ui::CurrentFonts().caption, {start.x + Dp(45), start.y + Dp(20)}, ui::Col(ui::color::muted), title);
    ui::DrawLabel(draw, ui::CurrentFonts().label, {start.x + Dp(16), start.y + Dp(54)}, ui::Col(ui::color::text), detail);
    ui::DrawChevron(draw, {end.x - Dp(19), start.y + Dp(27)}, Dp(9), ui::Col(ui::color::muted));
    return pressed;
}

void hero(SDL_Texture* photo, ImFont* headline, bool ready) {
    const float width = ImGui::GetContentRegionAvail().x;
    const float height = Dp(312);
    const ImVec2 p = ImGui::GetCursorScreenPos();
    auto* draw = ImGui::GetWindowDrawList();
    const ImVec2 end{p.x + width, p.y + height};
    draw->AddRectFilled(p, end, ui::Col(ui::color::window), Dp(16));
    if (photo) {
        float photoWidth{}, photoHeight{};
        if (SDL_GetTextureSize(photo, &photoWidth, &photoHeight)) {
            const float scale = std::max(width / photoWidth, height / photoHeight);
            const float cropX = width / (scale * photoWidth);
            const float cropY = height / (scale * photoHeight);
            draw->AddImageRounded(reinterpret_cast<ImTextureID>(photo), p, end,
                                  {0.5f - cropX * 0.5f, 0.06f * (1.0f - cropY)},
                                  {0.5f + cropX * 0.5f, cropY + 0.06f * (1.0f - cropY)},
                                  IM_COL32_WHITE, Dp(16));
            const auto ink = ui::Col(ui::color::window);
            draw->AddRectFilledMultiColor(p, {p.x + width * 0.8f, end.y},
                ink, ui::Col(ui::color::window, 0.04f), ui::Col(ui::color::window, 0.04f), ink);
            draw->AddRectFilledMultiColor({p.x, p.y + height * 0.52f}, end,
                ui::Col(ui::color::window, 0.0f), ui::Col(ui::color::window, 0.0f), ink, ink);
        }
    }
    const auto& fonts = ui::CurrentFonts();
    ui::DrawLabel(draw, fonts.caption, {p.x + Dp(24), p.y + Dp(128)}, ui::Col(ui::color::accent), "WII  /  NATIVE PC");
    draw->AddText(headline, Dp(51), {p.x + Dp(21), p.y + Dp(155)}, ui::Col(ui::color::text), "Mario Party 8");
    ui::DrawLabel(draw, fonts.body, {p.x + Dp(24), p.y + Dp(222)}, ui::Col(ui::color::text),
                  ready ? "Europe · PAL Rev 1" : "Select your PAL Rev 1 disc to get started");
    ImGui::Dummy({width, height});
}

struct Launcher {
    fs::path root;
    fs::path disc;
    json settings = json::object();
    json stored = json::object();
    Child child;
    std::vector<std::string> videoModes = fullscreenModes();
    std::deque<std::string> recentBuildLines;
    std::string status = "Settings loaded.";
    int page{};
    int displaySection{};
    int step = -1;
    float stepProgress{};
    std::streamoff buildLogOffset{};
    uint64_t nextLogRead{};
    uint64_t buildStarted{};
    uint64_t gameStarted{};
    bool buildFailed{};
    bool observingBuild{};
    bool repairRequested{};
    bool gameHasPicture{};
    bool usingRust{};
    bool rustReady() const {
        return fs::is_regular_file(root / "build/rust-port/hybrid/recomp/build/wii-recomp.exe");
    }

    explicit Launcher(fs::path path) : root(std::move(path)) {
        if (std::ifstream in(root / "settings.json", std::ios::binary); in) {
            try {
                in >> settings;
                if (!settings.is_object()) throw std::runtime_error("settings must be an object");
                for (const char* key : {"discImage", "renderScale", "displayMode", "fullscreenMode", "windowFilter",
                                        "windowAspect", "primaryPointer", "presentMode", "controllerAttachment"}) {
                    if (settings.contains(key) && !settings[key].is_string()) settings.erase(key);
                }
                for (const char* key : {"windowWidth", "windowHeight", "displayLimit", "audioVolume",
                                        "mouseOffsetX", "mouseOffsetY"}) {
                    if (settings.contains(key) && !settings[key].is_number_integer()) settings.erase(key);
                }
                for (const char* key : {"customWindow", "capDisplay", "showFps", "muteAudio", "logFrameRate",
                                        "logFrameTimes", "logShaders", "nativeOnly"}) {
                    if (settings.contains(key) && !settings[key].is_boolean()) settings.erase(key);
                }
                disc = utf8Path(settings.value("discImage", ""));
            } catch (const std::exception&) {
                settings = json::object();
                status = "Settings unreadable. Defaults loaded.";
            }
        }
        stored = settings;
        if (logInUse(buildLog())) {
            observingBuild = true;
            page = 1;
            step = 0;
            status = "A previously started build is still running.";
        }
    }

    bool ready() const {
        return fs::is_regular_file(root / "play/wii-recomp.exe") && fs::is_regular_file(root / "play/games/RM8P01.wrd");
    }

    fs::path buildLog() const { return root / "build/launcher-setup.log"; }
    fs::path runtimeLog() const {
        return root / (usingRust ? "build/launcher-rust-game.log" : "build/launcher-game.log");
    }

    bool prepareLog(const fs::path& log) {
        std::error_code error;
        fs::create_directories(log.parent_path(), error);
        if (error) { status = "Could not create the log folder."; return false; }
        if (!fs::exists(log, error)) return true;
        auto previous = log;
        previous.replace_extension(".previous.log");
        if (MoveFileExW(log.c_str(), previous.c_str(), MOVEFILE_REPLACE_EXISTING)) return true;
        status = "Could not archive the previous log. Check for an active session.";
        return false;
    }

    void readBuildProgress() {
        std::ifstream log(buildLog(), std::ios::binary);
        log.seekg(buildLogOffset);
        std::string line;
        const auto advance = [&](int phase) {
            if (phase > step) { step = phase; stepProgress = 0.0f; }
        };
        while (std::getline(log, line)) {
            if (log.eof()) break; // Read an unfinished line again once its newline arrives.
            buildLogOffset = log.tellg();
            if (!line.empty() && line.back() == '\r') line.pop_back();
            if (!line.empty()) {
                if (recentBuildLines.size() == 6) recentBuildLines.pop_front();
                recentBuildLines.push_back(line.substr(0, 360));
            }
            if (line.starts_with("progress 0.05")) advance(0);
            if (line.starts_with("progress 0.15")) advance(1);
            if (line.find("== build the console") != std::string::npos) advance(2);
            if (line.find("== translate the program") != std::string::npos) advance(3);
            if (line.find("== compile the title") != std::string::npos) advance(4);
            if (line.find("== pack the recompiled disc image") != std::string::npos) advance(5);
            if (line.starts_with("progress 0.92")) advance(6);
            if (line.starts_with("progress 1 ")) advance(static_cast<int>(buildSteps.size()));
            unsigned done, total;
            if (step == 4 && std::sscanf(line.c_str(), "[%u/%u]", &done, &total) == 2 && total) {
                stepProgress = std::clamp(static_cast<float>(done) / total, 0.0f, 1.0f);
            }
            if (step == 6 && std::sscanf(line.c_str(), "install-copy %u", &done) == 1) {
                stepProgress = std::min(static_cast<float>(done) / 100, 1.0f);
            }
        }
    }

    bool save() {
        const auto temp = root / "settings.json.tmp";
        std::ofstream out(temp, std::ios::binary);
        out << settings.dump(2) << '\n';
        out.close();
        if (!out || !MoveFileExW(temp.c_str(), (root / "settings.json").c_str(), MOVEFILE_REPLACE_EXISTING)) {
            status = "Could not save settings.";
            return false;
        }
        stored = settings;
        status = "Settings saved.";
        return true;
    }

    void poll() {
        if (child.process && !child.building && !gameHasPicture && SDL_GetTicks() >= nextLogRead) {
            std::ifstream log(runtimeLog(), std::ios::binary);
            std::array<char, 65536> output;
            log.read(output.data(), output.size());
            gameHasPicture = std::string_view(output.data(), static_cast<std::size_t>(log.gcount())).find("\nframe 1: ") != std::string_view::npos;
            if (gameHasPicture) {
                status = "Game running.";
                std::ofstream timing(root / "build/launcher-startup.log", std::ios::app);
                timing << (usingRust ? "Rust hybrid" : "C runtime") << ": first rendered frame after "
                       << (SDL_GetTicks() - gameStarted) << " ms\n";
            }
            nextLogRead = SDL_GetTicks() + 250;
        }
        if ((observingBuild || (child.process && child.building)) && SDL_GetTicks() >= nextLogRead) {
            readBuildProgress();
            nextLogRead = SDL_GetTicks() + 250;
            if (observingBuild && !logInUse(buildLog())) {
                observingBuild = false;
                readBuildProgress();
                buildFailed = step < static_cast<int>(buildSteps.size()) || !ready();
                status = buildFailed ? "Build stopped. Open the build log." : "Build complete.";
            }
        }
        if (!child.process || WaitForSingleObject(child.process, 0) != WAIT_OBJECT_0) return;
        DWORD exitCode{};
        GetExitCodeProcess(child.process, &exitCode);
        CloseHandle(child.process);
        child.process = nullptr;
        if (child.building) {
            readBuildProgress();
            buildFailed = exitCode != 0 || !ready();
            if (!buildFailed) step = static_cast<int>(buildSteps.size());
            status = buildFailed ? "Build stopped. Check the build log." : "Build complete.";
        }
        else {
            gameHasPicture = false;
            status = exitCode == 0 ? "Ready to play." : "Game stopped with code " + std::to_string(exitCode) + ". Open the game log.";
        }
    }

    void play(bool rust = false) {
        usingRust = rust;
        if (!save() || !prepareLog(runtimeLog())) return;
        child.building = false;
        gameHasPicture = false;
        gameStarted = SDL_GetTicks();
        nextLogRead = 0;
        status = start(root, L"-File " + quoted(root / "play-windows.ps1") + (rust ? L" -Rust" : L""),
                       CREATE_NO_WINDOW, child, runtimeLog()) ? "Starting the game. Waiting for the first picture." : "Could not start the game.";
    }

    void build() {
        if (!save() || !prepareLog(buildLog())) return;
        repairRequested = false;
        child.building = true;
        step = 0;
        stepProgress = 0;
        buildLogOffset = 0;
        buildStarted = SDL_GetTicks();
        buildFailed = false;
        recentBuildLines.clear();
        const auto args = L"-File " + quoted(root / "setup-windows.ps1") + L" -Disc " + quoted(disc) + L" -ReportProgress";
        const bool launched = start(root, args, CREATE_NO_WINDOW, child, buildLog());
        buildFailed = !launched;
        status = launched ? "Installing the game." : "Could not start the build.";
    }

    void backup() {
        const auto source = root / "play/saves";
        if (!fs::is_directory(source)) { status = "No save data yet."; return; }
        SYSTEMTIME now{};
        GetLocalTime(&now);
        wchar_t name[40]{};
        swprintf(name, std::size(name), L"%04u-%02u-%02u_%02u-%02u-%02u-%03u",
                 now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds);
        const auto destination = root / "save-backups" / name;
        try {
            fs::create_directories(destination.parent_path());
            fs::copy(source, destination, fs::copy_options::recursive);
            status = "Backup created in save-backups.";
        } catch (const fs::filesystem_error&) {
            status = "Save backup failed. Check disk space and permissions.";
        }
    }

    void pageContent(SDL_Texture* photo, ImFont* headline, HWND owner) {
        const bool idle = !child.process && !observingBuild;
        if (page == 0) {
            const bool installed = ready();
            hero(photo, headline, installed);
            const auto run = ui::SplitPrimaryButton("play", "Play", Dp(235, 52),
                {Dp(46), Icon::Down, ImGui::IsPopupOpen("runtime-picker"), false}, idle && installed, Icon::Play);
            if (run.button) play();
            if (run.segment) ImGui::OpenPopup("runtime-picker");
            if (ImGui::BeginPopup("runtime-picker")) {
                if (ImGui::MenuItem("Play with the C runtime", nullptr, false, idle && installed)) play();
                if (ImGui::MenuItem("Play Rust hybrid (experimental)", nullptr, false, idle && installed && rustReady())) play(true);
                ImGui::EndPopup();
            }
            ImGui::SameLine();
            if (ui::SecondaryButton("setup", installed ? "Game files" : "Set up game", Dp(150, 52), true, Icon::Disc)) page = 1;
            ImGui::SameLine();
            ui::Chip(installed ? "Ready to play" : "Disc required", installed ? ui::color::success : ui::color::warning,
                     installed ? Icon::Check : Icon::Disc);
            ImGui::Dummy(Dp(0, 9));
            ImGui::Spacing();
            const float width = (ImGui::GetContentRegionAvail().x - Dp(24)) / 3;
            const auto mode = settings.value("displayMode", "windowed") == "fullscreen" ? "Fullscreen" : "Windowed";
            if (shortcut("display", Icon::Display, "Display", mode, width)) page = 2;
            ImGui::SameLine();
            const auto volume = settings.value("muteAudio", false) ? "Muted" : std::to_string(settings.value("audioVolume", 100)) + '%';
            if (shortcut("audio", Icon::Audio, "Audio", volume.c_str(), width)) page = 3;
            ImGui::SameLine();
            if (shortcut("controls", Icon::Gamepad, "Controls", "Player 1 settings", width)) page = 4;
            return;
        }
        if (page == 1) {
            ui::PageHeader("Build", "Mario Party 8 · Europe · Revision 1 · RM8P01");
            const bool installed = ready();
            const bool building = observingBuild || (child.process && child.building);
            if (!building) {
                ui::BeginCard("disc", "Disc image", installed ? "Native game package ready" : "Choose a PAL Rev 1 image to build", Icon::Disc);
                if (installed && !repairRequested) {
                    if (ui::SecondaryButton("repair", "Repair or rebuild", Dp(159, 40), idle, Icon::Refresh)) repairRequested = true;
                } else {
                    ImGui::TextWrapped("%s", disc.empty() ? "No image selected" : utf8(disc).c_str());
                    if (ui::SecondaryButton("browse", "Choose image", Dp(159, 40), idle, Icon::Folder)) {
                        if (auto file = pickDisc(owner); !file.empty()) {
                            disc = std::move(file);
                            settings["discImage"] = utf8(disc);
                        }
                    }
                    ImGui::SameLine();
                    if (ui::PrimaryButton("compile", installed ? "Rebuild game" : "Build game", Dp(159, 40),
                                          idle && fs::is_regular_file(disc), Icon::Play)) build();
                }
                ImGui::SameLine();
                if (ui::GhostButton("build-log", "Build log", Dp(118, 40), fs::is_regular_file(buildLog()), Icon::Clipboard)) open(buildLog());
                ui::EndCard();
            }
            if (step >= 0) {
                ui::BeginCard("install", buildFailed ? "Installation stopped" : "Installation progress", nullptr, Icon::Download);
                const auto phase = static_cast<std::size_t>(step);
                if (phase < buildSteps.size()) {
                    ui::Chip(buildSteps[phase], buildFailed ? ui::color::danger : ui::color::info,
                             buildFailed ? Icon::Error : Icon::Refresh);
                } else {
                    ui::Chip("Build complete", ui::color::success, Icon::Check);
                }
                if (!idle && buildStarted) {
                    ImGui::SameLine();
                    const auto seconds = (SDL_GetTicks() - buildStarted) / 1000;
                    ImGui::Text("Elapsed %llu:%02llu", static_cast<unsigned long long>(seconds / 60),
                                static_cast<unsigned long long>(seconds % 60));
                }
                const float progress = (step + stepProgress) / static_cast<float>(buildSteps.size());
                ImGui::ProgressBar(std::min(progress, 1.0f), Dp(-1, 21), "");
                if (!idle && step == 3) ImGui::TextWrapped("Translating the game can take several minutes.");
                ui::EndCard();
                if (ImGui::BeginTable("build-details", 2, ImGuiTableFlags_SizingStretchProp)) {
                    ImGui::TableSetupColumn("stages", ImGuiTableColumnFlags_WidthStretch, 0.85f);
                    ImGui::TableSetupColumn("messages", ImGuiTableColumnFlags_WidthStretch, 1.15f);
                    ImGui::TableNextColumn();
                    ui::BeginCard("stages", "Build stages", nullptr, Icon::Layers);
                    for (std::size_t i = 0; i < buildSteps.size(); ++i) {
                        const auto color = i < phase ? ui::color::success : i == phase ? ui::color::accent : ui::color::muted;
                        ui::TextWrappedColored(ui::CurrentFonts().body, color, buildSteps[i]);
                    }
                    ui::EndCard();
                    ImGui::TableNextColumn();
                    ui::BeginCard("log-tail", "Latest build messages", nullptr, Icon::Clipboard);
                    for (const auto& line : recentBuildLines) {
                        ui::TextWrappedColored(ui::CurrentFonts().caption, ui::color::muted, line.c_str());
                    }
                    if (ui::GhostButton("build-log-details", "Open full log", Dp(131, 37),
                                        fs::is_regular_file(buildLog()), Icon::Clipboard)) open(buildLog());
                    ui::EndCard();
                    ImGui::EndTable();
                }
            }
            return;
        }
        if (page == 2) {
            ui::PageHeader("Display", "Changes apply the next time you play.");
            if (ImGui::BeginTabBar("display-sections")) {
                if (ImGui::BeginTabItem("Resolution")) {
                    displaySection = 0;
                    ImGui::EndTabItem();
                }
                if (ImGui::BeginTabItem("Frame pacing")) {
                    displaySection = 1;
                    ImGui::EndTabItem();
                }
                ImGui::EndTabBar();
            }
            ImGui::Spacing();
            if (displaySection == 0) {
                ui::BeginCard("display", "Resolution and scaling", nullptr, Icon::Display);
                if (ui::BeginRows("resolution")) {
                    ui::Row("Internal render scale", "Higher scales sharpen 3D graphics and increase GPU load.");
                    choice("##scale", "renderScale", settings, scaleValues, scaleLabels, 2);
                    ui::Row("Upscaling filter", "Choose smooth scaling or preserve hard pixel edges.");
                    choice("##filter", "windowFilter", settings, windowFilters, windowFilterLabels);
                    ui::Row("Start in fullscreen", "F11 switches while playing.");
                    auto mode = settings.value("displayMode", "windowed") == "fullscreen";
                    if (ui::Toggle("fullscreen", &mode)) settings["displayMode"] = mode ? "fullscreen" : "windowed";
                    ui::Row("Fullscreen mode", "Modes are listed for the primary monitor. Unavailable modes use the desktop.");
                    fullscreenChoice(settings, videoModes);
                    ui::Row("Aspect ratio", "Keep the Wii picture's original proportions or fill the window.");
                    choice("##aspect", "windowAspect", settings, windowAspects, windowAspectLabels);
                    ui::Row("Custom window size");
                    toggle("customWindow", settings);
                    if (settings.value("customWindow", false)) {
                        ui::Row("Window width and height", "Enter dimensions in pixels.");
                        int size[]{settings.value("windowWidth", 1280), settings.value("windowHeight", 720)};
                        ImGui::SetNextItemWidth(Dp(245));
                        if (ImGui::InputInt2("##size", size)) {
                            settings["windowWidth"] = std::clamp(size[0], 320, 8192);
                            settings["windowHeight"] = std::clamp(size[1], 240, 8192);
                        }
                        if (!settings.contains("windowWidth")) settings["windowWidth"] = 1280;
                        if (!settings.contains("windowHeight")) settings["windowHeight"] = 720;
                    }
                    ui::EndRows();
                }
                ui::EndCard();
                return;
            }
            ui::BeginCard("frames", "Frame pacing", nullptr, Icon::Display);
            if (ui::BeginRows("pacing")) {
                ui::Row("Vulkan presentation", "Available modes depend on your graphics driver.");
                choice("##present", "presentMode", settings, presentModes, presentLabels);
                ui::Row("Cap display FPS", "PAL runs at 50 Hz. This cap only limits how often frames are sent to the display.");
                toggle("capDisplay", settings);
                if (settings.value("capDisplay", false)) {
                    ui::Row("Display FPS limit");
                    int fps = settings.value("displayLimit", 50);
                    ImGui::SetNextItemWidth(Dp(245));
                    if (ImGui::SliderInt("##limit", &fps, 30, 240, "%d FPS", ImGuiSliderFlags_AlwaysClamp) ||
                        !settings.contains("displayLimit")) {
                        settings["displayLimit"] = fps;
                    }
                }
                ui::Row("Show FPS in-game", "Show the Vulkan presentation rate in the top-left corner.");
                toggle("showFps", settings);
                ui::EndRows();
            }
            ui::EndCard();
            return;
        }
        if (page == 3) {
            ui::PageHeader("Audio", "Change the Windows playback level.");
            ui::BeginCard("audio", "Game sound", nullptr, Icon::Audio);
            if (ui::BeginRows("sound")) {
                ui::Row("Volume", "Set the playback level for the next game session.");
                int level = std::clamp(settings.value("audioVolume", 100), 0, 100);
                if (ui::PercentSlider("level", &level, Dp(245), "Off")) settings["audioVolume"] = level;
                ui::Row("Mute sound");
                toggle("muteAudio", settings);
                ui::EndRows();
            }
            ui::EndCard();
            return;
        }
        if (page == 4) {
            ui::PageHeader("Controls", "Configure the Wii Remote simulated for player 1.");
            ui::BeginCard("presets", "Play without a Wii Remote", nullptr, Icon::Mouse);
            if (ui::SecondaryButton("mouse-preset", "Keyboard + mouse", Dp(190, 40), true, Icon::Mouse)) {
                settings["primaryPointer"] = "mouse";
                settings["controllerAttachment"] = "none";
            }
            ImGui::SameLine();
            if (ui::SecondaryButton("pad-preset", "Gamepad + right stick", Dp(210, 40), true, Icon::Gamepad)) {
                settings["primaryPointer"] = "stick";
                settings["controllerAttachment"] = "none";
            }
            ui::EndCard();
            ui::BeginCard("p1", "Player 1", nullptr, Icon::Gamepad);
            if (ui::BeginRows("inputs")) {
                ui::Row("Pointer", "Mouse, controller gyro, or right stick.");
                choice("##pointer", "primaryPointer", settings, pointerValues, pointerLabels);
                ui::Row("Attachment", "Override the expansion attached to the Wii Remote.");
                choice("##attachment", "controllerAttachment", settings, attachments, attachmentLabels);
                ui::Row("Mouse cursor horizontal offset", "Positive moves the Wii pointer to the right.");
                int x = std::clamp(settings.value("mouseOffsetX", 0), -20, 20);
                ImGui::SetNextItemWidth(Dp(245));
                if (ImGui::SliderInt("##mouse-x", &x, -20, 20, "%d%%", ImGuiSliderFlags_AlwaysClamp)) settings["mouseOffsetX"] = x;
                ui::Row("Mouse cursor vertical offset", "Positive moves the Wii pointer down.");
                int y = std::clamp(settings.value("mouseOffsetY", 0), -20, 20);
                ImGui::SetNextItemWidth(Dp(245));
                if (ImGui::SliderInt("##mouse-y", &y, -20, 20, "%d%%", ImGuiSliderFlags_AlwaysClamp)) settings["mouseOffsetY"] = y;
                ui::EndRows();
            }
            ImGui::TextWrapped("A: Left click / Enter     B: Right click / Backspace     D-pad: Arrow keys");
            ImGui::TextWrapped("Shake: Q or the right shoulder button     Tilt: I / J / K / L     Accessory: F2");
            if (ui::SecondaryButton("mapping", "Edit controller mappings", Dp(220, 40),
                                    fs::is_regular_file(root / "play/controllers.ini"), Icon::Keyboard)) open(root / "play/controllers.ini");
            ui::EndCard();
            return;
        }
        if (page == 5) {
            ui::PageHeader("Save data", "Keep a backup of your local Wii saves.");
            ui::BeginCard("saves", "Local files", nullptr, Icon::Archive);
            if (ui::SecondaryButton("folder", "Open saves", Dp(164, 40), fs::is_directory(root / "play/saves"), Icon::Folder)) {
                open(root / "play/saves");
            }
            ImGui::SameLine();
            if (ui::PrimaryButton("backup", "Create backup", Dp(166, 40), idle && fs::is_directory(root / "play/saves"), Icon::Archive)) {
                backup();
            }
            if (fs::is_directory(root / "save-backups") &&
                ui::GhostButton("backups", "Open backups", Dp(164, 40), true, Icon::Folder)) open(root / "save-backups");
            ui::EndCard();
            return;
        }
        ui::PageHeader("Diagnostics", "Options for testing the Windows build.");
        ui::BeginCard("logs", "Session logs", nullptr, Icon::Clipboard);
        const auto gameLog = root / "build/launcher-game.log";
        const auto rustLog = root / "build/launcher-rust-game.log";
        if (ui::SecondaryButton("game-log", "Open game log", Dp(150, 40), fs::is_regular_file(gameLog), Icon::Clipboard)) open(gameLog);
        ImGui::SameLine();
        if (ui::SecondaryButton("setup-log", "Open build log", Dp(150, 40), fs::is_regular_file(buildLog()), Icon::Clipboard)) open(buildLog());
        ImGui::SameLine();
        if (ui::SecondaryButton("rust-log", "Open Rust log", Dp(150, 40), fs::is_regular_file(rustLog), Icon::Clipboard)) open(rustLog);
        ui::EndCard();
        ui::BeginCard("rust", "Experimental Rust hybrid", "Uses a separate save and cache directory.", Icon::Sliders);
        if (ui::SecondaryButton("play-rust", "Play Rust hybrid", Dp(178, 40),
                                idle && ready() && rustReady(), Icon::Play)) play(true);
        ui::EndCard();
        ui::BeginCard("diag", "Runtime logging", nullptr, Icon::Sliders);
        if (ui::BeginRows("diagrows")) {
            ui::Row("Log FPS", "Record rendered and presented frames per second in the game log.");
            toggle("logFrameRate", settings);
            ui::Row("Log frame times", "Report time between displayed frames.");
            toggle("logFrameTimes", settings);
            ui::Row("Log shader compilation", "Record shader and Vulkan pipeline compilation times.");
            toggle("logShaders", settings);
            ui::Row("Native-only", "Stop at an untranslated PowerPC address.");
            toggle("nativeOnly", settings);
            ui::EndRows();
        }
        ui::EndCard();
    }
};

} // namespace

int main(int argc, char** argv) {
    const bool smoke = argc >= 3 && std::string_view(argv[1]) == "--smoke";
    if (!SDL_Init(SDL_INIT_VIDEO)) return 1;
    SDL_Window* window = SDL_CreateWindow("Mario Party 8 Native", 1080, 690, SDL_WINDOW_RESIZABLE);
    if (!window) { SDL_Quit(); return 1; }
    SDL_SetWindowMinimumSize(window, 860, 590);
    SDL_Renderer* renderer = SDL_CreateRenderer(window, smoke ? "software" : nullptr);
    if (!renderer) { SDL_DestroyWindow(window); SDL_Quit(); return 1; }
    SDL_SetRenderVSync(renderer, 1);

    const auto project = utf8Path(SDL_GetBasePath());
    Launcher app(project);
    if (smoke && argc == 4) app.page = std::clamp(SDL_atoi(argv[3]), 0, 6);
    SDL_Surface* photo = SDL_LoadBMP(utf8(project / "assets/pacific-pier.bmp").c_str());
    SDL_Texture* texture = photo ? SDL_CreateTextureFromSurface(renderer, photo) : nullptr;
    SDL_DestroySurface(photo);
    auto owner = static_cast<HWND>(SDL_GetPointerProperty(SDL_GetWindowProperties(window), SDL_PROP_WINDOW_WIN32_HWND_POINTER, nullptr));

    IMGUI_CHECKVERSION();
    ImGui::CreateContext();
    ImGui::GetIO().IniFilename = nullptr;
    ImGui::GetIO().ConfigFlags |= ImGuiConfigFlags_NavEnableKeyboard;
    SDL_Rect available{};
    SDL_GetDisplayUsableBounds(SDL_GetDisplayForWindow(window), &available);
    const auto metrics = smoke ? ui::UiMetrics{} : ui::ComputeUiMetrics(
        {SDL_GetWindowDisplayScale(window), SDL_GetWindowPixelDensity(window)}, 0.0f,
        static_cast<float>(available.w), static_cast<float>(available.h));
    ui::SetUiScale(metrics.ui);
    ui::ApplyTheme(metrics.ui);
    const auto extent = ui::FitWindow(1080, 690, metrics.ui, static_cast<float>(available.w), static_cast<float>(available.h));
    SDL_SetWindowSize(window, extent.width, extent.height);
    SDL_SetWindowPosition(window, SDL_WINDOWPOS_CENTERED, SDL_WINDOWPOS_CENTERED);
    ImGui::GetIO().Fonts->Flags |= ImFontAtlasFlags_NoPowerOfTwoHeight;
    wchar_t windows[MAX_PATH]{};
    GetWindowsDirectoryW(windows, std::size(windows));
    const auto fonts = fs::path(windows) / "Fonts";
    ui::LoadFonts(utf8(fonts / "segoeui.ttf"), metrics.font_raster, metrics.density);
    ImFont* headline = ImGui::GetIO().Fonts->AddFontFromFileTTF(utf8(fonts / "segoeuib.ttf").c_str(),
                                                               51.0f * metrics.font_raster);
    if (!headline) headline = ui::CurrentFonts().title;
    ImGui_ImplSDL3_InitForSDLRenderer(window, renderer);
    ImGui_ImplSDLRenderer3_Init(renderer);

    auto& style = ImGui::GetStyle();
    style.TabBarBorderSize = 0.0f;
    style.Colors[ImGuiCol_Tab] = style.Colors[ImGuiCol_TabDimmed] = ui::color::card;
    style.Colors[ImGuiCol_TabHovered] = ui::color::card_hover;
    style.Colors[ImGuiCol_TabSelected] = style.Colors[ImGuiCol_TabDimmedSelected] = ui::color::accent_dark;
    style.Colors[ImGuiCol_TabSelectedOverline] = style.Colors[ImGuiCol_TabDimmedSelectedOverline] = ui::color::accent;
    style.Colors[ImGuiCol_PlotHistogram] = ui::color::accent;
    const std::array pages{"Play", "Build", "Display", "Audio", "Controls", "Save data", "Diagnostics"};
    const std::array icons{Icon::Play, Icon::Disc, Icon::Display, Icon::Audio, Icon::Gamepad, Icon::Archive, Icon::Sliders};
    bool running = true;
    bool launcherHidden = false;
    int result = 0;
    int smokeFrames = 0;
    while (running) {
        SDL_Event event;
        while (SDL_PollEvent(&event)) {
            ImGui_ImplSDL3_ProcessEvent(&event);
            if (event.type == SDL_EVENT_QUIT || event.type == SDL_EVENT_WINDOW_CLOSE_REQUESTED) running = false;
        }
        app.poll();
        if (!smoke && app.gameHasPicture != launcherHidden) {
            launcherHidden = app.gameHasPicture;
            if (launcherHidden) SDL_HideWindow(window);
            else SDL_ShowWindow(window);
        }
        if (launcherHidden) {
            SDL_Delay(100);
            continue;
        }
        ImGui_ImplSDLRenderer3_NewFrame();
        ImGui_ImplSDL3_NewFrame();
        ImGui::NewFrame();
        ImGui::SetNextWindowPos({0, 0});
        ImGui::SetNextWindowSize(ImGui::GetIO().DisplaySize);
        ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, {0, 0});
        ImGui::Begin("##root", nullptr, ImGuiWindowFlags_NoDecoration | ImGuiWindowFlags_NoMove | ImGuiWindowFlags_NoSavedSettings);
        ImGui::PopStyleVar();
        ImGui::PushStyleColor(ImGuiCol_ChildBg, ui::color::sidebar);
        ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, Dp(12, 17));
        ImGui::BeginChild("sidebar", Dp(194, 0), ImGuiChildFlags_AlwaysUseWindowPadding);
        ImGui::PopStyleVar();
        ImGui::PopStyleColor();
        ui::TextColored(ui::CurrentFonts().heading, ui::color::text, "MARIO PARTY 8");
        ui::TextColored(ui::CurrentFonts().caption, ui::color::muted, "Windows native build");
        ImGui::Dummy(Dp(0, 24));
        for (std::size_t i = 0; i < pages.size(); ++i) {
            if (ui::NavItem(pages[i], icons[i], app.page == i, ImGui::GetContentRegionAvail().x)) app.page = static_cast<int>(i);
        }
        ImGui::EndChild();
        ImGui::SameLine(0.0f, 0.0f);
        ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, Dp(22, 20));
        ImGui::BeginChild("content", Dp(0, -61), ImGuiChildFlags_AlwaysUseWindowPadding);
        ImGui::PopStyleVar();
        app.pageContent(texture, headline, owner);
        ImGui::EndChild();
        ImGui::SetCursorPos({Dp(215), ImGui::GetIO().DisplaySize.y - Dp(54)});
        ui::TextColored(ui::CurrentFonts().caption, ui::color::muted, app.status.c_str());
        ImGui::SameLine(ImGui::GetIO().DisplaySize.x - Dp(148));
        if (ui::SecondaryButton("save", "Save settings", Dp(128, 37), app.settings != app.stored, Icon::Check)) app.save();
        ImGui::End();
        ImGui::Render();
        SDL_SetRenderDrawColor(renderer, 10, 14, 23, 255);
        SDL_RenderClear(renderer);
        ImGui_ImplSDLRenderer3_RenderDrawData(ImGui::GetDrawData(), renderer);
        if (smoke && ++smokeFrames >= 4) {
            SDL_Surface* screenshot = SDL_RenderReadPixels(renderer, nullptr);
            result = screenshot && SDL_SaveBMP(screenshot, argv[2]) ? 0 : 1;
            SDL_DestroySurface(screenshot);
            running = false;
        }
        SDL_RenderPresent(renderer);
    }
    ImGui_ImplSDLRenderer3_Shutdown();
    ImGui_ImplSDL3_Shutdown();
    ImGui::DestroyContext();
    SDL_DestroyTexture(texture);
    SDL_DestroyRenderer(renderer);
    SDL_DestroyWindow(window);
    SDL_Quit();
    return result;
}
