# Architecture

macstream streams a Mac's screen to a Windows PC and sends the PC's keyboard and mouse back,
over a LAN or a VPN, with no browser, account or relay in between.

## Goal

The lowest latency and the sharpest picture of any remote desktop on a LAN. Every change to the
pipeline (capture, encode, transport, decode, present, input) is judged by measurement, so the
client reports each stage's time and the end-to-end latency on a clock it synchronizes with the
host.

Hardware on the reference pair sets the ceiling. The M5 Pro encodes HEVC Main, Main 10, Main 4:4:4
and Main 4:4:4 10-bit in hardware with low-latency rate control; the RTX 4090 decodes all of them
through D3D11 (DXVA HEVC Main 4:4:4, Main 10 4:4:4). So text can stream at full chroma, which
4:2:0 video blurs.

## Roadmap

1. Video plus keyboard and mouse: the whole path working, HEVC 4:2:0, Media Foundation decoding.
2. Local cursor: the host leaves the pointer out of the video and sends its shape
   and hotspot when they change; the client shows it as the real Windows cursor, so the pointer
   moves at the PC's own speed instead of waiting a whole video round trip. Still to come: pointer
   moves the Mac makes itself, and hiding the pointer while typing, which macOS does not report to
   other apps.
3. Measurement: clock sync over the control stream, per-stage timings in the
   frame header and the client, a stats overlay, and a repeatable benchmark run.
4. Launcher (this milestone): a Slint window and tray icon on the PC for paired hosts, whether
   each answers and its round trip, pairing and settings, so nothing needs a terminal. The session window stays raw Win32 and Direct3D, and overlays on it are drawn with
   Direct2D, because a UI toolkit in the video path costs a copy or a frame.
5. Browser client: WebTransport and WebCodecs, Chromium first, as the nothing-to-install option.
   It starts with a spike on how a browser can trust the host over HTTPS on a LAN, which decides
   how smooth this can be. The native client stays the fast path.
6. Quality: HEVC 4:4:4 (8- and 10-bit) end to end. Media Foundation's HEVC decoder handles only
   Main and Main 10, so decoding moves to FFmpeg's HEVC decoder on D3D11VA, which drives the
   4:4:4 DXVA profiles and outputs D3D11 textures without copies. Bitrate and resolution chosen for the LAN, up to native 5K.
7. Speed: the client connects while its GPU starts, so the first picture shows in about 140 ms
   instead of 400. Measured and left out because they gained nothing: presenting on vblank
   through a waitable swap chain (the display stage stayed about 5.7 ms in every present mode,
   which points at Windows composition) and other congestion controllers or initial windows (on
   the LAN the window is tens of megabytes and nothing is lost). Next: a 120 Hz virtual display
   on the Mac, and the 3.5 ms a frame takes to transfer.
8. The other direction: a Windows host (Windows.Graphics.Capture, NVENC, SendInput, with a small
   service for the login and UAC screens) and a Mac client (VideoToolbox decoding, Metal). The
   protocol and `macstream-net` already run anywhere, so this is platform code only. Linux is
   left to the browser client.
9. Audio both ways: the Mac's sound on the PC (ScreenCaptureKit audio, Opus, WASAPI), and the
   PC's microphone as a microphone on the Mac, which needs a virtual audio device installed once
   with an administrator's password. Then clipboard, file transfer, display choice, and remote use
   (bitrate adaptation, reconnects).

## Crates

| Crate | Runs on | Owns |
| --- | --- | --- |
| `macstream-proto` | anywhere | Wire types: control messages, the video frame header, input events, key tables. No I/O. |
| `macstream-net` | anywhere | QUIC endpoints, identities, pairing, the paired-peer stores, and both sides of a session. Platform work plugs in through `HostPlatform` and its per-client `PlatformSession` on the host, and the frame channel and `InputSender` on the client. |
| `macstream-host` | macOS | The host app: ScreenCaptureKit capture, VideoToolbox encoding, CGEvent input, the menu bar item and the local control socket. |
| `macstream-client` | Windows | The client app: Media Foundation decoding on D3D11, presentation, keyboard and mouse capture. |
| `macstream-launcher` | Windows | The launcher: a tray icon and Slint window listing paired Macs with their presence and round trip, pairing and settings. Sessions run in its process through `macstream-client`, one at a time, each on its own thread. |

