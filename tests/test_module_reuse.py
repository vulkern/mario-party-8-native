"""Run the synthetic runtime dispatch test with no game files or network access.

Usage: python tests/test_module_reuse.py [--runtime build/runtime] [--cc clang]
A Git checkout containing the runtime commit in game.json is needed.
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


PROJECT = Path(__file__).resolve().parents[1]
FIXTURE = PROJECT / "tests" / "module_reuse"
SOURCE = Path("recomp/runtime")
FILES = (
    "apploader.h", "console.h", "dispatch.c", "dispatch.h", "interp.h",
    "loader.h", "modules.c", "modules.h", "profile.h", "title.h",
)


def run(compiler, runtime, fixture, executable):
    subprocess.run(
        [compiler, "-std=c11", "-Wall", "-Wextra", "-Werror", "-I", str(runtime),
         str(runtime / "modules.c"), str(runtime / "dispatch.c"), str(fixture),
         "-o", str(executable)],
        check=True,
    )
    env = os.environ.copy()
    env.pop("WII_RECOMP_NO_MODULES", None)
    env.pop("WII_RECOMP_NATIVE_ONLY", None)
    env.pop("WII_RECOMP_DISCOVERED", None)
    return subprocess.run([str(executable)], capture_output=True, text=True, env=env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=PROJECT / "build" / "runtime")
    parser.add_argument("--cc", default=os.environ.get("CC"))
    args = parser.parse_args()
    compiler = args.cc or shutil.which("clang") or shutil.which("cc")
    if not compiler and os.name == "nt":
        msys = Path(os.environ.get("MSYS2_ROOT", "C:/msys64"))
        candidate = msys / "clang64" / "bin" / "clang.exe"
        if candidate.is_file():
            compiler = str(candidate)
    if not compiler:
        parser.error("A C compiler is required. Select it with --cc.")

    commit = json.loads((PROJECT / "game.json").read_text(encoding="utf-8"))["runtime"]["commit"]
    patch = PROJECT / "patches" / "runtime-module-reuse.patch"
    with tempfile.TemporaryDirectory(prefix="wii-module-reuse-") as scratch:
        work = Path(scratch)
        runtime = work / SOURCE
        runtime.mkdir(parents=True)
        for filename in FILES:
            revision = f"{commit}:{SOURCE.as_posix()}/{filename}"
            blob = subprocess.check_output(["git", "-C", str(args.runtime), "show", revision])
            (runtime / filename).write_bytes(blob)
        shutil.copyfile(FIXTURE / "cpu.h", runtime / "cpu.h")
        fixture = runtime / "fixture.c"
        shutil.copyfile(FIXTURE / "fixture.c", fixture)
        suffix = ".exe" if os.name == "nt" else ""

        baseline = run(compiler, runtime, fixture, work / f"before{suffix}")
        expected = "FAIL: old translation was reused after a same-ID replacement"
        if baseline.returncode != 1 or expected not in baseline.stderr:
            raise SystemExit(f"The unpatched runtime did not reproduce the expected failure.\n{baseline.stderr}")
        print("Unpatched runtime reproduced the stale translation.")

        subprocess.run(["git", "apply", str(patch)], cwd=work, check=True)
        patched = run(compiler, runtime, fixture, work / f"after{suffix}")
        if patched.returncode:
            raise SystemExit(patched.stderr)
        print(patched.stdout.strip())


if __name__ == "__main__":
    main()
