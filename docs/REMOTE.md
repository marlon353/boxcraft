# Use another computer as a BoxCraft provider

The CLI can inspect a BoxCraft library on another computer. The host runs the
engine and owns the VM definitions, disks and state. No passwords, private keys,
guest files or console traffic pass through a BoxCraft service.

## Set up the host

Install `boxcraft-server` built from this revision and the OS's OpenSSH Server.
Use a dedicated unprivileged host account and library. Register the fixed
subsystem in the host's `sshd_config`:

```text
Subsystem boxcraft-provider /opt/boxcraft/boxcraft-server --library /var/lib/boxcraft/library.json
```

On Windows use [Windows OpenSSH Server](https://learn.microsoft.com/windows-server/administration/openssh/openssh_server_configuration),
whose configuration defaults to `%ProgramData%\ssh\sshd_config`. Put the
executable in an administrator-controlled location whose path has no spaces
([Windows OpenSSH subsystem caveat](https://learn.microsoft.com/powershell/scripting/learn/remoting/ssh-remoting-in-powershell)):

```text
Subsystem boxcraft-provider C:/BoxCraft/boxcraft-server.exe
```

With no `--library`, the provider uses the SSH account's default BoxCraft
library. Validate the OpenSSH configuration and restart or reload OpenSSH
through your normal host administration procedure. BoxCraft does not open a
second listener. As an alternative to the standalone binary, the desktop
executable can be the subsystem with `--serve-provider`; it runs the same
protocol without opening a window. Prefer `boxcraft-server.exe` on Windows.

Authenticate with public keys: create a client key locally using OpenSSH
(`ssh-keygen -t ed25519 -f ~/.ssh/boxcraft_provider`), and install **only its
public key** in the dedicated server account's authorized keys. Verify the
server's host-key fingerprint through a trusted independent channel before
adding it to the client's OpenSSH known hosts. Never distribute the private key
or disable host-key checking. Limit the SSH service to the intended listeners,
accounts and network. Subsystem registration alone **does not** revoke shell
access for an SSH account. If an account must be provider-only, enforce that
restriction in the SSH server policy (forced provider command, no shell,
PTY, forwarding, SFTP or other subsystems), and test that alternative SSH
requests are refused before sharing that account.

## View a provider in the desktop

Under **This computer**, choose **Remote host…**. Enter the host name or alias
from your normal OpenSSH configuration and select **Connect**. A host with no
BoxCraft provider that answers `pvesh` is shown as a **Remote node**,
[described below](#a-host-without-boxcraft-that-answers-pvesh). For a provider, the separate
view shows the provider’s platform, virtualization availability and its
machine inventory. Select **Check status** for a machine when the provider supports managed
state. An opted-in Linux x86-64 or Apple silicon Mac provider can offer **Start from disk**,
**Pause**, **Resume**, or **Shut down**, based on its capabilities and the
selected machine’s last status. Status expires for controls after 15 seconds.
Check again after a command or connection error: the desktop never assumes a
new state or retries automatically. **Back to this computer** restores the
local view without waiting, but does not cancel a command already sent.
The app does not save the host name or any SSH credentials. Remote force-off,
reset, and console controls are not part of this view.

## Use the provider

Configure the account, identity and non-default port as needed in a normal
OpenSSH client host entry, e.g. `boxcraft-lab`. The CLI uses the regular
known-hosts checks and accepts `--ssh-config FILE` for an alternate client
configuration:

```sh
boxcraft-cli remote boxcraft-lab host
boxcraft-cli remote boxcraft-lab list
boxcraft-cli remote boxcraft-lab status 00000000-0000-0000-0000-000000000000
```

Host, inventory and definition status use the same protocol on supported builds
regardless of operating system. When the engine has no managed-session backend,
the status response reports `state: null`, not a guess that the guest is off.
The Linux x86-64, Apple silicon and Windows x64 backends report managed status.
On Linux x86-64 and Apple silicon the administrator can opt in to disk start
and power via SSH with server `--allow-power` (desktop counterpart:
`--allow-provider-power`). The server's virtualization probe and per-machine
preflight still apply. Use `remote boxcraft-lab start ID` for an existing
server-side disk or `remote boxcraft-lab power ID shutdown` for a graceful shutdown.
Cutting power or resetting requires `--confirm`. A connection loss or 45-second
client deadline during a power request has an uncertain outcome: check status
rather than automatically retrying.

## Browser client and persistent provider

The WebAssembly client uses the same authenticated RPC instead of running a
hypervisor in the browser. On the machine that owns the VMs, run the native
BoxCraft server:

```sh
boxcraft-server web --library /path/to/lab.json --token-file /private/path/token \
  --static-dir /path/to/built-boxcraft-web --allow-power --allow-preview
```

Open the returned loopback URL, or use an HTTPS endpoint with the explicitly
configured browser origin and a TLS reverse proxy. Read the token from the
private file; it is not printed by the server. Omit `--allow-power` for
read-only inventory and status. The separate `--allow-preview` grant enables still guest screen images; omit it to keep guest pixels private even if power control is enabled. Guest preview requires a recent running or paused status and returns a bounded, read-only still (at most 640 × 360), never keyboard input or clipboard. The browser keeps the current image in memory and clears it when changing status, connection or guest power. Nothing is recorded or sent to another service.

The persistent HTTP server can also start and control supported Windows x64
guests. Unlike an independent SSH request, it stays alive while a Windows
QEMU guest and its disk lease belong to it. Keep that server running until
its guests have shut down; terminating it can interrupt its QEMU guests.
The web client can connect to a supported host independent of the client
operating system or architecture, and displays only the capabilities the
server reports. Interactive console streaming and guest input remain separate,
not yet offered. On Apple silicon, a real QEMU guest returned a nonuniform
576 × 360 RGB preview through the authenticated HTTP grant; the wire reply
was 829,556 bytes and its lifecycle remained running until cleanup. Other host architectures report the limitations of their
native engine rather than pretending to start machines.

On Apple silicon the authenticated HTTP endpoint was exercised with an installed
Debian Arm64 QEMU guest: start, independent provider status, pause, resume and
confirmed power-off worked. A graceful shutdown request was accepted but the
guest had not shut down within the test deadline; it was powered off for cleanup.
Unauthenticated requests and unconfirmed force-off were refused. The Windows
lifetime and capability rules have automated coverage; real Windows HTTP guest
lifecycle and the packaged browser UI have not yet been exercised.

### When a host cannot be used

Each failure is one plain message in the CLI, the desktop and scripts that read the CLI's error
line. BoxCraft tells the causes apart from what it already gets back: OpenSSH's exit status 255
and its own wording for its errors, OpenSSH's report that the host refused the subsystem, and the
far shell's exit status 127 for a missing command. It makes no network probe of its own.

- **SSH could not connect.** The message names the reason: no host by that name, connection
  refused, permission denied for the login, a host key that could not be verified, or a timeout.
  No `pvesh` request follows. Host-key checking is never relaxed:
  verify the fingerprint and add it to your known hosts yourself.
- **SSH connected, but the host has neither the provider nor `pvesh`.** The message says the host
  has no BoxCraft provider and points to [Set up the host](#set-up-the-host). The desktop also
  offers **Open the setup guide**.
- Anything else, such as a `pvesh` that answers with something BoxCraft cannot read, keeps its own
  message.

What SSH and the remote shell wrote to stderr is kept out of the message. Add `--diagnostics`
before the request to print it after the error:

```sh
boxcraft-cli remote boxcraft-lab --diagnostics host
```

The desktop marks the message as an error, reads it out to a screen reader, and shows this
command for the host you entered.

The current CLI has no remote console, file transfer, installation, guest
input, device forwarding or discovery. The provider uses a bounded, versioned JSON message, one request
per authenticated SSH subsystem session. It does not accept executable names,
arbitrary commands, or client-supplied file paths.

## A host without BoxCraft that answers pvesh

A second kind of remote host needs no BoxCraft on the far side: a node that answers `pvesh`,
the command line of Proxmox VE. BoxCraft runs that command over the same SSH configuration, with
the same host-key checking, batch mode and no forwarding, and reads its JSON answers. It handles
no password, API token or TLS connection. The SSH account must be allowed to run `pvesh` on the
node, which its documentation describes as run by root, so treat the key as a root key.

**This has not been run against a real Proxmox VE node.** It was written from the published
documentation of version 9.3.1 (the `pvesh` and `qm` manual pages and the API viewer), and checked
only against a stand-in that answers with JSON written by hand from those field descriptions.
Expect differences on a real node, and check a VM's state on the node itself before relying on
what BoxCraft shows.

BoxCraft never guesses the kind of a host from its name. `host`, `list` and the desktop's
**Connect** ask for the BoxCraft provider first. Only when none answers do they run
`pvesh get /version`. A VM number can only belong to a node, and a UUID only to a BoxCraft
library, so `status`, `start` and `power` go straight to that kind.

```sh
boxcraft-cli remote lab-node host
boxcraft-cli remote lab-node list
boxcraft-cli remote lab-node status 100
boxcraft-cli remote lab-node --allow-power start 100
boxcraft-cli remote lab-node --allow-power power 100 shutdown
boxcraft-cli remote lab-node --allow-power power 100 off --confirm
```

| Request | Command run on the node |
| --- | --- |
| `host` | `pvesh get /version` and `pvesh get /nodes`, each with `--output-format json` |
| `list` | `pvesh get /nodes/NODE/qemu` |
| `status 100` | `pvesh get /nodes/NODE/qemu/100/status/current` |
| `start`, `power … shutdown`, `off`, `reset`, `pause`, `resume` | `pvesh create /nodes/NODE/qemu/100/status/` followed by `start`, `shutdown`, `stop`, `reset`, `suspend` or `resume` |

Each request is its own SSH connection with a 45-second deadline, and a request that names a VM
first asks for the node's name. Every word sent holds only letters, digits, `/` and `-`: a VM
number must be a plain number from 100 to 999999999, and a node name that holds anything but
letters, digits and inner hyphens is refused and never sent back. Answers are limited to 1 MiB
and 1,024 VMs. Unknown members are ignored, and a member that is missing or unreadable is left
out of the result (`null`), never filled in. A VM is `running`, `paused` or `off`; any other
reported run state is `null`.

Power is off unless you allow it for that request with `--allow-power`, placed before the
subcommand, or in the desktop with **Allow power controls for this host**, which is cleared by
**Refresh** and by leaving the page. `off` and `reset` also need `--confirm` and are not in the
desktop. The desktop offers **Start**, **Pause**, **Resume** and **Shut down** after a status
check less than 15 seconds old, and none for a template or a VM with a configuration lock. The
allowance only stops BoxCraft from sending a command by accident. What the SSH account may do is
decided on the node. A reply of success means the node accepted the request: check status to see
the result.

Not offered for this kind of host: containers, consoles and displays, storage, snapshots,
creating or deleting machines, clusters with several nodes (the host is refused), API tokens and
HTTPS access, and suspending to disk.

Proxmox is a trademark of Proxmox Server Solutions GmbH. BoxCraft is independent of it and reads
only its published documentation.

Check BoxCraft's side without a node (the script puts a stand-in named `ssh` first on `PATH`):

```sh
cargo build --locked -p boxcraft-cli
python3 scripts/smoke-node.py target/debug/boxcraft-cli
```

## Verify independent provider sessions

On a Linux x86-64 system with KVM, QEMU and SeaBIOS, use the disposable,
offline boot-sector fixture. It creates a separate private library and
sparse disk, never connects to an existing VM, and tests only the provider
process lifetime (not SSH authentication):

```sh
cargo build --locked -p boxcraft-cli -p boxcraft-server
python3 scripts/smoke-provider.py target/debug/boxcraft-cli target/debug/boxcraft-server
```

The fixture checks that a disk guest survives the start process exiting, that
independent requests see the same guest and disk, and that power-off requires
confirmation. CI always runs the read-only provider checks and explicitly
reports when no KVM device is exposed. An exposed but unusable KVM device,
or a failure starting or stopping the guest, fails the check.
