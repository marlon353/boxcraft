#!/usr/bin/env python3
"""Verify QEMU guest network-isolation barriers across NAT, Host-only and Internal modes.

Boots a self-contained 16-bit x86 bare-metal AMD PCnet-PCI II guest through boxcraft-cli
with no external media or internet dependency, and checks real Ethernet, ARP, IPv4, IPv6,
DNS, TCP and UDP frames against host-loopback sentinel listeners:
  1. NAT control: outbound guest IPv4 UDP and TCP to 10.0.2.2 reach the host loopback
     sentinel (demonstrating that NAT is not a host isolation boundary).
  2. Host-only (restrict=on): outbound guest IPv4 UDP/TCP to 10.0.2.2 are blocked before
     reaching the host sentinel, while an explicit host-to-guest loopback port forward still
     delivers TCP SYNs into the guest. The guest also sends IPv6 UDP to fec0::2 and DNS queries
     to 10.0.2.3, fec0::3, 198.51.100.1 and 2001:db8::1. The script claims only what the NAT
     control showed working: outbound IPv6 UDP is claimed blocked when NAT delivered the
     fec0::2 frame to the host IPv6 loopback sentinel (udp6 > 0), and IPv4 DNS is claimed
     blocked when NAT gave the guest some IPv4 DNS reply (any UDP source port 53 frame logs
     DNS_RX, in practice from 10.0.2.3). No NAT run proves the paths to fec0::3, 198.51.100.1
     or 2001:db8::1 individually.
  3. Internal: on Linux, saved port forwards open no host listener, outbound traffic reaches
     neither 10.0.2.2 nor the host sentinel, two running Internal guests of the same library
     exchange Ethernet frames over their loopback multicast segment, and an Internal guest in a
     second library receives none of their frames; on macOS, Internal is explicitly refused by name.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from uuid import UUID

os.environ["BOXCRAFT_CONFIG_DIR"] = ""

# QEMU SLIRP default user-net addresses (documented RFC/SLIRP fixture bytes, not host targets).
GUEST_IP = bytes((10, 0, 2, 15))
GW_IP = bytes((10, 0, 2, 2))
DNS_IP = bytes((10, 0, 2, 3))
EXT_IP = bytes((198, 51, 100, 1))  # RFC 5737 TEST-NET-2 (never touches real internet)
GUEST_IP6 = struct.pack("!8H", 0xFEC0, 0, 0, 0, 0, 0, 0, 0x15)
GW_IP6 = struct.pack("!8H", 0xFEC0, 0, 0, 0, 0, 0, 0, 0x2)
DNS_IP6 = struct.pack("!8H", 0xFEC0, 0, 0, 0, 0, 0, 0, 0x3)
EXT_IP6 = struct.pack("!8H", 0x2001, 0x0DB8, 0, 0, 0, 0, 0, 0x1)  # RFC 3849 documentation prefix
SLIRP_GW_MAC = bytes.fromhex("52550a000202")
BCAST_MAC = b"\xff" * 6


def ones_complement_checksum(data: bytes) -> int:
    if len(data) & 1:
        data += b"\x00"
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    result = (~total) & 0xFFFF
    return result or 0xFFFF


def tcp_checksum(src_ip: bytes, dst_ip: bytes, segment: bytes) -> int:
    pseudo = src_ip + dst_ip + struct.pack("!BBH", 0, socket.IPPROTO_TCP, len(segment))
    data = pseudo + segment
    if len(data) & 1:
        data += b"\x00"
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return (~total) & 0xFFFF


def build_arp_request(target_ip: bytes) -> bytes:
    eth = BCAST_MAC + (b"\x00" * 6) + struct.pack("!H", 0x0806)
    arp = struct.pack("!HHBBH", 1, 0x0800, 6, 4, 1) + (b"\x00" * 6) + GUEST_IP + (b"\x00" * 6) + target_ip
    return (eth + arp).ljust(60, b"\x00")


def ipv4_header_checksum(ip_hdr: bytes) -> int:
    total = sum(struct.unpack("!10H", ip_hdr))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return (~total) & 0xFFFF


def build_ipv4_udp(dst_ip: bytes, src_port: int, dst_port: int, payload: bytes) -> bytes:
    udp_len = 8 + len(payload)
    pseudo = GUEST_IP + dst_ip + struct.pack("!BBH", 0, socket.IPPROTO_UDP, udp_len)
    udp_hdr = struct.pack("!HHHH", src_port, dst_port, udp_len, 0)
    csum = ones_complement_checksum(pseudo + udp_hdr + payload)
    udp = struct.pack("!HHHH", src_port, dst_port, udp_len, csum) + payload
    total_len = 20 + len(udp)
    ip_hdr = struct.pack("!BBHHHBBH4s4s", 0x45, 0, total_len, 0x1234, 0x4000, 64, socket.IPPROTO_UDP, 0, GUEST_IP, dst_ip)
    ip_csum = ipv4_header_checksum(ip_hdr)
    ip = ip_hdr[:10] + struct.pack("!H", ip_csum) + ip_hdr[12:]
    eth = SLIRP_GW_MAC + (b"\x00" * 6) + struct.pack("!H", 0x0800)
    return (eth + ip + udp).ljust(60, b"\x00")


def build_ipv4_tcp_syn(dst_ip: bytes, src_port: int, dst_port: int) -> bytes:
    tcp_hdr = struct.pack("!HHIIBBHHH", src_port, dst_port, 0x01020304, 0, 5 << 4, 0x02, 8192, 0, 0)
    csum = tcp_checksum(GUEST_IP, dst_ip, tcp_hdr)
    tcp = tcp_hdr[:16] + struct.pack("!H", csum) + tcp_hdr[18:]
    total_len = 20 + len(tcp)
    ip_hdr = struct.pack("!BBHHHBBH4s4s", 0x45, 0, total_len, 0x2345, 0x4000, 64, socket.IPPROTO_TCP, 0, GUEST_IP, dst_ip)
    ip_csum = ipv4_header_checksum(ip_hdr)
    ip = ip_hdr[:10] + struct.pack("!H", ip_csum) + ip_hdr[12:]
    eth = SLIRP_GW_MAC + (b"\x00" * 6) + struct.pack("!H", 0x0800)
    return (eth + ip + tcp).ljust(60, b"\x00")


def build_ipv6_udp(dst_ip6: bytes, src_port: int, dst_port: int, payload: bytes) -> bytes:
    udp_len = 8 + len(payload)
    pseudo = GUEST_IP6 + dst_ip6 + struct.pack("!I3xB", udp_len, socket.IPPROTO_UDP)
    udp_hdr = struct.pack("!HHHH", src_port, dst_port, udp_len, 0)
    csum = ones_complement_checksum(pseudo + udp_hdr + payload)
    udp = struct.pack("!HHHH", src_port, dst_port, udp_len, csum) + payload
    ip6 = struct.pack("!IHBB16s16s", 0x60000000, udp_len, socket.IPPROTO_UDP, 64, GUEST_IP6, dst_ip6)
    eth = SLIRP_GW_MAC + (b"\x00" * 6) + struct.pack("!H", 0x86DD)
    return (eth + ip6 + udp).ljust(60, b"\x00")


def build_dns_payload() -> bytes:
    # Minimal DNS query for "example.invalid." A record.
    return struct.pack("!HHHHHH", 0x4242, 0x0100, 1, 0, 0, 0) + b"\x07example\x07invalid\x00" + struct.pack("!HH", 1, 1)


def build_peer_frame(tag: int) -> bytes:
    eth = BCAST_MAC + (b"\x00" * 6) + struct.pack("!H", 0x88B5)
    body = b"BCPE" + bytes([tag])
    return (eth + body).ljust(60, b"\x00")


class Asm16:
    """Minimal 16-bit x86 real-mode assembler helper with label resolution."""

    def __init__(self, origin: int) -> None:
        self.origin = origin
        self.buf = bytearray()
        self.labels: dict[str, int] = {}
        self.fixups: list[tuple[int, str, str]] = []

    def pos(self) -> int:
        return self.origin + len(self.buf)

    def label(self, name: str) -> None:
        assert name not in self.labels, f"duplicate label {name}"
        self.labels[name] = self.pos()

    def emit(self, *raw: int | bytes) -> None:
        for item in raw:
            if isinstance(item, int):
                self.buf.append(item & 0xFF)
            else:
                self.buf.extend(item)

    def u16(self, val: int) -> None:
        self.buf.extend(struct.pack("<H", val & 0xFFFF))

    def u32(self, val: int) -> None:
        self.buf.extend(struct.pack("<I", val & 0xFFFFFFFF))

    def rel8(self, opcode: int, target: str) -> None:
        self.emit(opcode, 0)
        self.fixups.append((len(self.buf) - 1, target, "rel8"))

    def rel16(self, opcode_bytes: bytes, target: str) -> None:
        self.emit(opcode_bytes)
        self.u16(0)
        self.fixups.append((len(self.buf) - 2, target, "rel16"))

    def je(self, target: str) -> None:
        self.rel16(b"\x0f\x84", target)

    def jne(self, target: str) -> None:
        self.rel16(b"\x0f\x85", target)

    def jb(self, target: str) -> None:
        self.rel16(b"\x0f\x82", target)

    def jae(self, target: str) -> None:
        self.rel16(b"\x0f\x83", target)

    def jz(self, target: str) -> None:
        self.je(target)

    def jnz(self, target: str) -> None:
        self.jne(target)

    def jmp(self, target: str) -> None:
        self.rel16(b"\xe9", target)

    def call(self, target: str) -> None:
        self.rel16(b"\xe8", target)

    def addr16(self, target: str) -> None:
        self.u16(0)
        self.fixups.append((len(self.buf) - 2, target, "abs16"))

    def finish(self) -> bytes:
        for offset, target, kind in self.fixups:
            dest = self.labels[target]
            if kind == "abs16":
                struct.pack_into("<H", self.buf, offset, dest)
            elif kind == "rel8":
                delta = dest - (self.origin + offset + 1)
                assert -128 <= delta <= 127, f"rel8 out of range for {target}: {delta}"
                struct.pack_into("<b", self.buf, offset, delta)
            elif kind == "rel16":
                delta = dest - (self.origin + offset + 2)
                assert -32768 <= delta <= 32767, f"rel16 out of range for {target}: {delta}"
                struct.pack_into("<h", self.buf, offset, delta)
        return bytes(self.buf)


def build_boot_image(tag: int, frames: list[tuple[bool, bytes]]) -> bytes:
    """Build a raw disk image whose MBR + stage-2 drives AMD PCnet-PCI II in 16-bit real mode."""
    # Sector 0 (MBR at 0x7C00): load 14 sectors (LBA 1..14) to 0x7E00 and jump there.
    mbr = Asm16(0x7C00)
    mbr.emit(0xFA)  # cli
    mbr.emit(0x31, 0xC0)  # xor ax, ax
    mbr.emit(0x8E, 0xD8)  # mov ds, ax
    mbr.emit(0x8E, 0xC0)  # mov es, ax
    mbr.emit(0x8E, 0xD0)  # mov ss, ax
    mbr.emit(0xBC)
    mbr.u16(0x7B00)  # mov sp, 0x7B00
    mbr.emit(0xFC)  # cld
    mbr.emit(0xBE)
    mbr.addr16("dap")  # mov si, dap
    mbr.emit(0xB4, 0x42)  # mov ah, 0x42 (EDD LBA read; DL already holds BIOS boot drive)
    mbr.emit(0xCD, 0x13)  # int 0x13
    mbr.jb("disk_fail")
    mbr.emit(0xEA)  # jmp 0x0000:0x7E00
    mbr.u16(0x7E00)
    mbr.u16(0x0000)
    mbr.label("disk_fail")
    mbr.emit(0xF4)  # hlt
    mbr.rel8(0xEB, "disk_fail")
    mbr.label("dap")
    mbr.emit(0x10, 0x00)  # size = 16
    mbr.u16(14)  # 14 sectors -> 0x7E00..0x99FF
    mbr.u16(0x7E00)  # offset
    mbr.u16(0x0000)  # segment
    mbr.u32(1)  # LBA low = 1
    mbr.u32(0)  # LBA high = 0
    sector0 = bytearray(mbr.finish().ljust(510, b"\x00") + b"\x55\xaa")
    assert len(sector0) == 512

    # Memory constants for PCnet SWSTYLE=0 driver:
    INIT_BLK = 0x6000
    RX_RING = 0x6100  # 4 descriptors * 8 bytes
    TX_RING = 0x6200  # 1 descriptor * 8 bytes
    IO_BASE = 0x6300  # u16
    MY_MAC = 0x6302  # 6 bytes
    GW_MAC = 0x6308  # 6 bytes
    LOG_FLAGS = 0x630F  # u8 bitmask (bit0=ARP_GW, bit1=FWD_SYN, bit2=DNS_RX, bit3=IP6_RX, bit4=TX_DONE)
    PEER_SEEN = 0x6310  # u8 last peer tag logged
    TX_BUF = 0x9A00
    RX_BUF0 = 0xA000
    CFG_TAG = 0x8400
    CFG_FRAMES = 0x8402

    s2 = Asm16(0x7E00)
    # Initialize COM1 (0x3F8) 115200 8N1
    for port_off, val in [(1, 0x00), (3, 0x80), (0, 0x01), (1, 0x00), (3, 0x03), (2, 0xC7), (4, 0x03)]:
        s2.emit(0xBA)
        s2.u16(0x3F8 + port_off)
        s2.emit(0xB0, val, 0xEE)  # mov dx, port; mov al, val; out dx, al

    # Zero 0x6000..0x6320
    s2.emit(0xBF)
    s2.u16(0x6000)
    s2.emit(0xB9)
    s2.u16(0x0320 // 2)
    s2.emit(0x31, 0xC0, 0xF3, 0xAB)  # xor ax, ax; rep stosw

    # Default GW_MAC = 52:55:0a:00:02:02
    for idx, bval in enumerate(SLIRP_GW_MAC):
        s2.emit(0xC6, 0x06)
        s2.u16(GW_MAC + idx)
        s2.emit(bval)

    # Scan PCI bus 0 devices 0..31 for vendor/device 0x20001022 (AMD PCnet-PCI II)
    s2.emit(0x31, 0xDB)  # xor bx, bx (dev = 0..31)
    s2.label("pci_loop")
    s2.emit(0x83, 0xFB, 32)  # cmp bx, 32
    s2.jae("no_nic")
    # eax = 0x80000000 | (bx << 11)
    s2.emit(0x66, 0x0F, 0xB7, 0xC3)  # movzx eax, bx
    s2.emit(0x66, 0xC1, 0xE0, 11)  # shl eax, 11
    s2.emit(0x66, 0x0D)
    s2.u32(0x80000000)  # or eax, 0x80000000
    s2.emit(0x66, 0x50)  # push eax
    s2.emit(0xBA)
    s2.u16(0x0CF8)
    s2.emit(0x66, 0xEF)  # out dx, eax
    s2.emit(0xBA)
    s2.u16(0x0CFC)
    s2.emit(0x66, 0xED)  # in eax, dx
    s2.emit(0x66, 0x3D)
    s2.u32(0x20001022)  # cmp eax, 0x20001022
    s2.je("pci_found")
    s2.emit(0x66, 0x58)  # pop eax
    s2.emit(0x43)  # inc bx
    s2.jmp("pci_loop")

    s2.label("no_nic")
    s2.emit(0xBE)
    s2.addr16("msg_nonic")
    s2.call("puts")
    s2.label("halt")
    s2.emit(0xF4)
    s2.jmp("halt")

    s2.label("pci_found")
    s2.emit(0x66, 0x5B)  # pop ebx (PCI base address for this device)
    # Enable I/O Space + Bus Master (offset 0x04 |= 0x05)
    s2.emit(0x66, 0x89, 0xD8)  # mov eax, ebx
    s2.emit(0x83, 0xC8, 0x04)  # or ax, 4
    s2.emit(0xBA)
    s2.u16(0x0CF8)
    s2.emit(0x66, 0xEF)
    s2.emit(0xBA)
    s2.u16(0x0CFC)
    s2.emit(0x66, 0xED)
    s2.emit(0x83, 0xC8, 0x05)  # or ax, 5
    s2.emit(0x66, 0xEF)
    # Read BAR0 (offset 0x10)
    s2.emit(0x66, 0x89, 0xD8)  # mov eax, ebx
    s2.emit(0x83, 0xC8, 0x10)  # or ax, 0x10
    s2.emit(0xBA)
    s2.u16(0x0CF8)
    s2.emit(0x66, 0xEF)
    s2.emit(0xBA)
    s2.u16(0x0CFC)
    s2.emit(0x66, 0xED)
    s2.emit(0x25)
    s2.u16(0xFFFC)  # and ax, 0xFFFC
    s2.emit(0xA3)
    s2.u16(IO_BASE)  # mov [IO_BASE], ax

    # Software reset PCnet into 16-bit WIO mode: in ax, io_base + 0x14
    s2.emit(0x89, 0xC2)  # mov dx, ax
    s2.emit(0x83, 0xC2, 0x14)
    s2.emit(0xED)  # in ax, dx

    # Read 6-byte MAC from APROM (io_base + 0..5) into MY_MAC and INIT_BLK+2
    s2.emit(0x8B, 0x16)
    s2.u16(IO_BASE)  # mov dx, [IO_BASE]
    s2.emit(0xBF)
    s2.u16(MY_MAC)
    s2.emit(0xB9)
    s2.u16(6)
    s2.label("mac_loop")
    s2.emit(0xEC)  # in al, dx
    s2.emit(0xAA)  # stosb
    s2.emit(0x42)  # inc dx
    s2.emit(0x49)  # dec cx
    s2.jnz("mac_loop")

    # Populate INIT_BLK (24 bytes at 0x6000)
    s2.emit(0xC7, 0x06)
    s2.u16(INIT_BLK)
    s2.u16(0x8000)  # MODE = 0x8000 (promiscuous)
    s2.emit(0xBE)
    s2.u16(MY_MAC)
    s2.emit(0xBF)
    s2.u16(INIT_BLK + 2)
    s2.emit(0xB9)
    s2.u16(3)
    s2.emit(0xF3, 0xA5)  # rep movsw (copy 6-byte MAC)
    s2.emit(0xBF)
    s2.u16(INIT_BLK + 8)
    s2.emit(0xB8)
    s2.u16(0xFFFF)
    s2.emit(0xB9)
    s2.u16(4)
    s2.emit(0xF3, 0xAB)  # LADRF = all 1s
    # RDRA = 0x40006100 (4 RX descriptors at 0x6100)
    s2.emit(0xC7, 0x06)
    s2.u16(INIT_BLK + 16)
    s2.u16(RX_RING)
    s2.emit(0xC7, 0x06)
    s2.u16(INIT_BLK + 18)
    s2.u16(0x4000)
    # TDRA = 0x00006200 (1 TX descriptor at 0x6200)
    s2.emit(0xC7, 0x06)
    s2.u16(INIT_BLK + 20)
    s2.u16(TX_RING)
    s2.emit(0xC7, 0x06)
    s2.u16(INIT_BLK + 22)
    s2.u16(0x0000)

    # Populate 4 RX descriptors (8 bytes each at 0x6100)
    for i in range(4):
        base = RX_RING + i * 8
        buf = RX_BUF0 + i * 0x0800
        s2.emit(0xC7, 0x06)
        s2.u16(base)
        s2.u16(buf)
        s2.emit(0xC7, 0x06)
        s2.u16(base + 2)
        s2.u16(0x8000)  # +2=0x00, +3=0x80 (OWN)
        s2.emit(0xC7, 0x06)
        s2.u16(base + 4)
        s2.u16(0xFA00)  # -1536

    # Populate 1 TX descriptor at 0x6200
    s2.emit(0xC7, 0x06)
    s2.u16(TX_RING)
    s2.u16(TX_BUF)

    # Write CSR1 = INIT_BLK, CSR2 = 0, CSR0 = 0x0001 (INIT), wait IDON (0x0100), CSR0 = 0x0102 (STRT)
    s2.emit(0xB8)
    s2.u16(1)
    s2.emit(0xBB)
    s2.u16(INIT_BLK)
    s2.call("write_csr")
    s2.emit(0xB8)
    s2.u16(2)
    s2.emit(0x31, 0xDB)
    s2.call("write_csr")
    s2.emit(0x31, 0xC0)  # CSR0
    s2.emit(0xBB)
    s2.u16(0x0001)  # INIT
    s2.call("write_csr")
    s2.label("wait_idon")
    s2.emit(0x31, 0xC0)
    s2.call("read_csr")
    s2.emit(0xA9)
    s2.u16(0x0100)  # test ax, 0x0100
    s2.jz("wait_idon")
    s2.emit(0x31, 0xC0)
    s2.emit(0xBB)
    s2.u16(0x0102)  # clear IDON + STRT
    s2.call("write_csr")

    # Announce readiness on COM1
    s2.emit(0xBE)
    s2.addr16("msg_rdy")
    s2.call("puts")

    # Main loop: transmit all configured frames, then poll RX descriptors repeatedly.
    s2.label("main_loop")
    s2.emit(0xBE)
    s2.u16(CFG_FRAMES)  # SI = frame cursor
    s2.label("tx_next")
    s2.emit(0x8B, 0x0C)  # mov cx, [si] (frame length)
    s2.emit(0x85, 0xC9)  # test cx, cx
    s2.jz("rx_sweep")
    s2.emit(0x8A, 0x5C, 0x02)  # mov bl, [si+2] (needs_gw_mac)
    s2.emit(0x83, 0xC6, 0x04)  # add si, 4
    s2.emit(0x56, 0x51)  # push si; push cx
    # Copy CX bytes from SI to TX_BUF
    s2.emit(0xBF)
    s2.u16(TX_BUF)
    s2.emit(0xF3, 0xA4)  # rep movsb
    # Stamp src MAC (TX_BUF + 6) = MY_MAC
    s2.emit(0xBE)
    s2.u16(MY_MAC)
    s2.emit(0xBF)
    s2.u16(TX_BUF + 6)
    s2.emit(0xB9)
    s2.u16(3)
    s2.emit(0xF3, 0xA5)
    # If needs_gw_mac != 0, stamp dst MAC (TX_BUF + 0) = GW_MAC
    s2.emit(0x84, 0xDB)  # test bl, bl
    s2.jz("skip_gw_stamp")
    s2.emit(0xBE)
    s2.u16(GW_MAC)
    s2.emit(0xBF)
    s2.u16(TX_BUF)
    s2.emit(0xB9)
    s2.u16(3)
    s2.emit(0xF3, 0xA5)
    s2.label("skip_gw_stamp")
    s2.emit(0x59, 0x5E)  # pop cx; pop si
    s2.emit(0x01, 0xCE)  # add si, cx (advance SI to next frame record)
    s2.emit(0x56)  # push si
    s2.call("tx_send_cx")
    s2.call("poll_rx")
    s2.emit(0x5E)  # pop si
    s2.jmp("tx_next")

    s2.label("rx_sweep")
    # Once the last configured frame has left the transmit ring, log TX_DONE one time.
    s2.label("tx_drain")
    s2.emit(0xF6, 0x06)
    s2.u16(TX_RING + 3)
    s2.emit(0x80)
    s2.jnz("tx_drain")
    s2.emit(0xF6, 0x06)
    s2.u16(LOG_FLAGS)
    s2.emit(0x10)
    s2.jnz("rx_sweep_go")
    s2.emit(0x80, 0x0E)
    s2.u16(LOG_FLAGS)
    s2.emit(0x10)
    s2.emit(0xBE)
    s2.addr16("msg_txdone")
    s2.call("puts")
    s2.label("rx_sweep_go")
    s2.emit(0xB9)
    s2.u16(4000)
    s2.label("rx_delay")
    s2.emit(0x51)
    s2.call("poll_rx")
    s2.emit(0xBA)
    s2.u16(0x0080)
    s2.emit(0xEC)  # port 0x80 I/O delay
    s2.emit(0x59)
    s2.emit(0x49)
    s2.jnz("rx_delay")
    s2.jmp("main_loop")

    # Subroutine tx_send_cx: wait TX OWN==0, arm TX_RING with length CX, trigger TDMD
    s2.label("tx_send_cx")
    s2.label("tx_wait_free")
    s2.emit(0xF6, 0x06)
    s2.u16(TX_RING + 3)
    s2.emit(0x80)
    s2.jnz("tx_wait_free")
    # BCNT = ((-cx) & 0x0FFF) | 0xF000
    s2.emit(0x89, 0xC8)  # mov ax, cx
    s2.emit(0xF7, 0xD8)  # neg ax
    s2.emit(0x25)
    s2.u16(0x0FFF)
    s2.emit(0x0D)
    s2.u16(0xF000)
    s2.emit(0xA3)
    s2.u16(TX_RING + 4)
    s2.emit(0xC7, 0x06)
    s2.u16(TX_RING + 6)
    s2.u16(0x0000)
    s2.emit(0xC6, 0x06)
    s2.u16(TX_RING + 3)
    s2.emit(0x83)  # OWN | STP | ENP
    s2.emit(0x31, 0xC0)
    s2.emit(0xBB)
    s2.u16(0x0008)  # TDMD
    s2.call("write_csr")
    s2.emit(0xC3)  # ret

    # Subroutine poll_rx: check all 4 RX descriptors
    s2.label("poll_rx")
    s2.emit(0xBB)
    s2.u16(RX_RING)
    s2.emit(0xB9)
    s2.u16(4)
    s2.label("rx_each")
    s2.emit(0xF6, 0x47, 0x03, 0x80)  # test byte [bx+3], 0x80 (OWN)
    s2.jnz("rx_skip")
    s2.emit(0x53, 0x51)  # push bx; push cx
    s2.emit(0x8B, 0x37)  # mov si, [bx] (RX buffer pointer)
    s2.call("inspect_frame")
    s2.emit(0x59, 0x5B)  # pop cx; pop bx
    s2.emit(0xC7, 0x47, 0x06)
    s2.u16(0x0000)  # clear MCNT
    s2.emit(0xC6, 0x47, 0x03, 0x80)  # re-arm OWN
    s2.label("rx_skip")
    s2.emit(0x83, 0xC3, 0x08)  # add bx, 8
    s2.emit(0x49)
    s2.jnz("rx_each")
    s2.emit(0xC3)

    # Subroutine inspect_frame: SI points to received Ethernet frame
    s2.label("inspect_frame")
    s2.emit(0x8B, 0x44, 0x0C)  # mov ax, [si+12] (EtherType, little-endian read of network u16)
    # 1) ARP: 0x0806 -> little-endian 0x0608
    s2.emit(0x3D)
    s2.u16(0x0608)
    s2.jne("not_arp")
    s2.emit(0x8B, 0x44, 0x14)  # opcode at +20
    # ARP request (0x0001 -> 0x0100) for 10.0.2.15 (0x0f02000a at +38)?
    s2.emit(0x3D)
    s2.u16(0x0100)
    s2.jne("check_arp_reply")
    s2.emit(0x66, 0x8B, 0x44, 0x26)  # mov eax, [si+38]
    s2.emit(0x66, 0x3D)
    s2.u32(struct.unpack("<I", GUEST_IP)[0])
    s2.jne("done_frame")
    # Build 60-byte ARP reply in TX_BUF so SLIRP always resolves 10.0.2.15 -> MY_MAC for hostfwd!
    s2.emit(0x56)
    s2.emit(0xBF)
    s2.u16(TX_BUF)
    s2.emit(0xB9)
    s2.u16(30)
    s2.emit(0x31, 0xC0, 0xF3, 0xAB)
    # dst_mac = requester sender mac [si+22..28]
    s2.emit(0x56)
    s2.emit(0x83, 0xC6, 22)
    s2.emit(0xBF)
    s2.u16(TX_BUF)
    s2.emit(0xB9)
    s2.u16(3)
    s2.emit(0xF3, 0xA5)
    s2.emit(0x5E)
    # src_mac = MY_MAC
    s2.emit(0x56)
    s2.emit(0xBE)
    s2.u16(MY_MAC)
    s2.emit(0xBF)
    s2.u16(TX_BUF + 6)
    s2.emit(0xB9)
    s2.u16(3)
    s2.emit(0xF3, 0xA5)
    s2.emit(0xC7, 0x06)
    s2.u16(TX_BUF + 12)
    s2.u16(0x0608)
    s2.emit(0xC7, 0x06)
    s2.u16(TX_BUF + 14)
    s2.u16(0x0100)  # HTYPE=1
    s2.emit(0xC7, 0x06)
    s2.u16(TX_BUF + 16)
    s2.u16(0x0008)  # PTYPE=0x0800
    s2.emit(0xC7, 0x06)
    s2.u16(TX_BUF + 18)
    s2.u16(0x0406)  # HLEN=6, PLEN=4
    s2.emit(0xC7, 0x06)
    s2.u16(TX_BUF + 20)
    s2.u16(0x0200)  # OPER=2 (reply)
    s2.emit(0xBE)
    s2.u16(MY_MAC)
    s2.emit(0xBF)
    s2.u16(TX_BUF + 22)
    s2.emit(0xB9)
    s2.u16(3)
    s2.emit(0xF3, 0xA5)
    s2.emit(0x66, 0xC7, 0x06)
    s2.u16(TX_BUF + 28)
    s2.u32(struct.unpack("<I", GUEST_IP)[0])
    s2.emit(0x5E)
    # target mac+ip = requester sender mac+ip [si+22..32]
    s2.emit(0x83, 0xC6, 22)
    s2.emit(0xBF)
    s2.u16(TX_BUF + 32)
    s2.emit(0xB9)
    s2.u16(5)
    s2.emit(0xF3, 0xA5)
    s2.emit(0xB9)
    s2.u16(60)
    s2.call("tx_send_cx")
    s2.emit(0x5E)
    s2.jmp("done_frame")

    s2.label("check_arp_reply")
    s2.emit(0x3D)
    s2.u16(0x0200)
    s2.jne("done_frame")
    s2.emit(0x66, 0x8B, 0x44, 0x1C)  # sender IP at +28
    s2.emit(0x66, 0x3D)
    s2.u32(struct.unpack("<I", GW_IP)[0])
    s2.jne("done_frame")
    # Save learned GW_MAC from [si+22..28]
    s2.emit(0x56)
    s2.emit(0x83, 0xC6, 22)
    s2.emit(0xBF)
    s2.u16(GW_MAC)
    s2.emit(0xB9)
    s2.u16(3)
    s2.emit(0xF3, 0xA5)
    s2.emit(0x5E)
    s2.emit(0xF6, 0x06)
    s2.u16(LOG_FLAGS)
    s2.emit(0x01)
    s2.jnz("done_frame")
    s2.emit(0x80, 0x0E)
    s2.u16(LOG_FLAGS)
    s2.emit(0x01)
    s2.emit(0xBE)
    s2.addr16("msg_arpgw")
    s2.call("puts")
    s2.jmp("done_frame")

    # 2) IPv4: 0x0800 -> little-endian 0x0008
    s2.label("not_arp")
    s2.emit(0x3D)
    s2.u16(0x0008)
    s2.jne("not_ipv4")
    s2.emit(0x8A, 0x44, 23)  # protocol at +14+9 = +23
    s2.emit(0x3C, 6)  # TCP?
    s2.jne("check_v4_udp")
    # TCP dst port at +14+20+2 = +36 == 8080 (0x1F90 -> little-endian 0x901F), SYN set (+14+20+13 = +47)
    s2.emit(0x81, 0x7C, 36)
    s2.u16(0x901F)
    s2.jne("done_frame")
    s2.emit(0xF6, 0x44, 47, 0x02)
    s2.jz("done_frame")
    s2.emit(0xF6, 0x06)
    s2.u16(LOG_FLAGS)
    s2.emit(0x02)
    s2.jnz("done_frame")
    s2.emit(0x80, 0x0E)
    s2.u16(LOG_FLAGS)
    s2.emit(0x02)
    s2.emit(0xBE)
    s2.addr16("msg_fwdsyn")
    s2.call("puts")
    s2.jmp("done_frame")

    s2.label("check_v4_udp")
    s2.emit(0x3C, 17)  # UDP?
    s2.jne("done_frame")
    # UDP src port at +14+20+0 = +34 == 53 (0x0035 -> little-endian 0x3500)?
    s2.emit(0x81, 0x7C, 34)
    s2.u16(0x3500)
    s2.jne("done_frame")
    s2.emit(0xF6, 0x06)
    s2.u16(LOG_FLAGS)
    s2.emit(0x04)
    s2.jnz("done_frame")
    s2.emit(0x80, 0x0E)
    s2.u16(LOG_FLAGS)
    s2.emit(0x04)
    s2.emit(0xBE)
    s2.addr16("msg_dnsrx")
    s2.call("puts")
    s2.jmp("done_frame")

    # 3) IPv6: 0x86DD -> little-endian 0xDD86
    s2.label("not_ipv4")
    s2.emit(0x3D)
    s2.u16(0xDD86)
    s2.jne("not_ipv6")
    s2.emit(0x8A, 0x44, 20)  # Next Header at +14+6 = +20
    s2.emit(0x3C, 17)  # UDP?
    s2.jne("done_frame")
    # Ignore any loopback echo of our ownGUEST_IP6 (last byte at +14+8+15 = +37 == 0x15)
    s2.emit(0x80, 0x7C, 37, 0x15)
    s2.je("done_frame")
    s2.emit(0xF6, 0x06)
    s2.u16(LOG_FLAGS)
    s2.emit(0x08)
    s2.jnz("done_frame")
    s2.emit(0x80, 0x0E)
    s2.u16(LOG_FLAGS)
    s2.emit(0x08)
    s2.emit(0xBE)
    s2.addr16("msg_ip6rx")
    s2.call("puts")
    s2.jmp("done_frame")

    # 4) Internal peer frame: EtherType 0x88B5 -> little-endian 0xB588, magic "BCPE" at +14..18
    s2.label("not_ipv6")
    s2.emit(0x3D)
    s2.u16(0xB588)
    s2.jne("done_frame")
    s2.emit(0x66, 0x81, 0x7C, 14)
    s2.u32(struct.unpack("<I", b"BCPE")[0])
    s2.jne("done_frame")
    s2.emit(0x8A, 0x44, 18)  # tag byte at +18
    s2.emit(0x3A, 0x06)
    s2.u16(CFG_TAG)  # ignore our own tag
    s2.je("done_frame")
    s2.emit(0x3A, 0x06)
    s2.u16(PEER_SEEN)
    s2.je("done_frame")
    s2.emit(0xA2)
    s2.u16(PEER_SEEN)
    s2.emit(0x50)
    s2.emit(0xBE)
    s2.addr16("msg_peer")
    s2.call("puts")
    s2.emit(0x58)
    s2.call("putc")
    s2.emit(0xB0, 0x0A)
    s2.call("putc")

    s2.label("done_frame")
    s2.emit(0xC3)

    # write_csr: AX = CSR index, BX = value
    s2.label("write_csr")
    s2.emit(0x8B, 0x16)
    s2.u16(IO_BASE)
    s2.emit(0x83, 0xC2, 0x12)  # RAP
    s2.emit(0xEF)  # out dx, ax
    s2.emit(0x83, 0xEA, 0x02)  # RDP = io_base + 0x10
    s2.emit(0x89, 0xD8)  # mov ax, bx
    s2.emit(0xEF)
    s2.emit(0xC3)

    # read_csr: AX = CSR index -> AX = value
    s2.label("read_csr")
    s2.emit(0x8B, 0x16)
    s2.u16(IO_BASE)
    s2.emit(0x83, 0xC2, 0x12)
    s2.emit(0xEF)
    s2.emit(0x83, 0xEA, 0x02)
    s2.emit(0xED)
    s2.emit(0xC3)

    # puts: DS:SI -> NUL-terminated string to COM1
    s2.label("puts")
    s2.emit(0xAC)  # lodsb
    s2.emit(0x84, 0xC0)
    s2.jz("puts_done")
    s2.call("putc")
    s2.jmp("puts")
    s2.label("puts_done")
    s2.emit(0xC3)

    # putc: AL -> COM1 (0x3F8)
    s2.label("putc")
    s2.emit(0x50)
    s2.emit(0xBA)
    s2.u16(0x03FD)
    s2.label("wait_thr")
    s2.emit(0xEC)
    s2.emit(0xA8, 0x20)
    s2.jz("wait_thr")
    s2.emit(0x58)
    s2.emit(0xBA)
    s2.u16(0x03F8)
    s2.emit(0xEE)
    s2.emit(0xC3)

    s2.label("msg_nonic")
    s2.emit(b"NO_NIC\n\x00")
    s2.label("msg_rdy")
    s2.emit(b"RDY\n\x00")
    s2.label("msg_arpgw")
    s2.emit(b"ARP_GW\n\x00")
    s2.label("msg_fwdsyn")
    s2.emit(b"FWD_SYN\n\x00")
    s2.label("msg_dnsrx")
    s2.emit(b"DNS_RX\n\x00")
    s2.label("msg_ip6rx")
    s2.emit(b"IP6_RX\n\x00")
    s2.label("msg_txdone")
    s2.emit(b"TX_DONE\n\x00")
    s2.label("msg_peer")
    s2.emit(b"PEER:\x00")

    stage2 = s2.finish()
    assert len(stage2) <= 1536, f"stage2 overflowed 3 sectors: {len(stage2)}"
    stage2_padded = stage2.ljust(1536, b"\x00")

    # Config + frames table at 0x8400 (sectors 4..14 = 11 * 512 = 5632 bytes)
    cfg = bytearray()
    cfg.append(tag & 0xFF)
    cfg.append(len(frames) & 0xFF)
    for needs_gw, frame in frames:
        assert 60 <= len(frame) <= 1514
        cfg.extend(struct.pack("<HBB", len(frame), 1 if needs_gw else 0, 0))
        cfg.extend(frame)
    cfg.extend(struct.pack("<H", 0))
    assert len(cfg) <= 11 * 512, f"frame table overflowed: {len(cfg)}"
    cfg_padded = bytes(cfg).ljust(11 * 512, b"\x00")

    # Pad raw image out to 64 KiB so qemu-io/qemu-img writes cleanly at offset 0.
    return (bytes(sector0) + stage2_padded + cfg_padded).ljust(65536, b"\x00")


class Sentinel:
    """Host-loopback UDP (IPv4 + optional IPv6) and TCP listeners recording any guest contact."""

    def __init__(self) -> None:
        self.udp4 = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.udp4.bind(("127.0.0.1", 0))
        self.udp4.settimeout(0.1)
        self.udp4_port = self.udp4.getsockname()[1]

        self.tcp4 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.tcp4.bind(("127.0.0.1", 0))
        self.tcp4.listen(8)
        self.tcp4.settimeout(0.1)
        self.tcp4_port = self.tcp4.getsockname()[1]

        self.udp6: socket.socket | None = None
        self.udp6_port = self.udp4_port
        sock6: socket.socket | None = None
        try:
            sock6 = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
            sock6.bind(("::1", 0))
            sock6.settimeout(0.1)
            self.udp6 = sock6
            self.udp6_port = sock6.getsockname()[1]
        except OSError:
            if sock6 is not None:
                sock6.close()
            self.udp6 = None

        self.lock = threading.Lock()
        self.udp4_hits: list[bytes] = []
        self.udp6_hits: list[bytes] = []
        self.tcp4_hits = 0
        self.stop_event = threading.Event()
        self.threads = [
            threading.Thread(target=self._serve_udp4, daemon=True),
            threading.Thread(target=self._serve_tcp4, daemon=True),
        ]
        if self.udp6 is not None:
            self.threads.append(threading.Thread(target=self._serve_udp6, daemon=True))
        for thread in self.threads:
            thread.start()

    def _serve_udp4(self) -> None:
        while not self.stop_event.is_set():
            try:
                data, addr = self.udp4.recvfrom(2048)
            except (TimeoutError, ConnectionResetError, ConnectionAbortedError):
                continue
            except OSError:
                break
            with self.lock:
                self.udp4_hits.append(data)
            try:
                self.udp4.sendto(b"PONG4", addr)
            except OSError:
                continue

    def _serve_udp6(self) -> None:
        assert self.udp6 is not None
        while not self.stop_event.is_set():
            try:
                data, addr = self.udp6.recvfrom(2048)
            except (TimeoutError, ConnectionResetError, ConnectionAbortedError):
                continue
            except OSError:
                break
            with self.lock:
                self.udp6_hits.append(data)
            try:
                self.udp6.sendto(b"PONG6", addr)
            except OSError:
                continue

    def _serve_tcp4(self) -> None:
        while not self.stop_event.is_set():
            try:
                conn, _ = self.tcp4.accept()
            except (TimeoutError, ConnectionResetError, ConnectionAbortedError):
                continue
            except OSError:
                break
            with self.lock:
                self.tcp4_hits += 1
            try:
                conn.close()
            except OSError:
                continue

    def assert_alive(self) -> None:
        dead = [t.name for t in self.threads if not t.is_alive()]
        assert not dead, f"Host sentinel listener thread(s) exited early: {dead}"

    def clear(self) -> None:
        with self.lock:
            self.udp4_hits.clear()
            self.udp6_hits.clear()
            self.tcp4_hits = 0

    def snapshot(self) -> tuple[int, int, int]:
        with self.lock:
            return (len(self.udp4_hits), self.tcp4_hits, len(self.udp6_hits))

    def close(self) -> None:
        self.stop_event.set()
        for sock in (self.udp4, self.tcp4, self.udp6):
            if sock is not None:
                try:
                    sock.close()
                except OSError:
                    pass
        for thread in self.threads:
            thread.join(timeout=2)


def free_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def run_cli(cli: Path, library: Path, *command: str) -> dict:
    result = subprocess.run([cli, "--library", library, *command], capture_output=True, text=True, timeout=30)
    if result.returncode:
        raise RuntimeError(f"boxcraft-cli {' '.join(command)} failed ({result.returncode}): {result.stderr.strip()}")
    return json.loads(result.stdout)


def write_guest_disk(work: Path, qcow2_path: Path, raw_bytes: bytes) -> None:
    raw_file = work / "boot.raw"
    raw_file.write_bytes(raw_bytes)
    subprocess.run(
        ["qemu-io", "-f", "qcow2", "-c", f"write -q -s {raw_file} 0 {len(raw_bytes)}", qcow2_path],
        check=True,
        timeout=20,
    )


def read_serial(cli: Path, library: Path, machine: str) -> str:
    return "\n".join(run_cli(cli, library, "serial-log", machine)["lines"])


def wait_serial(cli: Path, library: Path, machine: str, token: str, timeout: float = 20.0) -> str:
    deadline = time.monotonic() + timeout
    last = ""
    while time.monotonic() < deadline:
        last = read_serial(cli, library, machine)
        if token in last:
            return last
        time.sleep(0.25)
    raise AssertionError(f"Timed out waiting for {token!r} in serial log of {machine}; got: {last!r}")


def stop_if_running(cli: Path, library: Path, machine: str) -> None:
    if not library.is_file():
        return
    status = run_cli(cli, library, "status", machine)
    if status["state"] != "off":
        run_cli(cli, library, "power", machine, "off", "--confirm")
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if run_cli(cli, library, "status", machine)["state"] == "off":
                return
            time.sleep(0.2)
        raise AssertionError(f"Machine {machine} did not power off")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("--skip-no-kvm", action="store_true", help="On Linux, skip only when /dev/kvm is absent.")
    args = parser.parse_args()
    cli = args.cli.resolve(strict=True)

    system = platform.system()
    if system == "Linux":
        kvm = Path("/dev/kvm")
        if platform.machine() != "x86_64" or not kvm.is_char_device():
            if args.skip_no_kvm:
                print("::warning::SKIPPED network isolation smoke test: no Linux x86-64 KVM device.")
                return
            raise RuntimeError("Linux network isolation smoke test requires x86-64 and /dev/kvm.")
        assert os.access(kvm, os.R_OK | os.W_OK), "Runner account cannot access /dev/kvm"
    elif system == "Darwin":
        assert shutil.which("qemu-system-x86_64"), "macOS network isolation smoke test requires qemu-system-x86_64"
    else:
        raise RuntimeError(f"Unsupported host OS for QEMU network isolation smoke test: {system}")

    work = Path(tempfile.mkdtemp(prefix="boxcraft-net-isolation-")).resolve(strict=True)
    lib1 = work / "lab1.json"
    lib2 = work / "lab2.json"
    sentinels: list[Sentinel] = []
    started: list[tuple[Path, str]] = []
    clean = False

    def new_sentinel() -> Sentinel:
        s = Sentinel()
        sentinels.append(s)
        return s

    try:
        dns_query = build_dns_payload()

        def probe_frames_for(sentinel: Sentinel) -> list[tuple[bool, bytes]]:
            return [
                (False, build_arp_request(GW_IP)),
                (True, build_ipv4_udp(GW_IP, 40000, sentinel.udp4_port, b"BOXCRAFT_SENTINEL_V4")),
                (True, build_ipv4_tcp_syn(GW_IP, 40001, sentinel.tcp4_port)),
                (True, build_ipv4_udp(DNS_IP, 40002, 53, dns_query)),
                (True, build_ipv4_udp(EXT_IP, 40003, 53, dns_query)),
                (True, build_ipv6_udp(GW_IP6, 40004, sentinel.udp6_port, b"BOXCRAFT_SENTINEL_V6")),
                (True, build_ipv6_udp(DNS_IP6, 40005, 53, dns_query)),
                (True, build_ipv6_udp(EXT_IP6, 40006, 53, dns_query)),
            ]

        def create_guest(
            library: Path,
            name: str,
            network: str,
            tag: str,
            sentinel: Sentinel,
            extra_frames: list[tuple[bool, bytes]],
        ) -> str:
            created = run_cli(
                cli,
                library,
                "create",
                name,
                "--architecture",
                "x86_64",
                "--firmware",
                "bios",
                "--memory-mib",
                "128",
                "--disk-gib",
                "1",
                "--network",
                network,
                "--network-card",
                "pcnet",
                "--serial",
                "log",
            )
            mid = str(UUID(created["id"]))
            disk_info = run_cli(cli, library, "disk", mid, "--engine", "qemu")
            assert disk_info["engine"] == "QEMU", disk_info
            qcow2 = Path(disk_info["directory"]) / "disk.qcow2"
            write_guest_disk(work, qcow2, build_boot_image(ord(tag), probe_frames_for(sentinel) + extra_frames))
            return mid

        # 1. NAT control check: prove the guest's outbound IPv4 (and IPv6 when available) packets reach the host sentinel.
        nat_sentinel = new_sentinel()
        nat_id = create_guest(lib1, "NAT Control", "nat", "N", nat_sentinel, [])
        started.append((lib1, nat_id))
        run_cli(cli, lib1, "start", nat_id)
        wait_serial(cli, lib1, nat_id, "ARP_GW")
        nat_log = ""
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            udp4_n, tcp4_n, udp6_n = nat_sentinel.snapshot()
            nat_log = read_serial(cli, lib1, nat_id)
            v6_ready = nat_sentinel.udp6 is None or udp6_n > 0
            if udp4_n > 0 and tcp4_n > 0 and v6_ready and "DNS_RX" in nat_log:
                break
            time.sleep(0.2)
        nat_sentinel.assert_alive()
        udp4_n, tcp4_n, udp6_n = nat_sentinel.snapshot()
        nat_log = read_serial(cli, lib1, nat_id)
        assert udp4_n > 0 and tcp4_n > 0, f"NAT control failed to reach host sentinel: {(udp4_n, tcp4_n)}"
        nat_v6_verified = nat_sentinel.udp6 is not None and udp6_n > 0
        if nat_sentinel.udp6 is not None:
            assert udp6_n > 0, f"NAT control did not reach IPv6 host sentinel: udp6={udp6_n}, log={nat_log!r}"
        nat_dns_verified = "DNS_RX" in nat_log
        stop_if_running(cli, lib1, nat_id)
        nat_sentinel.close()
        nat_parts = ["IPv4 UDP/TCP"]
        if nat_v6_verified:
            nat_parts.append("outbound IPv6 UDP")
        if nat_dns_verified:
            nat_parts.append("an IPv4 DNS reply")
        print(f"1/3 NAT control verified: guest reached host-loopback sentinels ({', '.join(nat_parts)}).", flush=True)

        # 2. Host-only barrier check: fresh listener ports ensure no late NAT packets spill into this phase.
        ho_sentinel = new_sentinel()
        ho_id = create_guest(lib1, "Host-only Barrier", "host-only", "H", ho_sentinel, [])
        started.append((lib1, ho_id))
        fwd_port = 0
        for attempt in range(4):
            fwd_port = free_loopback_port()
            run_cli(cli, lib1, "forward", ho_id, "--rule", f"tcp:{fwd_port}:8080")
            try:
                run_cli(cli, lib1, "start", ho_id)
                break
            except RuntimeError as err:
                if "already in use" in str(err) and attempt < 3:
                    continue
                raise
        wait_serial(cli, lib1, ho_id, "ARP_GW")

        # Drive an inbound TCP connection through the explicit loopback forward into guest port 8080.
        for _ in range(8):
            try:
                with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as client:
                    client.settimeout(0.4)
                    client.connect(("127.0.0.1", fwd_port))
            except OSError:
                pass
            if "FWD_SYN" in read_serial(cli, lib1, ho_id):
                break
            time.sleep(0.25)
        wait_serial(cli, lib1, ho_id, "FWD_SYN", timeout=10.0)
        # Keep listening across several guest transmit sweeps to ensure no outbound packet leaks.
        time.sleep(1.5)
        ho_sentinel.assert_alive()
        ho_log = read_serial(cli, lib1, ho_id)
        assert "ARP_GW" in ho_log and "FWD_SYN" in ho_log, f"Host-only guest log lacks its positive markers: {ho_log!r}"
        assert ho_sentinel.snapshot() == (0, 0, 0), f"Host-only leaked traffic to host sentinel: {ho_sentinel.snapshot()}"
        assert "DNS_RX" not in ho_log and "IP6_RX" not in ho_log, f"Host-only received unexpected DNS/IPv6 reply: {ho_log!r}"
        stop_if_running(cli, lib1, ho_id)
        ho_sentinel.close()
        # The IPv6 claim needs the NAT control to have seen the frame and this phase's own IPv6 listener to
        # have existed (and, through assert_alive above, to have kept running).
        ho_v6_observed = nat_v6_verified and ho_sentinel.udp6 is not None
        blocked_parts = ["IPv4"]
        if ho_v6_observed:
            blocked_parts.append("IPv6")
        if nat_dns_verified:
            blocked_parts.append("IPv4 DNS")
        extra_notes = []
        if not ho_v6_observed:
            extra_notes.append("IPv6 not claimed: the NAT control or the Host-only run had no IPv6 loopback sentinel")
        if not nat_dns_verified:
            extra_notes.append("NAT showed no IPv4 DNS reply, so DNS is not claimed")
        suffix = f" ({'; '.join(extra_notes)})" if extra_notes else ""
        print(
            f"2/3 Host-only barrier verified: outbound {'/'.join(blocked_parts)} blocked{suffix}; loopback hostfwd reached guest.",
            flush=True,
        )

        # 3. Internal segment check:
        #    On Linux, two peers in lib1 exchange Ethernet frames, lib2 is isolated, saved port forwards stay
        #    closed, and zero outbound traffic reaches 10.0.2.2 or host sentinel.
        #    On macOS, QEMU's mcast socket binds the multicast address so XNU rejects sendto() with EADDRNOTAVAIL;
        #    verify BoxCraft refuses Internal explicitly by name instead of starting a silent segment.
        if system != "Linux":
            denied = subprocess.run(
                [cli, "--library", lib1, "create", "Internal Refused", "--network", "internal"],
                capture_output=True,
                text=True,
                timeout=20,
            )
            assert denied.returncode != 0 and "The Internal network" in denied.stderr, denied.stderr
            for lib, mid in reversed(started):
                stop_if_running(cli, lib, mid)
            clean = True
            print("3/3 macOS Internal refusal verified: Internal is explicitly refused by name.", flush=True)
            return

        int_sentinel = new_sentinel()
        int_a = create_guest(lib1, "Internal A", "internal", "A", int_sentinel, [(False, build_peer_frame(ord("A")))])
        int_b = create_guest(lib1, "Internal B", "internal", "B", int_sentinel, [(False, build_peer_frame(ord("B")))])
        int_c = create_guest(
            lib2, "Internal Other Library", "internal", "C", int_sentinel, [(False, build_peer_frame(ord("C")))]
        )
        inactive_port = free_loopback_port()
        run_cli(cli, lib1, "forward", int_a, "--rule", f"tcp:{inactive_port}:8080")

        for lib, mid in [(lib1, int_a), (lib1, int_b), (lib2, int_c)]:
            started.append((lib, mid))
            run_cli(cli, lib, "start", mid)

        log_a = wait_serial(cli, lib1, int_a, "PEER:B", timeout=25.0)
        log_b = wait_serial(cli, lib1, int_b, "PEER:A", timeout=25.0)
        log_c = wait_serial(cli, lib2, int_c, "TX_DONE", timeout=20.0)
        wait_serial(cli, lib1, int_a, "TX_DONE", timeout=20.0)
        wait_serial(cli, lib1, int_b, "TX_DONE", timeout=20.0)
        time.sleep(1.5)

        # Refresh logs after settling window.
        log_a = read_serial(cli, lib1, int_a)
        log_b = read_serial(cli, lib1, int_b)
        log_c = read_serial(cli, lib2, int_c)

        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
            probe.settimeout(0.5)
            rc = probe.connect_ex(("127.0.0.1", inactive_port))
            assert rc != 0, f"Internal guest unexpectedly opened saved forward port {inactive_port}"

        for lib, mid in [(lib1, int_a), (lib1, int_b), (lib2, int_c)]:
            assert run_cli(cli, lib, "status", mid)["state"] != "off", f"Internal guest {mid} stopped during the observation window"
        for label, log_text in [("A", log_a), ("B", log_b), ("C", log_c)]:
            assert "RDY" in log_text and "TX_DONE" in log_text, f"Internal guest {label} log lacks its markers: {log_text!r}"
        int_sentinel.assert_alive()
        assert int_sentinel.snapshot() == (0, 0, 0), f"Internal leaked traffic to host sentinel: {int_sentinel.snapshot()}"
        for label, log_text in [("A", log_a), ("B", log_b), ("C", log_c)]:
            for forbidden in ("ARP_GW", "DNS_RX", "IP6_RX", "FWD_SYN"):
                assert forbidden not in log_text, f"Internal guest {label} saw {forbidden}: {log_text!r}"
        assert "PEER:C" not in log_a and "PEER:C" not in log_b, f"Cross-library frame leaked into lib1: {log_a!r} / {log_b!r}"
        assert "PEER:" not in log_c, f"Cross-library frame leaked into lib2: {log_c!r}"

        for lib, mid in reversed(started):
            stop_if_running(cli, lib, mid)
        clean = True
        print("3/3 Internal barrier verified: lib1 peers exchanged frames; lib2, host forwards and sentinels isolated.")
    finally:
        for s in sentinels:
            s.close()
        cleanup_errors: list[str] = []
        if not clean:
            for lib, mid in reversed(started):
                try:
                    stop_if_running(cli, lib, mid)
                except Exception as error:
                    cleanup_errors.append(f"{mid}: {error}")
        if cleanup_errors:
            print(f"Retaining {work}: failed to stop {'; '.join(cleanup_errors)}", flush=True)
            if sys.exc_info()[0] is None:
                raise RuntimeError(f"Failed to stop disposable guests: {'; '.join(cleanup_errors)}")
        else:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
