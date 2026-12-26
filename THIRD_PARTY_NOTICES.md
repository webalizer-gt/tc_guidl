# Third-party notices

tc_guidl itself is licensed under the MIT license (see `LICENSE`).
It uses the following third-party software.

## Slint

The user interface is built with [Slint](https://slint.dev), used under the
Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0
(<https://slint.dev/terms-and-conditions>). Made with Slint.

## libmpv / mpv and FFmpeg (Windows packages only)

The Windows installer and the portable ZIP contain `libmpv-2.dll`, a build of
[mpv](https://mpv.io) including [FFmpeg](https://ffmpeg.org) and further
libraries. The DLL is an **LGPL** build taken unmodified from
<https://github.com/zhongfly/mpv-winbuild> (archive `mpv-dev-lgpl-x86_64-*.7z`;
the exact archive name is recorded in `libmpv-SOURCE.txt` next to the DLL).

- mpv: LGPL-2.1-or-later, source: <https://github.com/mpv-player/mpv>
- FFmpeg: LGPL-2.1-or-later, source: <https://ffmpeg.org/download.html>
- Build scripts and the sources of all bundled libraries:
  <https://github.com/zhongfly/mpv-winbuild> and
  <https://github.com/shinchiro/mpv-winbuild-cmake>

The full license text is in `licenses/LGPL-2.1.txt`. tc_guidl loads the DLL at
runtime; it can be replaced by any other compatible `libmpv-2.dll`.

On Linux, libmpv is not bundled; the system library is used.

## Vulkan loader (Windows packages only)

The Windows builds of libmpv need the Vulkan loader `vulkan-1.dll`, which is
normally installed with the graphics driver. For systems without one (e.g.
virtual machines), the packages contain `vulkan\vulkan-1.dll` from the LunarG
Vulkan Runtime (<https://vulkan.lunarg.com/>), taken unmodified. tc_guidl only
loads it if the system has no Vulkan loader of its own.

- Vulkan-Loader: Apache-2.0 and MIT, source: <https://github.com/KhronosGroup/Vulkan-Loader>

The license texts are in `licenses/VulkanRT-License.txt`.

## Rust crates

tc_guidl is built from Rust crates published on <https://crates.io>, mainly
under the MIT and/or Apache-2.0 licenses, among them reqwest, rustls, serde,
chrono, image, rfd, libloading and anyhow. Their license texts are available on
crates.io and in the respective source repositories; the complete dependency
list is in `Cargo.lock`.
