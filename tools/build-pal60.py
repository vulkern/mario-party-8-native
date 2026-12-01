"""Build an experimental 60 Hz library from a local, prepared Mario Party 8 disc."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess


PROJECT = Path(__file__).resolve().parents[1]
PAL_DOL_SHA256 = "ee21002cf43b64f3187742823eb04395c5efce486f9c71465ed436c2b7b3dc19"
TITLE_LINE = "build title.dll: link_title "
OVERRIDES = {
    "f_800090e8": (
        "cpu.r[3] = cpu.r[3] + (uint32_t)(-29228);",
        "cpu.r[3] = cpu.r[3] + (uint32_t)(-29168);",
    ),
    "f_8000f9b8": (
        "cpu.r[0] = (uint32_t)(50);\nwr32((cpu.r[13] + -32736), cpu.r[0]);",
        "cpu.r[0] = (uint32_t)(60);\nwr32((cpu.r[13] + -32736), cpu.r[0]);",
    ),
}


def write_changed(path: Path, text: str):
    raw = text.encode("utf-8")
    if not path.is_file() or path.read_bytes() != raw:
        path.write_bytes(raw)


def build(runtime: Path, ninja: Path) -> Path:
    spec = json.loads((PROJECT / "game.json").read_text(encoding="utf-8"))
    pinned = spec["runtime"]["commit"]
    actual = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=runtime, text=True).strip()
    if actual != pinned:
        raise ValueError("Prepare the runtime pinned by game.json before building PAL60.")
    build_dir = runtime / "recomp" / "build-RM8P01"
    generated = build_dir / "generated"
    dols = build_dir.glob("disc-*/sys/main.dol")
    if not any(hashlib.sha256(path.read_bytes()).hexdigest() == PAL_DOL_SHA256 for path in dols):
        raise ValueError("Build from the supported PAL Rev 1 disc before preparing PAL60.")

    ninja_path = build_dir / "build.ninja"
    manifest = ninja_path.read_text(encoding="utf-8")
    lines = manifest.splitlines()
    title_rule = next((line for line in lines if line.startswith(TITLE_LINE)), "")
    if not title_rule:
        raise ValueError("The local title.dll build target is missing.")
    title_rule = title_rule.replace("build title.dll:", "build title-pal60.dll:", 1)

    files = {}
    for name, (old, new) in OVERRIDES.items():
        entry = re.compile(rf"^void {name}\(void\) \{{.*?(?=^void |\Z)", re.MULTILINE | re.DOTALL)
        for source in generated.glob("*.c"):
            if not re.fullmatch(r"(?:part|cold)\d{4}", source.stem):
                continue
            text = files.get(source)
            if text is None:
                text = source.read_text(encoding="utf-8")
            found = entry.search(text)
            if not found:
                continue
            if found.group().count(old) != 1:
                raise ValueError(f"{name} differs from the expected PAL Rev 1 translation.")
            files[source] = text[:found.start()] + found.group().replace(old, new) + text[found.end():]
            break
        else:
            raise ValueError(f"The existing build has no translation for {name}.")

    extra_rules = []
    for source, text in files.items():
        original = f"obj/{source.stem}.o"
        new_name = f"pal60_{source.stem}"
        replacing = f"obj/{new_name}.o"
        line = f"build {original}: cc generated/{source.name}"
        if manifest.count(line) != 1 or original not in title_rule.split():
            raise ValueError(f"Cannot find the title's compiler rule for {source.name}.")
        flags = lines[lines.index(line) + 1]
        if not flags.startswith("  cflags = "):
            raise ValueError(f"Cannot find the title's compiler flags for {source.name}.")
        extra_rules.extend([f"build {replacing}: cc generated/{new_name}.c", flags])
        title_rule = title_rule.replace(original, replacing)
        write_changed(generated / f"{new_name}.c", text)

    write_changed(build_dir / "build-pal60.ninja", manifest + "\n" + "\n".join([*extra_rules, title_rule]) + "\n")
    env = dict(os.environ, PATH=str(ninja.parent) + os.pathsep + os.environ["PATH"])
    subprocess.run([str(ninja), "-f", "build-pal60.ninja", "title-pal60.dll"], cwd=build_dir, env=env, check=True)
    return build_dir / "title-pal60.dll"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=PROJECT / "build" / "runtime")
    args = parser.parse_args()
    msys = Path(os.environ.get("MSYS2_ROOT", "C:/msys64"))
    ninja = msys / "clang64" / "bin" / "ninja.exe"
    if os.name != "nt" or not ninja.is_file():
        parser.error("The PAL60 experiment uses the Windows MSYS2 CLANG64 build.")
    try:
        output = build(args.runtime.resolve(), ninja.resolve())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"PAL60 build failed: {error}\n")
    print(f"Experimental PAL60 library: {output}")
    print("Play with .\\play-windows.ps1 -Rust -Pal60")


if __name__ == "__main__":
    main()
