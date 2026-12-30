<p align="center">
  <img src="crates/launcher/ui/icon.svg" width="88" alt="">
</p>

<h1 align="center">DeskStream</h1>

<p align="center">
  <strong>Control your Mac from Windows, or your PC from a Mac.</strong><br>
  Low-latency remote desktop over your LAN or VPN, built in Rust.<br>
  Pair once with a PIN. No account, cloud service or relay.
</p>

<p align="center">
  <a href="https://github.com/zanotra/deskstream/releases/tag/v0.4.2"><img alt="Version 0.4.2" src="https://img.shields.io/badge/version-v0.4.2-4279da"></a>
  <a href="docs/guide.md#install-on-a-mac"><img alt="macOS 14.2+" src="https://img.shields.io/badge/macOS-14.2%2B-161616"></a>
  <a href="docs/guide.md#get-the-app-on-windows"><img alt="Windows 10 and 11" src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078d4"></a>
  <a href="LICENSE"><img alt="License GPL-3.0-or-later" src="https://img.shields.io/badge/license-GPL--3.0--or--later-1081a8"></a>
  <a href="https://github.com/zanotra/deskstream/releases"><img alt="Release downloads" src="https://img.shields.io/github/downloads/zanotra/deskstream/total?label=downloads&amp;color=298a55"></a>
  <a href="https://github.com/zanotra/deskstream/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/zanotra/deskstream/actions/workflows/ci.yml/badge.svg?branch=main"></a>
</p>

<p align="center">
  <a href="https://github.com/zanotra/deskstream/releases/download/v0.4.2/deskstream-0.4.2-windows-x86_64.exe"><img src="docs/images/windows.svg" width="208" alt="Download DeskStream 0.4.2 for Windows x64"></a>
  <a href="https://github.com/zanotra/deskstream/releases/download/v0.4.2/deskstream-0.4.2-macos-arm64.dmg"><img src="docs/images/macos.svg" width="208" alt="Download DeskStream 0.4.2 for Apple silicon"></a>
</p>

<p align="center">
  <a href="https://github.com/zanotra/deskstream/releases/latest">Latest release and checksums</a> ·
  <a href="docs/third-party.md">Third-party notices</a> ·
  <a href="#get-started">Get started</a> ·
  <a href="docs/guide.md">User guide</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="CONTRIBUTING.md">Build from source</a>
</p>

![DeskStream showing paired computers, round-trip times and video settings](docs/images/deskstream.png)

<p align="center"><sub>Windows and macOS previews from the main branch. Devices and readings are examples.</sub></p>

## Get started

Install DeskStream on both computers. On **Windows x64**, run the portable EXE. On **Apple silicon** with macOS 14.2 or later, open the DMG and drag DeskStream into Applications.

### First launch

Neither download is signed by Apple or Microsoft, so each warns the first time it opens. You get past it once on each computer.

- **Mac:** macOS says it cannot check DeskStream for malware and does not open it. Close the message, open **System Settings > Privacy & Security**, scroll to the line about DeskStream and click **Open Anyway**, then confirm with **Open Anyway** and your password. On macOS 14 you can instead Control-click DeskStream in Applications and choose **Open**.
- **Windows:** if SmartScreen shows **Windows protected your PC**, click **More info**, then **Run anyway**. With Smart App Control on, Windows 11 blocks DeskStream with no such option and allows no exception for one app, so it runs only after Smart App Control is turned off under **Windows Security > App & browser control > Smart App Control settings**.

### Connect

1. **On the computer you want to control**, open **Settings > Host** and enable **Allow connections to this device**. Choose **Pair a device** to see its address and a six-digit PIN.
2. **On your other computer**, choose **Pair a device** and enter that address and PIN within two minutes.
3. Select the paired computer and click **Connect**. Use **Ctrl+Alt+Shift+Q** to disconnect, or **Control+Option+Shift+Q** on a Mac.

Both computers need a direct network route. If the host stays offline, select it and choose **Check again**, and check that its firewall allows UDP port 7420 on your trusted network.

