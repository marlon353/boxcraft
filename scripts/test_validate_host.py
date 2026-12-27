#!/usr/bin/env python3
"""Synthetic unit tests for scripts/validate-host.py (no hypervisor required)."""
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT = Path(__file__).resolve().parent / "validate-host.py"
SPEC = importlib.util.spec_from_file_location("validate_host", SCRIPT)
assert SPEC and SPEC.loader
validate_host = importlib.util.module_from_spec(SPEC)
sys.modules["validate_host"] = validate_host
SPEC.loader.exec_module(validate_host)


class ValidateHostTests(unittest.TestCase):
    def test_every_lane_points_to_an_existing_smoke_script(self) -> None:
        lanes = validate_host.build_lanes()
        names = [lane.name for lane in lanes]
        self.assertEqual(len(names), len(set(names)), "duplicate lane names")
        self.assertGreaterEqual(len(lanes), 10)
        cli, server = Path("/tmp/cli"), Path("/tmp/server")
        for lane in lanes:
            cmd = lane.command(cli, server, False)
            self.assertEqual(cmd[0], sys.executable)
            script = Path(cmd[1])
            self.assertTrue(script.is_file(), f"missing script for lane {lane.name}: {script}")

    def test_lane_eligibility_matches_os_and_architecture_requirements(self) -> None:
        lanes = {lane.name: lane for lane in validate_host.build_lanes()}
        for linux_only in ("landlock-confinement", "provider-session", "remote-console", "rest-api"):
            darwin_res = validate_host.run_lane(
                lanes[linux_only], Path("/tmp/cli"), Path("/tmp/srv"), "Darwin", False, 30, arch="arm64"
            )
            self.assertEqual(darwin_res.status, "skipped", linux_only)
            arm_linux_res = validate_host.run_lane(
                lanes[linux_only], Path("/tmp/cli"), Path("/tmp/srv"), "Linux", False, 30, arch="aarch64"
            )
            self.assertEqual(arm_linux_res.status, "skipped", linux_only)
        # network-isolation skips Linux aarch64, while still matching Darwin and Linux x86_64.
        net = lanes["network-isolation"]
        self.assertFalse(validate_host._matches_target(net.targets, "Linux", "aarch64"))
        self.assertTrue(validate_host._matches_target(net.targets, "Linux", "x86_64"))
        self.assertTrue(validate_host._matches_target(net.targets, "Darwin", "arm64"))

    def test_missing_kvm_fails_before_qemu_img_skip_unless_allow_no_kvm_is_set(self) -> None:
        provider = next(lane for lane in validate_host.build_lanes() if lane.name == "provider-session")
        # Even when qemu-img is also absent, missing /dev/kvm must fail unless --allow-no-kvm is passed.
        with mock.patch.object(validate_host, "_has_kvm", return_value=False), mock.patch.object(
            validate_host.shutil, "which", return_value=None
        ):
            failed = validate_host.run_lane(
                provider, Path("/tmp/cli"), Path("/tmp/srv"), "Linux", False, 30, arch="x86_64"
            )
            self.assertEqual(failed.status, "failed")
            self.assertIn("/dev/kvm", failed.detail)

            skipped = validate_host.run_lane(
                provider, Path("/tmp/cli"), Path("/tmp/srv"), "Linux", True, 30, arch="x86_64"
            )
            self.assertEqual(skipped.status, "skipped")
            self.assertIn("--allow-no-kvm", skipped.detail)

    def test_missing_qemu_system_x86_64_skips_linux_guest_boot_lanes(self) -> None:
        vbox = next(lane for lane in validate_host.build_lanes() if lane.name == "vbox-snapshots")
        fake_which = lambda name: "/usr/bin/qemu-img" if name == "qemu-img" else None
        with mock.patch.object(validate_host.shutil, "which", side_effect=fake_which):
            res = validate_host.run_lane(vbox, Path("/tmp/cli"), Path("/tmp/srv"), "Linux", False, 30, arch="x86_64")
            self.assertEqual(res.status, "skipped")
            self.assertIn("qemu-system-x86_64", res.detail)

    def test_timeout_sends_interrupt_so_child_finally_cleanup_runs(self) -> None:
        if os.name != "posix":
            return
        with tempfile.TemporaryDirectory() as tmp:
            marker = Path(tmp) / "cleaned"
            script = (
                "import pathlib, time\n"
                f"marker = pathlib.Path({str(marker)!r})\n"
                "try:\n"
                "    time.sleep(10)\n"
                "finally:\n"
                "    marker.write_text('done')\n"
            )
            timed_out, _rc, _out, _err, note = validate_host._run_with_cooperative_timeout(
                [sys.executable, "-c", script],
                env=validate_host._env_isolated(),
                timeout=0.3,
                cleanup_grace=3.0,
            )
            self.assertTrue(timed_out)
            self.assertIn("cleanup completed", note)
            self.assertEqual(marker.read_text(), "done")

    def test_markdown_renderer_surfaces_readiness_verdicts_and_escapes_pipes(self) -> None:
        report = {
            "timestamp_utc": "2026-12-25T00:00:00Z",
            "commit": "abc1234",
            "os": "Linux",
            "arch": "x86_64",
            "release": "6.12.0",
            "host_probe": {
                "backend": "KVM",
                "status": "available",
                "qemu": {
                    "version": "QEMU 11.1",
                    "seccomp_sandbox": True,
                    "landlock_sandbox": True,
                },
            },
            "vm_check": {"status": "passed", "output": {}},
            "gpu_readiness": {"probe_ok": True, "output": {"iommu": True, "vfio_pci": True, "gpus": [{}]}},
            "readiness_3d": {
                "probe_ok": True,
                "output": {"supported": True, "opengl": None, "vulkan": "needs kernel 6.13", "default_node": "/dev/dri/renderD128"},
            },
            "lanes": [
                {
                    "name": "provider-session",
                    "category": "boot-and-isolation",
                    "boots_guest": True,
                    "status": "passed",
                    "duration_secs": 1.25,
                    "detail": "ok | verified",
                }
            ],
            "summary": {"passed": 1, "failed": 0, "skipped": 0, "guest_boot_passed": 1},
        }
        md = validate_host.render_markdown(report)
        self.assertIn("`provider-session`", md)
        self.assertIn("ok / verified", md)
        self.assertIn("iommu=True, vfio_pci=True, gpus=1", md)
        self.assertIn("OpenGL=ready; Vulkan=unavailable (needs kernel 6.13); default_node=/dev/dri/renderD128", md)
        self.assertIn("1 passed, 0 failed, 0 skipped (1 real-guest lanes passed)", md)

    def test_exit_code_reflects_vm_check_and_atomic_write_replaces_cleanly(self) -> None:
        self.assertEqual(validate_host._compute_exit_code(True, True, False, 0), 0)
        self.assertEqual(validate_host._compute_exit_code(True, False, False, 0), 1)
        self.assertEqual(validate_host._compute_exit_code(True, False, True, 0), 0)
        self.assertEqual(validate_host._compute_exit_code(False, True, False, 0), 1)
        self.assertEqual(validate_host._compute_exit_code(True, True, False, 1), 1)

        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "report.md"
            target.write_text("old", encoding="utf-8")
            validate_host._write_atomic(target, "new")
            self.assertEqual(target.read_text(encoding="utf-8"), "new")
            self.assertEqual(list(Path(tmp).iterdir()), [target])
            with self.assertRaises(ValueError):
                validate_host._write_atomic(Path(tmp) / ".." / "escape.md", "bad")


if __name__ == "__main__":
    unittest.main()
