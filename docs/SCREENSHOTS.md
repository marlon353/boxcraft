# Keeping screenshots current

Refresh the affected images in the same change as a visible update to the manager, installer flow, guest controls or guest media. Review the README at normal GitHub width. Keep the existing filenames when the workflow still makes sense. Update the alt text, dimensions, captions and [guest attribution](../ATTRIBUTION.md) when their content changes.

## Capture a candidate set

On a Linux x86-64 development host, use KVM, QEMU with SeaBIOS, qemu-img, xorriso and Python 3. No display, X server or window is needed. Run from the repository root.

```sh
# First run downloads the catalog versions of Debian, FreeDOS and Alpine Extended, about 2.6 GiB.
scripts/capture-screenshots.sh --download /var/tmp/demo
# Reuse the cached media on subsequent runs. The directory must not exist yet.
scripts/capture-screenshots.sh /var/tmp/demo
# Also install Ubuntu Server and capture its review and the installed guest. Adds about 3.8 GiB and ten minutes.
scripts/capture-screenshots.sh --download --ubuntu /var/tmp/demo
# Also capture the Windows 11 review from your own copy of Microsoft's x64 English (United States) ISO. Nothing is installed.
scripts/capture-screenshots.sh --ubuntu --windows /path/to/Win11.iso /var/tmp/demo
```

