# Attribution

BoxCraft code, documentation, test descriptors and the small BIOS smoke guest were authored for this project. The desktop uses the icon catalog, theme, fonts and components supplied through [craft-libs](https://github.com/storytold/craft-libs). The screenshots show BoxCraft with a synthetic inventory and an installed [Ubuntu Server 24.04.5 LTS](https://releases.ubuntu.com/24.04/) guest, an installed [Alpine Linux 3.25.1](https://alpinelinux.org/downloads/) guest, live sessions of the [Debian 13.8 installer](https://www.debian.org/distrib/) and [FreeDOS 1.4 LiveCD](https://www.freedos.org/download/), and the setup review for a Windows 11 image that is never started. Guest artwork and trademarks belong to their respective owners. No installer images, guest binaries or reference hypervisor screenshots are included.

The workspace layout follows Storytold's [CADCraft](https://github.com/storytold/cadcraft), [DeckCraft](https://github.com/storytold/deckcraft) and [StencilCraft](https://github.com/storytold/stencilcraft). The standard license texts follow the CADCraft template. Cargo.lock records the Rust dependency sources. Preserve the applicable upstream notices and review transitive licenses before binary distribution.

Oracle VirtualBox and VMware Workstation Pro are independent reference products. See [the behavior sources](docs/FEATURES.md). BoxCraft uses the host's QEMU, or one bundled with a package as a separate, unmodified program with its source published beside the release; see [bundled software](docs/BUNDLED-SOFTWARE.md) and [NOTICE](NOTICE). BoxCraft bundles no OS installers. Its packages carry one set of guest drivers and tools, [the VirtIO drivers for Windows](#virtio-drivers-for-windows-bundled), unchanged; what it [downloads at your request](#software-downloaded-at-your-request) is listed below.

## Test data for remote nodes

The JSON answers in `crates/provider/src/pve.rs` (test module), `crates/ui-egui/src/remote.rs` (test module) and `scripts/smoke-node.py` were written by hand for this project from the field names and types in the published Proxmox VE 9.3.1 API viewer and manual pages (<https://pve.proxmox.com/pve-docs/>, read 2026-12-21). Every name, number and identifier in them is made up. Nothing was copied from a node, a sample output or source code. Proxmox is a trademark of Proxmox Server Solutions GmbH; no affiliation or endorsement is implied.

## App icon

The BoxCraft tortoise illustration was supplied by Dylan Taylor for use as the app icon.

The icon uses a 112 px corner radius on a 512 px tile, matching StencilCraft. The macOS bundle uses the same artwork on a centered 412 px tile to match the suite’s Dock icon margins. The deeper-navy variant of the same artwork is kept as the nightly icon (`assets/boxcraft-icon-nightly.png`, `assets/boxcraft-icon-nightly-macos.png`, and the packaged nightly icons in `assets/app-icon/`).

The ArtCraft wordmarks in `docs/brand/` (`artcraft-logo.svg` and `artcraft-logo-white.svg`) are trademarks of the ArtCraft Team and are not open source; see [`docs/brand/LICENSE-brand.txt`](docs/brand/LICENSE-brand.txt).

## Installer catalog data

The bundled [osinfo-db snapshot](crates/io/assets/osinfo-db/UPSTREAM.md) is distributed as a separate, unmodified GPL-2.0-or-later resource. The BoxCraft source remains under MIT or Apache-2.0.

## Software downloaded at your request

BoxCraft includes none of this. It holds a pinned address, size and SHA-256, and downloads the file from its publisher to your computer when you ask, or when guided setup has said it will and you did not decline.

| What | Publisher and source | Version | Licence, as the file states it | How BoxCraft uses it |
| --- | --- | --- | --- | --- |
| VirtIO drivers for Windows (`virtio-win-0.1.302.iso`, SHA-256 `303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d`) | The Fedora Project's virtio-win packaging, [direct downloads on fedorapeople.org](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/), built from [kvm-guest-drivers-windows](https://github.com/virtio-win/kvm-guest-drivers-windows) | 0.1.302-1, the `stable-virtio` release on 2026-12-21 | `virtio-win_license.txt` on the disc is the BSD 3-Clause licence (`BSD-3-Clause`), copyright Red Hat, Inc. and/or its affiliates, Google, Inc., Virtuozzo, Inc. and IBM Corporation. The disc also carries the QEMU guest agent, the SPICE agent and their installers, which have their own terms and which BoxCraft does not install | Attached read-only to a Windows guest on an Arm64 machine. The guided setup answer file adds one driver from it, the network driver in `NetKVM\w11\ARM64`, to Windows' driver store. See [the catalog notes](docs/CATALOG.md#the-virtio-driver-disc-for-windows) |

Windows 11 on Arm reported the network driver it took from the disc as provided by Red Hat, Inc. and signed by Microsoft Windows Hardware Compatibility Publisher. No file from the disc is in this repository. BoxCraft packages carry part of it, unchanged, as the next section says.

## VirtIO drivers for Windows, bundled

BoxCraft packages carry the Windows 10 and 11 drivers for x64 and Arm64, the guest tools installers and the licence file from the disc above, unchanged and without its debug symbols, as `packaging/virtio-win/MANIFEST` lists them by SHA-256. They are the Fedora Project's build, under the BSD 3-Clause licence in `virtio-win_license.txt`, which travels with them; the QEMU guest agent inside the guest tools installer is GPL-2.0-or-later, from QEMU's source. [Bundled software](docs/BUNDLED-SOFTWARE.md#the-virtio-drivers-for-windows) says how they are taken from the disc and checked.

## Guest icons

The catalog identifies Debian with the [Debian Open Use Logo, without lettering](https://www.debian.org/logos/openlogo-nd.svg),
copyright © 1999 Software in the Public Interest, Inc., used under [CC BY-SA 3.0 Unported](https://creativecommons.org/licenses/by-sa/3.0/).
The bundled SVG omits Illustrator metadata and the external DTD; the artwork is unchanged.
The installer catalog also uses these unmodified upstream images, distributed under their own terms:

- [FreeDOS fish](https://www.freedos.org/_images/logos/fdfish-color-plain.svg), artwork from the FreeDOS Project,
  SVG by Mateusz Viste. The [project's reuse grant](https://mail.gnome.org/archives/commits-list/2018-February/msg09891.html)
  permits redistribution under Creative Commons Attribution; the mark is used only to identify FreeDOS media.
  Source SHA-256: `d7abef50d7ecdbe64137d38f66df9e476cc10170a911d6f78a874d32ae650bfb`.
- [NixOS snowflake](https://brand.nixos.org/logos/nixos-logomark-default-flat-recommended.svg), NixOS project,
  under [CC BY 4.0 International](https://creativecommons.org/licenses/by/4.0/), as recorded in the
  [upstream brand repository](https://github.com/NixOS/branding/tree/5680445945a2b7dc2dbdc1e183f5b59af0f3233e#logo-attribution).
  Source SHA-256: `85521ddf7d1c1f229d3e955c186efcdd9fae0b958c08da74dca213f61b45bae2`.
- `assets/guest-icons/android.svg`: [Android robot icon](https://github.com/google/material-design-icons/blob/6d7ca43bd6e6668531a00fcaca06d921b63dd716/symbols/web/android/materialsymbolsrounded/android_48px.svg)
  from Google Material Symbols (`google/material-design-icons`, commit `6d7ca43bd6e6668531a00fcaca06d921b63dd716`),
  by Google LLC, under the [Apache License, Version 2.0](LICENSE-APACHE) (`Apache-2.0`).
  Modified from upstream by adding `fill="#34a853"` so the icon renders in Android green on light and dark themes;
  the path geometry is unchanged. Upstream source SHA-256: `e885ad586c1d7c8af5416922491d77a2b96eec9691e7363db1b56290f7668a29`.
  Android is a trademark of Google LLC; the mark is used only to identify Android media and guests, and no affiliation or endorsement is implied.

Other guest badges use Craft's glyphs or initials. No third-party endorsement or guest support is implied.
[GNOME Boxes' logo permissions](https://mail.gnome.org/archives/commits-list/2018-February/msg09865.html)
are specific to that project and are not the basis for any image reuse here.
No VirtualBox artwork is bundled.

## Private guest artwork preview

The images in `assets/guest-icons/boxes-preview` are unmodified copies from the
[GNOME Boxes logo repository](https://gitlab.gnome.org/GNOME/gnome-boxes-logos/-/tree/0bb12c09524931c12315e0b9b9b5460ff2c7e78e/logos)
for identifying guest systems in private BoxCraft development builds.
The original [upstream notices](assets/guest-icons/boxes-preview/UPSTREAM-README.md)
are retained verbatim. The project-specific grants to Boxes do not transfer to
BoxCraft, and these images are not cleared for public release, public artifacts,
or a public repository. Remove or separately clear each mark before public distribution.
The marks remain the property of their respective owners; no affiliation or endorsement is implied.

The [Tux artwork](https://github.com/garrett/Tux/blob/ecd40de64250ea2b24c849e901c3297ad01e54f6/tux.svg) is
Larry Ewing’s Linux mascot, originally created in The GIMP, redrawn in Inkscape
by Garrett LeSage and refined by IFo Hancroft. The vector source is published
under CC0; see the Linux kernel [Tux usage FAQ](https://www.kernel.org/faq.html#can-i-use-the-word-linux-or-the-tux-logo).

Alpine Linux uses the exact [Alpine Linux website favicon](https://www.alpinelinux.org/favicon.svg).
Its upstream SVG identifies it as derived from SuperTinyIcons, copyright 2017 Terence Eden,
under the MIT license. The [license notice](assets/guest-icons/alpine-LICENSE.txt) is included.

### Additional private vendor artwork

The files in `assets/guest-icons/vendor-preview` are also private preview assets, not cleared for
public distribution. They are unmodified publisher files:

- Windows: the blue Windows symbol from [Microsoft’s product catalog](https://www.microsoft.com/en-gb/microsoft-products-and-apps)
  ([asset](https://cdn-dynmedia-1.microsoft.com/is/image/microsoftcorp/apps-windows-fy-24?scl=1&fmt=png-alpha)).
  See [Microsoft’s trademark guidance](https://www.microsoft.com/en-us/legal/intellectualproperty/trademarks).
- FreeBSD: the orb cropped directly from the transparent bitmap supplied by Dylan Taylor for this preview,
  retaining the original artwork and alpha but omitting the separate wordmark. FreeBSD is a registered
  trademark of the FreeBSD Foundation; see its [brand terms](https://freebsdfoundation.org/legal/trademark-usage-terms-and-conditions/).
- KDE Linux: the [KDE Linux project’s own website icon](https://linux.kde.org/apple-touch-icon.png);
  used only to identify KDE Linux, not unrelated distributions with KDE Plasma.
  See the [KDE logo and terms](https://kde.org/stuff/clipart/).

The following additional private preview marks use publisher assets as well:

- OpenBSD: the exact transparent Puffy bitmap supplied by Dylan Taylor, with no recoloring or repainting.
  See the [OpenBSD Project’s artwork page](https://www.openbsd.org/artwork.html).
- NetBSD: the [NetBSD flag and wordmark](https://www.netbsd.org/images/NetBSD.png),
  © 2004 The NetBSD Foundation, under its [logo usage guidelines](https://www.netbsd.org/about/disclaimer.html).
- Haiku: the official [black wordmark](https://github.com/haiku/haiku/blob/master/data/artwork/HAIKU%20logo%20-%20black.svg)
  and [white wordmark](https://www.haiku-os.org/images/haiku_logo_white.svg). Haiku branding belongs to Haiku, Inc.
- Solus: the unmodified `Solus.svg` circular mark from the
  [Solus media kit](https://downloads.getsol.us/branding-assets/solus.zip); see [Solus branding](https://getsol.us/branding/).
- PureOS: the [PureOS website’s icon](https://pureos.net/images/favicon-192x192.png).
- Oracle Linux: the Oracle mark selected by Dylan Taylor, rasterized from the
  [exact SVG Repo source](https://www.svgrepo.com/svg/448245/oracle/) credited to HashiCorp.
  SVG Repo labels it [Logo License](https://www.svgrepo.com/page/licensing/#Logo); Oracle’s trademark rights are not altered.

### Additional private catalog preview marks

- `assets/guest-icons/vendor-preview/eurolinux.png`: exact [site icon](https://docs.euro-linux.com/assets/favicon.png)
  from the [official EuroLinux distribution documentation](https://docs.euro-linux.com/). EuroLinux mark belongs
  to its owner; no public redistribution permission assumed.
- `assets/guest-icons/vendor-preview/hyperbola.png`: exact [144px touch icon](https://www.hyperbola.info/static/logos/hyperbola-icon-144x144.png)
  declared on the [Hyperbola project homepage](https://www.hyperbola.info/). Copyright Hyperbola Project;
  the site states its content is [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).
  Unmodified image; no separate trademark permission is assumed.
- `assets/guest-icons/vendor-preview/slackware.png`: Slackware “Blue S” © its owner; reduced to 192px
  from the [project-maintained Slackware Live artwork](https://slackware.nl/slackware-live/liveslak/blueSW-900px.png).
  The [Slackware Live documentation](https://docs.slackware.com/slackware:liveslak) identifies the Blue S artwork.
  No public redistribution right to the artwork is assumed.
- `assets/guest-icons/vendor-preview/ucs.png`: exact [product artwork](https://www.univention.com/wp-content/uploads/2025/02/LOGO_USC_OHNE_RAND_RGB_GRAU-1-300x135.png)
  from [Univention's UCS 5.2 release](https://www.univention.com/blog-en/2025/02/ucs-5-2-release/).
  Courtesy of Univention GmbH. Unauthorised use prohibited. Univention’s
  [press terms](https://www.univention.com/about-us/press-downloads/) require written permission for copying for
  distribution and other commercial purposes. Included only for private identification, not for distribution.

## Serial concurrency test

The BoxCraft host test target uses [Loom](https://github.com/tokio-rs/loom) (0.7.3, MIT) to model serial terminal output ordering. It is not linked into the application.
