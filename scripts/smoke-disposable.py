#!/usr/bin/env python3
"""Check a disposable QEMU disk run end to end with boxcraft-cli and a booted x86 guest.

The guest reads one sector of its system disk and one of its data disk, overwrites both, reads them
back and prints `before>after` on its serial port. A disposable run must show the guest its own writes
and leave both disks as they were, after a power-off and after QEMU is killed. A normal run keeps them.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import tempfile
import time

os.environ["BOXCRAFT_CONFIG_DIR"] = ""


def boot_sector() -> bytes:
    code = bytearray()
    # xor ax, ax; mov ds, ax; mov es, ax; mov ss, ax; mov sp, 0x7c00
    code += bytes([0x31, 0xC0, 0x8E, 0xD8, 0x8E, 0xC0, 0x8E, 0xD0, 0xBC, 0x00, 0x7C])

    def put_al() -> bytes:
        return bytes([0xBA, 0xF8, 0x03, 0xEE])  # mov dx, 0x3f8; out dx, al

    def put(char: str) -> bytes:
        return bytes([0xB0, ord(char)]) + put_al()

    def transfer(write: bool, drive: int, sector: int) -> bytes:
        # mov bx, 0x7e00; mov ax, 0x0201 or 0x0301; mov cx, sector; mov dx, drive; int 0x13
        return bytes([0xBB, 0x00, 0x7E, 0xB8, 0x01, 0x03 if write else 0x02, 0xB9, sector, 0x00, 0xBA, drive, 0x00])  \
            + bytes([0xCD, 0x13])

    def show(drive: int, sector: int) -> bytes:
        return transfer(False, drive, sector) + bytes([0xA0, 0x00, 0x7E]) + put_al()  # mov al, [0x7e00]

    def fill(char: str, drive: int, sector: int) -> bytes:
        # mov di, 0x7e00; mov cx, 512; mov al, char; rep stosb
        return bytes([0xBF, 0x00, 0x7E, 0xB9, 0x00, 0x02, 0xB0, ord(char), 0xF3, 0xAA]) + transfer(True, drive, sector)

    # The system disk's second sector and the data disk's first.
    code += show(0x80, 2) + show(0x81, 1) + put(">")
    code += fill("X", 0x80, 2) + fill("Y", 0x81, 1)
    code += show(0x80, 2) + show(0x81, 1) + put("\r") + put("\n")
    code += bytes([0xFA, 0xF4, 0xEB, 0xFD])  # cli; hlt; jmp $
    assert len(code) <= 510
    sector = bytearray(512)
    sector[: len(code)] = code
    sector[510:512] = b"\x55\xaa"
    return bytes(sector)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("--skip-no-kvm", action="store_true", help="On Linux, skip when /dev/kvm is absent.")
    args = parser.parse_args()
    cli = args.cli.resolve(strict=True)
    if platform.system() == "Linux" and not Path("/dev/kvm").is_char_device():
        if args.skip_no_kvm:
            print("::warning::SKIPPED disposable run smoke test: no KVM device.")
            return
        raise RuntimeError("The disposable run smoke test needs /dev/kvm on Linux.")
    assert shutil.which("qemu-system-x86_64"), "The disposable run smoke test needs qemu-system-x86_64"

    work = Path(tempfile.mkdtemp(prefix="boxcraft-disposable-")).resolve(strict=True)
    library = work / "lab.json"

    def run(*command: str, check: bool = True) -> subprocess.CompletedProcess:
        result = subprocess.run([cli, "--library", library, *command], capture_output=True, text=True, timeout=60)
        if check and result.returncode:
            raise RuntimeError(f"boxcraft-cli {' '.join(command)} failed: {result.stderr.strip()}")
        return result

    def call(*command: str) -> dict:
        return json.loads(run(*command).stdout)

    def refused(*command: str) -> str:
        result = run(*command, check=False)
        assert result.returncode != 0, f"boxcraft-cli {' '.join(command)} was not refused: {result.stdout}"
        return result.stderr

    ident = None
    try:
        ident = call(
            "create", "Disposable lab", "--architecture", "x86_64", "--firmware", "bios", "--cpus", "1",
            "--memory-mib", "128", "--disk-gib", "1", "--network", "disconnected", "--serial", "log",
        )["id"]
        folder = Path(call("disk", ident, "--engine", "qemu")["directory"])
        data_id = call("data-disk", ident, "--add", "1")["data_disks"][0]["id"]
        system, data = folder / "disk.qcow2", folder / f"data-{data_id}.qcow2"

        def write(image: Path, content: bytes) -> None:
            raw = work / "seed.raw"
            raw.write_bytes(content)
            subprocess.run(
                ["qemu-io", "-f", "qcow2", "-c", f"write -q -s {raw} 0 {len(content)}", image], check=True, timeout=20
            )

        def sector(image: Path, index: int) -> bytes:
            raw = work / "read.raw"
            subprocess.run(["qemu-img", "convert", "-f", "qcow2", "-O", "raw", image, raw], check=True, timeout=60)
            with raw.open("rb") as file:
                file.seek(index * 512)
                return file.read(512)

        def digest(path: Path) -> str:
            return hashlib.sha256(path.read_bytes()).hexdigest()

        def leftovers() -> list[str]:
            return sorted(entry.name for entry in folder.iterdir() if entry.name.startswith("disposable-"))

        def state() -> dict:
            return call("status", ident)

        def wait_off() -> None:
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                if state()["state"] in ("off", "interrupted"):
                    return
                time.sleep(0.2)
            raise AssertionError("The guest did not stop")

        def seen() -> str:
            """The line this run's guest printed. A start moves the last run's serial log aside."""
            log = folder / "serial.log"
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                # The guest prints the first half before it writes, so only a finished line counts.
                try:
                    text = log.read_text(errors="replace")
                except FileNotFoundError:
                    time.sleep(0.2)
                    continue
                lines = [line for line in text.splitlines(keepends=True) if ">" in line]
                if lines and lines[-1].endswith("\n"):
                    return lines[-1].strip()
                time.sleep(0.2)
            raise AssertionError("The guest printed nothing on its serial port")

        write(system, boot_sector() + b"S" * 512)
        write(data, b"D" * 512)
        before = (digest(system), digest(data))

        # 1. A disposable run: the guest sees its own writes, and the disks keep their bytes.
        started = call("start", ident, "--disposable")
        assert started["boot"] == "disposable" and started["disposable"] is True, started
        assert "discarded" in started["notice"], started
        assert seen() == "SD>XY", seen()
        assert state().get("disposable") is True, state()
        assert "disposable-system.qcow2" in leftovers() and "disposable-data-0.qcow2" in leftovers(), leftovers()
        assert "disposable" in refused("suspend", ident)
        refused("snapshot", ident, "create", "During")
        refused("clone", ident, "Copy")
        assert "running" in refused("start", ident)
        assert "running" in refused("start", ident, "--disposable")
        call("power", ident, "off", "--confirm")
        wait_off()
        assert leftovers() == [], leftovers()
        assert "disposable" not in state(), state()
        assert (digest(system), digest(data)) == before, "A disposable run changed a disk"

        # 2. Again, and this time QEMU is killed: the next look at the machine clears what it left.
        call("start", ident, "--disposable")
        assert seen() == "SD>XY", seen()
        os.kill(int((folder / "qemu.pid").read_text().strip()), signal.SIGKILL)
        wait_off()
        assert leftovers() == [], leftovers()
        assert (digest(system), digest(data)) == before, "A killed disposable run changed a disk"
        call("snapshot", ident, "create", "Clean")
        call("snapshot", ident, "delete", "Clean", "--confirm")

        # 3. A normal run keeps the same writes, so the discard above was not a guest that never wrote.
        assert call("start", ident)["boot"] == "disk"
        assert seen() == "SD>XY", seen()
        assert "disposable" not in state(), state()
        call("power", ident, "off", "--confirm")
        wait_off()
        assert sector(system, 1) == b"X" * 512 and sector(data, 0) == b"Y" * 512

        # 4. What a disposable run does not offer is refused before anything is written.
        assert "installer" in refused("start", ident, "--disposable", "--installer", str(work / "none.iso"))
        assert leftovers() == [], leftovers()
        print("Disposable runs showed the guest its writes, kept both disks, and cleaned up after a kill.")
    finally:
        # Deleting the library under a QEMU that still runs would leave nothing to stop it with.
        stopped = ident is None or not library.is_file()
        if not stopped:
            try:
                run("power", ident, "off", "--confirm", check=False)
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline and not stopped:
                    status = run("status", ident, check=False)
                    if status.returncode == 0:
                        stopped = json.loads(status.stdout).get("state") in ("off", "interrupted")
                    if not stopped:
                        time.sleep(0.2)
            except (OSError, subprocess.SubprocessError, ValueError):
                stopped = False
        if stopped:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"::warning::The guest could not be confirmed stopped. Its files are kept in {work}")

if __name__ == "__main__":
    main()