| Hosting on | What you need |
| --- | --- |
| Mac | Allow Screen & System Audio Recording and Accessibility when prompted. |
| Windows | An NVIDIA GPU with NVENC and driver 570 or newer. See the [Windows service guide](docs/guide.md#host-on-windows-and-connect-from-a-mac) for sign-in screens and elevated apps. |

## What works where

Each column goes from the computer you sit at to the host, the computer you control.

| | Windows to Mac | Mac to Windows | Mac to Mac | Windows to Windows |
| --- | :---: | :---: | :---: | :---: |
| Screen, keyboard and mouse | ✅ | ✅ | ✅ | ✅ |
| Sound | ✅ | ✅ | ✅ | ✅ |
| Your microphone on the host | ✅ with BlackHole | ❌ | ❌ | ❌ |
| Clipboard text, rich text and images | ✅ | ✅ | ✅ | ✅ |
| Files | ✅ both ways | Mac to PC only, by copy and paste | ❌ | ✅ sent to the host |
| Several host displays at once | ✅ up to 4 windows | One window, switch displays | One window, switch displays | One window, switch displays |
| Virtual displays sized to your monitor | ✅ | ❌ | ❌ | ❌ |

A Windows host needs an NVIDIA GPU, and its Windows Service keeps sessions working across sign-in, lock and UAC screens. There is no download for Linux or Intel Macs.

## Inside a session

- **Choose between sharp text and fast motion.** Highest quality defaults to 60 fps and can request [4K at 120 Hz](docs/guide.md#4k-at-120-hz). Lowest latency supports up to 1296p at 120 fps. A Windows host can go [above 120](docs/guide.md#above-120-fps).
- **Use multiple displays.** Open remote displays in separate windows, or create a virtual display on a Mac to match your monitor. [Displays](docs/guide.md#displays)
- **Move files and clipboard content.** Copy text and images between computers. Drop files onto the Windows session window to send them to the Mac, or copy from Finder and paste in Explorer. [Clipboard and files](docs/guide.md#clipboard)
- **Listen and talk.** Play remote audio locally. To send a microphone to a Mac, install BlackHole 2ch on the Mac. [Sound](docs/guide.md#sound) · [Microphone](docs/guide.md#microphone)
- **Check latency.** Open the stats overlay with Ctrl+Alt+Shift+S to see frame time, bitrate and network round trip. [Run a benchmark](docs/guide.md#measure-latency)

## Benchmarks

On a wired LAN, a Windows PC sent a 256 MiB file to a Mac at **27.5 MB/s** while the Mac sent synthetic frames at 120 fps. Median frame transport time rose from **2.87 ms to 3.75 ms** during the copy. We saw **zero skipped frames** across five transfers.

In a separate test, sending 1,024 small files took **2.30 seconds**, down from 3.92 seconds. A headless HEVC replay also delivered **4K at 120 fps** over the LAN. That test measures transport only.

In a separate [4K120 encoding test](docs/benchmarks.md#mac-4k120-encoding), an M5 Pro Mac encoded generated frames in H.264 while streaming to a Windows PC. The PC decoded all 16,200 frames at 120 fps. The test excluded live capture and display.

[See the measurements, limitations and how to benchmark your setup](docs/benchmarks.md).

## Privacy and control

Computers connect directly over QUIC with TLS 1.3. Pairing pins each computer’s identity and works in both directions. Each computer decides whether to allow incoming connections.

DeskStream checks GitHub for a newer release when it starts and once a day, and installs one only
when you choose **Update** and its signature checks out. Turn the check off under
**Settings > General**. [Updates](docs/guide.md#updates)

**Only pair devices you trust.** Clipboard sharing is on by default and can send the current clipboard when you connect. Turn it off under **Settings > Clipboard and files** before connecting, or disable it for a paired device under **Host**. [Manage paired devices](docs/guide.md#manage-pairings)

## Project

[Contributing](CONTRIBUTING.md) · [Architecture](docs/architecture.md) · [Keyboard shortcuts](docs/guide.md#keyboard-shortcuts) · [Report a bug](https://github.com/zanotra/deskstream/issues/new/choose) · [Report a vulnerability privately](SECURITY.md)

DeskStream is licensed under the [GNU General Public License, version 3 or (at your option) any later version](LICENSE). See [third-party notices](docs/third-party.md) for dependencies and artwork.
