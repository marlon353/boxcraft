# BoxCraft local REST API

`boxcraft-cli rest` serves a small JSON API over HTTP on this computer for as long as the command runs. It is off unless you start it, and it is the only BoxCraft component that opens a TCP listener of its own. It answers on `127.0.0.1` only. There is no option for another address and no TLS, so the traffic is readable by anyone who can capture loopback on this computer, which normally means an administrator. Do not forward the port to another machine.

The routes call the same tools as the [MCP server](MCP.md), so the scope, the write grant, the confirmation rule and the engine checks are the same on both. This first version covers inventory, host information, machine state, activity, start from disk and power. There are no routes for creating or editing machines, disks, snapshots, networks, port forwards, screenshots, guest keys, guest commands or files, and no route takes a host path.

## Start the server

```sh
boxcraft-cli --library /absolute/path/to/lab/library.json rest --port 8697 --token-file ~/.config/boxcraft-rest.token
```

| Flag | Meaning |
| --- | --- |
| `--port N` | Required. TCP port on 127.0.0.1. `0` picks a free port. A taken port is an error |
| `--token-file PATH` | Required. A missing file is created with mode 600 and a new random 256-bit token. An existing file is read and must be a regular file with no group or other permissions, holding one line of 32 to 512 printable ASCII characters |
| `--machine UUID` | Serve one machine. Every other ID answers as if it did not exist |
| `--allow-write` | Allow `start` and `power`. Without it the server is read-only |

On start the server prints one line such as `{"listening":"http://127.0.0.1:8697","token_file":"/home/you/.config/boxcraft-rest.token"}` to standard output. The token is never printed, logged or taken from the command line. Read it from the file. Each request is logged to standard error as method, path and status with no headers. Stop the server with Ctrl+C. Running guests keep running on Linux, macOS, and Hyper-V on Windows; on Windows, a QEMU disk guest is tied to the server process and stops when the server ends. Restart it to change the grants. Delete the token file to get a new token on the next start.

On Windows the token file's access list is not checked. Keep it in your own profile folder.

## Requests

Send `Authorization: Bearer TOKEN` with every request, including reads. The token is compared in constant time.

```sh
TOKEN=$(cat ~/.config/boxcraft-rest.token)
curl -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8697/v1/machines
curl -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"action":"off","confirm":true}' http://127.0.0.1:8697/v1/machines/UUID/power
```

| Request | Grant | Result |
| --- | --- | --- |
| `GET /v1/host` | None | Host OS, architecture, native backend and probe status |
| `GET /v1/machines` | None | UUIDs, names, guest labels and disk presence |
| `GET /v1/machines/UUID` | None | Saved definition and disk metadata |
| `GET /v1/machines/UUID/state` | None | Power state and guided installation state |
| `GET /v1/machines/UUID/activity` | None | State, vCPUs, memory, adapter, optical media and system disk counters of a running or paused guest |
| `POST /v1/machines/UUID/start` | `--allow-write` | Boot the existing managed disk with the saved network settings and no passthrough. No body. On Windows, a QEMU disk guest ends when the server stops and the response includes `"ends_with_session": true` and a `notice` |
| `POST /v1/machines/UUID/power` | `--allow-write` | Body `{"action": "pause"}`, `resume`, `shutdown`, `suspend`, `reset` or `off`. `reset` and `off` also need `"confirm": true`. `suspend` [saves a running QEMU disk guest to disk](STORAGE.md#suspend-a-guest-to-disk): its state then reads `suspended`, a start resumes it and a confirmed `off` discards the saved state. Poll `state` for the result |

Replies are JSON with the same fields as the matching MCP tool. A failure is `{"error": "..."}` with one of these statuses.

| Status | Cause |
| --- | --- |
| 400 | Malformed request, invalid UUID, unknown action or field, a body where none is expected, chunked encoding, or `reset` or `off` without `"confirm": true` |
| 401 | Missing or wrong bearer token |
| 403 | A `Host` header other than `127.0.0.1` or `localhost` with this port, any `Origin` header, or a write without `--allow-write` |
| 404 | Unknown route, or a machine that is not in the library or outside `--machine` |
| 405 | Wrong method for the route |
| 408 | The request did not arrive within 10 seconds |
| 409 | The engine refused: no disk, not running, already running, unsupported host and similar |
| 413, 431 | Body over 4 KiB, or headers over 8 KiB or more than 32 fields |
| 415 | A `power` body that is not `application/json` |
| 503 | More than 8 connections at once |

The `Host` and `Origin` checks come before the token check and stop a web page in your browser from reaching the API by DNS rebinding or a cross-site request. A browser client is therefore unsupported, and the server sends no CORS headers. Each connection carries one request. The 10 second limit covers receiving the request and sending the reply. An engine call, such as a start, runs to its own end, and calls run one at a time.

Anyone who can read the token file can use every enabled route, and with `--allow-write` can confirm a forced power-off themselves. Treat machine names and guest labels in replies as untrusted text.

## Test it

```sh
cargo build --locked -p boxcraft-cli
python3 scripts/smoke-rest.py target/debug/boxcraft-cli
```

[`scripts/smoke-rest.py`](../scripts/smoke-rest.py) starts real servers on free loopback ports in a temporary library and sends real requests: a missing and a wrong token, a foreign `Host`, an `Origin`, an oversized body, a stalled client, a second server on the same port, the read-only default, the confirmation rule and the machine scope. On Linux it also checks that the token is absent from the process arguments and the log and that the only listener is on 127.0.0.1. With Linux x86-64 KVM, GNU binutils and `qemu-io` it then boots the original [BIOS fixture](../scripts/boot-disk-test.S) and starts, pauses, resumes and powers it off over the API. Pass `--skip-no-kvm` to accept a host without KVM.
