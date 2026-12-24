#!/usr/bin/env python3
"""Exercise native settings and disk copy with synthetic, not Oracle-exported, fixtures."""
import json
import subprocess
import shutil
import sys
import tempfile
from pathlib import Path
import os

# No preferences file of the person running this decides what a new machine gets.
os.environ["BOXCRAFT_CONFIG_DIR"] = ""

cli = Path(sys.argv[1]).resolve()
layout = Path(__file__).with_name("fixtures").joinpath("virtualbox-single-disk.vbox").read_bytes()
with tempfile.TemporaryDirectory(prefix="boxcraft-vbox-") as tmp:
    root = Path(tmp)
    library = root / "library.json"
    raw, source, vbox = (root / "baseline.raw", root / "Old Disk.vdi", root / "Guest.vbox")
    raw.write_bytes(bytes(range(256)) * 256 + bytes(64 * 1024))
    subprocess.run(["qemu-img", "convert", "-f", "raw", "-O", "vdi", raw, source], check=True)
    original = source.read_bytes()
    vbox.write_bytes(layout)
    call = [cli, "--library", library, "import-virtualbox"]
    options = ["--architecture", "x86_64", "--trust-source"]
    result = json.loads(subprocess.check_output([*call, vbox, *options]))
    machine = result["machine"]
    config = machine["config"]
    for key, expected in [("name", "Legacy VM"), ("cpus", 3), ("memory_mib", 3072),
                          ("firmware", "uefi"), ("architecture", "x86_64"), ("network", "disconnected")]:
        assert config[key] == expected, (key, config[key], expected)
    assert not machine.get("forwards")
    dirs = root / "library.json.machines"
    target = dirs / result["id"] / "disk.qcow2"
    assert (target.parent / "vars.fd").stat().st_size > 0
    subprocess.run(["qemu-img", "compare", "-q", "-f", "raw", "-F", "qcow2", raw, target], check=True)
    before = library.read_bytes()
    for bad_name, bad_xml, reason in [
        ("path", layout.replace(b"Old Disk.vdi", b"../Old Disk.vdi"), b"nearby filename"),
        ("uuid", layout.replace(b'<Image uuid="{e416031d', b'<Image uuid="{f416031d'), b"locally registered disk"),
        ("snapshot", layout.replace(b"<Machine ", b'<Machine stateFile="saved.sav" '), b"saved or encrypted VM state"),
        ("link", layout.replace(b"Old Disk.vdi", b"Symlink.vdi"), None),
        ("hardlink", layout.replace(b"Old Disk.vdi", b"Hardlink.vdi"), b"without links"),
    ]:
        bad = root / "Bad.vbox"
        bad.write_bytes(bad_xml)
        if bad_name == "link":
            (root / "Symlink.vdi").symlink_to(source)
        if bad_name == "hardlink":
            (root / "Hardlink.vdi").hardlink_to(source)
        denied = subprocess.run([*call, bad, "--name", f"Refused {bad_name}", *options], capture_output=True)
        assert denied.returncode != 0 and (reason is None or reason in denied.stderr), denied.stderr
        assert library.read_bytes() == before and {entry.name for entry in dirs.iterdir()} == {result["id"]}
    assert source.read_bytes() == original and vbox.read_bytes() == layout
    # Remove only the synthetic aliases created by the refusal checks above.
    (root / "Symlink.vdi").unlink()
    (root / "Hardlink.vdi").unlink()
    if sys.platform in ("linux", "darwin"):
        # A second disk has different guest bytes and is added to the same atomic publication.
        second_raw = root / "data.raw"
        second_disk = root / "Data.vhd"
        second_raw.write_bytes((b"second disk marker" * 8192)[:128 * 1024])
        subprocess.run(["qemu-img", "convert", "-f", "raw", "-O", "vpc", second_raw, second_disk], check=True)
        second_original = second_disk.read_bytes()
        second_id = b"{64b16922-aa4a-4e9e-a659-0f9429511c1a}"
        multi = root / "Multi.vbox"
        multi_layout = layout.replace(
            b"</HardDisks>",
            b'<HardDisk uuid="' + second_id + b'" location="Data.vhd" format="VHD" type="Normal"/></HardDisks>',
        ).replace(
            b"</StorageController>",
            b'<AttachedDevice type="HardDisk" port="1" device="0"><Image uuid="' + second_id +
            b'"/></AttachedDevice></StorageController>',
        )
        multi.write_bytes(multi_layout)
        # A missing second source must not leave a partly registered guest or a published disk.
        disabled = root / "MissingData.vhd"
        second_disk.rename(disabled)
        failing = subprocess.run([*call, multi, "--name", "Missing data disk", *options], capture_output=True)
        assert failing.returncode != 0, failing
        assert library.read_bytes() == before and {entry.name for entry in dirs.iterdir()} == {result["id"]}
        disabled.rename(second_disk)
        # A failure during the second conversion, after the first disk has been staged,
        # must also leave no registered machine or partial published folder.
        wrappers = root / "fault-injection"
        wrappers.mkdir()
        real_qemu = shutil.which("qemu-img")
        assert real_qemu
        wrapper = wrappers / "qemu-img"
        wrapper.write_text(
            f"#!{sys.executable}\n"
            "import os, sys\n"
            "if sys.argv[1:2] == ['convert'] and os.path.basename(sys.argv[-1]).startswith('data-'):\n"
            "    sys.exit(27)\n"
            f"os.execv({real_qemu!r}, [{real_qemu!r}, *sys.argv[1:]])\n"
        )
        wrapper.chmod(0o700)
        env = dict(os.environ, PATH=str(wrappers) + os.pathsep + os.environ["PATH"])
        failed = subprocess.run([*call, multi, "--name", "Conversion failure", *options], env=env, capture_output=True)
        assert failed.returncode != 0, failed
        assert library.read_bytes() == before and {entry.name for entry in dirs.iterdir()} == {result["id"]}
        found = json.loads(subprocess.check_output([cli, "inspect", multi]))
        assert len(found["data_disk_bytes"]) == 1 and found["data_disk_bytes"][0] >= second_raw.stat().st_size
        migrated = json.loads(subprocess.check_output([*call, multi, "--name", "Two disks", *options]))
        extra, = migrated["machine"]["data_disks"]
        new_folder = dirs / migrated["id"]
        subprocess.run(["qemu-img", "compare", "-q", "-f", "raw", "-F", "qcow2", raw, new_folder / "disk.qcow2"], check=True)
        # VHD conversion may round up the virtual capacity; compare against the VHD, not its input.
        subprocess.run(["qemu-img", "compare", "-q", "-f", "vpc", "-F", "qcow2", second_disk,
                        new_folder / f'data-{extra["id"]}.qcow2'], check=True)
        assert source.read_bytes() == original
        assert second_disk.read_bytes() == second_original and multi.read_bytes() == multi_layout
print("VirtualBox settings preserved and disk copy matched; unsafe media rejected without side effects")
