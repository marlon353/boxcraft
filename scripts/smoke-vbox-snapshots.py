#!/usr/bin/env python3
"""Cold branching VDI snapshot import through the real CLI and qemu-img.
All input images and settings are synthetic, not exported from VirtualBox.
"""
import hashlib
import json
import os
from pathlib import Path
import struct
import shutil
import time
import subprocess
import sys
import tempfile
import uuid

os.environ["BOXCRAFT_CONFIG_DIR"] = ""
cli = Path(sys.argv[1]).resolve()
free, zero, block = 0xFFFFFFFF, 0xFFFFFFFE, 65536


def payload(value):
    data = bytearray([value] * block)
    if value in (65, 68):
        # Standalone BIOS boot sector: write a branch marker to QEMU's debug
        # port and halt. No OS or borrowed boot code is needed.
        data[:8] = bytes([0xB0, value, 0xE6, 0xE9, 0xFA, 0xF4, 0xEB, 0xFD])
        data[510:512] = b"\x55\xaa"
    return bytes(data)


def vdi(path, ident, revision, parent, layout, chunks):
    # VDI 1.1 header and block map, deliberately exercising inherited and explicit-zero blocks.
    data = bytearray(1024)
    for offset, value in [
        (64, 0xBEDA107F), (68, 0x10001), (72, 384),
        (76, 4 if parent else 1), (340, 512), (344, 1024), (360, 512),
        (368, len(layout) * block), (376, block), (384, len(layout)), (388, len(chunks)),
    ]:
        struct.pack_into("<I", data, offset, value)
    data[392:408] = ident.bytes_le
    data[408:424] = revision.bytes_le
    if parent:
        data[424:440] = parent[0].bytes_le
        data[440:456] = parent[1].bytes_le
    for i, entry in enumerate(layout):
        struct.pack_into("<I", data, 512 + i * 4, entry)
    path.write_bytes(data + b"".join(payload(value) for value in chunks))


def attachment(ident):
    return f'<StorageControllers><StorageController name="SATA" type="AHCI"><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{{{ident}}}"/></AttachedDevice></StorageController></StorageControllers>'


def snapshot(name, ident, disk, children="", ram_mib=1024):
    nesting = f"<Snapshots>{children}</Snapshots>" if children else ""
    return f'<Snapshot uuid="{{{ident}}}" name="{name}"><Hardware><CPU count="2"/><Memory RAMSize="{ram_mib}"/></Hardware>{attachment(disk)}{nesting}</Snapshot>'


def medium(ident, file, children=""):
    return f'<HardDisk uuid="{{{ident}}}" location="{file}" format="VDI" type="Normal">{children}</HardDisk>'


