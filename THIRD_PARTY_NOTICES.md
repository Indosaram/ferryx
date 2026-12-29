# Third-party notices

This file covers third-party components that Ferryx ships as separate files or absorbed source
trees. Rust and JavaScript dependencies compiled into the app are listed in the CycloneDX SBOMs
attached to every release (see `docs/releases/LOCAL_RELEASE_RUNBOOK.md`, "Release provenance").
Desktop installs carry this file and the abseil-cpp license in `Ferryx.app/Contents/Resources/legal/`
(macOS), `usr/lib/Ferryx/legal/` (deb and AppImage) or `legal/` next to `ferryx.exe` (Windows).

## FFmpeg (remote desktop builds only)

Releases built with the `remote-desktop` cargo feature include the FFmpeg 9 libraries
(libavutil, libavcodec, libavformat, libavfilter, libavdevice, libswscale, libswresample) as
unmodified **shared libraries**. Releases built without the feature do not contain FFmpeg.

- License: GNU Lesser General Public License 2.1 or later on every platform. All three are built
  by `scripts/build-ffmpeg-lgpl.sh` from the same source tarball. No build enables
  `--enable-gpl`, `--enable-nonfree` or `--enable-libopenh264`; `scripts/stage-ffmpeg.mjs` refuses
  any that does.
- Where they are: `Ferryx.app/Contents/Frameworks/` (macOS), `usr/lib/Ferryx/ffmpeg/` (deb and
  AppImage), and next to `ferryx.exe` (Windows NSIS and MSIX). The license texts, the exact
  `configure` line (`build-receipt.txt`) and the source location (`SOURCE.txt`) are installed
  next to them in `ffmpeg-legal/`.
- Corresponding source, also attached to each remote desktop release:
  `https://ffmpeg.org/releases/ffmpeg-9.0.2.tar.xz`, sha256
  `8c3850283eb25fa026482078a04051e0be17347b09ef81a0849bec15a96e002e` (pinned in
  `src-tauri/resources/ffmpeg/pin.json`), built by `scripts/build-ffmpeg-lgpl.sh` in the Ferryx
  source tree. The Windows build also compiles against two header-only packages, both pinned by
  sha256 in that script and not linked as libraries: nv-codec-headers `n12.1.14.0` (MIT) and
  AMD AMF headers `v1.5.3` (MIT).
- Relinking: Ferryx loads FFmpeg dynamically. You may replace the bundled libraries with your
  own build of the same major versions: put them in the same directory under the same file
  names. On macOS, replacing them breaks the app's code signature; re-sign the app ad hoc
  (`codesign --force --deep --sign - Ferryx.app`) to run it. Ferryx's own source is available at
  https://github.com/Indosaram/ferryx, so you can also rebuild the app against a modified FFmpeg.
- Written offer: for at least three years after each release, the Ferryx maintainers will
  provide the corresponding FFmpeg source on request, for no more than the cost of
  distribution. Ask through https://github.com/Indosaram/ferryx/issues.

FFmpeg is a trademark of Fabrice Bellard, originator of the FFmpeg project.

## Bun and fap-drivers (agent runtime, macOS and Linux apps)

