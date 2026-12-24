#!/usr/bin/env python3
"""Exercise independent provider stdio sessions, optionally with a disposable KVM guest."""

import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time
from uuid import UUID

# No preferences file of the person running this decides what a new machine gets.
os.environ["BOXCRAFT_CONFIG_DIR"] = ""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("server", type=Path)
    parser.add_argument("--skip-no-kvm", action="store_true", help="Run read-only checks, then skip only if KVM is absent.")
    args = parser.parse_args()
    cli, server = args.cli.resolve(strict=True), args.server.resolve(strict=True)
    work = Path(tempfile.mkdtemp(prefix="boxcraft-provider-smoke-")).resolve(strict=True)
    library = work / "library.json"
    failed_to_stop = False
    launch_attempted = False
    machine = None

    def local(*command):
        return run([cli, "--library", library, *command])

    def provider(operation, *, allow_power=False, denied=False, **fields):
        # communicate() closes stdin and waits for this subprocess to exit. Any
        # next request therefore runs in a completely new provider process.
        flags = ["--allow-power"] if allow_power else []
        payload = json.dumps({"version": 1, "command": {"operation": operation, **fields}}) + "\n"
        response = run([server, "--library", library, *flags], payload)
        assert response["version"] == 1, response
        result = response["result"]
        assert set(result) == ({"Err"} if denied else {"Ok"}), response
        return result["Err" if denied else "Ok"]

    def wait_status(expected):
        state = None
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            state = provider("status", id=machine)["state"]
            if state == expected:
                return
            time.sleep(0.2)
        raise AssertionError(f"Still {state!r}; expected {expected!r}")

    try:
        machine = str(UUID(local("create", "Provider fixture", "--architecture", "x86_64", "--firmware", "bios",
                                 "--memory-mib", "256", "--disk-gib", "1")["id"]))
        assert [row["id"] for row in provider("list")] == [machine]
        report = provider("host")
        assert not report["operations"]["start_from_disk"] and not report["operations"]["power"], report
        assert "not enabled" in provider("start", id=machine, denied=True)
        assert provider("status", id=machine)["id"] == machine
        print("Independent provider inventory and read-only grant checks passed.", flush=True)
        kvm = Path("/dev/kvm")
        if platform.system() != "Linux" or platform.machine() != "x86_64" or not kvm.is_char_device():
            if args.skip_no_kvm:
                print("::warning::SKIPPED managed provider lifecycle: no Linux x86-64 KVM device.")
                return
            raise RuntimeError("Lifecycle requires Linux x86-64 and /dev/kvm; only read-only checks ran.")
        # A present but unusable device is a failure, not a pass or an automatic skip.
        assert os.access(kvm, os.R_OK | os.W_OK), "Runner account cannot access /dev/kvm"
        local("check")
        report = provider("host", allow_power=True)
        assert report["operations"]["start_from_disk"] and report["operations"]["power"], report
        local("disk", machine)
        disk = library.with_name("library.json.machines") / machine / "disk.qcow2"
        assert disk.is_file() and disk.resolve(strict=True) == disk and disk.stat().st_nlink == 1
        fixture = Path(__file__).resolve().with_name("boot-disk-test.S")
        subprocess.run(["as", "--32", "--defsym", "BOXCRAFT_KEYS=1", fixture, "-o", "disk.o"],
                       cwd=work, check=True, timeout=20)
        subprocess.run(["ld", "-m", "elf_i386", "--oformat", "binary", "-Ttext", "0x7c00", "disk.o", "-o", "disk.bin"],
                       cwd=work, check=True, timeout=20)
        subprocess.run(["qemu-io", "-f", "qcow2", "-c", "write -q -s disk.bin 0 512",
                        "-c", "write -q -P 0xa5 512 512", disk], cwd=work, check=True, timeout=20)
        before = provider("status", id=machine)
        assert before["state"] == "off" and before["disk"] is not None, before

        launch_attempted = True
        started = provider("start", id=machine, allow_power=True)
        assert started["id"] == machine, started
        pidfile = disk.with_name("qemu.pid")
        pid = int(pidfile.read_text())
        if report["host"].get("qemu", {}).get("seccomp_sandbox") is True:
            proc_status = Path(f"/proc/{pid}/status").read_text()
            assert "NoNewPrivs:\t1\n" in proc_status, proc_status
            assert "Seccomp:\t2\n" in proc_status, proc_status
        reconnected = provider("status", id=machine)
        assert reconnected == {**before, "state": "running"}, reconnected
        assert int(pidfile.read_text()) == pid

        provider("power", id=machine, action="pause", confirm=False, allow_power=True)
        wait_status("paused")
        assert int(pidfile.read_text()) == pid
        provider("power", id=machine, action="resume", confirm=False, allow_power=True)
        wait_status("running")
        assert int(pidfile.read_text()) == pid
        assert "Add --confirm" in provider("power", id=machine, action="off", confirm=False, allow_power=True, denied=True)
        assert provider("status", id=machine)["state"] == "running"

        provider("power", id=machine, action="off", confirm=True, allow_power=True)
        wait_status("off")
        assert provider("status", id=machine)["disk"] == before["disk"]
        subprocess.run(["qemu-io", "-f", "qcow2", "-c", "read -q -P 0xa5 512 512", disk],
                       cwd=work, check=True, timeout=20)
        launch_attempted = False
        print("Managed provider lifecycle passed: one guest and disk survived independent sessions; confirmed off.")
    finally:
        if launch_attempted:
            try:
                if local("status", machine)["state"] != "off":
                    local("power", machine, "off", "--confirm")
                    wait_status("off")
            except Exception as error:
                failed_to_stop = True
                print(f"Retaining disposable library {work}: could not confirm shutdown ({error}).", flush=True)
        if not failed_to_stop:
            shutil.rmtree(work)


def run(command, input_text=None):
    result = subprocess.run(command, input=input_text, capture_output=True, text=True, timeout=20)
    if result.returncode:
        raise RuntimeError(f"{Path(command[0]).name} exited {result.returncode}: {result.stderr.strip()}")
    return json.loads(result.stdout)


if __name__ == "__main__":
    main()
