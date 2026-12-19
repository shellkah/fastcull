# FastCull

**Fast, keyboard-driven photo culling for Linux and macOS.** Point it at a folder of
shots, race through them with single keypresses to sort each into a quality tier
(and optionally tag them), then on **Apply** it safely reorganizes everything
into a clean destination-folder structure.

[![CI](https://github.com/shellkah/fastcull/actions/workflows/ci.yml/badge.svg)](https://github.com/shellkah/fastcull/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/shellkah/fastcull?sort=semver)](https://github.com/shellkah/fastcull/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platform: Linux | macOS](https://img.shields.io/badge/platform-Linux%20%7C%20macOS-informational)](#platform)

![FastCull main culling view](docs/design/screens/1b-main.png)

## What it is

FastCull occupies the same niche as **Photo Mechanic** / **FastRawViewer**: the
*culling* step that happens **before** serious editing — done fast, with the
keyboard, on large shoots. You blast through thousands of frames, tier each one
with a single key, and let FastCull do the organizing. It is deliberately **not**
an editor.

Its defining trait is **safety**: nothing touches disk until you press Apply,
your decisions survive across sessions, and **v1 never deletes anything** —
every operation is a verified move, and a crash mid-Apply is recoverable from a
journal.

## Features

- **Single-key tiering** — Keep / Pick / Best / Reject, or leave in the residual
  *Rest*. Auto-advance keeps you moving (toggle off with `--no-auto-advance`).
- **RAW + JPEG as one shot** — the RAW sibling travels with its JPEG. A RAW
  with no JPEG, in any format rawler reads (RAF, CR3, NEF, ARW, DNG, …), is
  cullable via its embedded preview (ORF and SRW carry none, so they show a
  placeholder until `r` develops them), and `r` shows the RAW developed in-app
  with a flat, neutral look.
- **Non-destructive & resumable** — decisions live in a session sidecar; close
  and reopen and you pick up exactly where you left off.
- **Crash-safe Apply** — moves are journaled; an interrupted Apply is detected on
  next launch and offered for resume.
- **Free-form tags** — comma-separated, with autocomplete, written as XMP.
- **Loupe & histogram HUD** — smooth zoom (fit to 400%, mini-map, full-res preload), EXIF line, luma histogram.
- **Writes standard sidecars** — `dc:subject` keywords + `xmp:Rating`, readable
  by Lightroom / darktable / Bridge.

## Screenshots

| Startup / folder pick | Apply dialog | Crash recovery | Tag entry |
|---|---|---|---|
| ![](docs/design/screens/2a-startup.png) | ![](docs/design/screens/2b-apply-dialog.png) | ![](docs/design/screens/2d-crash-recovery.png) | ![](docs/design/screens/2f-tag-entry.png) |

## Install

### Download a release

Grab the tarball for your architecture from the
[latest release](https://github.com/shellkah/fastcull/releases/latest):

```sh
tar xzf fastcull-vX.Y.Z-x86_64-linux.tar.gz    # or -aarch64-linux
./fastcull-vX.Y.Z-x86_64-linux/fastcull --help
```

The binary statically links Skia; at runtime it needs only **libjpeg-turbo** and
**fontconfig**, present on virtually every desktop Linux (install explicitly if
missing):

```sh
sudo apt install libturbojpeg0 libfontconfig1
```

#### Add to the application launcher (optional)

The tarball bundles an installer that copies the binary onto your `PATH`,
installs the icon, and registers a launcher entry — no root required:

```sh
cd fastcull-vX.Y.Z-x86_64-linux
./install.sh                       # per-user → ~/.local
```

Prefer a system-wide install? `sudo PREFIX=/usr/local ./install.sh`. Undo either
with `./uninstall.sh` (pass the same `PREFIX` you installed with).

### macOS

Download `fastcull-vX.Y.Z-macos.dmg` from the
[latest release](https://github.com/shellkah/fastcull/releases/latest), open it,
and drag **FastCull** to Applications. It is an **Apple Silicon** (`arm64`)
build, fully self-contained — libjpeg-turbo is bundled, so no Homebrew is
required to run it.

FastCull is ad-hoc signed, not notarized, so on first launch Gatekeeper will
refuse to open it. Clear that once:

```sh
xattr -dr com.apple.quarantine /Applications/FastCull.app
```

or right-click the app in Finder and choose **Open** the first time. Verify a
download with its sidecar: `shasum -a 256 -c fastcull-vX.Y.Z-macos.dmg.sha256`.

### Build from source

Requires **Rust 1.85+** (2024 edition).

**Linux** — system packages:

```sh
sudo apt install -y pkg-config libturbojpeg0-dev libfontconfig1-dev \
  clang libclang-dev libxkbcommon-dev libwayland-dev libx11-dev libxcb1-dev
cargo build --release          # binary at target/release/fastcull
```

Register it in your desktop launcher (binary + icon + menu entry):

```sh
culler/linux/install.sh        # per-user → ~/.local; sudo PREFIX=/usr/local for system-wide
```

**macOS** — Xcode Command Line Tools + Homebrew's libjpeg-turbo (no fontconfig;
Skia uses CoreText):

```sh
xcode-select --install         # if not already present
brew install jpeg-turbo
export PKG_CONFIG_PATH="$(brew --prefix jpeg-turbo)/lib/pkgconfig"
cargo build --release          # binary at target/release/fastcull
```

> `culler-core` links the system **libjpeg-turbo** through `pkg-config` (the
> legacy TurboJPEG API); it targets libjpeg-turbo 2.1.x on Linux and Homebrew's
> 3.x on macOS (both keep the legacy `tj*` API). See the note in
> `culler-core/Cargo.toml` for why the `turbojpeg` crate is pinned.

## Usage

```sh
fastcull /path/to/shoot   # open a folder directly
fastcull                  # no arg → startup screen, pick a folder interactively
```

The source folder is scanned **flat** (non-recursive). A folder with no shots
(and no interrupted apply to recover) is refused with `no photos found in
<path>` rather than opening an empty window — the first form above exits with
that message, the startup screen shows it and stays open. Work through
the shots, then press **`A`** to Apply — files are *moved* into per-tier bucket
folders under a destination you choose (prefilled with `<source>/sorted`;
**Choose…** opens a folder picker), with tags + rating written as XMP
sidecars. When the move finishes the app returns to the startup screen with a
summary, ready for the next shoot.

### Keys

| Key | Action | Key | Action |
|---|---|---|---|
| `→` / `Space` | Next shot | `1` | Keep |
| `←` / `Backspace` | Previous shot | `2` | Pick |
| `Tab` | Next unvisited | `3` | Best |
| `Z` | Toggle zoom (level + spot persist) | `X` | Reject |
| `R` | Toggle developed RAW / JPEG (camera preview for RAW-only) | `` ` `` / `0` | Rest (clear tier) |
| `F` | Cycle filter | `U` | Undo last decision |
| `Return` | Toggle loupe focus | `T` | Add tags |
| `F11` | Fullscreen | `A` | **Apply** |
| `+` / `-` | Zoom in / out (steps; stops at 100%) | `Ctrl`+`S` | Force-save session |
| Arrows (zoomed) | Pan; `Shift` = half screen, `Ctrl`/`⌘` = edge | `?` | Key sheet / help |
| `Esc` | Leave zoom | `Esc` (in an overlay) | Close key sheet / Apply dialog / tag entry |

### Destination layout

| Tier | Key | Bucket folder | XMP rating |
|---|---|---|---|
| Best | `3` | `04_bests` | 5 |
| Pick | `2` | `03_picks` | 4 |
| Keep | `1` | `02_keep` | 3 |
| Rest | `` ` `` / `0` | `01_rest` | — |
| Reject | `X` | `00_rejected` | −1 |

Rename any bucket with `--bucket-rejected`, `--bucket-rest`, `--bucket-keep`,
`--bucket-picks`, `--bucket-bests`.

## Platform

**Linux and macOS.** FastCull renders with Slint/Skia and links the system
libjpeg-turbo. On Linux it uses the XDG desktop portal for folder picking and is
released natively for `x86_64` and `aarch64`; on macOS it uses the native AppKit
picker and ships as a self-contained **Apple Silicon** (`arm64`) `.dmg`. Intel
Macs and Windows are not supported.

## Development

```sh
cargo test --workspace        # 467 tests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

Two crates: **`culler-core`** (scan, EXIF/XMP, JPEG/RAW decode, plan + apply
engine, persistence) and **`culler`** (the Slint GUI + CLI, which builds the
`fastcull` binary). Design docs live in
[`docs/`](docs/) — start with
[`docs/specs/2026-07-08-fastcull-design.md`](docs/specs/2026-07-08-fastcull-design.md).

## License

[MIT](LICENSE) © 2026 Yoann (shellkah)

FastCull links [rawler](https://github.com/dnglab/dnglab) (LGPL-2.1) for RAW
decoding. Its licence, source pointer and the other bundled crates' notices are
in [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md), shipped with every
release.
