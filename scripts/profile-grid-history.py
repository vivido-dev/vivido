#!/usr/bin/env python3
"""Profile two private 120x40 native macOS windows under history and media load.

Pass a release vivido binary and the SDK's sdk_01_show_image example.
The reported CLI-to-PTY and CLI-to-frame times include client startup.
"""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import time
import tty
import zlib


def host_time_ns():
    # Both processes must timestamp against the same kernel clock origin.
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


def wait_for(predicate, timeout=30):
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() >= deadline:
            raise TimeoutError("private benchmark fixture did not reach the requested state")
        time.sleep(0.005)


def child(role, directory, producer):
    image = None
    released = False
    if role == "reader":
        tty.setraw(0)
    os.write(1, b"\x1b[?25l")
    (directory / role).touch()
    line = ("0123456789 abcdefghij 界e\u0301\r\n".encode()) * 300
    finished = False
    try:
        while True:
            if not released and image is None and (directory / f"image-{role}").exists():
                image = subprocess.Popen([producer, directory / "image.png"], stdin=subprocess.PIPE)
            if image and (directory / f"release-{role}").exists():
                image.communicate(input=b"\n", timeout=10)
                if image.returncode:
                    raise RuntimeError(f"{role} producer failed to close: {image.returncode}")
                image = None
                released = True
                (directory / f"released-{role}").touch()
            if (directory / f"redraw-{role}").exists():
                (directory / f"redraw-{role}").unlink()
                os.write(1, b".")
            if image and image.poll() is not None:
                raise RuntimeError(f"{role} image producer exited with {image.returncode}")
            if role == "reader":
                ready, _, _ = select.select([0], [], [], 0.01)
                if ready:
                    key = os.read(0, 1)
                    instant = host_time_ns()
                    os.write(1, key)
                    with (directory / "acks").open("a") as file:
                        print(key.hex(), instant, file=file)
            elif (directory / "stop").exists():
                if not finished:
                    os.write(1, b"\r\nLOAD-DONE\r\n")
                    finished = True
                time.sleep(0.01)
            elif (directory / "start").exists():
                os.write(1, line)
                time.sleep(0.003)
            else:
                time.sleep(0.01)
    finally:
        if image and image.poll() is None:
            image.terminate()
            image.wait()


def image_fixture(path):
    # Flattened 1024x1024 RGBA8 is exactly 4 MiB, independent of PNG compression.
    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data)))
    width = 1024
    header = struct.pack(">IIBBBBB", width, width, 8, 6, 0, 0, 0)
    row = b"\0" + b"\x40\x90\xf0\xff" * width
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
                     + chunk(b"IDAT", zlib.compress(row * width)) + chunk(b"IEND", b""))


def memory(pid):
    text = subprocess.check_output(["vmmap", "-w", str(pid)], text=True, timeout=60)
    sizes = Counter()
    for line in text.splitlines():
        fields = re.match(r"owned unmapped \(graphics\).*?\[\s*\S+\s+([\d.]+)([KMG])", line)
        if fields:
            count, unit = fields.groups()
            sizes[int(float(count) * {"K": 1024, "M": 1024**2, "G": 1024**3}[unit])] += 1
    if not sizes:
        raise ValueError("vmmap did not report resident graphics regions")
    return {"process_footprint": re.search(r"^Physical footprint:\s*(\S+)", text, re.M)[1],
            "graphics_resident_bytes": sum(size * n for size, n in sizes.items()),
            "graphics_regions_by_resident_bytes": sizes}


