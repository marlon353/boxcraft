#!/usr/bin/env python3
"""Opt-in Linux physical-GPU 3D (virgl/venus) and software-renderer rejection smoke check."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def run_cli(cli: str, args: list[str], *, env: dict[str, str] | None = None, check: bool = True) -> subprocess.CompletedProcess[str]:
    merged = os.environ.copy()
    merged["BOXCRAFT_CONFIG_DIR"] = ""
    if env:
        merged.update(env)
    return subprocess.run([cli, *args], text=True, capture_output=True, env=merged, check=check, timeout=60)


def wait_stopped(cli: str, lib: Path, vid: str, timeout: float = 15.0) -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        res = run_cli(cli, ["--library", str(lib), "status", vid], check=False)
        if res.returncode == 0:
            last = json.loads(res.stdout)
            if last.get("state") in ("off", "interrupted"):
                return last
        time.sleep(0.25)
    raise AssertionError(f"Guest {vid} did not stop within {timeout}s (last={last})")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", default="target/debug/boxcraft-cli", help="Path to boxcraft-cli binary")
    args = parser.parse_args()

    cli = str(Path(args.cli).resolve())
    if not Path(cli).is_file():
        print(f"boxcraft-cli not found at {cli}", file=sys.stderr)
        return 2

    readiness = json.loads(run_cli(cli, ["3d-readiness"]).stdout)
    if not readiness.get("supported"):
        print("SKIP: 3D displays are not supported on this host", file=sys.stderr)
        return 0
    if readiness.get("opengl") is not None:
        print(f"SKIP: OpenGL 3D unavailable on this host: {readiness['opengl']}", file=sys.stderr)
        return 0

    default_node = readiness.get("default_node")
    assert default_node, f"Expected a default_node when opengl is ready: {readiness}"
    print(f"Host 3D ready: default_node={default_node}, vulkan_ready={readiness.get('vulkan') is None}")

    # 1. Software-renderer environment override must be rejected without launching QEMU.
    sw = json.loads(run_cli(cli, ["3d-readiness"], env={"LIBGL_ALWAYS_SOFTWARE": "1"}).stdout)
    assert sw.get("opengl") and "LIBGL_ALWAYS_SOFTWARE" in sw["opengl"], f"Expected software refusal: {sw}"
    assert sw.get("vulkan") and "LIBGL_ALWAYS_SOFTWARE" in sw["vulkan"], f"Expected software vulkan refusal: {sw}"
    print("OK: LIBGL_ALWAYS_SOFTWARE=1 rejected by 3d-readiness")

    with tempfile.TemporaryDirectory(prefix="bc-smoke-3d-", dir="/var/tmp") as tmp:
        lib = Path(tmp) / "lib.json"

        modes = ["virgl"]
        if readiness.get("vulkan") is None:
            modes.append("venus")

        for mode in modes:
            vm = json.loads(
                run_cli(
                    cli,
                    [
                        "--library",
                        str(lib),
                        "create",
                        f"gl-{mode}",
                        "--guest",
                        "Linux",
                        "--architecture",
                        "x86_64",
                        "--firmware",
                        "bios",
                        "--display",
                        mode,
                        "--render-node",
                        default_node,
                        "--disk-gib",
                        "1",
                        "--memory-mib",
                        "512",
                    ],
                ).stdout
            )
            vid = vm["id"]
            run_cli(cli, ["--library", str(lib), "disk", vid])

            # Confirm start is refused when LIBGL_ALWAYS_SOFTWARE=1 is set.
            sw_start = run_cli(
                cli,
                ["--library", str(lib), "start", vid],
                env={"LIBGL_ALWAYS_SOFTWARE": "1"},
                check=False,
            )
            assert sw_start.returncode != 0, f"Expected software override refusal for {mode}"
            assert "Software rendering" in sw_start.stderr, sw_start.stderr

            # Start real KVM 3D session, capture a PNG framebuffer, pause, resume, and power off cleanly.
            started = json.loads(run_cli(cli, ["--library", str(lib), "start", vid]).stdout)
            assert started.get("state") == "running", started
            try:
                time.sleep(1.0)
                status = json.loads(run_cli(cli, ["--library", str(lib), "status", vid]).stdout)
                assert status.get("state") == "running", status

                shot = Path(tmp) / f"{mode}.png"
                run_cli(cli, ["--library", str(lib), "capture", vid, str(shot)])
                png = shot.read_bytes()
                assert png.startswith(b"\x89PNG\r\n\x1a\n") and len(png) > 512, f"Invalid PNG ({len(png)} bytes)"

                run_cli(cli, ["--library", str(lib), "power", vid, "pause"])
                paused = json.loads(run_cli(cli, ["--library", str(lib), "status", vid]).stdout)
                assert paused.get("state") == "paused", paused
                run_cli(cli, ["--library", str(lib), "power", vid, "resume"])
                resumed = json.loads(run_cli(cli, ["--library", str(lib), "status", vid]).stdout)
                assert resumed.get("state") == "running", resumed
                print(f"OK: {mode} on {default_node} started, captured ({len(png)} bytes), paused/resumed, stopping")
            finally:
                run_cli(cli, ["--library", str(lib), "power", vid, "off", "--confirm"], check=False)

            after = wait_stopped(cli, lib, vid)
            assert after.get("state") in ("off", "interrupted"), after
            if after.get("state") == "interrupted":
                print(
                    f"NOTE: {mode} QEMU exited with teardown abort after QMP quit (state=interrupted, process exited)"
                )

        # 2. Any render node that failed zero-guest EGL init (e.g. proprietary NVIDIA GBM) must be refused before launch.
        failed_nodes = [n for n in readiness.get("render_nodes", []) if n.get("egl_ready") is False]
        for node in failed_nodes:
            bad = json.loads(
                run_cli(
                    cli,
                    [
                        "--library",
                        str(lib),
                        "create",
                        f"gl-bad-{Path(node['path']).name}",
                        "--guest",
                        "Linux",
                        "--architecture",
                        "x86_64",
                        "--firmware",
                        "bios",
                        "--display",
                        "virgl",
                        "--render-node",
                        node["path"],
                        "--disk-gib",
                        "1",
                        "--memory-mib",
                        "512",
                    ],
                ).stdout
            )
            bid = bad["id"]
            run_cli(cli, ["--library", str(lib), "disk", bid])
            refused = run_cli(cli, ["--library", str(lib), "start", bid], check=False)
            assert refused.returncode != 0, f"Expected pre-launch refusal for non-EGL node {node['path']}"
            assert "egl-headless" in refused.stderr, refused.stderr
            print(f"OK: non-EGL node {node['path']} ({node.get('driver')}) refused pre-launch")

    print("smoke-3d: PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
