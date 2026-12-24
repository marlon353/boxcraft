#!/usr/bin/env python3
"""Synthetic cold ARM64 UEFI VDI checkpoints. Requires QEMU Arm UEFI firmware.

A minimal position-independent PE/COFF application writes its unique checkpoint
marker to QEMU's PL011 serial port. The FAT16 EFI partition is built here, not
copied from an OS or another application. No VirtualBox install required.
"""
import struct
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
def pe(marker):
    b = bytearray(1024)
    b[:2] = b'MZ'
    struct.pack_into('<I', b, 0x3c, 0x80)
    b[0x80:0x84]=b'PE\0\0'
    struct.pack_into('<HHIIIHH', b, 0x84, 0xaa64, 1, 0,0,0,240,0x2022)
    o=0x98
    struct.pack_into('<H',b,o,0x20b)
    struct.pack_into('<III',b,o+4,512,0,0)
    struct.pack_into('<IIQ',b,o+16,0x1000,0x1000,0)
    struct.pack_into('<II',b,o+32,4096,512)
    struct.pack_into('<HHHHHH',b,o+40,0,0,0,0,2,0)
    struct.pack_into('<IIIHH',b,o+56,8192,512,0,10,0)
    struct.pack_into('<QQQQII',b,o+72,0x10000,0x1000,0x10000,0x1000,0,16)
    # Dummy relocation block allowing position independent code to load anywhere.
    struct.pack_into('<II',b,o+112+5*8,0x1100,12)
    sect=o+240
    b[sect:sect+8]=b'.text\0\0\0'
    struct.pack_into('<IIIIIIHHI',b,sect+8,512,0x1000,512,512,0,0,0,0,0x60000020)
    ins=[0xd2a12001]
    for c in marker:
        ins.extend([0x52800000|(c<<5),0xb9000020])
    ins.append(0x14000000)
    struct.pack_into('<'+'I'*len(ins),b,512,*ins)
    struct.pack_into('<IIHH',b,512+256,0x1000,12,0,0)
    return b
def fatdisk(marker):
    part=2048; n=32768; disk=bytearray((part+n)*512)
    disk[446:462]=bytes([0,0,2,0,0xef,0xff,0xff,0xff])+struct.pack('<II',part,n)
    disk[510:512]=b'\x55\xaa'
    o=part*512
    b=memoryview(disk)[o:]
    b[:3]=b'\xeb\x3c\x90'; b[3:11]=b'MSDOS5.0'
    struct.pack_into('<HBHBHHBHHHII',b,11,512,1,1,2,512,n,0xf8,128,32,64,part,0)
    b[36]=0x80; b[38]=0x29; struct.pack_into('<I',b,39,1234); b[43:54]=b'BOXCRAFT   '; b[54:62]=b'FAT16   '; b[510:512]=b'\x55\xaa'
    for f in (1,129):
        struct.pack_into('<HHHHHH',b,f*512,0xfff8,0xffff,0xffff,0xffff,5,0xffff)
    root=257*512; data=(257+32)*512
    def entry(pos,name,attrs,cluster,size=0):
        b[pos:pos+11]=name
        b[pos+11]=attrs
        struct.pack_into('<HI',b,pos+26,cluster,size)
    entry(root,b'EFI        ',0x10,2)
    entry(data,b'.          ',0x10,2); entry(data+32,b'..         ',0x10,0)
    entry(data+64,b'BOOT       ',0x10,3)
    entry(data+512,b'.          ',0x10,3); entry(data+544,b'..         ',0x10,2)
    entry(data+576,b'BOOTAA64EFI',0x20,4,1024)
    b[data+1024:data+2048]=pe(marker)
    return disk

def vdi(path, ident, revision, parent, raw, previous=None):
    block = 65536
    assert len(raw) % block == 0
    header = bytearray(2048)
    layout = []
    chunks = []
    for pos in range(0, len(raw), block):
        data = raw[pos:pos + block]
        if previous is not None and data == previous[pos:pos + block]:
            layout.append(0xffffffff)
        elif not any(data):
            layout.append(0xfffffffe)
        else:
            layout.append(len(chunks))
            chunks.append(data)
    for offset, value in [(64, 0xBEDA107F), (68, 0x10001), (72, 384),
                          (76, 4 if parent else 1), (340, 512), (344, 2048),
                          (360, 512), (368, len(raw)), (376, block),
                          (384, len(layout)), (388, len(chunks))]:
        struct.pack_into('<I', header, offset, value)
    header[392:408] = ident.bytes_le
    header[408:424] = revision.bytes_le
    if parent:
        header[424:440] = parent[0].bytes_le
        header[440:456] = parent[1].bytes_le
    struct.pack_into('<' + 'I' * len(layout), header, 512, *layout)
    path.write_bytes(header + b''.join(chunks))


def digest(path):
    return hashlib.sha256(path.read_bytes()).digest()