with tempfile.TemporaryDirectory(prefix="boxcraft-vbox-snapshots-") as tmp:
    root = Path(tmp)
    snapshots = root / "Snapshots"
    snapshots.mkdir()
    base, a, b, work = [uuid.uuid4() for _ in range(4)]
    rb, ra, rc, rw = [uuid.uuid4() for _ in range(4)]
    root_id, a_id, b_id = [uuid.uuid4() for _ in range(3)]
    vdi(root / "base.vdi", base, rb, None, [0, 1, free], [65, 66])
    vdi(snapshots / "a.vdi", a, ra, (base, rb), [free, zero, 0], [67])
    vdi(snapshots / "b.vdi", b, rc, (base, rb), [0, free, free], [68])
    vdi(snapshots / "work.vdi", work, rw, (a, ra), [free, 0, free], [69])
    registry = medium(base, "base.vdi", medium(a, "Snapshots/a.vdi", medium(work, "Snapshots/work.vdi")) + medium(b, "Snapshots/b.vdi"))
    tree = snapshot("Base", root_id, base, snapshot("Branch A", a_id, a) + snapshot("Branch B", b_id, b), ram_mib=512)
    xml = f'<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="Branching VM" currentSnapshot="{{{a_id}}}" snapshotFolder="Snapshots"><MediaRegistry><HardDisks>{registry}</HardDisks></MediaRegistry><Platform architecture="x86"><CPU count="2"/></Platform><Hardware><Memory RAMSize="1024"/></Hardware>{attachment(work)}{tree}</Machine></VirtualBox>'
    vbox = root / "branching.vbox"
    vbox.write_text(xml)
    source_files = [vbox, root / "base.vdi", *sorted(snapshots.iterdir())]
    original = {p: hashlib.sha256(p.read_bytes()).digest() for p in source_files}
    library = root / "lab.json"
    launch = [cli, "--library", library]
    inspect = json.loads(subprocess.check_output([cli, "inspect", vbox]))
    assert inspect["snapshot_names"] == ["Base", "Branch A", "Branch B"], inspect
    result = json.loads(subprocess.check_output([*launch, "import-virtualbox", vbox, "--architecture", "x86_64", "--trust-source"]))
    ident = result["id"]
    image = root / "lab.json.machines" / ident / "disk.qcow2"

    def listing(*args):
        return json.loads(subprocess.check_output([*launch, "snapshot", ident, *args]))

    def verify(values):
        expected = root / "expected.raw"
        expected.write_bytes(b"".join(payload(v) for v in values))
        subprocess.run(["qemu-img", "compare", "-q", "-f", "raw", "-F", "qcow2", expected, image], check=True)

    def boot(marker):
        qemu = shutil.which("qemu-system-x86_64")
        if qemu is None:
            return
        log = root / "boot-marker"
        log.unlink(missing_ok=True)
        vm = subprocess.Popen([qemu, "-machine", "pc,accel=tcg", "-m", "64", "-display", "none",
                               "-serial", "none", "-monitor", "none", "-debugcon", f"file:{log}",
                               "-drive", f"file={image},format=qcow2,if=ide", "-snapshot", "-no-reboot"],
                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            for _ in range(100):
                if log.exists() and bytes([marker]) in log.read_bytes():
                    return
                if vm.poll() is not None:
                    break
                time.sleep(0.1)
            raise AssertionError(f"Restored disk did not boot marker {marker}")
        finally:
            vm.terminate()
            vm.communicate(timeout=5)

    listed = listing("list")
    assert listed["current"] == {"parent": "Branch A", "parent_known": True}, listed
    assert [(item["name"], item["parent"], item["parent_known"]) for item in listed["tree"]] == [
        ("Base", None, True), ("Branch A", "Base", True), ("Branch B", "Base", True)]
    print("Imported snapshot listing:", listed)
    verify([65, 69, 67])
    boot(65)
    for name, values, expected_ram in [("Base", [65, 66, 0], 512), ("Branch B", [68, 66, 0], 1024), ("Branch A", [65, 0, 67], 1024)]:
        listing("restore", name, "--confirm")
        verify(values)
        machines = json.loads(subprocess.check_output([*launch, "list"]))
        current_machine = next(m for m in machines if m["id"] == ident)
        assert current_machine["config"]["memory_mib"] == expected_ram, (name, current_machine["config"]["memory_mib"], expected_ram)
        boot(values[0])
    listing("rename", "Branch B", "--to", "Alternate")
    listing("delete", "Base", "--confirm")
    listing("restore", "Alternate", "--confirm")
    verify([68, 66, 0])
    listing("create", "Local")
    listing("restore", "Local", "--confirm")
    verify([68, 66, 0])
    subprocess.run(["qemu-img", "check", "-q", image], check=True)

    # Wrong parent revision, missing file, online snapshot, and a traversal must not publish.
    before = library.read_bytes()
    dirs = root / "lab.json.machines"
    current = snapshots / "work.vdi"
    pristine = current.read_bytes()
    broken = bytearray(pristine)
    broken[440] ^= 1
    current.write_bytes(broken)
    denied = subprocess.run([*launch, "import-virtualbox", vbox, "--name", "Wrong revision", "--architecture", "x86_64", "--trust-source"], capture_output=True)
    assert denied.returncode != 0 and b"revision" in denied.stderr or denied.returncode != 0 and b"UUID" in denied.stderr, denied.stderr
    current.write_bytes(pristine)
    current.rename(snapshots / "missing.vdi")
    denied = subprocess.run([*launch, "import-virtualbox", vbox, "--name", "Missing child", "--architecture", "x86_64", "--trust-source"], capture_output=True)
    assert denied.returncode != 0
    (snapshots / "missing.vdi").rename(current)
    for tag, bad in [
        ("online", xml.replace("<Snapshot ", '<Snapshot stateFile="ram.sav" ', 1)),
        ("historical firmware", xml.replace('<Hardware><CPU count="2"/>', '<Hardware><Firmware type="EFI"/><CPU count="2"/>', 1)),
        ("traversal", xml.replace("Snapshots/work.vdi", "../work.vdi")),
    ]:
        vbox.write_text(bad)
        denied = subprocess.run([*launch, "import-virtualbox", vbox, "--name", tag, "--architecture", "x86_64", "--trust-source"], capture_output=True)
        assert denied.returncode != 0, tag
    vbox.write_text(xml)
    assert library.read_bytes() == before and list(dirs.iterdir()) == [image.parent]
    assert all(hashlib.sha256(p.read_bytes()).digest() == original[p] for p in source_files)
print("Cold branching VDI snapshot sectors and management verified; originals unchanged.")
