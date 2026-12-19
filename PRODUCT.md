# Product

<!-- impeccable:product-schema 1 -->

## Platform

desktop (one unified native Slint app and binary, `deskstream`, on both macOS and Windows)

## Users

The developer, streaming from their own Mac to their Windows PC, often for hours of work at a time. Built to the standard of a public release: anyone who downloads it should be able to pair, connect and understand every state without help.

## Product Purpose

A free, simple replacement for Parsec between a Mac and a Windows PC. The goal is the fastest, highest-quality remote desktop between the two: the Mac's screen on the PC with keyboard, mouse and later sound, mic, clipboard and files, feeling as if the Mac were local.

## Positioning

A Rust host and a native Windows client speaking their own QUIC protocol, with no browser and no relay in the path. The Mac's pointer is drawn locally on the PC so the mouse never waits for the network, and every frame's latency is measured stage by stage, from the Mac's screen to the PC's.

## Operating Context

- The unified app lives in the Windows system tray or macOS menu bar, with a small window opened from it. It stays out of the way: during a session the stream window is the product.
- The user keeps a list of devices (Macs and Windows PCs), picks one and connects. The list shows which hosts are online, checked by pinging them, so a dead host is visible before clicking.
- Any install can also host this computer via Settings > Host (or choose to share during the guided first-run start flow, which walks through macOS Screen Recording and Accessibility permissions). Pairing shows a six-digit PIN and LAN address directly in the Host page.
- Outgoing sessions run in a child process of the same `deskstream` binary (raw Win32/D3D11 on Windows, raw AppKit/Metal on macOS). The Slint UI never draws inside the stream window.

## Capabilities and Constraints

- Today: pairing by PIN, a list of paired hosts, connecting, a stats overlay and a benchmark command. All of it is command line until the launcher exists.
- Settings live in one file the launcher's Settings pages edit: general behavior, video (a quality preset, format, bitrate, frame rate), sound, the session (lock the device when it ends, an idle timeout) and the stats overlay with its trouble warnings. Each device can override format, bitrate and sound and carry a nickname. Resolution and a virtual display for a device with none come later.
- Undecided: whether the launcher can connect straight from the tray menu, and whether hosts are found automatically on the LAN or only added by address.
- Later clients: a browser client (WebTransport and WebCodecs) and a Mac client. A Windows host follows. The launcher is Windows-only.

## Brand Commitments

- The name is deskstream, written in lower case.
- The user pointed to two references for the launcher's look: their own Plant Notice client (`~/projects/plant-notice/apps/client/DESIGN.md`, a graphite and chalk "instrument panel") "but in a small simple window", or the style of T3 Code.

## Evidence on Hand

- Measured latency from `deskstream bench`: a full-screen video at 57.8 fps with a 5.5 ms median from the Mac's screen to the PC's, and a round trip of 0.8 ms on the LAN. These were taken with Parsec also running and are not yet a clean baseline.
- No users, testimonials or comparisons with other products exist. None may be invented.

## Product Principles

- Speed is the product: nothing the launcher does may cost the stream a frame, and it gets out of the way the moment a session starts.
- Say what is true: online, offline, pairing and failure states come from real checks, worded plainly.
- Built as if public: every state a stranger could reach is designed, not left to a log line.
- Small and quiet: one compact window and a tray icon, not a dashboard.