def main():
    cli = Path(sys.argv[1]).resolve()
    firmware = Path(sys.argv[2]).resolve()
    os.environ["BOXCRAFT_CONFIG_DIR"] = ""
    with tempfile.TemporaryDirectory(prefix='boxcraft-uefi-vdi-') as tmp:
        root = Path(tmp)
        (root / 'Snapshots').mkdir()
        ids = [uuid.uuid4() for _ in range(9)]
        base, a, b, work, rb, ra, rc, rw, snap = ids
        sa, sb = uuid.uuid4(), uuid.uuid4()
        states = [fatdisk(b'BOXCRAFT-ROOT!'), fatdisk(b'BOXCRAFT-BRANCH-A!'),
                  fatdisk(b'BOXCRAFT-BRANCH-B!'), fatdisk(b'BOXCRAFT-CURRENT!')]
        vdi(root / 'base.vdi', base, rb, None, states[0])
        vdi(root / 'Snapshots/a.vdi', a, ra, (base, rb), states[1], states[0])
        vdi(root / 'Snapshots/b.vdi', b, rc, (base, rb), states[2], states[0])
        vdi(root / 'Snapshots/work.vdi', work, rw, (a, ra), states[3], states[1])
        def medium(ident, file, children=''):
            return f'<HardDisk uuid="{{{ident}}}" location="{file}" format="VDI" type="Normal">{children}</HardDisk>'
        def attach(ident):
            return f'<StorageControllers><StorageController name="VirtIO"><AttachedDevice type="HardDisk"><Image uuid="{{{ident}}}"/></AttachedDevice></StorageController></StorageControllers>'
        configuration = '<Platform architecture="ARM"><CPU count="2"/></Platform><Hardware><Memory RAMSize="1024"/><Firmware type="EFI"/></Hardware>'
        def snapshot(name, ident, disk, children=''):
            nest = f'<Snapshots>{children}</Snapshots>' if children else ''
            return f'<Snapshot name="{name}" uuid="{{{ident}}}">{configuration}{attach(disk)}{nest}</Snapshot>'
        registry = medium(base, 'base.vdi', medium(a, 'Snapshots/a.vdi', medium(work, 'Snapshots/work.vdi')) + medium(b, 'Snapshots/b.vdi'))
        tree = snapshot('Root', snap, base, snapshot('Branch A', sa, a) + snapshot('Branch B', sb, b))
        xml = f'<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="ARM checkpoints" currentSnapshot="{{{sa}}}"><MediaRegistry><HardDisks>{registry}</HardDisks></MediaRegistry>{configuration}{attach(work)}{tree}</Machine></VirtualBox>'
        vbox = root / 'guest.vbox'
        vbox.write_text(xml)
        hashes = {p: digest(p) for p in [vbox, root / 'base.vdi', *sorted((root / 'Snapshots').iterdir())]}
        library = root / 'library.json'
        launch = [cli, '--library', library]
        args = [*launch, 'import-virtualbox', vbox, '--architecture', 'aarch64', '--trust-source']
        inspected = json.loads(subprocess.check_output([cli, 'inspect', vbox]))
        assert inspected['snapshot_names'] == ['Root', 'Branch A', 'Branch B']
        assert inspected['firmware'] == 'uefi' and inspected['architecture'] == 'aarch64'
        assert inspected['fresh_snapshot_firmware_required']
        denied = subprocess.run(args, capture_output=True)
        assert denied.returncode != 0 and b'--fresh-snapshot-firmware' in denied.stderr
        assert not library.exists()
        imported = json.loads(subprocess.check_output([*args, '--fresh-snapshot-firmware']))
        ident = imported['id']
        folder = root / 'library.json.machines' / ident
        image = folder / 'disk.qcow2'
        variables = folder / 'vars.fd'
        fresh = digest(variables)
        assert len(list((folder / 'snapshot-vars').glob('*.fd'))) == 3
        assert all(digest(v) == fresh for v in (folder / 'snapshot-vars').glob('*.fd'))
        def snapshot_command(*args):
            subprocess.run([*launch, 'snapshot', ident, *args], check=True, stdout=subprocess.DEVNULL)
        def boot(expected, marker):
            assert digest(variables) == fresh
            raw = root / 'expected.raw'
            raw.write_bytes(expected)
            subprocess.run(['qemu-img', 'compare', '-q', '-f', 'raw', '-F', 'qcow2', raw, image], check=True)
            log = root / 'serial'
            log.unlink(missing_ok=True)
            vm = subprocess.Popen(['qemu-system-aarch64', '-machine', 'virt,accel=tcg', '-cpu', 'cortex-a72',
                                  '-m', '256', '-display', 'none', '-monitor', 'none', '-serial', f'file:{log}',
                                  '-drive', f'if=pflash,format=raw,readonly=on,file={firmware}',
                                  '-drive', f'if=pflash,format=raw,file={variables}',
                                  '-drive', f'if=none,id=disk,format=qcow2,file={image}',
                                  '-device', 'virtio-blk-pci,drive=disk'],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                for _ in range(200):
                    if log.exists() and marker in log.read_bytes():
                        return
                    if vm.poll() is not None:
                        break
                    time.sleep(0.1)
                raise AssertionError(f'UEFI checkpoint did not boot {marker!r}: {log.read_bytes()[-1000:]}')
            finally:
                vm.terminate()
                vm.communicate(timeout=5)
        boot(states[3], b'BOXCRAFT-CURRENT!')
        assert digest(variables) != fresh, 'Firmware must have updated its working store'
        for name, expected, marker in [('Root', states[0], b'BOXCRAFT-ROOT!'),
                                       ('Branch B', states[2], b'BOXCRAFT-BRANCH-B!'),
                                       ('Branch A', states[1], b'BOXCRAFT-BRANCH-A!')]:
            snapshot_command('restore', name, '--confirm')
            boot(expected, marker)
        snapshot_command('rename', 'Branch B', '--to', 'Alternate')
        snapshot_command('restore', 'Alternate', '--confirm')
        boot(states[2], b'BOXCRAFT-BRANCH-B!')
        snapshot_command('delete', 'Root', '--confirm')
        snapshot_command('create', 'Local')
        assert all(digest(p) == sha for p, sha in hashes.items())
        print('Cold ARM64 UEFI checkpoints boot from fresh independent variables after import and restore; originals unchanged.')


if __name__ == '__main__':
    main()