def run(binary, producer, ax_probe, directory, input_only, offscreen):
    socket = directory / "probe.sock"
    env = dict(os.environ, XDG_RUNTIME_DIR=str(directory), AGENT_MESH_WATCH="off")
    env.pop("VIVIDO_SOCKET", None)
    env.pop("VIVIDO_WINDOW_ID", None)
    image_fixture(directory / "image.png")

    def worker(role):
        return ["-e", sys.executable, Path(__file__).resolve(), role, directory, producer]

    dimensions = ["-o", "window.dimensions.columns=120", "window.dimensions.lines=40"]
    if offscreen:
        launch = [binary, "--headless", "--foreground", "--session", "grid-profile",
                  "--headless-size", "120x40"]
    else:
        launch = [binary, "--no-activate", "--hold", "--socket", socket,
                  "--config-file", "/dev/null", *dimensions]
    startup = directory / "startup"
    with startup.open("w") as stdout:
        process = subprocess.Popen([*launch, *worker("writer")], env=env,
                                   start_new_session=True, stdout=stdout, stderr=subprocess.DEVNULL)

    def msg(*arguments):
        return subprocess.check_output([binary, "msg", "-s", socket, *arguments], env=env,
                                       text=True, timeout=35).strip()

    def inspect(window):
        return json.loads(msg("inspect", "-w", window))

    def state(window):
        view = inspect(window)
        grid = view["window"]["grid"]
        assert grid == {"columns": 120, "rows": 40}, grid
        return {"frame": view["window"]["sequences"]["frame"], "history": view["scrollback_size"],
                "uploaded_pixels": view["render_optimization"]["uploaded_pixels"],
                "document_builds": view["accessibility"].get("document_builds")}

    output = {"states": {}, "memory": {}, "latency_ms": {}}
    try:
        if offscreen:
            def announced():
                return re.search(r"^VIVIDO_SOCKET=(.+?); export VIVIDO_SOCKET$", startup.read_text(), re.M)
            wait_for(announced)
            socket = Path(announced()[1])
        wait_for(lambda: socket.exists() and (directory / "writer").exists())
        first = str(json.loads(msg("list-windows"))["windows"][0]["window_id"])
        if not input_only:
            wait_for(lambda: state(first)["frame"] > 0)
            output["memory"]["one_idle"] = memory(process.pid)
        second = msg("create-window", "--no-activate", *dimensions, *worker("reader"))
        wait_for(lambda: (directory / "reader").exists())
        if not input_only:
            wait_for(lambda: state(second)["frame"] > 0)
            output["memory"]["two_idle"] = memory(process.pid)
        acknowledgements = directory / "acks"
        n = 0
        for stage in ("idle", "loaded", "settled"):
            if stage == "loaded":
                (directory / "start").touch()
                wait_for(lambda: state(first)["history"] == 10_000)
            if stage == "settled":
                (directory / "stop").touch()
                msg("wait", "text", "LOAD-DONE", "-w", first)
            start_state = state(first)
            reads, frames = [], []
            for _ in range(31):
                previous_frame = state(second)["frame"]
                key = chr(ord("a") + n % 26)
                started = host_time_ns()
                msg("typing", key, "-w", second)
                if not input_only:
                    msg("wait", "frame", "--after-frame", str(previous_frame), "-w", second)
                    frames.append((host_time_ns() - started) / 1e6)
                n += 1
                wait_for(lambda: acknowledgements.exists()
                         and len(acknowledgements.read_text().splitlines()) >= n)
                read_key, stamp = acknowledgements.read_text().splitlines()[n - 1].split()
                received = int(stamp)
                assert bytes.fromhex(read_key) == key.encode() and started <= received <= host_time_ns(), (
                    "uncorrelated PTY acknowledgement", n, read_key, key, received - started
                )
                reads.append((received - started) / 1e6)
            output["states"][stage] = {"start": start_state, "end": state(first)}
            output["latency_ms"][stage] = {"pty_read": reads, "frame_ack": frames}
        if not input_only:
            output["memory"]["history_settled"] = memory(process.pid)
            for role, window in (("writer", first), ("reader", second)):
                (directory / f"image-{role}").touch()
                wait_for(lambda: state(window)["uploaded_pixels"] >= 1024**2)
                output["memory"][f"image_{role}"] = memory(process.pid)
                output["states"][f"image_{role}"] = [state(first), state(second)]
            for role in ("writer", "reader"):
                (directory / f"release-{role}").touch()
                wait_for(lambda: (directory / f"released-{role}").exists())
                # Track textures may survive five seconds without rendering. Force a subsequent
                # frame so the compositor has had an opportunity to apply its eviction policy.
                time.sleep(5.1)
                window = first if role == "writer" else second
                previous_frame = state(window)["frame"]
                (directory / f"redraw-{role}").touch()
                msg("wait", "frame", "--after-frame", str(previous_frame), "-w", window)
                output["memory"][f"released_{role}"] = memory(process.pid)
                output["states"][f"released_{role}"] = [state(first), state(second)]
        if ax_probe:
            msg("close-window", "-w", second)
            wait_for(lambda: len(json.loads(msg("list-windows"))["windows"]) == 1)
            report = subprocess.check_output([ax_probe, str(process.pid)], text=True, timeout=20)
            count = int(re.search(r"AXNumberOfCharacters: (\d+)", report)[1])
            offset, length = map(int, re.search(
                r"AXVisibleCharacterRange: location=(\d+), length=(\d+)", report).groups())
            assert 0 < offset < count and 0 < length <= count - offset, report
            assert count > 200_000 and "terminal role: AXTextArea" in report, report
            output["native_ax"] = {"utf16_length": count, "visible": [offset, length]}
        return output
    finally:
        if process.poll() is None:
            try:
                msg("quit")
                process.wait(timeout=10)
            except (OSError, subprocess.SubprocessError):
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
                    process.wait(timeout=10)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] in ("writer", "reader"):
        child(sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]))
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("--binary", required=True, type=Path)
        parser.add_argument("--producer", type=Path, help="SDK sdk_01_show_image example")
        parser.add_argument("--input-only", action="store_true",
                            help="measure PTY input with no frame or GPU sampling")
        parser.add_argument("--offscreen", action="store_true", help="use the production headless Metal frontend")
        parser.add_argument("--ax-probe", type=Path, help="optional ax_visible_character_range executable")
        parser.add_argument("--output", required=True, type=Path)
        args = parser.parse_args()
        if args.offscreen and args.ax_probe:
            parser.error("--ax-probe requires a native window")
        if args.producer is None and not args.input_only:
            parser.error("--producer is required for GPU measurements")
        with tempfile.TemporaryDirectory(prefix="vv-t02-", dir="/tmp") as temporary:
            result = run(args.binary.resolve(), args.producer.resolve() if args.producer else "-",
                         args.ax_probe.resolve() if args.ax_probe else None,
                         Path(temporary), args.input_only, args.offscreen)
        args.output.write_text(json.dumps(result, indent=2) + "\n")
