"""Compare startup and presentation in the C and Rust Wii Recomp hosts."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import time


ROOT = Path(__file__).resolve().parent.parent
PRESENT = re.compile(r"^shown ([0-9.]+)")
SLOW = re.compile(r"^slow frame ([0-9.]+) ms: stream ([0-9.]+), present ([0-9.]+), disc ([0-9.]+)")
COMPILATION = re.compile(r"^shader: (stage [0-9a-f]+|pipeline) compiled in ([0-9.]+) ms")


def trace_summary(path):
    try:
        events = json.loads(path.read_text(encoding="utf-8"))["traceEvents"]
    except (FileNotFoundError, json.JSONDecodeError):
        return None
    active = {}
    longest = {}
    for event in events:
        key = (event["tid"], event["name"])
        if event["ph"] == "B":
            active.setdefault(key, []).append(event["ts"])
        elif event["ph"] == "E" and active.get(key):
            duration = (event["ts"] - active[key].pop()) / 1_000
            name = event["name"]
            longest[name] = max(longest.get(name, 0), duration)
    return [{"operation": name, "max_ms": round(duration, 2)}
            for name, duration in sorted(longest.items(), key=lambda item: -item[1])[:8]]


def measure(executable, image, folder, args):
    folder.mkdir()
    msys = Path(os.environ.get("MSYS2_ROOT", "C:/msys64"))
    env = {
        **{key: value for key, value in os.environ.items() if not key.startswith("WII_RECOMP_")},
        "PATH": os.pathsep.join((str(ROOT / "play"), str(msys / "clang64" / "bin"), os.environ["PATH"])),
        "WII_RECOMP_SCALE": "2",
        "WII_RECOMP_PRESENT": args.present,
        "WII_RECOMP_FULLSCREEN": "0",
        "WII_RECOMP_FPS_LOG": "1",
        "WII_RECOMP_FRAME_LOG": "1",
        "WII_RECOMP_SHADER_LOG": "1",
        "WII_RECOMP_MUTE": "1",
        "WII_RECOMP_POINTER": "mouse",
        "WII_RECOMP_WINDOW_TITLE": f"Wii Recomp benchmark - {folder.name}",
        "WII_RECOMP_SAVES": str(folder / "saves"),
        "WII_RECOMP_CONTROLLERS": str(folder / "controllers.ini"),
        "WII_RECOMP_TITLE_DATA": str(folder / "title-data"),
        "WII_RECOMP_CACHE": str(folder / "native-cache"),
        "WII_RECOMP_SHADER_CACHE": str(folder / "shader-cache"),
        "WII_RECOMP_GAPS": str(folder / "gaps.txt"),
        "WII_RECOMP_REMOTE_SLOTS": str(folder / "remotes.txt"),
        "WII_RECOMP_CERTIFICATES": str(folder / "certificates"),
    }
    if args.native_library:
        env["WII_RECOMP_NATIVE"] = str(args.native_library)
    timeline = folder / "timeline.json"
    if args.trace_frames:
        env["WII_RECOMP_TIMELINE"] = f"0:{args.trace_frames}:{timeline}"
    log_path = folder / "runtime.log"
    first_picture = None
    began = time.monotonic()
    with log_path.open("wb") as output, log_path.open("rb") as reader:
        process = subprocess.Popen([executable, image], cwd=folder, env=env,
                                   stdout=output, stderr=subprocess.STDOUT)
        try:
            while process.poll() is None and time.monotonic() - began < args.seconds:
                if first_picture is None and b"frame 1:" in reader.read():
                    first_picture = round(time.monotonic() - began, 2)
                elif first_picture is None:
                    # Preserve a partial line when a log write straddles the polling time.
                    reader.seek(max(0, reader.tell() - 8))
                time.sleep(0.1)
            exit_code = process.poll()
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=10)

    intervals = []
    worst = None
    stop = None
    compilation = {"stages": [], "pipelines": []}
    for line in log_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if match := PRESENT.match(line):
            intervals.append(float(match[1]))
        if match := SLOW.match(line):
            total, _, present, disc = map(float, match.groups())
            if worst is None or total > worst["frame_ms"]:
                worst = {"frame_ms": total, "present_ms": present, "disc_ms": disc}
        if line.startswith("stop:"):
            stop = line
        if match := COMPILATION.match(line):
            key = "pipelines" if match[1] == "pipeline" else "stages"
            compilation[key].append(float(match[2]))
    intervals.sort()
    return {
        "first_frame_seconds": first_picture,
        "present_intervals": len(intervals),
        "median_present_ms": intervals[len(intervals) // 2] if intervals else None,
        "p99_present_ms": intervals[(len(intervals) - 1) * 99 // 100] if intervals else None,
        "worst_frame": worst,
        "exit_code_before_deadline": exit_code,
        "runtime_error": stop,
        "shader_compilation": {
            key: {"count": len(times), "total_ms": round(sum(times), 2), "max_ms": max(times, default=None)}
            for key, times in compilation.items()
        },
        "longest_traced_operations": trace_summary(timeline) if args.trace_frames else None,
        "timeline": str(timeline) if timeline.is_file() else None,
        "log": str(log_path),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, default=ROOT / "play" / "games" / "RM8P01.wrd")
    parser.add_argument("--seconds", type=int, default=45, help="Wall-clock seconds per host")
    parser.add_argument("--present", choices=("fifo", "immediate", "mailbox"), default="fifo")
    parser.add_argument("--rust-host", type=Path,
                        default=ROOT / "build" / "rust-port" / "hybrid" / "recomp" / "build" / "wii-recomp.exe")
    parser.add_argument("--native-library", type=Path,
                        help="Use the same existing native title DLL for both hosts, bypassing disc extraction")
    parser.add_argument("--trace-frames", type=int, default=0,
                        help="Capture a Vulkan and host timeline from startup through the given number of frames")
    args = parser.parse_args()
    if args.seconds < 5:
        parser.error("--seconds must be at least 5")
    if not 0 <= args.trace_frames <= 1000:
        parser.error("--trace-frames must be between 0 and 1000")
    hosts = {
        "c": ROOT / "play" / "wii-recomp.exe",
        "rust": args.rust_host.resolve(),
    }
    image = args.image.resolve()
    if args.native_library:
        args.native_library = args.native_library.resolve()
    for path in (image, *hosts.values(), args.native_library):
        if path is None:
            continue
        if not path.is_file():
            parser.error(f"Required file missing: {path}")
    folder = ROOT / "build" / "rust-port" / "benchmarks" / f"{time.time_ns()}"
    folder.mkdir(parents=True)
    report = {}
    for name, executable in hosts.items():
        print(f"Measuring {name} for up to {args.seconds} seconds", flush=True)
        report[name] = measure(executable, image, folder / name, args)
    result = json.dumps(report, indent=2)
    (folder / "report.json").write_text(result + "\n", encoding="utf-8")
    print(result)


if __name__ == "__main__":
    main()
