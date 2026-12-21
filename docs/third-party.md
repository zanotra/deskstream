# Third-party software and artwork

deskstream’s own code uses [GPLv3](../LICENSE). Third-party components retain their own licenses.

## Dependency notices

The v0.2.1 downloads predate the addition of the GPL and combined notices to release assets.
New releases include `THIRD-PARTY-NOTICES.txt` alongside the app downloads. The same file
ships in both CI artifacts. It covers Rust dependencies for both platforms, libopus, Lucide
and Syne. To regenerate it from [Cargo.lock](../Cargo.lock) on x86-64 Linux with Cargo,
curl and jq installed, run the following command from the repository root.

```sh
bash tools/notices.sh > THIRD-PARTY-NOTICES.txt
```

## Video

The Windows client decodes video with [FFmpeg](https://ffmpeg.org) 9.1, licensed under the GNU
Lesser General Public License, version 2.1 or later, whose text ships in the `deskstream-windows`
artifact and alongside the extracted DLLs as `FFmpeg-COPYING.LGPLv2.1.txt`. It is built from the
unmodified 9.1 release (see `tools/toolchain.env` for its address and checksum) with one patch,
`tools/ffmpeg/*.patch`, which adds HEVC 4:4:4 hardware decoding, by `tools/build-ffmpeg.sh`; that
script and the patch are the complete corresponding source beside FFmpeg's own. The Windows host
encodes with the same DLLs, which compile in NVIDIA's NVENC headers
([nv-codec-headers](https://github.com/FFmpeg/nv-codec-headers) 13.0, MIT), whose notices ship
beside them as `nv-codec-headers-LICENSE.txt`. The app loads FFmpeg's DLLs dynamically at run time
and always prefers `avcodec-63.dll` and `avutil-61.dll` placed beside `deskstream.exe` over the
bundled copies, so you can rebuild them, or build them with other options, and drop them next to
`deskstream.exe`, as long as they keep the same major versions.

## Fonts and icons

The launcher and session overlay use system fonts. Windows uses Segoe UI Variable (Segoe UI
on older versions) and Consolas. macOS uses San Francisco and SF Mono. The deskstream wordmark
is an outline drawn from Syne, with its [license](../crates/launcher/ui/Syne-OFL.txt) in the repository.

The launcher’s icons are drawn from [Lucide](https://lucide.dev): Copyright (c) 2026 Lucide Icons and
Contributors, under the ISC License, with the icons Lucide derived from Feather Copyright (c)
2013-present Cole Bemis, under the MIT License. Both notices are in full in
[`Lucide-LICENSE.txt`](../crates/launcher/ui/Lucide-LICENSE.txt).

## Audio

Both apps include [libopus](https://opus-codec.org) for sound, under the BSD 3-Clause license in
[`crates/audio/LICENSE-opus`](../crates/audio/LICENSE-opus).