`macstream-net` is where protocol behaviour lives and is tested, on loopback with a fake platform
(`crates/net/tests/session.rs`). The apps hold only what needs the OS.

## Connection

One QUIC connection per session or presence watch, TLS 1.3 with hybrid post-quantum key exchange (aws-lc-rs).
Both sides present self-signed certificates; trust is by SHA-256 fingerprint, pinned at pairing:

- The client refuses a host whose certificate differs from the one it paired with, inside the
  handshake.
- The host accepts any client certificate in the handshake, then reads the client's first
  message. A pairing request needs an open pairing window; a session request needs a paired
  fingerprint, or the host closes with `CloseCode::NotPaired`.

The first bidirectional stream the client opens is the control stream. Its first message,
`ClientOpening`, says what the connection is for.

## Pairing

The host opens a two-minute window and shows a six-digit PIN (menu bar, or `macstream-host pair`
over SSH). The client runs SPAKE2 with the PIN, then each side sends an HMAC of the SPAKE2 key over
the TLS session's exported keying material: client first, so a client guessing PINs learns nothing
from the host. The export binds the proof to this TLS session and so to both certificates.

- Each attempt counts when it starts, not when it fails, so attempts run side by side cannot try
  more than three PINs. The third attempt closes the window.
- A success records the client before telling it, and only if the window it started in is still
  open; it closes the window. When the record cannot be saved, the window stays open and the
  client hears why.
- Unpairing a client ends its session. Checking that a client is paired and making it the active
  session happen under one lock, so an unpair cannot miss a session that is starting.

## Presence

The launcher keeps a connection open to each paired Mac, opened with `ClientOpening::Presence`,
to show whether it answers and who is streaming from it.

- The host replies with `Presence`: its protocol version, its name, who it is streaming to
  (nobody, the asking client, or another client by name) and what kind of Mac it is (laptop,
  all-in-one, compact or tower), which the launcher draws beside the name. The asking client is
  recognised by its certificate, so a renamed PC still knows its own session. The host sends
  another each time the session changes.
- The host reads its kind once at start: the marketing name Apple silicon keeps in the device
  tree (`IODeviceTree:/product`, `product-name`), or on Intel the model identifier (`hw.model`).
  A model it does not recognise sends none, and the launcher draws a plain monitor.
- The launcher keeps the kind each Mac last named, and the codec, size and frame rate of its last
  session from this PC, in `launcher.json`, so a card shows them before the Mac answers again.
- Only paired clients get one. Others, and a watch whose client is unpaired later, are closed with
  `CloseCode::NotPaired`.
- When the protocol versions differ, the host still sends its `Presence`, then closes with
  `CloseCode::VersionMismatch`, so the launcher can say which side to update. The version leads
  every `Presence` and the client reads it before the rest, so this holds even when the message
  has changed shape between the versions.
- The round trip on each card is QUIC's own estimate, which the keep-alive refreshes each second,
  so watching costs no traffic beyond the keep-alive.

## Connection limits

The host serves one person, so it bounds what strangers on the network can make it hold:

- A QUIC retry validates each client's address before any handshake work.
- At most 32 handshakes run at once, 4 per IPv4 address or IPv6 /64, each within 5 seconds.
- After the handshake, paired clients go straight on. Unpaired peers can only pair; at most 4 are
  handled at once (more are closed with `CloseCode::Busy`), each within one 10-second deadline.
- The host lets a client open one bidirectional stream and no unidirectional ones, with small
  receive windows.

## Session

1. Client sends `ClientHello`: protocol version, hardware decoders in preference order, and its
   monitor's size and refresh rate. The client lists its decoders and makes its GPU device while
   the handshake runs, and keeps making the device while the host starts its capture.
2. Host starts capture and encoding through `HostPlatform::start_session`, sized to fit the
   client's monitor, and replies `HostHello::Accepted` with the codec, size and frame rate it chose.
   One session runs at a time: a new one closes the old with `CloseCode::Replaced` and starts only
   once the old capture has stopped and its input is released.
3. Video: each encoded frame goes on its own unidirectional stream: a 32-byte `FrameHeader`, then
   the frame as Annex B with parameter sets ahead of every keyframe. Streams make each frame
   reliable without making one late frame hold up the connection. The client puts finished frames
   back in order (`Sequencer`); a keyframe that finishes early makes older frames unnecessary.
