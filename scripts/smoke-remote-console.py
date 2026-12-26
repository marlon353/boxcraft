#!/usr/bin/env python3
"""Exercise authenticated HTTP remote console grants, deduplicated frames, and guest input."""

import argparse
import base64
from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import stat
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
    parser.add_argument(
        "--skip-no-kvm",
        action="store_true",
        help="Run grant and HTTP checks without a guest, then skip only if KVM is absent.",
    )
    args = parser.parse_args()
    cli, server_bin = args.cli.resolve(strict=True), args.server.resolve(strict=True)
    work = Path(tempfile.mkdtemp(prefix="boxcraft-remote-console-smoke-")).resolve(strict=True)
    library, token_file, grants_file, log = (
        work / "library.json",
        work / "token",
        work / "grants.json",
        work / "server.log",
    )
    started = False
    failed_to_stop = False
    machine = None

    def local(*command):
        done = subprocess.run(
            [cli, "--library", library, *command],
            capture_output=True,
            text=True,
            timeout=30,
            check=True,
        )
        return json.loads(done.stdout)

    @contextmanager
    def web_server(*flags):
        with open(log, "ab") as errors:
            process = subprocess.Popen(
                [
                    server_bin,
                    "web",
                    "--listen",
                    "127.0.0.1:0",
                    "--token-file",
                    token_file,
                    "--library",
                    library,
                    *flags,
                ],
                stdout=subprocess.PIPE,
                stderr=errors,
                text=True,
            )
        try:
            line = process.stdout.readline()
            assert line, "boxcraft-server web did not print its listening JSON"
            info = json.loads(line)
            host, _, port_str = info["listening"].removeprefix("http://").partition(":")
            assert host == "127.0.0.1", info
            port = int(port_str)
            token = token_file.read_text().strip()
            assert token not in line and len(token) == 64

            def raw_rpc(command, *, auth=f"Bearer {token}", origin=None):
                payload = json.dumps({"version": 1, "command": command}).encode()
                lines = [
                    "POST /api/v1/rpc HTTP/1.1",
                    f"Host: 127.0.0.1:{port}",
                    "Content-Type: application/json",
                    f"Content-Length: {len(payload)}",
                ]
                if auth is not None:
                    lines.append(f"Authorization: {auth}")
                if origin is not None:
                    lines.append(f"Origin: {origin}")
                req = ("\r\n".join(lines) + "\r\n\r\n").encode() + payload
                with socket.create_connection(("127.0.0.1", port), timeout=30) as conn:
                    conn.sendall(req)
                    reply = b""
                    while chunk := conn.recv(65536):
                        reply += chunk
                head, _, body = reply.partition(b"\r\n\r\n")
                assert token.encode() not in reply
                return int(head.split()[1]), json.loads(body), len(body)

            def rpc(operation, *, denied=False, **fields):
                status, body, wire_len = raw_rpc({"operation": operation, **fields})
                assert status == 200, (status, body)
                assert body["version"] == 1, body
                result = body["result"]
                assert set(result) == ({"Err"} if denied else {"Ok"}), body
                return result["Err" if denied else "Ok"], wire_len

            yield rpc, raw_rpc, info
        finally:
            process.terminate()
            process.wait(timeout=10)
            process.stdout.close()

    def wait_state(rpc, expected):
        state = None
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            status, _ = rpc("status", id=machine)
            state = status["state"]
            if state == expected:
                return
            time.sleep(0.2)
        raise AssertionError(f"Still {state!r}; expected {expected!r}")

    def top_left_rgb(frame):
        raw = base64.b64decode(frame["rgb_base64"])
        assert len(raw) == frame["width"] * frame["height"] * 3
        # Sample near the top-left VGA text cell (row 0, col 0) where boot-disk-test.S
        # draws the blue banner background and flips it to bright green on F2.
        w = frame["width"]
        best_green = (0, 0, 0)
        best_blue = (0, 0, 0)
        for y in range(min(14, frame["height"])):
            for x in range(min(14, w)):
                offset = (y * w + x) * 3
                r, g, b = raw[offset], raw[offset + 1], raw[offset + 2]
                if g - max(r, b) > best_green[1] - max(best_green[0], best_green[2]):
                    best_green = (r, g, b)
                if b - max(r, g) > best_blue[2] - max(best_blue[0], best_blue[1]):
                    best_blue = (r, g, b)
        return best_blue, best_green

    try:
        machine = str(
            UUID(
                local(
                    "create",
                    "Remote console fixture",
                    "--architecture",
                    "x86_64",
                    "--firmware",
                    "bios",
                    "--memory-mib",
                    "256",
                    "--disk-gib",
                    "1",
                )["id"]
            )
        )

        # Separate grants: preview alone refuses input and power; input alone refuses preview.
        with web_server("--allow-preview") as (rpc, raw_rpc, info):
            if os.name == "posix":
                assert stat.S_IMODE(token_file.stat().st_mode) == 0o600
            assert info["allow_preview"] is True and info["allow_input"] is False and info["allow_power"] is False
            assert raw_rpc({"operation": "host"}, auth=None)[0] == 401
            assert raw_rpc({"operation": "host"}, origin="https://untrusted.example")[0] == 403
            host, _ = rpc("host")
            ops = host["operations"]
            assert ops["preview"] == ops["managed_state"]
            assert ops["input"] is False and ops["interactive_console"] is False and ops["power"] is False
            for op, fields in [
                ("key", {"id": machine, "key": "f2", "confirm": False}),
                ("type_text", {"id": machine, "text": "hi"}),
                ("click", {"id": machine, "x": 1, "y": 1, "button": "left", "count": 1}),
                ("drag", {"id": machine, "from_x": 1, "from_y": 1, "to_x": 20, "to_y": 20}),
                ("scroll", {"id": machine, "x": 1, "y": 1, "notches": 1}),
                ("release_keys", {"id": machine}),
            ]:
                err, _ = rpc(op, denied=True, **fields)
                assert "not enabled" in err, (op, err)

        with web_server("--allow-input") as (rpc, _, info):
            assert info["allow_preview"] is False and info["allow_input"] is True
            host, _ = rpc("host")
            ops = host["operations"]
            assert ops["preview"] is False
            assert ops["input"] == ops["managed_state"]
            assert ops["interactive_console"] is False
            err, _ = rpc("preview", denied=True, id=machine)
            assert "not enabled" in err, err

        print("Remote console auth, origin, and independent grant checks passed.", flush=True)

        kvm = Path("/dev/kvm")
        if platform.system() != "Linux" or platform.machine() != "x86_64" or not kvm.is_char_device():
            if args.skip_no_kvm:
                print("::warning::SKIPPED live remote console KVM check: no Linux x86-64 KVM device.")
                return
            raise RuntimeError("Live remote console check requires Linux x86-64 and /dev/kvm.")
        assert os.access(kvm, os.R_OK | os.W_OK), "Runner account cannot access /dev/kvm"

        local("check")
        local("disk", machine)
        disk = library.with_name("library.json.machines") / machine / "disk.qcow2"
        fixture = Path(__file__).resolve().with_name("boot-disk-test.S")
        subprocess.run(
            ["as", "--32", "--defsym", "BOXCRAFT_KEYS=1", fixture, "-o", "disk.o"],
            cwd=work,
            check=True,
            timeout=20,
        )
        subprocess.run(
            ["ld", "-m", "elf_i386", "--oformat", "binary", "-Ttext", "0x7c00", "disk.o", "-o", "disk.bin"],
            cwd=work,
            check=True,
            timeout=20,
        )
        subprocess.run(
            ["qemu-io", "-f", "qcow2", "-c", "write -q -s disk.bin 0 512", "-c", "write -q -P 0xa5 512 512", disk],
            cwd=work,
            check=True,
            timeout=20,
        )

        with web_server("--allow-power", "--allow-preview", "--allow-input") as (rpc, _, info):
            assert info["allow_power"] and info["allow_preview"] and info["allow_input"]
            host, _ = rpc("host")
            assert host["operations"]["interactive_console"] is True, host

            started = True
            rpc("start", id=machine)
            wait_state(rpc, "running")

            # Wait for the BIOS boot sector banner (blue background in top-left cell).
            # Pass if_none_match=0 to opt into source dimensions and frame_hash metadata, and also
            # verify legacy preview (without if_none_match) emits only the original 4 fields.
            legacy, _ = rpc("preview", id=machine)
            assert set(legacy.keys()) == {"id", "width", "height", "rgb_base64"}, legacy.keys()
            banner = None
            banner_wire = 0
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                frame, wire_len = rpc("preview", id=machine, if_none_match=0)
                assert frame.get("unchanged", False) is False
                assert frame["source_width"] >= frame["width"] and frame["source_height"] >= frame["height"]
                assert frame["frame_hash"] > 0
                blue, _ = top_left_rgb(frame)
                if blue[2] > blue[0] + 40 and blue[2] > blue[1] + 40:
                    banner, banner_wire = frame, wire_len
                    break
                time.sleep(0.2)
            assert banner is not None, "Guest boot banner never appeared in remote preview"

            # Deduplication: matching if_none_match skips resending unchanged pixel data.
            # Retry a few times in case a VGA text cursor blink lands between captures
            # (especially under software emulation on slower CI runners).
            dedup, dedup_wire = rpc("preview", id=machine, if_none_match=banner["frame_hash"])
            for _ in range(8):
                if dedup.get("unchanged", False):
                    break
                banner, banner_wire = dedup, dedup_wire
                dedup, dedup_wire = rpc("preview", id=machine, if_none_match=banner["frame_hash"])
            assert dedup.get("unchanged", False) is True and dedup["rgb_base64"] == "", {
                k: v for k, v in dedup.items() if k != "rgb_base64"
            }
            assert dedup["frame_hash"] == banner["frame_hash"]
            assert dedup_wire < 512 and dedup_wire < banner_wire, (dedup_wire, banner_wire)

            # Destructive Ctrl+Alt+Delete still requires explicit confirmation over remote RPC.
            err, _ = rpc("key", denied=True, id=machine, key="ctrl+alt+delete", confirm=False)
            assert "confirm" in err.lower(), err

            # Out-of-bounds pointer coordinates are refused cleanly.
            err, _ = rpc(
                "click",
                denied=True,
                id=machine,
                x=banner["source_width"],
                y=0,
                button="left",
                count=1,
            )
            assert "outside" in err.lower(), err

            # Send F2 over authenticated HTTP RPC and confirm the guest paints cell 0 green.
            acked, _ = rpc("key", id=machine, key="f2", confirm=False)
            assert acked == {"id": machine, "key": "f2"}, acked

            changed = None
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                frame, _ = rpc("preview", id=machine, if_none_match=banner["frame_hash"])
                if not frame.get("unchanged", False):
                    _, green = top_left_rgb(frame)
                    if green[1] > green[0] + 40 and green[1] > green[2] + 40:
                        changed = frame
                        break
                time.sleep(0.15)
            assert changed is not None, "Remote F2 input did not produce the expected green guest cell"
            assert changed["frame_hash"] != banner["frame_hash"]

            # Exercise in-bounds pointer click, drag, scroll, and key-up recovery.
            clicked, _ = rpc("click", id=machine, x=10, y=10, button="left", count=1)
            assert clicked["id"] == machine and clicked["count"] == 1
            err, _ = rpc("drag", denied=True, id=machine, from_x=10, from_y=10, to_x=10, to_y=10)
            assert "differ" in err.lower(), err
            err, _ = rpc(
                "drag",
                denied=True,
                id=machine,
                from_x=10,
                from_y=10,
                to_x=banner["source_width"],
                to_y=10,
            )
            assert "outside" in err.lower(), err
            dragged, _ = rpc("drag", id=machine, from_x=10, from_y=10, to_x=40, to_y=30)
            assert dragged == {"id": machine, "from_x": 10, "from_y": 10, "to_x": 40, "to_y": 30}, dragged
            scrolled, _ = rpc("scroll", id=machine, x=10, y=10, notches=-1)
            assert scrolled["id"] == machine and scrolled["notches"] == -1
            released, _ = rpc("release_keys", id=machine)
            assert released == {"id": machine, "released": True}, released

        # Verify persistent server restart and one-time pairing flow: guest stays running, and a
        # restarted boxcraft-server web backed by --grants-file pairs via a single-use code +
        # verified host fingerprint, serves preview + release_keys, rejects code replay, revokes
        # live, and completes confirmed power-off.
        with web_server("--grants-file", grants_file, "--allow-power", "--allow-preview", "--allow-input") as (
            rpc,
            raw_rpc,
            info,
        ):
            host_fp = info["host_fingerprint"]
            port = int(info["listening"].removeprefix("http://127.0.0.1:"))

            def post_pair(code, expected_fp):
                payload = json.dumps(
                    {"version": 1, "code": code, "expected_fingerprint": expected_fp}
                ).encode()
                req = (
                    "\r\n".join(
                        [
                            "POST /api/v1/pair HTTP/1.1",
                            f"Host: 127.0.0.1:{port}",
                            "Content-Type: application/json",
                            f"Content-Length: {len(payload)}",
                        ]
                    )
                    + "\r\n\r\n"
                ).encode() + payload
                with socket.create_connection(("127.0.0.1", port), timeout=15) as conn:
                    conn.sendall(req)
                    reply = b""
                    while chunk := conn.recv(65536):
                        reply += chunk
                head, _, body = reply.partition(b"\r\n\r\n")
                return int(head.split()[1]), head.decode("ascii", errors="replace"), json.loads(body)

            pair_out = json.loads(
                subprocess.run(
                    [
                        server_bin,
                        "pair",
                        "create",
                        "--grants-file",
                        grants_file,
                        "--label",
                        "Smoke Paired Browser",
                        "--machine",
                        machine,
                        "--allow-preview",
                        "--allow-input",
                        "--ttl-seconds",
                        "600",
                        "--code-ttl-seconds",
                        "120",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=15,
                    check=True,
                ).stdout
            )
            assert pair_out["host_fingerprint"] == host_fp
            # Wrong fingerprint returns 409 without consuming the code.
            st, head, _ = post_pair(pair_out["code"], "sha256:" + "00" * 32)
            assert st == 409 and host_fp in head, (st, head)
            # Valid fingerprint redeems the one-time code for a scoped bearer grant.
            st, head, paired = post_pair(pair_out["code"], host_fp)
            assert st == 200 and host_fp in head, (st, head, paired)
            assert paired["preview"] is True and paired["input"] is True and paired["power"] is False
            # Replay of the same one-time code is rejected with 401.
            st, _, _ = post_pair(pair_out["code"], host_fp)
            assert st == 401, st
            # Paired scoped token drives live preview and release_keys, and cannot power off.
            paired_auth = f"Bearer {paired['token']}"
            st, body, _ = raw_rpc(
                {"operation": "preview", "id": machine, "if_none_match": changed["frame_hash"]},
                auth=paired_auth,
            )
            assert st == 200 and "Ok" in body["result"], (st, body)
            st, body, _ = raw_rpc({"operation": "release_keys", "id": machine}, auth=paired_auth)
            assert st == 200 and body["result"].get("Ok") == {"id": machine, "released": True}, (st, body)
            st, body, _ = raw_rpc(
                {"operation": "power", "id": machine, "action": "off", "confirm": True},
                auth=paired_auth,
            )
            assert st == 200 and "Err" in body["result"], (st, body)
            # Live revocation invalidates the paired token immediately without restart.
            subprocess.run(
                [server_bin, "grant", "revoke", "--grants-file", grants_file, "--id", paired["grant_id"]],
                capture_output=True,
                text=True,
                timeout=15,
                check=True,
            )
            st, _, _ = raw_rpc({"operation": "host"}, auth=paired_auth)
            assert st == 401, st

            wait_state(rpc, "running")
            reconnected, _ = rpc("preview", id=machine, if_none_match=changed["frame_hash"])
            assert reconnected["id"] == machine and reconnected["frame_hash"] > 0, reconnected
            released, _ = rpc("release_keys", id=machine)
            assert released == {"id": machine, "released": True}, released

            # Power off cleanly with explicit confirmation and verify disk marker survived.
            err, _ = rpc("power", denied=True, id=machine, action="off", confirm=False)
            assert "--confirm" in err, err
            rpc("power", id=machine, action="off", confirm=True)
            wait_state(rpc, "off")
            started = False

        subprocess.run(
            ["qemu-io", "-f", "qcow2", "-c", "read -q -P 0xa5 512 512", disk],
            cwd=work,
            check=True,
            timeout=20,
        )
        assert token_file.read_text().strip() not in log.read_text()
        assert pair_out["code"] not in log.read_text()
        assert paired["token"] not in log.read_text()
        print(
            f"Live remote console KVM check passed: banner ({banner['source_width']}x{banner['source_height']}, "
            f"{banner_wire} B) deduped to {dedup_wire} B, F2 turned cell 0 green, click/drag/scroll/release_keys, "
            f"one-time pairing + live grant revocation, and persistent server restart reconnection succeeded."
        )
    finally:
        if started:
            try:
                subprocess.run([cli, "--library", library, "power", machine, "off", "--confirm"], timeout=20)
                deadline = time.monotonic() + 15
                while local("status", machine)["state"] != "off":
                    if time.monotonic() > deadline:
                        raise RuntimeError(f"The guest is still running. Retaining {work}")
                    time.sleep(0.2)
            except Exception as error:
                failed_to_stop = True
                print(f"Retaining disposable library {work}: could not confirm shutdown ({error}).", flush=True)
        if not failed_to_stop:
            shutil.rmtree(work)


if __name__ == "__main__":
    main()
