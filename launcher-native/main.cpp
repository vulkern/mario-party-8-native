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
#include <cfloat>
#include <deque>
#include <filesystem>
#include <fstream>
#include <string>
#include <utility>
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
constexpr std::array runtimeValues{"standard", "rust", "pal60"};
constexpr std::array runtimeLabels{"C runtime", "Rust hybrid (experimental)", "Rust hybrid PAL60 (experimental)"};
enum BuildStep { Tools, Disc, Host, Translate, Compile, Package, Install, Verify, BuildComplete };
constexpr std::array buildSteps{
    "Check build tools", "Extract and verify the Wii disc", "Build the Windows runtime",
    "Translate PowerPC code to C", "Compile the native title library", "Pack the game and shader recipes",
    "Install local files", "Verify the installed files",
};
static_assert(buildSteps.size() == BuildComplete);

enum StartupStep { LoadGame, PrepareShaders, RenderFirstFrame, StartupComplete };
constexpr std::array startupSteps{"Load the native title", "Prepare known Vulkan shaders", "Render the first frame"};
static_assert(startupSteps.size() == StartupComplete);

struct Child {
    HANDLE process{};
    bool building{};
    ~Child() { if (process) CloseHandle(process); }
};

enum class Appearance { System, Light, Dark };
constexpr std::array appearanceKeys{"system", "light", "dark"};
constexpr std::array appearanceLabels{"System", "Light", "Dark"};

Appearance readAppearance(const fs::path& root) {
    std::ifstream input(root / "launcher-appearance");
    std::string stored;
    input >> stored;
    const auto found = std::find(appearanceKeys.begin(), appearanceKeys.end(), stored);
    return found == appearanceKeys.end() ? Appearance::System :
        static_cast<Appearance>(found - appearanceKeys.begin());
}

bool darkAppearance(Appearance appearance) {
    return appearance == Appearance::Dark ||
        (appearance == Appearance::System && SDL_GetSystemTheme() != SDL_SYSTEM_THEME_LIGHT);
}

bool storeAppearance(const fs::path& root, Appearance appearance) {
    const auto target = root / "launcher-appearance";
    const auto temp = root / (L"launcher-appearance-" + std::to_wstring(GetCurrentProcessId()) + L".tmp");
    std::ofstream out(temp);
    out << appearanceKeys[static_cast<std::size_t>(appearance)] << '\n';
    out.close();
    if (out && MoveFileExW(temp.c_str(), target.c_str(), MOVEFILE_REPLACE_EXISTING)) return true;
    std::error_code error;
    fs::remove(temp, error);
    return false;
}