4. Input: key presses, buttons, scroll and `ReleaseAll` go on the control stream, in order. Pointer
   motion goes as QUIC datagrams with a sequence number, latest wins; each button event carries the
   position too, so a lost move never misplaces a click. Every control-stream event carries the
   last move's sequence number, and a button supersedes the moves sent before it, so a late move
   cannot turn a click into a drag.
5. When the client closes, or the connection drops, the host drops the `PlatformSession`, which
   stops capture and releases every key and button the client held. If the capture stops on its
   own, for example when someone stops sharing on the Mac, the session ends with
   `CloseCode::CaptureStopped`.
6. Pointer: the host sends `HostMessage::Cursor` on the control stream whenever the Mac's pointer
   changes shape, latest only, with `None` while it is hidden. The client turns it into a Windows
   cursor over the video, scaled with the video. A host that cannot read the pointer leaves it in
   the video and sends nothing, and the client then shows no cursor of its own.

### Latency rules

- The host queues at most two encoded frames (`FrameSink`). When the network has not taken them, the
  next frame is dropped, the encoder is asked for a keyframe, and everything until it is dropped too,
  because P-frames after a gap cannot be decoded. A frame the encoder fails to produce counts as
  dropped.
- The client queues at most three frames for the decoder; past that it skips to the next keyframe
  and asks for one. Until the decoder has first emptied the queue, while the PC's GPU is still
  starting, up to 120 frames wait instead: the host streams from the moment the session opens,
  and decoding a short backlog is far quicker than the keyframe a skip would cost. The queue
  never holds more than 64 MiB, so a host cannot fill the client's memory meanwhile.
- The renderer decodes every frame but presents only when no newer one waits, so a backlog clears
  in one present.
- The encoder runs in real-time mode, no B-frames, and makes a keyframe only on request.
- Keyframes go out at most one per 250 ms. A request inside that interval is served when it ends,
  never dropped, since the client may still be waiting.

## Measurement

Every frame carries the host's timings in its header: when it was sent, on the host's session
clock; how long it waited to be sent; and how far behind the Mac's own screen its encoding
finished. That last one is the encoder's output time less the capture's presentation time, when
the Mac's screen shows the frame, both on the Mac's host time clock. It is negative when encoding
finishes first; the capture+encode stage then shows 0, while the total still starts at the Mac's
screen.

The client stamps its first and last bytes, the start and end of decoding, and the present, on
its own session clock. `Ping` and `Pong` on the control stream relate the two clocks: each pong
gives the host's time at about the midpoint of its round trip, and the sample with the shortest
round trip of the last 16 sets the offset, so a delayed reply never skews it. From those the
client splits each frame's time into capture+encode, host queue, network, transfer, client queue,
decode and draw+present. Decoding returns once the GPU has the work, so GPU decode time still
running shows up in draw+present.

The total runs from the Mac's screen showing the frame to `Present` returning on the PC. DXGI's
frame statistics then say when the PC's display started showing each present: the display stage
runs from `Present` returning to that vblank, and glass to glass from the Mac's screen to the PC's.
Only presents that were still the newest on screen when the client next asked get those two, so
they have fewer samples. The same statistics give the display's refresh rate.

The report also says when each step of connecting finished, from the start: the handshake, Media
Foundation's decoder list, the host accepting (after its capture starts), the GPU device, the
renderer (swap chain and decoder), the first frame's last byte and the first picture presented.
The host logs QUIC's round trip, congestion window and losses when each session ends.

## Keys

Keys travel by physical position as USB HID keyboard usages (`macstream-proto::keys`). The client
maps Windows scan codes to usages; the host maps usages to macOS virtual key codes and posts
modifier keys as flag changes with the combined modifier state on every event. The Mac's keyboard
layout decides what each key types. The Windows key is Command, Alt is Option.

## Coordinates

Pointer positions are normalized to `0..=65535` across the captured display, so the client needs
neither the host's point size nor its scale factor. The host maps them to the display's bounds in
points.

## Platform notes

- macOS ties Screen Recording and Accessibility permission to the app's signature. The host is a
  signed `.app` bundle with a stable identity, so permission survives rebuilds.
- Windows decodes HEVC through Microsoft's HEVC Video Extensions (Media Foundation). Without them
  the client offers only H.264, which Windows decodes itself.