The command runs [the offscreen walk](#look-at-the-desktop-without-a-screen) once for each file in [scripts/shots](../scripts/shots), in order. Each file is a list of steps that click widgets by their accessible name, so a new row, menu item or tab does not move a click. Between walks the script uses `boxcraft-cli` on the same library to add what a page needs to be worth showing: port rules, a shared folder, a snapshot, a data disk, an optical disc and a floppy image.

Every picture is the real desktop drawing real state. The guests are real: Debian and FreeDOS boot as live sessions with no disk or network, Alpine is installed by guided setup and then started with NAT for the traffic capture, and with `--ubuntu` Ubuntu Server is installed and started twice. The walk gets a home directory, configuration and library of its own inside the directory you name, with no display and no session bus. Catalog files live in the ignored target/screenshot-media directory and are copied into the directory's Media folder, which the desktop verifies when opening setup. The script powers off every guest when it ends.

The directory's path is visible in a few pictures (storage location, shared folder). Use a short neutral one such as `/var/tmp/demo`, never a path under your home directory. Delete the directory when you are done: it holds the guests' disks.

A step that cannot find its widget stops the run and names the widget. Fix [the steps](../scripts/shots) and run again. When a layout change moves what a scrolled picture shows, adjust the `scroll` step of that picture.

The pictures are 1000 × 700 at 1× scale in the dark theme, with no window frame, which is what a window without decorations shows. File dialogs are not drawn, so no picture shows one. Windows and macOS windows cannot be captured this way from Linux: capture those on their own hosts, and never caption a Linux picture as another platform.

## Installed Ubuntu guest

With `--ubuntu` the script installs Ubuntu Server 24.04.5 with [Guided setup](GUIDED-SETUP.md) through the CLI, with the synthetic account `demo` on the host `boxcraft`. The first start from disk signs in, runs `touch ~/persistent` and shuts down. The second start signs in and shows the OS, login, virtualization type, root disk, address and the saved file, then opens the Console menu for `guest-ubuntu.png`. Check that the menu does not cover the guest results. It then installs qemu-guest-agent from Ubuntu's servers over NAT for `guest-info.png`, so that picture needs internet access.

## Review before copying

| File in docs | Review |
| --- | --- |
| get-started.png | The empty library with its four first steps. |
| catalog.png | Image sources, file sizes and buttons fit. A verified local image offers Launch. The catalog.png in docs predates moving KDE Linux Nightly to a rolling nightly entry and still needs a recapture on Linux. |
| guided-setup.png | The verified Debian label, hardware and creation actions are readable. |
| guided-install.png | The Alpine installer or its first boot in the console, with **Guided install** and **Offline** in the status line. |
| ubuntu-setup.png, windows-setup.png | The account fields, offline mode, destination and final confirmation are visible. The Windows review shows the licence and the unverified-media confirmations unticked. |
| guest-debian.png, guest-freedos.png | Real boot menus, captured input hint and entire power toolbar are visible. |
| guest-ubuntu.png | The Console menu with its shortcuts beside the guest's answers. |
| paused.png | The installer stays visible under a dim overlay. Resume remains reachable. |
| manager.png | The active row, hardware, live preview and Show console agree. |
| machine-menu.png | The whole context menu of a powered-off disk machine fits. |
| settings-general.png, settings-system.png, settings-display.png, settings-storage.png, settings-network.png | The category named is selected in the list on the left, its sections are in view, and no row is cut at the right edge. |
| snapshots.png, port-forwarding.png, shared-folders.png, disk-encryption.png, remote-display.png | The page shows its populated state: two snapshots as a tree with **Current state** below the second, two rules, one folder. Encryption and remote display show their warnings and stay off. The snapshots.png in docs predates the tree and still needs a recapture on Linux. |
| snapshot-tree.png | Captured on an Apple silicon Mac with the offscreen walk, from a scratch library with an emulated x86-64 BIOS machine: a branch, a selected row with **Restore**, **Rename** and **Delete**, and **Current state** with **You are here**. |
| traffic-capture.png, traffic-captures.png | The header shows **Capturing traffic** with a size, and the page lists the file. |
| disks-and-media.png | The **Virtual disks** section with a kept Apple Virtualization disk selected: its path, the sentence saying how much deleting it frees, and **Restore as a machine…** and **Delete…**. There is no Trash tab, because the library has no old Trash folder. Taken with the offscreen walk on a Mac, so the row where Linux and Windows draw the menu is empty. |
| guest-info.png | **Guest agent Detected** with the reported OS, hostname and addresses. |
| third-party.png | The page for a build without a bundled QEMU. A packaged build lists the bundle instead. |
| debian-installer.png, freedos-shell.png | The app's Screenshot action captured only guest pixels. Check the installer language picker and the output of ver and dir. |

Look at every image. Check for personal information, paths, clipped text and stray messages. Copy only reviewed images from the printed directory to docs. Skip churn from timers, cursor position and other incidental changes. For example, after a manager change use `cp /var/tmp/demo/shots/manager.png docs/manager.png`. Review the Markdown and staged diff together.

Keep installers and reference product captures out of Git. When hardware is unavailable, document which screenshots still need recapture.

## Look at the desktop without a screen

An opt-in test draws the real desktop offscreen and saves PNGs, on Linux, Windows and macOS. It needs no display, window or session: wgpu picks a software adapter, so it also runs over SSH. The capture command above is built on it. Use it directly to check a page, a host state or a theme where no window can be shown.

```sh
BOXCRAFT_SHOTS=/tmp/shots BOXCRAFT_SHOTS_LIBRARY=/tmp/scratch/library.json BOXCRAFT_SHOTS_SCRIPT=/tmp/steps.txt \
  cargo test -p boxcraft-ui-egui walk_the_desktop -- --ignored
```

Always name a scratch library. The walk reads and saves no preferences, so yours do not change what it draws. To check the preferences page, add `BOXCRAFT_SHOTS_PREFERENCES=/tmp/scratch/preferences`, a scratch folder that then holds the walk's `config.toml`. The steps file has one step per line:

| Step | Effect |
| --- | --- |
| `shot NAME` | Save NAME.png at 1000 × 700, and NAME.txt with the accessible role and name of every widget. |
| `click LABEL`, `rclick LABEL` | Click or right-click the widget with that accessible name, such as `click New` or `rclick Alpine, Alpine Linux   ·   Powered off`. An open menu's item wins over a button of the same name. A name that is not on screen is listed in log.txt: `NOT FOUND` when no widget has it, and `OFF SCREEN` when the widget lies outside the window, such as a button below the fold of a long page, and nothing is clicked. Make the window taller with `size`, or `scroll` it into view first. |
| `focus-on LABEL` | Move keyboard focus to that widget, as a screen reader does. `key Enter` or `key Space` then presses it, which checks a control without the pointer. |
| `double LABEL` | Double-click that widget. On a machine row this starts the machine or opens its console, so it starts a real guest where `click Start VM` would. |
| `at X Y`, `move X Y`, `scroll X Y DY` | Click a point, move the pointer there, or turn the wheel there by DY points (negative scrolls down). |
| `type TEXT`, `key NAME`, `keys TEXT` | Type into the focused host field, press a key such as `Escape`, or press the keys of a US keyboard one by one, which is what a guest with input reads. |
| `chord KEYS` | Press a key with modifiers, such as `chord cmd+N` or `chord shift+Tab`. `cmd` is Command on a Mac and Ctrl elsewhere; `ctrl`, `alt` and `shift` are the others. |
| `focus TAG` | List in log.txt the role and name of the accessibility node that has keyboard focus, such as `FOCUS TAG: Some(Node(Button)) Some("New")`. Use it after `key Tab` to check the Tab order. |
| `size W H`, `wait MS` | Resize the window, or let a running guest draw. |
| `until MS LABEL` | Wait until that widget can be clicked, such as the end of a verification or a guest powering off. Past MS milliseconds the step is listed in log.txt. |
| `iso PATH` | Attach an ISO to the selected machine, as **Choose ISO…** would. |
| `pick PATH` | Answer every file dialog asked from here on with PATH, as choosing that file would. Put it before the click that opens the dialog, such as `click Add existing` or `click Choose file…` on the Export page. |
| `menu ID` | macOS only, where the main menu is the system menu bar and cannot be clicked: run a menu item by its ID, such as `menu boxcraft.support`, `menu boxcraft.help`, `menu boxcraft.preferences` or `menu boxcraft.raw-config`. While a console shows, its menus are there instead of the Machine menu, such as `menu boxcraft.pause`, `menu boxcraft.suspend`, `menu boxcraft.screenshot` or `menu boxcraft.view.actual`. An item that is disabled is listed in log.txt. |
| `host disabled`, `host denied`, `host no-whpx`, `host ready` | Show the Hyper-V setup steps for a feature that is off or an account without permission, the Windows Hypervisor Platform steps shown while Hyper-V runs the guests, or probe the host again. |

`click Start VM` starts a real guest on a host that can run one, and the console is drawn with its frames. A guest that lives in the window, such as an Apple disk guest, is powered off when the test ends. A QEMU disk guest keeps running in the background after it: end the steps with its power-off, or stop it with `boxcraft-cli power ID off --confirm`. File dialogs and the window frame are not drawn. On macOS the test cannot install the system menu bar, so an empty row is drawn where Linux and Windows show File, Machine and Help. The real app has no such row.
