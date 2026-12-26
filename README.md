# tc_guidl

Bulk download Twitch clips from a specific channel and time frame, with a built-in video
player for previews. Native application for Windows and Linux, written in Rust with
[Slint](https://slint.dev).

Version 2 is a complete rewrite of the former Python/PySide6 application, which is still
available under the tag [`v1.0`](https://github.com/webalizer-gt/tc_guidl/tree/v1.0).

## Download

Get the latest version from the [releases page](https://github.com/webalizer-gt/tc_guidl/releases/latest):

| System | File |
|---|---|
| Windows, installer (recommended) | `tc_guidl-<version>-windows-setup.exe` |
| Windows, portable | `tc_guidl-<version>-windows-portable.zip` |
| Linux x86_64 | `tc_guidl-<version>-linux-x86_64.tar.gz` |

- **Installer:** installs for the current user (no administrator rights needed), creates a
  start menu entry and an uninstaller. Includes the built-in player.
- **Portable ZIP:** unpack anywhere and start `tc_guidl.exe`. Configuration is stored next to
  the executable. Includes the built-in player.
- **Linux:** unpack and start `tc_guidl`. For the built-in player install libmpv
  (e.g. `sudo apt install libmpv2`, see below).

The files are not code-signed. Windows SmartScreen may therefore show a warning:
"More info" → "Run anyway".

## Features

- Search all clips of a broadcaster in a date range (both days inclusive, local time)
- Filter the result live: all words must match, `"quoted text"` is a phrase, `-word` excludes.
  Search everywhere or only in title, game or creator. Sort by date, views or length.
- Built-in video player (libmpv): click the thumbnail or double-click a clip to play it in
  the preview panel, streamed directly from Twitch or from the downloaded file. Pause, seek,
  stop. Without libmpv, clips open in an external VLC/mpv instead.
- Download with per-clip progress, cancel button, existing files are skipped
- "Download & open in VLC/mpv"
- Twitch token is renewed automatically when it expires
- File name schema built from date, game, title, creator and broadcaster

## Prerequisites

- A Twitch account with two-factor authentication (needed for the developer console)
- A Twitch Client-ID and Client-Secret (see the help page in the app or the original README)
- Optional: libmpv for the built-in player (see below)
- Optional: [VLC](https://www.videolan.org/) or [mpv](https://mpv.io/) as external player
- Optional: [yt-dlp](https://github.com/yt-dlp/yt-dlp) as fallback downloader
  (in `PATH` or next to the executable)

## Built-in player (libmpv)

libmpv is loaded at runtime. If it is missing, the app works as before and uses VLC/mpv.

| System | Installation |
|---|---|
| Windows | included in the installer and the portable ZIP |
| Debian/Ubuntu | `sudo apt install libmpv2` |
| Fedora | `sudo dnf install mpv-libs` |
| Arch | `sudo pacman -S mpv` |

The Windows packages contain the LGPL build of `libmpv-2.dll` from
<https://github.com/zhongfly/mpv-winbuild> (`mpv-dev-lgpl-x86_64-*.7z`), see
`THIRD_PARTY_NOTICES.md`. For a self-built `tc_guidl.exe`, put that DLL next to the executable.

This libmpv needs the Vulkan loader `vulkan-1.dll`, which comes with the graphics driver.
On systems without one (e.g. VMs with a basic display driver) the bundled copy in
`vulkan\vulkan-1.dll` is used instead; the system's loader always takes precedence.

Frames are rendered by mpv's software renderer (up to 1280×720, the size of the preview
panel). This needs no GPU integration and behaves the same on all systems.

## Configuration file

The file format is the same as in the Python version, an existing `config.json` keeps working.

| Situation | Location |
|---|---|
| `config.json` or `portable.txt` next to the executable (portable ZIP, old Python version) | next to the executable |
| Windows (installer) | `%APPDATA%\tc_guidl\config.json` |
| Linux | `~/.config/tc_guidl/config.json` |

The configuration contains your Twitch Client-Secret in plain text; keep it private.

Optional key `gql_client_id`: clips are downloaded through the (unofficial) Twitch web API,
which needs the client id of the Twitch web player. Twitch changes it occasionally. If downloads
fail with "Client-ID header is invalid", put the current id (see yt-dlp's `twitch.py`) into the
config file, no rebuild required. If yt-dlp is installed, it is used automatically as fallback.

## Building

```sh
cargo build --release        # target/release/tc_guidl(.exe)
cargo test                   # unit tests
cargo test -- --ignored      # also downloads a real clip from Twitch and tests the player
                             # (needs libmpv and ffmpeg)
```

Linux needs no `-dev` packages: X11/Wayland, fontconfig and the file dialog (XDG portal) are
loaded at runtime. On Windows, a standard Rust MSVC toolchain is enough.

### Continuous integration and releases

- `.github/workflows/build.yml`: clippy, tests and release build on Linux and Windows for every
  push to `main` and every pull request.
- `.github/workflows/release.yml`: builds the installer (Inno Setup, `installer/tc_guidl.iss`),
  the portable ZIP and the Linux archive and publishes them as a GitHub release.

To publish a new version, raise `version` in `Cargo.toml`, commit, then tag and push:

```sh
git tag v2.0.1
git push origin main v2.0.1
```

The tag must match the version in `Cargo.toml`, otherwise the workflow stops.

## Project layout

| File | Content |
|---|---|
| `ui/app.slint` | the complete user interface |
| `src/main.rs` | wiring between UI and logic, background threads |
| `src/twitch.rs` | Helix API: token, users, clips, games |
| `src/download.rs` | direct MP4 download via Twitch GQL, yt-dlp fallback |
| `src/clips.rs` | file names, filter, sorting |
| `src/config.rs` | `config.json` |
| `src/player.rs` | built-in player: libmpv loaded at runtime, software rendering |
| `src/external.rs` | VLC/mpv/yt-dlp detection and launching |
| `ui/widgets.slint` | buttons, inputs etc. in the style of the original app |

## License

tc_guidl is released under the [MIT license](LICENSE). Third-party components (Slint, libmpv,
FFmpeg, Rust crates) are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Made with [Slint](https://slint.dev).
