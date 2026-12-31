#!/usr/bin/env python3
"""Cancel-only, isolated opening campaign on the current Hyprland session."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time

REPO = Path(__file__).resolve().parent.parent
FIXTURE = REPO / "tests/latency/fixtures/opening"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", choices=("cpu", "gpu"))
    parser.add_argument("output", type=Path, help="new directory for trace and reports")
    parser.add_argument("--runs", type=int, default=200)
    parser.add_argument("--bin-dir", type=Path, default=REPO / "target/release")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    real_runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    display = Path(os.environ["WAYLAND_DISPLAY"])
    if not display.is_absolute():
        display = real_runtime / display
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    shutil.copytree(FIXTURE / "swirl", args.output / "fixture" / "ing.ovenl.swirl")
    env = os.environ.copy()
    if args.backend == "gpu":
        env["SWIRL_EXPERIMENTAL_GPU"] = "1"
    else:
        env.pop("SWIRL_EXPERIMENTAL_GPU", None)
    binaries = [args.bin_dir.resolve() / name for name in ("swirld", "swirl")]
    metadata = {
        "backend": args.backend,
        "measured_runs": args.runs,
        "menu_items": 20,
        "binary_sha256": {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in binaries},
        "lock_sha256": hashlib.sha256((REPO / "Cargo.lock").read_bytes()).hexdigest(),
        "first_open_metric": "client start to observed first wp_presentation log; 1 ms polling, includes client process startup",
    }
    trace = args.output / "trace.log"
    first_feedback = []
    stop_observer = threading.Event()
    with tempfile.TemporaryDirectory(prefix="s", dir="/tmp") as temporary:
        runtime = Path(temporary)
        (runtime / "hypr").symlink_to(real_runtime / "hypr")
        socket_path = runtime / "hypr" / os.environ["HYPRLAND_INSTANCE_SIGNATURE"] / ".socket.sock"
        if len(os.fsencode(socket_path)) >= 108:
            raise RuntimeError("isolated Hyprland socket path exceeds Unix socket limit")
        env.update(
            XDG_RUNTIME_DIR=str(runtime),
            XDG_CONFIG_HOME=str(args.output / "fixture"),
            WAYLAND_DISPLAY=str(display),
            # Avoid registering a second shortcut backend with the user's portal.
            DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(runtime / "no-session-bus"),
        )
        with trace.open("w") as log:
            started = time.perf_counter()
            process = subprocess.Popen([str(binaries[0])], env=env, stdout=subprocess.DEVNULL, stderr=log)
            observer = None
            try:
                deadline = time.monotonic() + 30
                while "event=daemon_ready" not in trace.read_text():
                    if process.poll() is not None:
                        raise RuntimeError(trace.read_text())
                    if time.monotonic() > deadline:
                        raise TimeoutError("daemon startup")
                    time.sleep(0.01)
                metadata["daemon_startup_wall_ms"] = (time.perf_counter() - started) * 1000
                benchmark_start = time.perf_counter()

                def observe_first_frame():
                    deadline = time.monotonic() + 10
                    while not stop_observer.is_set() and time.monotonic() < deadline:
                        if "event=first_frame invocation_id=1 " in trace.read_text():
                            first_feedback.append((time.perf_counter() - benchmark_start) * 1000)
                            return
                        stop_observer.wait(0.001)

                observer = threading.Thread(target=observe_first_frame)
                observer.start()
                subprocess.run([str(binaries[1]), "benchmark", str(args.runs), "main"], env=env, check=True, timeout=120)
                observer.join(timeout=10)
                if not first_feedback:
                    raise RuntimeError("first presentation feedback was not observed")
                metadata["first_open_client_to_feedback_wall_ms"] = first_feedback[0]
                subprocess.run([str(binaries[1]), "quit"], env=env, check=True, timeout=5)
                process.wait(timeout=5)
            finally:
                stop_observer.set()
                if observer is not None:
                    observer.join(timeout=1)
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
    if args.backend == "gpu" and "event=experimental_gpu" not in trace.read_text():
        raise RuntimeError("GPU was requested but the binary did not report a hardware adapter")
    (args.output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    analysis = subprocess.run(
        ["python3", str(REPO / "scripts/analyze_latency.py"), str(trace), "--expected-runs", str(args.runs), "--json"],
        text=True, capture_output=True,
    )
    (args.output / "analysis.json").write_text(analysis.stdout)
    print(analysis.stdout or analysis.stderr)
    raise SystemExit(analysis.returncode)


if __name__ == "__main__":
    main()
