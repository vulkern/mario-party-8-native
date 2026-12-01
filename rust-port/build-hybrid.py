"""Build a separate Windows runtime with the Rust disc, boot and settings modules."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys


def run(args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--without-video", action="store_true", help="Keep C video timing for fault isolation")
    args = parser.parse_args()
    if sys.platform != "win32":
        sys.exit("The hybrid build currently targets Windows x64.")
    port = Path(__file__).resolve().parent
    project = port.parent
    runtime = project / "build" / "runtime"
    pinned_commit = json.loads((project / "game.json").read_text(encoding="utf-8"))["runtime"]["commit"]
    if not (runtime / ".git").exists():
        sys.exit("Run the project's Windows setup to prepare its pinned Wii Recomp source.")
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=runtime, text=True).strip()
    if commit != pinned_commit:
        sys.exit(f"Wii Recomp checkout is {commit}. Expected {pinned_commit}.")
    offset_patch = project / "patches" / "runtime-large-disc.patch"
    if subprocess.run(["git", "apply", "--reverse", "--check", str(offset_patch)], cwd=runtime,
                      capture_output=True).returncode:
        sys.exit("The Windows runtime needs the project's 64-bit file offset patch.")

    msys = Path(os.environ.get("MSYS2_ROOT", "C:/msys64"))
    tools = msys / "clang64" / "bin"
    ninja = tools / "ninja.exe"
    if not (tools / "clang.exe").is_file() or not ninja.is_file():
        sys.exit("The MSYS2 CLANG64 compiler and Ninja must be installed.")
    env = dict(os.environ, MSYS2_ROOT=str(msys), PATH=f"{tools};{os.environ['PATH']}")
    scratch = project / "build" / "rust-port"
    target = scratch / "target"
    triple = "x86_64-pc-windows-gnu"
    run(["cargo", "build", "--locked", "--lib", "--release", "--target", triple,
         "--target-dir", str(target), "--manifest-path", str(port / "Cargo.toml")])

    hybrid = scratch / ("hybrid-without-video" if args.without_video else "hybrid")
    hybrid_build = hybrid / "recomp" / "build"
    (hybrid_build / "obj").mkdir(parents=True, exist_ok=True)
    for folder in ("runtime", "translate"):
        relative = Path("recomp", folder)
        shutil.copytree(runtime / relative, hybrid / relative, dirs_exist_ok=True)
    for header in sorted((port / "include").glob("*.h")):
        shutil.copy2(header, hybrid / "recomp" / "runtime")
    if not (hybrid / ".git").exists():
        run(["git", "init", "--quiet"], cwd=hybrid)
    patches = sorted(
        str(path) for path in port.glob("runtime-*.patch")
        if not (args.without_video and path.name == "runtime-video.patch")
    )
    run(["git", "apply", "--whitespace=nowarn", *patches], cwd=hybrid)
    run([sys.executable, str(hybrid / "recomp" / "translate" / "build_file.py"),
         str(hybrid_build)], env=env)

    shutil.copy2(target / triple / "release" / "libmp8_disc.a", hybrid_build)
    ninja_file = hybrid_build / "build.ninja"
    lines = ninja_file.read_text(encoding="utf-8").splitlines()
    console_link = lines.index("rule link") + 1
    lines[console_link] += " -lkernel32 -lntdll -luserenv -lws2_32 -ldbghelp"
    target_line = next(i for i, line in enumerate(lines) if line.startswith("build wii-recomp.exe "))
    lines[target_line] += " libmp8_disc.a"
    ninja_file.write_text("\n".join(lines) + "\n", encoding="utf-8")
    run([str(ninja), "-C", str(hybrid_build), "wii-recomp.exe"], env=env)
    print(f"Hybrid runtime: {hybrid_build / 'wii-recomp.exe'}")


if __name__ == "__main__":
    main()