void applyAppearance(bool dark, float scale, HWND owner) {
    ui::color::SetDark(dark);
    ui::ApplyTheme(scale);
    auto& style = ImGui::GetStyle();
    style.TabBarBorderSize = 0.0f;
    style.Colors[ImGuiCol_Tab] = style.Colors[ImGuiCol_TabDimmed] = ui::color::card;
    style.Colors[ImGuiCol_TabHovered] = ui::color::card_hover;
    style.Colors[ImGuiCol_TabSelected] = style.Colors[ImGuiCol_TabDimmedSelected] = ui::color::field;
    style.Colors[ImGuiCol_TabSelectedOverline] = style.Colors[ImGuiCol_TabDimmedSelectedOverline] = ui::color::border;
    style.Colors[ImGuiCol_PlotHistogram] = ui::color::accent;
    if (const auto dwm = LoadLibraryExW(L"dwmapi.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32)) {
        using SetAttribute = HRESULT (WINAPI*)(HWND, DWORD, LPCVOID, DWORD);
        const auto set = reinterpret_cast<SetAttribute>(GetProcAddress(dwm, "DwmSetWindowAttribute"));
        const BOOL enabled = dark;
        constexpr DWORD immersiveDarkMode = 20;
        if (set && owner) set(owner, immersiveDarkMode, &enabled, sizeof(enabled));
        FreeLibrary(dwm);
    }
}

bool chooseAppearance(Appearance& appearance) {
    const auto width = ImGui::GetContentRegionAvail().x;
    if (ui::SecondaryButton("appearance", "Appearance", {width, Dp(34)}, true, Icon::Sliders)) {
        ImGui::OpenPopup("appearance-menu");
    }
    ImGui::SetNextWindowPos(ImGui::GetItemRectMin(), ImGuiCond_Appearing, {0.0f, 1.0f});
    ImGui::SetNextWindowSize({width, 0}, ImGuiCond_Appearing);
    if (!ImGui::BeginPopup("appearance-menu")) return false;
    bool changed = false;
    for (std::size_t index = 0; index < appearanceLabels.size(); ++index) {
        const auto option = static_cast<Appearance>(index);
        if (ImGui::MenuItem(appearanceLabels[index], nullptr, appearance == option) && appearance != option) {
            appearance = option;
            changed = true;
        }
    }
    ImGui::EndPopup();
    return changed;
}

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

SDL_Texture* loadBanner(SDL_Renderer* renderer, const fs::path& root) {
    const auto cache = root / "build/launcher-art/RM8P01.bmp";
    const auto extractor = root / "wii-banner-art.exe";
    std::error_code error;
    if (!fs::is_regular_file(cache, error) && fs::is_regular_file(extractor, error)) {
        const auto extracted = root / "build/runtime/recomp/build-RM8P01";
        for (fs::directory_iterator dir(extracted, error), end; !error && dir != end; dir.increment(error)) {
            if (!dir->path().filename().native().starts_with(L"disc-")) continue;
            std::array<char, 8> header{};
            std::ifstream discHeader(dir->path() / "disc/header.bin", std::ios::binary);
            if (!discHeader.read(header.data(), header.size()) ||
                std::string_view(header.data(), 6) != "RM8P01" || header[7] != 1) continue;
            const auto source = dir->path() / "files/opening.bnr";
            if (!fs::is_regular_file(source, error)) { error.clear(); continue; }
            fs::create_directories(cache.parent_path(), error);
            if (error) break;
            const auto temp = cache.parent_path() / (L"banner-" + std::to_wstring(GetCurrentProcessId()) + L".bmp");
            std::wstring command = quoted(extractor) + L" " + quoted(source) + L" " + quoted(temp);
            STARTUPINFOW startup{};
            startup.cb = sizeof startup;
            PROCESS_INFORMATION info{};
            if (!CreateProcessW(extractor.c_str(), command.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW,
                                nullptr, root.c_str(), &startup, &info)) break;
            CloseHandle(info.hThread);
            DWORD exitCode = 1;
            if (WaitForSingleObject(info.hProcess, 1500) == WAIT_OBJECT_0) {
                GetExitCodeProcess(info.hProcess, &exitCode);
            } else {
                TerminateProcess(info.hProcess, 1);
            }
            CloseHandle(info.hProcess);
            if (exitCode == 0) MoveFileExW(temp.c_str(), cache.c_str(), MOVEFILE_REPLACE_EXISTING);
            fs::remove(temp, error);
            if (exitCode == 0) break;
            error.clear();
        }
    }
    SDL_Surface* image = SDL_LoadBMP(utf8(cache).c_str());
    SDL_Texture* texture = image ? SDL_CreateTextureFromSurface(renderer, image) : nullptr;
    SDL_DestroySurface(image);
    return texture;
}

void open(const fs::path& path) { ShellExecuteW(nullptr, L"open", path.c_str(), nullptr, nullptr, SW_SHOWNORMAL); }

bool logInUse(const fs::path& path) {
    const auto probe = CreateFileW(path.c_str(), FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                   nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (probe == INVALID_HANDLE_VALUE) return GetLastError() == ERROR_SHARING_VIOLATION;
    CloseHandle(probe);
    return false;
}

template <class Consume>
void readCompleteLogLines(const fs::path& path, std::streamoff& offset, Consume consume) {
    std::ifstream log(path, std::ios::binary);
    log.seekg(offset);
    std::string line;
    while (std::getline(log, line)) {
        if (log.eof()) break; // Retry an incomplete line once its newline is available.
        offset = log.tellg();
        if (!line.empty() && line.back() == '\r') line.pop_back();
        if (!consume(line)) break;
    }
}

template <std::size_t N>
void checklist(const char* id, const std::array<const char*, N>& labels, int current, bool failed = false) {
    if (!ImGui::BeginTable(id, 2, ImGuiTableFlags_SizingStretchProp)) return;
    ImGui::TableSetupColumn("Step", ImGuiTableColumnFlags_WidthStretch);
    ImGui::TableSetupColumn("Status", ImGuiTableColumnFlags_WidthFixed, Dp(79));
    for (int i = 0; i < static_cast<int>(N); ++i) {
        const bool active = i == current;
        const bool done = i < current;
        const auto tint = active ? (failed ? ui::color::danger : ui::color::accent) :
                          done ? ui::color::success : ui::color::muted;
        const char* state = active ? (failed ? "Stopped" : "In progress") : done ? "Done" : "Pending";
        const Icon icon = active ? (failed ? Icon::Error : Icon::Play) : done ? Icon::Check : Icon::None;
        ImGui::TableNextRow(0, Dp(28));
        if (active) ImGui::TableSetBgColor(ImGuiTableBgTarget_RowBg0, ui::Col(tint, 0.12f));
        ImGui::TableNextColumn();
        const auto pos = ImGui::GetCursorScreenPos();
        const auto center = ImVec2{pos.x + Dp(8), pos.y + Dp(10)};
        auto* draw = ImGui::GetWindowDrawList();
        if (icon == Icon::None) draw->AddCircle(center, Dp(3.5f), ui::Col(tint));
        else ui::DrawIcon(draw, icon, center, Dp(13), ui::Col(tint));
        ImGui::Dummy(Dp(17, 2));
        ImGui::SameLine(0, Dp(3));
        ui::TextWrappedColored(ui::CurrentFonts().body, active || done ? ui::color::text : ui::color::muted, labels[i]);
        ImGui::TableNextColumn();
        ui::TextColored(ui::CurrentFonts().caption, tint, state);
    }
    ImGui::EndTable();
}

bool settingLink(const char* id, Icon icon, const char* title, const char* detail) {
    const ImVec2 start = ImGui::GetCursorScreenPos();
    const float width = ImGui::GetContentRegionAvail().x;
    const float height = Dp(43);
    const bool pressed = ImGui::InvisibleButton(id, {width, height});
    auto* draw = ImGui::GetWindowDrawList();
    const ImVec2 end{start.x + width, start.y + height};
    if (ImGui::IsItemHovered() || ImGui::IsItemFocused()) {
        draw->AddRectFilled(start, end, ui::Col(ui::color::card_hover), Dp(7));
    }
    const auto centerY = start.y + height * 0.5f;
    const auto& fonts = ui::CurrentFonts();
    const auto labelSize = ui::TextSize(fonts.body, title);
    const auto valueSize = ui::TextSize(fonts.caption, detail);
    ui::DrawIcon(draw, icon, {start.x + Dp(16), centerY}, Dp(16), ui::Col(ui::color::muted));
    ui::DrawLabel(draw, fonts.body, {start.x + Dp(35), centerY - labelSize.y * 0.5f}, ui::Col(ui::color::text), title);
    ui::DrawLabel(draw, fonts.caption, {end.x - Dp(29) - valueSize.x, centerY - valueSize.y * 0.5f},
                  ui::Col(ui::color::muted), detail);
    ui::DrawChevron(draw, {end.x - Dp(12), centerY}, Dp(8), ui::Col(ui::color::muted));
    return pressed;
}

void artwork(ImDrawList* draw, SDL_Texture* texture, ImVec2 start, ImVec2 end) {
    float width{}, height{};
    if (!texture || !SDL_GetTextureSize(texture, &width, &height)) return;
    const float scale = std::min((end.x - start.x) / width, (end.y - start.y) / height);
    const ImVec2 center{(start.x + end.x) * 0.5f, (start.y + end.y) * 0.5f};
    const ImVec2 half{width * scale * 0.5f, height * scale * 0.5f};
    draw->AddImage(reinterpret_cast<ImTextureID>(texture),
                   {center.x - half.x, center.y - half.y}, {center.x + half.x, center.y + half.y});
}

void hero(SDL_Texture* banner, ImFont* headline, bool compact) {
    const float width = ImGui::GetContentRegionAvail().x;
    const float height = Dp(compact ? 166 : 184);
    const ImVec2 p = ImGui::GetCursorScreenPos();
    auto* draw = ImGui::GetWindowDrawList();
    const ImVec2 end{p.x + width, p.y + height};
    draw->AddRectFilled(p, end, ui::Col(ui::color::card), Dp(10));
    draw->AddRect(p, end, ui::Col(ui::color::border), Dp(10));
    if (banner) {
        artwork(draw, banner, {p.x + Dp(34), p.y + Dp(26)}, {end.x - Dp(34), end.y - Dp(26)});
    } else {
        constexpr const char* title = "Mario Party 8";
        const float size = Dp(44);
        const auto label = headline->CalcTextSizeA(size, FLT_MAX, 0.0f, title);
        draw->AddText(headline, size, {p.x + (width - label.x) * 0.5f, p.y + (height - label.y) * 0.5f},
                      ui::Col(ui::color::text), title);
    }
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
    int startupStep = LoadGame;
    float stepProgress{};
    std::streamoff buildLogOffset{};
    std::streamoff runtimeLogOffset{};
    uint64_t nextLogRead{};
    uint64_t buildStarted{};
    uint64_t gameStarted{};
    bool buildFailed{};
    bool observingBuild{};
    bool repairRequested{};
    bool gameHasPicture{};
    bool library{};
    bool playAfterBuild{};
    enum class Runtime { Standard, Rust, Pal60 };
    Runtime runtime = Runtime::Standard;
    bool rustReady() const {
        return fs::is_regular_file(root / "build/rust-port/hybrid/recomp/build/wii-recomp.exe");
    }

    bool pal60Ready() const {
        return rustReady() && fs::is_regular_file(root / "build/runtime/recomp/build-RM8P01/title-pal60.dll");
    }

    explicit Launcher(fs::path path, bool libraryMode) : root(std::move(path)), library(libraryMode) {
        if (library) page = 7;
        if (std::ifstream in(root / "settings.json", std::ios::binary); in) {
            try {
                in >> settings;
                if (!settings.is_object()) throw std::runtime_error("settings must be an object");
                for (const char* key : {"discImage", "renderScale", "displayMode", "fullscreenMode", "windowFilter",
                                        "windowAspect", "primaryPointer", "presentMode", "controllerAttachment",
                                        "launcherRuntime"}) {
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
            step = Tools;
            status = "A previously started build is still running.";
        }
    }

    bool ready() const {
        return fs::is_regular_file(root / "play/wii-recomp.exe") && fs::is_regular_file(root / "play/games/RM8P01.wrd");
    }

    fs::path buildLog() const { return root / "build/launcher-setup.log"; }
    fs::path runtimeLog() const {
        return root / (runtime == Runtime::Pal60 ? "build/launcher-pal60-game.log" :
                       runtime == Runtime::Rust ? "build/launcher-rust-game.log" : "build/launcher-game.log");
    }

    const char* runtimeName() const {
        if (runtime == Runtime::Pal60) return "Rust hybrid PAL60";
        if (runtime == Runtime::Rust) return "Rust hybrid";
        return "C runtime";
    }

    Runtime preferredRuntime() const {
        const auto value = settings.value("launcherRuntime", "standard");
        if (value == "pal60") return Runtime::Pal60;
        if (value == "rust") return Runtime::Rust;
        return Runtime::Standard;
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
        const auto advance = [&](int phase) {
            if (phase > step) { step = phase; stepProgress = 0.0f; }
        };
        readCompleteLogLines(buildLog(), buildLogOffset, [&](const std::string& line) {
            if (!line.empty()) {
                if (recentBuildLines.size() == 6) recentBuildLines.pop_front();
                recentBuildLines.push_back(line.substr(0, 360));
            }
            if (line.starts_with("progress 0.05 ")) advance(Tools);
            if (line.starts_with("progress 0.15 ")) advance(Disc);
            if (line == "== build the console") advance(Host);
            if (line == "== translate the program") advance(Translate);
            if (line == "== compile the title") advance(Compile);
            if (line == "== pack the recompiled disc image") advance(Package);
            if (line.starts_with("progress 0.92 ")) advance(Install);
            if (line.starts_with("progress 0.98 ")) advance(Verify);
            if (line.starts_with("progress 1 ")) advance(BuildComplete);
            unsigned done, total;
            if (step == Compile && std::sscanf(line.c_str(), "[%u/%u]", &done, &total) == 2 && total) {
                stepProgress = std::clamp(static_cast<float>(done) / total, 0.0f, 1.0f);
            }
            if (step == Install && std::sscanf(line.c_str(), "install-copy %u", &done) == 1) {
                stepProgress = std::min(static_cast<float>(done) / 100, 1.0f);
            }
            return true;
        });
    }

    void readStartupProgress() {
        readCompleteLogLines(runtimeLog(), runtimeLogOffset, [&](const std::string& line) {
            if (line.starts_with("shader recipes: preparing ")) {
                startupStep = PrepareShaders;
            } else if (line.starts_with("shader recipes: ") && line.find(" ready") != std::string::npos) {
                startupStep = RenderFirstFrame;
            }
            if (line.starts_with("frame 1: ")) startupStep = StartupComplete;
            return startupStep < StartupComplete;
        });
        gameHasPicture = startupStep == StartupComplete;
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
            readStartupProgress();
            if (gameHasPicture) {
                status = "Game running.";
                std::ofstream timing(root / "build/launcher-startup.log", std::ios::app);
                timing << runtimeName() << ": first rendered frame after "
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
                buildFailed = step < BuildComplete || !ready();
                if (buildFailed && step == BuildComplete) step = Verify;
                status = buildFailed ? "Build stopped. Open the build log." : "Build complete.";
                if (std::exchange(playAfterBuild, false) && !buildFailed) play(preferredRuntime());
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
            if (!buildFailed) step = BuildComplete;
            else if (step == BuildComplete) step = Verify;
            status = buildFailed ? "Build stopped. Check the build log." : "Build complete.";
            if (std::exchange(playAfterBuild, false) && !buildFailed) play(preferredRuntime());
        }
        else {
            gameHasPicture = false;
            status = exitCode == 0 ? "Ready to play." : "Game stopped with code " + std::to_string(exitCode) + ". Open the game log.";
        }
    }

    void play(Runtime selected = Runtime::Standard) {
        if ((selected == Runtime::Rust && !rustReady()) || (selected == Runtime::Pal60 && !pal60Ready())) {
            status = "The selected experimental runtime is unavailable. Check Advanced.";
            return;
        }
        runtime = selected;
        settings["launcherRuntime"] = selected == Runtime::Pal60 ? "pal60" :
                                      selected == Runtime::Rust ? "rust" : "standard";
        if (!save() || !prepareLog(runtimeLog())) return;
        child.building = false;
        gameHasPicture = false;
        startupStep = LoadGame;
        runtimeLogOffset = 0;
        gameStarted = SDL_GetTicks();
        nextLogRead = 0;
        const wchar_t* args = selected == Runtime::Pal60 ? L" -Rust -Pal60" : selected == Runtime::Rust ? L" -Rust" : L"";
        const bool launched = start(root, L"-File " + quoted(root / "play-windows.ps1") + args,
                                    CREATE_NO_WINDOW, child, runtimeLog());
        if (launched) page = library ? 7 : 0;
        status = launched ? "Starting the game." : "Could not start the game.";
    }

    void build() {
        if (!save() || !prepareLog(buildLog())) return;
        repairRequested = false;
        child.building = true;
        step = Tools;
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

    void requestPlay(HWND owner) {
        if (ready()) {
            play(preferredRuntime());
            return;
        }
        if (!fs::is_regular_file(disc)) {
            auto file = pickDisc(owner);
            if (file.empty()) return;
            disc = std::move(file);
            settings["discImage"] = utf8(disc);
        }
        if (observingBuild || (child.process && child.building)) {
            playAfterBuild = true;
            page = 1;
            return;
        }
        build();
        playAfterBuild = child.process && child.building;
        page = 1;
    }

    void libraryContent(SDL_Texture* banner, HWND owner, bool idle) {
        ui::PageHeader("Library", nullptr);
        if (!ImGui::BeginTable("library-layout", 2, ImGuiTableFlags_SizingStretchProp)) return;
        ImGui::TableSetupColumn("games", ImGuiTableColumnFlags_WidthStretch, 0.76f);
        ImGui::TableSetupColumn("selected-game", ImGuiTableColumnFlags_WidthStretch, 1.24f);
        ImGui::TableNextColumn();
        const bool installed = ready();
        ui::TextColored(ui::CurrentFonts().caption, ui::color::muted, "Games");
        ui::NavItem("Mario Party 8", Icon::Gamepad, true, ImGui::GetContentRegionAvail().x);
        ImGui::TableNextColumn();
        hero(banner, ui::CurrentFonts().title, false);
        ui::TextColored(ui::CurrentFonts().heading, ui::color::text, "Mario Party 8");
        ui::TextColored(ui::CurrentFonts().caption, ui::color::muted,
                        installed ? "Wii · PAL Rev 1 · Installed" : "Wii · PAL Rev 1 · Setup required");
        if (ui::PrimaryButton("library-play", installed ? "Play" : "Set up and play", Dp(154, 40), idle, Icon::Play)) {
            requestPlay(owner);
        }
        ImGui::SameLine();
        if (ui::GhostButton("library-options", "Settings", Dp(115, 40), true, Icon::Gear)) page = 2;
        ImGui::EndTable();
    }

    void pageContent(SDL_Texture* banner, ImFont* headline, HWND owner) {
        const bool idle = !child.process && !observingBuild;
        if (page == 0 || page == 7) {
            if (child.process && !child.building && !gameHasPicture) {
                ui::PageHeader("Starting Mario Party 8", runtimeName());
                ui::BeginCard("startup", "Game startup", nullptr, Icon::Play);
                checklist("startup-steps", startupSteps, startupStep);
                if (ui::GhostButton("startup-log", "Open game log", Dp(134, 38),
                                    fs::is_regular_file(runtimeLog()), Icon::Clipboard)) open(runtimeLog());
                ui::EndCard();
                return;
            }
            if (page == 7) {
                libraryContent(banner, owner, idle);
                return;
            }
            const bool installed = ready();
            hero(banner, headline, !library);
            const float segmentWidth = Dp(46);
            const auto run = ui::SplitPrimaryButton("play", installed ? "Play" : "Set up and play",
                {std::max(Dp(120), ImGui::GetContentRegionAvail().x - segmentWidth), Dp(48)},
                {segmentWidth, Icon::Down, ImGui::IsPopupOpen("runtime-picker"), false}, idle, Icon::Play);
            if (run.button) requestPlay(owner);
            if (run.segment) ImGui::OpenPopup("runtime-picker");
            if (ImGui::BeginPopup("runtime-picker")) {
                if (ImGui::MenuItem("Play with the C runtime", nullptr, false, idle && installed)) play();
                if (ImGui::MenuItem("Play Rust hybrid (experimental)", nullptr, false, idle && installed && rustReady())) play(Runtime::Rust);
                if (pal60Ready() && ImGui::MenuItem("Play Rust hybrid PAL60 (experimental)", nullptr, false, idle && installed)) play(Runtime::Pal60);
                ImGui::EndPopup();
            }
            if (settingLink("setup", Icon::Disc, "Game files", installed ? "Installed" : "Disc required")) page = 1;
            ImGui::Separator();
            const auto mode = settings.value("displayMode", "windowed") == "fullscreen" ? "Fullscreen" : "Windowed";
            if (settingLink("display", Icon::Display, "Graphics", mode)) page = 2;
            const auto volume = settings.value("muteAudio", false) ? "Muted" : std::to_string(settings.value("audioVolume", 100)) + '%';
            if (settingLink("audio", Icon::Audio, "Audio", volume.c_str())) page = 3;
            if (settingLink("controls", Icon::Gamepad, "Controller", "Player 1")) page = 4;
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
                ui::BeginCard("install", buildFailed ? "Installation stopped" : step == BuildComplete ? "Build complete" : "Installing",
                              nullptr, Icon::Download);
                if (step == BuildComplete) {
                    ui::Chip("Ready to play", ui::color::success, Icon::Check);
                } else if (buildFailed) {
                    ui::Chip("Open the build log for details", ui::color::danger, Icon::Error);
                } else {
                    const auto count = std::to_string(step) + " of " + std::to_string(BuildComplete) + " steps complete";
                    ui::TextColored(ui::CurrentFonts().caption, ui::color::muted, count.c_str());
                }
                if (building && buildStarted) {
                    ImGui::SameLine();
                    const auto seconds = (SDL_GetTicks() - buildStarted) / 1000;
                    ImGui::Text("Elapsed %llu:%02llu", static_cast<unsigned long long>(seconds / 60),
                                static_cast<unsigned long long>(seconds % 60));
                }
                const float progress = (step + stepProgress) / static_cast<float>(BuildComplete);
                ImGui::ProgressBar(std::min(progress, 1.0f), Dp(-1, 12), "");
                if (building && step == Translate) ImGui::TextWrapped("Translating PowerPC code can take several minutes.");
                ui::EndCard();
                if (ImGui::BeginTable("build-details", 2, ImGuiTableFlags_SizingStretchProp)) {
                    ImGui::TableSetupColumn("stages", ImGuiTableColumnFlags_WidthStretch, 1.12f);
                    ImGui::TableSetupColumn("messages", ImGuiTableColumnFlags_WidthStretch, 0.88f);
                    ImGui::TableNextColumn();
                    ui::BeginCard("stages", "Build checklist", nullptr, Icon::Layers);
                    checklist("build-steps", buildSteps, step, buildFailed);
                    ui::EndCard();
                    ImGui::TableNextColumn();
                    ui::BeginCard("log-tail", "Build log", nullptr, Icon::Clipboard);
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
        if (ui::BeginRows("default-runtime")) {
            ui::Row("Preferred runtime", "Used by Play in the library and the standalone launcher.");
            choice("##runtime", "launcherRuntime", settings, runtimeValues, runtimeLabels);
            ui::EndRows();
        }
        if (ui::SecondaryButton("play-rust", "Play Rust hybrid", Dp(178, 40),
                                idle && ready() && rustReady(), Icon::Play)) play(Runtime::Rust);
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
    const bool library = argc >= 2 && (std::string_view(argv[1]) == "--library" ||
        (smoke && argc >= 4 && std::string_view(argv[3]) == "library"));
    const int windowWidth = library ? 1080 : 840;
    const int windowHeight = library ? 690 : 650;
    if (!SDL_Init(SDL_INIT_VIDEO)) return 1;
    SDL_Window* window = SDL_CreateWindow(library ? "Wii Recomp" : "Mario Party 8", windowWidth, windowHeight,
                                         SDL_WINDOW_RESIZABLE);
    if (!window) { SDL_Quit(); return 1; }
    SDL_SetWindowMinimumSize(window, library ? 860 : 780, 590);
    SDL_Renderer* renderer = SDL_CreateRenderer(window, smoke ? "software" : nullptr);
    if (!renderer) { SDL_DestroyWindow(window); SDL_Quit(); return 1; }
    SDL_SetRenderVSync(renderer, 1);

    const auto project = utf8Path(SDL_GetBasePath());
    Launcher app(project, library);
    if (smoke && argc >= 4 && !library) app.page = std::clamp(SDL_atoi(argv[3]), 0, 6);
    auto appearance = readAppearance(project);
    if (smoke && argc >= 5) {
        if (std::string_view(argv[4]) == "light") appearance = Appearance::Light;
        if (std::string_view(argv[4]) == "dark") appearance = Appearance::Dark;
    }
    SDL_Texture* texture = loadBanner(renderer, project);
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
    bool dark = darkAppearance(appearance);
    applyAppearance(dark, metrics.ui, owner);
    const auto extent = ui::FitWindow(windowWidth, windowHeight, metrics.ui,
                                      static_cast<float>(available.w), static_cast<float>(available.h));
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

    const std::array pages{"Start", "Build", "Graphics", "Audio", "Controller", "Save data", "Advanced"};
    const std::array icons{Icon::Play, Icon::Disc, Icon::Display, Icon::Audio, Icon::Gamepad, Icon::Archive, Icon::Sliders};
    bool running = true;
    bool launcherHidden = false;
    int result = 0;
    int smokeFrames = 0;
    int previousStep = app.step;
    while (running) {
        SDL_Event event;
        while (SDL_PollEvent(&event)) {
            ImGui_ImplSDL3_ProcessEvent(&event);
            if (event.type == SDL_EVENT_QUIT || event.type == SDL_EVENT_WINDOW_CLOSE_REQUESTED) running = false;
        }
        app.poll();
        if (!texture && previousStep != BuildComplete && app.step == BuildComplete) {
            texture = loadBanner(renderer, project);
        }
        previousStep = app.step;
        if (!smoke && app.gameHasPicture != launcherHidden) {
            launcherHidden = app.gameHasPicture;
            if (launcherHidden) SDL_HideWindow(window);
            else SDL_ShowWindow(window);
        }
        if (launcherHidden) {
            SDL_Delay(100);
            continue;
        }
        if (const bool requested = darkAppearance(appearance); requested != dark) {
            dark = requested;
            applyAppearance(dark, metrics.ui, owner);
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
        const auto sidebarWidth = library ? 194.0f : 159.0f;
        ImGui::BeginChild("sidebar", Dp(sidebarWidth, 0), ImGuiChildFlags_AlwaysUseWindowPadding);
        ImGui::PopStyleVar();
        ImGui::PopStyleColor();
        ui::TextColored(ui::CurrentFonts().heading, ui::color::text, library ? "Wii Recomp" : "Mario Party 8");
        ImGui::Dummy(Dp(0, 15));
        if (library && ui::NavItem("Library", Icon::Layers, app.page == 7, ImGui::GetContentRegionAvail().x)) {
            app.page = 7;
        }
        for (std::size_t i = 0; i < pages.size(); ++i) {
            if (library && i == 0) continue;
            if (ui::NavItem(pages[i], icons[i], app.page == i, ImGui::GetContentRegionAvail().x)) app.page = static_cast<int>(i);
        }
        ImGui::SetCursorPosY(std::max(ImGui::GetCursorPosY(), ImGui::GetWindowHeight() - Dp(50)));
        if (chooseAppearance(appearance) && !storeAppearance(project, appearance)) {
            app.status = "Appearance could not be saved.";
        }
        ImGui::EndChild();
        const auto railEnd = ImGui::GetItemRectMax();
        ImGui::GetWindowDrawList()->AddLine({railEnd.x, 0}, railEnd, ui::Col(ui::color::border));
        ImGui::SameLine(0.0f, 0.0f);
        ImGui::PushStyleVar(ImGuiStyleVar_WindowPadding, Dp(22, 20));
        ImGui::BeginChild("content", Dp(0, -61), ImGuiChildFlags_AlwaysUseWindowPadding);
        ImGui::PopStyleVar();
        app.pageContent(texture, headline, owner);
        ImGui::EndChild();
        ImGui::SetCursorPos({Dp(sidebarWidth + 21), ImGui::GetIO().DisplaySize.y - Dp(54)});
        ui::TextColored(ui::CurrentFonts().caption, ui::color::muted, app.status.c_str());
        ImGui::SameLine(ImGui::GetIO().DisplaySize.x - Dp(148));
        if (ui::SecondaryButton("save", "Save settings", Dp(128, 37), app.settings != app.stored, Icon::Check)) app.save();
        ImGui::End();
        ImGui::Render();
        const auto color = ui::color::window;
        SDL_SetRenderDrawColorFloat(renderer, color.x, color.y, color.z, 1.0f);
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