The macOS and Linux apps carry, under their `fap` resource directory, the Bun runtime
(https://github.com/oven-sh/bun, MIT; it statically links JavaScriptCore under LGPL-2 and other
libraries listed in its licence) and fap-drivers
(https://github.com/sisyphuslabs/fap-drivers, MIT). The exact versions are pinned in
`src-tauri/resources/fap/pin.json`. Bun's licence ships as `licenses/bun-LICENSE.md`;
fap-drivers' `LICENSE` and `THIRD_PARTY_NOTICES.md` ship inside its directory. Windows packages
carry neither for this feature.

## OpenH264

No Ferryx release contains OpenH264 on any platform. Release payloads build FFmpeg without
`--enable-libopenh264` (Linux sets `FERRYX_FFMPEG_OPENH264=0`, Windows never enables it, macOS
uses VideoToolbox), and `scripts/stage-ffmpeg.mjs` refuses any receipt that enables it.
`scripts/build-ffmpeg-lgpl.sh` still enables it by default for local Linux developer builds, which
are not redistributed; there the remote desktop host can use it as a software fallback.

OpenH264 is BSD-2-Clause licensed, but Cisco pays the MPEG LA H.264 patent royalties only for the
binary that Cisco itself distributes (http://www.openh264.org/BINARY_LICENSE.txt), which is why
Ferryx does not redistribute it.

## ferryx-rd (MahoRD)

`crates/ferryx-rd` is absorbed from MahoRD under the MIT license:

```text
MIT License

Copyright (c) 2026 Indosaram and MahoRD contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

The same text is in `crates/ferryx-rd/LICENSE`.


## keyferryx (agent vault broker)

`crates/keyferryx-core` and `crates/keyferryx` are absorbed from keyferryx
(https://github.com/Indosaram/keyferryx) under Apache-2.0 OR MIT, at the licensee's choice. The
copies in this repository are now the source of truth for Ferryx; they are not published as
crates. Both license texts are in each crate directory (`LICENSE-APACHE`, `LICENSE-MIT`); the
MIT text begins "Copyright (c) 2026 Indo".


## WebRTC AudioProcessing (Remote Desktop viewer echo cancellation)

Builds with the `voice-processing` feature of `ferryx-rd-render` (the Remote Desktop viewer
microphone) statically link Google's WebRTC AudioProcessing module (AEC3) and abseil-cpp:

- `webrtc-audio-processing`, `webrtc-audio-processing-sys` and `webrtc-audio-processing-config`
  2.1.0 (Rust bindings), BSD-3-Clause. Fetched from https://github.com/Indosaram/webrtc-audio-processing
  (a mirror of the 5060-Solutions fork; tag `ferryx-pin-79d84c8`) at rev
  `79d84c8028de1143a8b2e30506e0b6875bf2a8a9`, the head of the upstream pull request
  tonarino/webrtc-audio-processing#102.
- The bundled libwebrtc-audio-processing sources (the freedesktop/PulseAudio packaging of WebRTC
  AudioProcessing, https://gitlab.freedesktop.org/pulseaudio/webrtc-audio-processing), BSD-3-Clause,
  with WebRTC's additional patent grant below.
- abseil-cpp 20240722.0, Apache License 2.0, downloaded at build time by meson's wrap from
  github.com/abseil/abseil-cpp with the wrapdb.mesonbuild.com patch (both pinned by sha256 in the
  bundled meson wrap file). The full license text is in
  `docs/legal/third-party/abseil-cpp-20240722.0-LICENSE.txt` in the source tree and next to this
  file in an installed app; abseil ships no NOTICE file.

License of the Rust bindings and of WebRTC AudioProcessing:

```text
Copyright (c) 2011, Google Inc. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

  * Redistributions of source code must retain the above copyright
    notice, this list of conditions and the following disclaimer.

  * Redistributions in binary form must reproduce the above copyright
    notice, this list of conditions and the following disclaimer in
    the documentation and/or other materials provided with the
    distribution.

  * Neither the name of Google nor the names of its contributors may
    be used to endorse or promote products derived from this software
    without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

WebRTC additional IP rights grant (PATENTS):

```text
Additional IP Rights Grant (Patents)

"This implementation" means the copyrightable works distributed by
Google as part of the WebRTC code package.

Google hereby grants to you a perpetual, worldwide, non-exclusive,
no-charge, irrevocable (except as stated in this section) patent
license to make, have made, use, offer to sell, sell, import,
transfer, and otherwise run, modify and propagate the contents of this
implementation of the WebRTC code package, where such license applies
only to those patent claims, both currently owned by Google and
acquired in the future, licensable by Google that are necessarily
infringed by this implementation of the WebRTC code package. This
grant does not include claims that would be infringed only as a
consequence of further modification of this implementation. If you or
your agent or exclusive licensee institute or order or agree to the
institution of patent litigation against any entity (including a
cross-claim or counterclaim in a lawsuit) alleging that this
implementation of the WebRTC code package or any code incorporated
within this implementation of the WebRTC code package constitutes
direct or contributory patent infringement, or inducement of patent
infringement, then any patent rights granted to you under this License
for this implementation of the WebRTC code package shall terminate as
of the date such litigation is filed.
```

## FerryxMic virtual microphone drivers

- Windows: `drivers/windows/FerryxMic` is derived from Microsoft's SysVAD sample
  (https://github.com/microsoft/Windows-driver-samples, `audio/sysvad`) under the Microsoft Public
  License; the text is in `drivers/windows/FerryxMic/LICENSE-MS-PL.txt` and the upstream commit
  in `drivers/windows/FerryxMic/UPSTREAM.txt`.
- macOS: `FerryxMic.driver` links libASPL (https://github.com/gavv/libASPL, submodule
  `drivers/macos/third_party/libASPL`, commit `47f688ed6bb637ab8b7f4b36864734b2b1f69b6b`):

```text
The MIT License (MIT)

Copyright (c) Victor Gaydov and contributors.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
