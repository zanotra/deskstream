# Architecture

DeskStream streams a desktop and returns keyboard and mouse input over a direct LAN or VPN
connection. Macs and Windows PCs can both connect and host. The examples below focus on
viewing a Mac from Windows.

## Goal

The lowest latency and the sharpest picture of any remote desktop on a LAN. Every change to the
pipeline (capture, encode, transport, decode, present, input) is judged by measurement, so the
client reports each stage's time and the end-to-end latency on a clock it synchronizes with the
host.

Hardware on the reference pair sets the ceiling. The M5 Pro encodes HEVC Main, Main 10 and Main
4:4:4 10-bit in hardware with low-latency rate control (its 8-bit 4:4:4 stays off; see the
platform notes); the RTX 4090 decodes all of them through D3D11 (DXVA HEVC Main 4:4:4, Main 10
4:4:4). So text streams at full chroma, which 4:2:0 video blurs.

## Roadmap

1. Video plus keyboard and mouse: the whole path working, HEVC 4:2:0, Media Foundation decoding.
2. Local cursor: the host leaves the pointer out of the video and sends its shape
   and hotspot when they change; the client shows it as the real Windows cursor, so the pointer
   moves at the PC's own speed instead of waiting a whole video round trip. Still to come: pointer
   moves the Mac makes itself, and hiding the pointer while typing, which macOS does not report to
   other apps.
3. Measurement: clock sync over the control stream, per-stage timings in the
   frame header and the client, a stats overlay, and a repeatable benchmark run.
4. Launcher: a native window and tray or menu bar icon for paired hosts, whether
   each answers and its round trip, pairing and settings, so nothing needs a terminal. The launcher
   paints its UI on demand in software (`tiny-skia` and `swash`) into a lazy native window that is
   destroyed when closed to the tray or menu bar. The session window stays raw Win32 and Direct3D,
   because a UI toolkit in the video path costs a copy or a frame. Its overlay is painted in
   software by code both clients share, with the launcher's fonts, only when what it says changes,
   and each client lays the bitmap over the picture: Direct2D on Windows, a Core Animation layer
   on the Mac. The [session menu](#session-menu) is painted and laid over the same way.
   The launcher and overlay share the client’s text renderer. It maps system font files on
   first use, keeping a single mapping for all weights of a variable font. Each window owns
   its glyph cache. On Windows, the renderer scales interface text by 1.06 and monospaced
   text by 1.10 before shaping, so wrapping, hit testing and drawing agree. Linux headless
   snapshots use DejaVu Sans and DejaVu Sans Mono from `fonts-dejavu-core`.
5. Browser client: WebTransport and WebCodecs, Chromium first, as the nothing-to-install option.
   It starts with a spike on how a browser can trust the host over HTTPS on a LAN, which decides
   how smooth this can be. The native client stays the fast path.
6. Quality (this milestone): HEVC Main 4:4:4 10 end to end, chosen when both machines can do it,
   with 4:2:0 as the fallback (see [video formats](#video-formats)). Media Foundation's HEVC
   decoder handles only Main and Main 10, so the client decodes with FFmpeg on D3D11VA, which
   outputs D3D11 textures without copies. Bitrate follows the format and the pixels sent, up to
   native 5K.
7. Speed: the client connects while its GPU starts, so the first picture shows in about 140 ms
   instead of 400. Measured and left out because they gained nothing: presenting on vblank
   through a waitable swap chain (the display stage stayed about 5.7 ms in every present mode,
   which points at Windows composition) and other congestion controllers (on the LAN the window is
   tens of megabytes and nothing is lost). A larger initial window gains nothing there either, but
   does [over a VPN](#connection). Next: a 120 Hz virtual display on the Mac (step 2 of displays
   below), and the 3.5 ms a frame takes to transfer.
8. The other direction: a Windows host (DXGI Desktop Duplication, NVENC, SendInput, WASAPI
   loopback sound, and a Windows Service for the login and UAC screens) and a Mac client
   (VideoToolbox decoding, Metal). The protocol and `deskstream-net` already run anywhere, so this
   is platform code only. Linux is left to the browser client. Done: the Windows host streams the
   PC's screen in all four formats, captures system sound via WASAPI loopback, takes keyboard and
   mouse, runs inside the unified launcher or as the `DeskstreamHost` Windows Service across UAC
   and lock screens (see [the Windows host](#the-windows-host)), and the Mac client shows it and
   sends the Mac's keyboard and mouse (see [the Mac client](#the-mac-client)).
9. Audio both ways: the Mac's sound on the PC (a Core Audio process tap, Opus, WASAPI), and the
   PC's microphone as a microphone on the Mac, which needs a virtual audio device installed once
   with an administrator's password ([Audio](#audio)).
10. Clipboard and files (this milestone): copying on one machine fills the other's clipboard,
    text and rich text first, then images, then files both ways ([Clipboard](#clipboard)).
11. Displays ([Displays](#displays)), each step its own change:
    1. Choosing which of the host's displays a session shows, and switching during it
       (Ctrl+Alt+Shift+D and 1 to 9). Done, on both hosts.
    2. Virtual displays on the Mac: the host makes a display of the size and refresh rate the
       client asks for, removed when the session ends, so the stream is the PC's native size
       with no dummy plug (`--display virtual`, Ctrl+Alt+Shift+0). Done in the client and the Mac
       host. A Windows host says it cannot make one, and the client does not offer it there.
       Then displays made as each session starts, one for each of the PC's monitors or a set
       number of one shape, from Settings for every device or one; switched between with D and
       1 to 9 until several show at once. Done in the Windows client, the launcher and the Mac
       host, and keeping them after the session on the Mac's say.
    3. Several displays at once: a stream per display on one connection, each in its own window
       or spread over the PC's monitors, with input going to the display under the pointer.
       Done in the protocol, the Mac host and the Windows client, up to 4 windows
       ([Several streams](#several-streams)); the Mac client keeps one window.
    4. The Mac client switching displays during a session, with the same shortcuts held as
       Control+Option+Shift. Done.

    Virtual displays on the Windows host are left out for now. Windows adds a monitor only
    through an Indirect Display Driver, which needs an installer run as administrator, and none
    of the existing ones fits as it is: Parsec's VDD is properly signed and removes its displays
    when the program stops pinging it, but its licence is Parsec's and sizes outside its EDID
    need a registry entry per size written as administrator; SudoVDA takes any size per call and
    has a watchdog, but installing it trusts its maker's certificate as a root for the whole
    machine, and it is unmaintained since April 2025; VirtualDrivers' VDD is MIT and signed, but
    any local user can reconfigure it through its pipe, sizes change by reloading the driver, and
    a crash leaves its monitors behind. A driver of our own would need attestation signing
    through Microsoft's Partner Center with an EV certificate. Any of these is a possible later
    step.
12. Remote use (reconnects).

## Crates

| Crate | Runs on | Owns |
| --- | --- | --- |
| `deskstream-proto` | anywhere | Wire types: control messages, the video frame header, audio packets, input events, key tables. No I/O. |
| `deskstream-net` | anywhere | QUIC endpoints, identities, pairing, the paired-peer stores, and both sides of a session. Platform work plugs in through `HostPlatform`, its per-client `PlatformSession` and each stream's `PlatformStream` on the host, and the frame channel and `InputSender` on the client. |
| `deskstream-clipboard` | macOS, Windows | The machine's clipboard as sessions share it: the Mac's pasteboard and the Windows clipboard, watched for copies and written with the other machine's, for hosts and clients alike. |
| `deskstream-audio` | anywhere | Opus encoding from a device at any rate, the playout that turns packets back into sound for a device on its own clock, and keeping a device's stream open as devices come and go. |
| `deskstream-host` | macOS 14.2 or later, Windows 10 or later | Host library and embeddable engine (`RunningHost`) plus `deskstream host` CLI. On the Mac: ScreenCaptureKit capture of the screen, a Core Audio process tap for the sound, VideoToolbox and x264 encoding, CGEvent input, macOS permission checks and the local control socket. On Windows: Desktop Duplication capture, NVENC encoding through FFmpeg, SendInput, and the local control pipe. |
| `deskstream-ffmpeg` | Windows | Loading FFmpeg's DLLs at run time, and bindings to the parts of avcodec and avutil the client decodes and the host encodes with. |
| `deskstream-client` | Windows, macOS | Client library. Shared: connecting, the render loop over each platform's decoder and presenter, stats, shortcuts, settings and key mapping. On Windows: FFmpeg decoding on D3D11VA, presentation through DXGI, sound through WASAPI, keyboard and mouse capture. On a Mac: VideoToolbox decoding, Metal presentation, the AppKit window and its keyboard and mouse, and sound through Core Audio; one window, no microphone and no files sent. |
| `deskstream-app-icon` | build hosts | Renders the Shared pixel artwork into the Windows icon resource, the Mac `.icns` and the menu bar template. |
| `deskstream-update` | Windows, macOS | Finding a newer release, checking its signed checksum, downloading it and putting it in place of the running copy. |
| `deskstream-launcher` | Windows, macOS | The unified `deskstream` binary: a native tray or menu bar icon and lazy native window listing paired devices, optional in-app hosting (`RunningHost`), guided first-run and macOS permissions setup, and CLI subcommands (`connect`, `pair`, `bench`, `host`). Outgoing sessions run one at a time, each as a child `deskstream connect` process of the same executable. |

`deskstream-net` is where protocol behaviour lives and is tested, on loopback with a fake platform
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

Video endpoints ask for 4 MiB socket buffers. Linux's default, about 200 KB, holds under 2 ms of a
gigabit transfer (the Mac's, 768 KB, about 6 ms), so packets arriving while the network task is
busy are dropped, and the sender slows down at each drop as if the network were congested. A transfer stream moves at most its receive window each round
trip, so the host gives each stream a file's credit, 4 MiB, and the credit alone bounds what a
file has on the way. `crates/clipboard/examples/files_bench.rs` measures files sent or read as a
paste reads them, and the video's latency and bitrate meanwhile, on loopback through a relay that
delays packets, or files sent between two machines.

The first picture takes the longest over a VPN, where each round trip counts:

- The host sends up to 256 KiB before the first acknowledgement (`INITIAL_WINDOW`). QUIC's usual
  14 KB would make an opening keyframe of 1 MB wait six round trips, and this saves four. Nothing
  is known of the path yet, so the size comes from links with a queue of 10 to 20 ms at 10 to
  100 Mbps as well as fast ones. 1 MiB saves one or two round trips more on a fast link, but
  overruns such a queue, and the first picture then comes later than with 256 KiB.
- A client that connected before skips the retry that validates its address, one round trip, with
  a token the host gave it on an earlier connection (see [connection limits](#connection-limits)).
  The client keeps the newest token of each host address in `tokens` in its data folder
  (`Tokens`), in files only its user can read, and never logs one. Those that have expired, such as
  a forgotten host's, go the next time one is kept. They are files because the launcher runs each
  session as a process of its own. The launcher's watches collect a token on each connection and use
  none, since attempts at a device that is off would use them up. A session takes the token out of
  its file before it uses it, and gets the next one as it connects.

## Pairing

The host opens a two-minute window and shows a six-digit PIN (Settings > Host, tray/menu bar, or
`deskstream host pair` over SSH). The client runs SPAKE2 with the PIN, then each side sends an HMAC of the SPAKE2 key over
the TLS session's exported keying material: client first, so a client guessing PINs learns nothing
from the host. The export binds the proof to this TLS session and so to both certificates.

- Each attempt counts when it starts, not when it fails, so attempts run side by side cannot try
  more than three PINs. The third attempt closes the window.
- A success records the client before telling it, and only if the window it started in is still
  open; it closes the window. When the record cannot be saved, the window stays open and the
  client hears why.
- Unpairing a client ends its session. Checking that a client is paired and making it the active
  session happen under one lock, so an unpair cannot miss a session that is starting.
- Pairing is mutual. Each device uses one shared TLS identity (`store::identity_dir`:
  `~/Library/Application Support/com.zanotra.deskstream/` on macOS,
  `%APPDATA%\zanotra\deskstream\data\` on Windows, or `<dir>` with `--data-dir`) for both
  hosting and connecting. During pairing, `PairStart` carries the connecting device's configured
  host UDP port (`host_port: Option<u16>`). On success, the connecting side saves the host in
  both `known_hosts.json` and local `paired-clients.json`, while the hosting side saves the peer
  in `paired-clients.json` and records its source IP plus `host_port` in `known_hosts.json`.
  When the other device has hosting turned off, it appears offline until hosting is enabled, and
  becomes connectable automatically without a second PIN.
- A host remembers the IP address each paired client last connected from, after the client has
  proved its certificate, until it restarts or unpairs the client. That address is only a hint for
  [presence](#a-device-that-moved): it replaces the one in `known_hosts.json` only once the paired
  certificate has answered there, so another device at that address gains nothing.
- Forgetting a device on the home screen (when no other address remains for that fingerprint) or
  unpairing it on the Host page removes both directions locally (`known_hosts.json` and
  `paired-clients.json`, plus any active session or per-device overrides).
- Identities and pairings live in the data folder `store::app_dirs` names: `com.zanotra.deskstream`
  on a Mac, `zanotra\deskstream` on Windows. The apps were called macstream before. On its first
  start each app moves the old folder to the new place in one rename, only when the new one does
  not exist yet, so pairings carry over and two folders never merge. A move that fails stops the
  app naming both folders, rather than start it with a new identity. `--data-dir` is left alone.

## Presence

Presence watches share a UDP socket per address family with 64 KiB send and receive buffers.
The launcher samples RTT once a second while visible and outside a session, for every device on
the same tick, so the new readings can share a repaint. In the tray it continues to receive
status changes.

The launcher checks each device in repeated attempts until one is answered:

- An attempt gives up when the device has not sent its first `Presence` within 4 seconds. QUIC
  sends to a silent address at 0, 1 and 3 seconds and would next at 7, so a fresh attempt reaches a
  device that just woke sooner than waiting on. This limit is separate from the 20 second idle
  timeout below, which an open watch keeps. Looking up the device's name does not count towards it.
- A device that has not answered its first check after 2 seconds shows as offline, "Not answering
  yet". The attempt goes on, so a slow link can still answer it, and Connect stays available until
  the attempt fails.
- While the window is visible, the next attempt starts 1 second after a silent one or after a watch
  is lost, so a silent device gets a packet at least every 2 seconds. Any other failure, such as a
  refusal or a name that does not resolve, comes at once, so the next attempt waits 5 seconds.
- In the tray, or during a session, the pauses grow from 5 to 10, 20 and 60 seconds. Showing the
  window starts an attempt at once.
- Check again, on the card of a device that is offline, starts over with a new attempt at once.
- When this computer's own addresses change, as when it switches between Wi-Fi and Ethernet, the
  launcher binds new sockets and checks every device again at once. It waits for the addresses to
  stay put for half a second first, since an adapter loses and gains several in a row.

### A device that moved

A paired device is stored with one address, and that address changes when the device switches
adapters or gets another from DHCP. Pairing is mutual, so the device that moved can usually still
reach this one. The host here notes the address it connects from, and the watch tries it:

- The stored address goes first. The noted one joins after 1 second without an answer.
- Whichever answers with the paired certificate is used. When that is the noted address, the
  launcher saves it in `known_hosts.json` with the port it already had.
- A newly noted address starts a check at once.
- A device stored by name keeps its name, which follows the device by itself. An IPv6 link-local
  address is not used, since it means nothing without its interface.

This needs hosting turned on here, in the app rather than the Windows service, which keeps its
clients to itself. When both computers move at once, neither can find the other, and the new
address has to be paired.

The launcher keeps a connection open to each paired Mac, opened with `ClientOpening::Presence`,
to show whether it answers and who is streaming from it.

- The host replies with `Presence`: its protocol version, its name, who it is streaming to
  (nobody, the asking client, or another client by name), its operating system (macOS or
  Windows), what kind of computer it is (laptop, all-in-one, compact or tower), which the
  launcher draws beside the name, and its [displays](#displays). The asking client is
  recognised by its certificate, so a renamed PC still knows its own session. The host sends
  another each time the session or the displays change.
- The host reads its kind once at start. A Mac reads the marketing name Apple silicon keeps in
  the device tree (`IODeviceTree:/product`, `product-name`), or on Intel the model identifier
  (`hw.model`). A PC reads the chassis type of the SMBIOS System Enclosure structure. A model or
  chassis it does not recognise sends none, and the launcher draws a plain monitor.
- The launcher keeps the kind each Mac last named, and the codec, size and frame rate of its last
  session from this PC, in `launcher.json`, so a card shows them before the Mac answers again.
  The card's name is the nickname from [Settings](#settings) when there is one.
- Only paired clients get one. Others, and a watch whose client is unpaired later, are closed with
  `CloseCode::NotPaired`.
- Protocol 20+ openings (`Presence`, `Session`, and `Pair`) use `ClientOpening::Extensible`, which
  carries a self-describing JSON payload advertising `min_protocol..=max_protocol` and capability
  strings. Both ends negotiate the highest overlapping version (`negotiate_protocol`), ignoring
  unknown fields and defaulting missing optional fields so future releases stay compatible across
  mismatched updates while hot-path video, audio, and input remain compact binary. Legacy v19
  openings (`ClientOpening::Presence`, `Session`, `Pair`) remain supported in both directions:
  v20+ hosts accept v19 directly, and v20+ clients automatically fall back to v19 if an older
  host drops `ClientOpening::Extensible` without replying.
- When compatible peers are on different versions, connections stay allowed and the launcher shows
  a non-blocking update hint on the card. Only when version ranges do not overlap does the host
  reply with `protocol: 0` (extensible) or its own version (legacy) and close with
  `CloseCode::VersionMismatch`, so the launcher can say which side to update.
- Each card reads QUIC's round trip estimate without sending a probe. A watch sets a 5 second
  keep-alive and a 20 second idle timeout, while the host disables keep-alives and sets a 20 second
  idle timeout so clients drive keep-alives (5 s / 20 s for presence watches, 1 s / 8 s for active
  sessions).

## Connection limits

The host serves one person, so it bounds what strangers on the network can make it hold:

- Each client's address is validated before any handshake work: by a QUIC retry, or by a token
  from an earlier connection. Each connection gives the client one token, sealed by the host and
  good for one connection from the same IP address within a week. A token that is forged, expired,
  used before or from another address counts as none, so it costs the retry and never the
  connection. A token shows that a client had the address, not who it is: strangers get them too,
  and every limit below applies the same. The week covers a client that was away for a few days, and
  a watch's token that waits as long for a session, and bounds how long an address that has changed
  hands still passes. The key and the memory of used tokens (`BloomTokenLog`, about 1 MiB at most)
  last as long as the host's endpoint, so its restart voids every token and none works twice.
- At most 32 handshakes run at once, 4 per IPv4 address or IPv6 /64, each within 5 seconds.
- After the handshake, paired clients go straight on. Unpaired peers can only pair; at most 4 are
  handled at once (more are closed with `CloseCode::Busy`), each within one 10-second deadline.
- The host lets a client open one bidirectional stream and no unidirectional ones, and have at
  most 512 KiB on the way unread across the connection. Once a paired client's session starts,
  it may open 36 more bidirectional streams (`MAX_TRANSFER_STREAMS`), for
  [transfers](#clipboard): four transfers and 32 small files. It may then have 28 MiB on the way:
  4 MiB for each of the four, the same for the control stream, and 8 MiB for all the small files
  together. The window follows those bytes, not the number of streams.
- Whatever a paired peer asks for, either side sends it at most four files over 256 KiB at once,
  and holds at most 8 MiB of smaller ones (`SMALL_FILES_BYTES`), each from when it is read until
  the peer has it. The rest wait their turn. A peer that makes room for a small file in more than
  1,024 pieces, each of which costs memory to track, gets no more of it.
- A host holds at most 8 made displays at once (`MAX_MADE_DISPLAYS`), kept ones included, each
  of 640x480 to 7680x4320 pixels at 24 to 240 Hz (`VirtualMode::check`); a hello asking for
  more, counting a shown shape it does not list in `make`, or other shapes, is refused before the
  host makes anything, and a shape asked of a Mac that already holds 8 is not made.
- Only a paired client's session makes the host create a graphics device: a pairing attempt, a
  presence watch or a stranger never does. Sessions start one at a time, and one that takes over
  from another is handed the device in use rather than a second one, so a paired client that keeps
  reconnecting cannot pile them up.
- A session has at most 4 streams (`MAX_STREAMS`), taking at most 400 Mbps together
  (`MAX_SESSION_BITRATE`): each stream that opens gets what the open ones leave, and none opens
  with less than 8 Mbps left. The Mac host also bounds the pixels a second a session's streams
  capture and encode together (`sizing::MAX_PIXEL_RATE`, one 3840x2160 stream at 60 fps, from a
  bench). It shares that evenly: every stream runs at the same frame rate, the bound over the
  streams' pixels, or slower when it wants less. A stream opening, closing, switching display
  or changing video mode shares it again, and the others go on at the new rate
  (`StreamControl::refit`), [in place](#video-formats) where they can, and tell the client. A
  stream, a switch or a video mode that would slow one below 30 fps (`sizing::MIN_SHARED_FPS`), or
  below what it wants when that is less, is refused; a stream alone is never slowed or refused.

## Session

1. Client sends `ClientHello`: protocol version, the video formats it can decode and show in
   order of preference, where its window opens, and its `Fit`: the largest picture and highest
   frame rate it wants (the monitor its window opens on, bounded by the mode's pixels and
   automatic frame rate). An explicit frame rate limit in [Settings](#settings) replaces
   the automatic rate within the monitor's refresh rate. The client also sends the decoder's
   frame size limit in bytes and the most bits per second it wants
   (`max_bitrate`, None for the host's choice), which [audio](#audio) it
   takes and offers, and its `SessionRequests`: whether to lock the screen when the session ends
   and how long the session may go without input. Finding those out needs the GPU device, which
   takes about 80 ms to make, longer than the handshake. So the client sends what it measured last
   time on the same adapter, driver and screen size, kept in `decoding.json`, and measures again on
   its device thread for the next session. It also says whether it shares the
   [clipboard](#clipboard). Only a first session, or one after a driver or screen change, waits
   for the device. If the host picks a format the GPU turns out not to decode any more, the
   session ends asking to connect again. The hello also names the display to show, or none for
   the main one; a display the host does not list refuses the session before any capture starts.
   It can list [displays to make](#displays) as the session starts (`make`).
2. Host starts the session through `HostPlatform::start_session`, which starts the sound, makes
   the display stream 0 opens on when that is one [asked for](#displays), then opens stream 0
   through `PlatformSession::open`: capture and encoding in the first format of the client's list
   it can encode, sized to fit the client's monitor. It replies
   `HostHello::Accepted` with its operating system, the format, size, frame rate and display it
   chose, the audio it will send and take, its displays, and the ids of the displays it made so
   far. The rest it makes while the session runs. It wakes the Mac's display first and keeps it
   awake until the session ends, since a display that is off gives the capture nothing and a quiet
   session would otherwise let it sleep.
   One session runs at a time: a new one closes the old with `CloseCode::Replaced` and starts only
   once the old capture has stopped and its input is released. What the old one's streams used that
   is slow to make again goes to the new one (`HostPlatform::hand_over`), which holds it until its
   first stream is open or it fails.
3. Video: each encoded frame goes on its own unidirectional stream: a 33-byte `FrameHeader`, then
   the frame as Annex B with parameter sets ahead of every keyframe. Streams make each frame
   reliable without making one late frame hold up the connection. The header's last byte is the
   frame's session stream (its slot), and its sequence number counts within that stream, each
   opening of a slot from a range of its own (`first_frame`), so frames of a closed stream still
   on their way fall behind those of the stream that takes its slot. The
   client puts each stream's finished frames back in order (`Sequencer`); a keyframe that
   finishes early makes older frames unnecessary.
4. Input: key presses, buttons, scroll and `ReleaseAll` go on the control stream, in order. Pointer
   motion goes as QUIC datagrams with a sequence number, latest wins; each button event carries the
   position too, so a lost move never misplaces a click. Every control-stream event carries the
   last move's sequence number, and a button supersedes the moves sent before it, so a late move
   cannot turn a click into a drag. Each event and move names the stream it came through, and its
   position lands on the display that stream shows. Buttons held belong to the session, so a drag
   can start on one stream and go on through another; `ReleaseAll` lets go where the pointer last
   was, whichever stream sends it.
5. When the client closes, or the connection drops, the host drops the `PlatformSession`, which
   stops capture and releases every key and button the client held. If the capture stops on its
   own, for example when someone stops sharing on the Mac, the session ends with
   `CloseCode::CaptureStopped`. That is stream 0's capture; another stream's closes that stream
   alone. When the display a capture showed went away, see [displays](#displays).
   - However a session ends on the client, an error before its window opens included, the client
     closes its connection and keeps its network running up to 300 ms for the host to hear it
     (`session::run`, `SessionEndpoint::close`). A host that misses the close captures on until the
     8 second idle timeout.
   - With `idle_timeout_secs` set, the host ends a session that sent no key, button, scroll or
     pointer move for that long with `CloseCode::Idle`. Pings do not count: they come on their own,
     and neither does the release of every key a client sends when its window loses focus.
   - With `lock_when_ended` set, the host locks its screen once the session's capture has stopped
     and its input is released (`HostPlatform::lock_screen`), whichever side ended it. A session
     replaced by another leaves the screen to the next, which carries that request until its own
     capture starts, so a takeover that fails still locks. The Mac host posts Control-Command-Q, the
     shortcut for Lock Screen; the Windows host does not lock yet and logs that it did not.
6. Pointer: the host sends `HostMessage::Cursor` on the control stream whenever the Mac's pointer
   changes shape, latest only, with `None` while it is hidden. The client turns it into a Windows
   cursor over the video, scaled with stream 0's video. A host that cannot read the pointer leaves it in
   the video and sends nothing, and the client then shows no cursor of its own.

### Several streams

A session starts with stream 0 and can open streams 1 to 3 beside it, each a display of the
host captured and encoded on its own, in the session's formats.

- `ClientMessage::Open` names the stream, what it shows (as the hello does, None for the main
  display) and its window's size, frame rate and frame limit (`Fit`). The host checks the slot
  and the display, then opens streams one at a time, each with the bitrate the others leave, the
  client's `max_bitrate` at most; it answers `Opened` with the stream, or `Closed` with why.
  Both sides count each slot's `Open`s from 1, and `Opened` and `Closed` carry that count, so a
  stream the host closed just as the client opened the slot again never closes the new one.
  `Close` stops one, as dropping its `ClientStream` does, unless the host closed it already;
  stream 0 lives as long as the session. A slot opened again waits until its last stream has
  stopped, so the platform never holds two of one slot's streams.
- `Show`, `RequestKeyframe`, `StreamChanged`, `ShowRefused` and `Closed` name their stream, so
  each switches, restarts after a frame too large and closes alone. The client routes frames by
  the header's slot to each stream's own queue.
- The host side is `PlatformSession::open`, which returns a `PlatformStream`: its info, restart
  and show, and dropping it stops its capture. The Mac host keeps the sound, the pointer, the
  keyboard and mouse, and the made displays per session, and the display each stream shows for
  its input. The Windows host streams one display and refuses another stream with a reason.
- The Windows client opens each stream other than 0 in a window of its own, with its own renderer
  and GPU device, menu, fullscreen and input; the sound, the microphone, the clipboard and the
  host's pointer are the session's. The first window shows stream 0 and is the session's: closing
  it, or Disconnect in any window, ends the session; closing another closes its stream. A window
  opens for a display no window shows (Ctrl+Alt+Shift+W takes the next in the host's order, the
  menu's window icon a given one), [where the window of that stream was left](#where-windows-open),
  else beside the window that asked. Windows at connect opens more as the session starts: one for
  each display, or a set number counting the first window, up to 4. They show the displays made at
  the start other than stream 0's, then the rest the host lists in its order. The window of a made
  display opens as the host reports it, and those of the rest once
  it has reported every one asked for, since how many it makes decides which fit
  (`displays::AtConnect`). A Windows host refuses each, and its window says why. No two windows show one
  display: Ctrl+Alt+Shift+D steps past displays other windows show, and a number or a menu row
  naming one leaves the window as it is with a notice. A drag follows the pointer from one window
  to another: the window it began in keeps the mouse captured, and sends each position through the
  stream of the session window under the pointer, or the last one it was over. The video choice
  applies to every window's stream. A stream the host closes, or one that cannot be shown, closes
  its window with a notice in the first. Only the first window's picture keeps the sound in step.

### Where windows open

- A window opens where the one of the same stream was left in the last session with that host: on
  the same monitor, full screen, maximized or at the same place in its work area. The first
  session, and one whose monitor is not connected, opens stream 0's window full screen on the main
  monitor and any other at 1280x720 beside the one that asked for it.
- `places::Places` holds them by stream, in `windows/<host's fingerprint>.json` in the data
  directory, one file per host since each session is a process of its own. Forgetting the device
  removes it. A benchmark neither reads nor writes it, so its runs compare.
- The client saves each time a window comes to rest, not only as it closes, since a computer that
  shuts down ends the session without closing its windows. A window on another monitor because its
  own went away, or was missing when it opened, does not count as left there until the person
  drags it.
- Windows names a monitor by its device interface (`EnumDisplayDevicesW`), which stays the same on
  the same connector; the number in `\\.\DISPLAY1` can move to another. On a Mac it is the
  display's UUID (`CGDisplayCreateUUIDFromDisplayID`), since a `CGDirectDisplayID` need not outlive
  a restart.
- A stream fits the monitor its window is on. Once a window comes to rest on another, or its
  monitor changes mode, the client asks for the stream again (`Videos::follow`) if the fit there
  differs, as the menu's choice of video does. Not during a drag, which would restart the encoder
  for each monitor it crosses. A full screen window whose monitor changes size fills it again.

### Hidden windows

A stream nobody can see costs both machines and the network as much as one in plain sight, so the
client pauses it.

- A window hidden for a second (`PAUSE_AFTER`) sends `ClientMessage::Pause` for its stream, and
  another to go on the moment any of it can be seen. The delay leaves windows that are only
  switched past alone. While hidden, a window presents nothing, and once shown it presents its last
  picture until the host's current one arrives.
- The Mac client goes by the window's occlusion state, which covers minimizing, hiding the app,
  other windows on top and another Space. The Windows client goes by minimizing alone:
  `DXGI_STATUS_OCCLUDED` does not say reliably that a window on the desktop is covered, so a covered
  window goes on streaming.
- The host names `pause` (`CAPABILITY_PAUSE`) among the capabilities in its reply to the hello, and
  the client asks only a host that did. An older host would end the session over a message it cannot
  decode; it streams to a hidden window as before, and so does a host asked by an older client.
- Pausing stops the stream's capture and encoder, rather than only what they send
  (`PlatformStream::set_paused`). What it leaves of the link goes to the other streams, as with a
  still one.
  Going on starts the capture anew. A new capture gives the whole picture first, so a screen that
  is still, or that changed or was resized meanwhile, comes back as it is now, as a keyframe. A
  request to show another display, switch video mode or share the pixel rate again takes effect
  while paused, without starting a capture. A display that went away meanwhile is noticed
  at the latest when the stream goes on, and handled as for a running stream.
- Going on counts as a requested keyframe, so however fast a client pauses and resumes, the capture
  restarts at most once per 250 ms. The last of the requests is the one that stays.
- A paused stream keeps its slot, its bitrate within the session's 400 Mbps and its share of the
  Mac's pixel rate, so it can always go on, and hiding a window never restarts another's stream.
- Sound, input, the clipboard, the session's idle timeout and its end are the session's, and a
  pause leaves them alone. A new session starts with every stream running.

### Latency rules

- Windows host sockets disable UDP segmentation offload. On a Windows VM with a VirtIO
  adapter, pairing succeeded but the first large burst repeatedly stalled the session
  at both 1200 and 1452 bytes per datagram. Sending individual datagrams restored delivery.
- The host queues at most two encoded frames (`FrameSink`). One more asks the encoder for a keyframe,
  which replaces everything still queued. Up to three frames may come before it, and they are kept:
  if the screen goes still no keyframe follows, and the last of them is the picture the client has
  to end up with. An encoder later than that has its frames dropped until the keyframe, because
  P-frames after a gap cannot be decoded. A frame the encoder fails to produce counts as dropped.
- QUIC takes whole frames into its own buffer long before the network carries them, so a full queue
  alone would say nothing about a slow link: at 100 Mbps, busy 4K60 pictures came to be seconds
  old. What tells is the client's acknowledgement of each frame's stream (`Link`, `Pipe`). A stream's
  next frame stays in the queue while the oldest one on its way is more than 100 ms past the round
  trip, or while those on their way would take the link longer than that. A keyframe adds the
  time the link needs for it, a second at most, or it would make the link late enough to ask for
  another. Once the link is late, the keyframe that starts a stream over waits until everything it
  was behind on has arrived. All of a session's streams count together, since they share the
  connection.
- Older frames go first (`video_priority`). When packets of a frame are lost, QUIC would send them
  again only after every frame queued behind it, though none of those can be decoded without it. On
  a link with a short queue, that made the first picture come at 250 or at 650 ms by chance.
- The streams' bitrate follows what the link carries (`Rate`), so frames seldom have to wait at all.
  Each acknowledgement says how long a frame waited for the ones before it and how fast the link
  carried it. When frames keep waiting for 150 ms and the wait does not shrink, the streams are
  cut to 80% of the link's speed, which clears the queue. They return to 95% within 6 s, then
  try for more, slowly at first and ever faster, as CUBIC does. A link that carries each frame
  faster than that for a second raises the aim at once. The part is one number for the session:
  every stream may use that part of its own bitrate, and what a still one leaves goes to the
  others. It never goes below a quarter, where the Mac's encoder starts to leave frames out of busy
  pictures. A link slower than that is left to the age limit above. An almost still screen is not
  cut at all: its frames are already smaller than the least part allows, and the link seems as slow
  as the little it is given.
- Other traffic can fill the network's queue for good. The round trip that waits are measured from
  is the shortest of the last 2 to 4 s, so its queue becomes part of the trip, and video that waits
  in the network rather than on the host is not cut twice for it.
- The encoder asks for its bitrate before every frame (`FrameSink::bitrate`), like for keyframe
  requests, and changes it while it runs. Only NVENC needs a keyframe for that, and only to go
  lower. The client is not told: `StreamInfo.bitrate` stays what the stream may take, which is also
  what counts against the session's 400 Mbps. A stream restarted for frames too large keeps its
  divisor apart from this.
- The client queues at most three frames for the decoder; past that it skips to the next keyframe
  and asks for one. Until the decoder has first emptied the queue, while the PC's GPU is still
  starting, up to 120 frames wait instead: the host streams from the moment the session opens,
  and decoding a short backlog is far quicker than the keyframe a skip would cost. The decoder
  queue and out-of-order frames each have a 24 MiB buffer budget. An empty decoder queue
  accepts one larger frame up to the protocol limit of 32 MiB.
- The renderer decodes every frame but presents only when no newer one waits, so a backlog clears
  in one present. With VSync on, the Mac client allows one drawable to await presentation, on a
  display whose refreshes it cannot tell in advance. The Metal presented handler releases that
  slot even when the drawable was skipped.
  The render thread keeps decoding in the meantime and replaces any pending picture
  with the newest one. When the screen goes still, feedback wakes the thread to show
  the last picture. After 100 ms without feedback, the next submission uses
  a fresh signal so an old callback cannot release the new drawable.
  The Windows swap chain already limits frame latency to one.
- With VSync on and a display at a fixed rate, the Mac client sends each picture for a refresh of
  its own (`Pacer`), without waiting for the last one to show: macOS composes the window first and
  shows it a refresh later, so waiting left out about every second refresh of a 60 Hz display. A
  picture goes just before its refresh, so that a newer one can still replace it. The time to spare
  is the longest the GPU took over the last 60 pictures plus 7 ms at first, shrinks slowly, and
  grows by 1 ms each time a picture misses its refresh. To tell a miss, the first pictures get a
  whole refresh to spare, which shows how long the display takes at best. This starts over when the
  refreshes change, as when the window moves to another display. The refresh after a miss gets no
  picture, or all that follow would queue and show late. A display with a variable rate may refresh
  as soon as a picture comes, so nothing is held for it. The wait has a stage of its own in the
  timings, and does not count as work when the client judges whether it is falling behind.
  Four 5 s runs of each on a MacBook Pro's display at 60 Hz, old and new in turn. Waiting did well
  only when pictures happened to come at a good time:

  | Stream | Waiting for the last picture: shown, median arrival to screen | A refresh each: shown, median arrival to screen |
  | --- | --- | --- |
  | 60 fps | 177 to 293 of 301, 22 to 42 ms | 298 to 301, 22 to 33 ms |
  | 64 fps | 169 to 239 of 321, 27 to 39 ms | 293 to 295, 31 to 32 ms |

- The encoder runs in real-time mode, no B-frames, and makes a keyframe only on request, or on
  NVENC when its bitrate goes down.
- Requested keyframes go out at most one per 250 ms. A request inside that interval is served when
  it ends, never dropped, since the client may still be waiting.

## Audio

Sound goes from the Mac to the PC, and the PC's microphone goes to the Mac. Each side says what
it can do: `ClientHello.audio` asks for the Mac's sound and offers the microphone, and
`HostHello::Accepted.audio` answers with what the host does, which is never more than was asked:
sound only when it can capture it, the microphone only when the Mac has a device to put it on.
Either side can say it has no audio at all.

- Coding: Opus at 48 kHz in 10 ms packets, in its restricted low-delay mode (CELT only, 2.5 ms
  look-ahead). The Mac's sound is stereo at 128 kb/s, where Opus is transparent for music; the
  microphone is mono at 48 kb/s, plenty for speech.
- Transport: each packet is one QUIC datagram, `Datagram::Audio` with a sequence number and the
  capture time on the host's session clock, at most 1000 bytes. The client relates its own clock
  to the host's before it sends its microphone. A lost packet is concealed
  rather than sent again: on any network a resend arrives a round trip late, after the sound it
  carried was due, and the playout would have to wait for it or make it up anyway. A stream per
  packet adds that wait to every loss, and one long stream holds every later packet behind a lost
  one. Datagrams never hold up video or input: quinn writes queued datagrams into each packet
  ahead of stream data, sound is about 20 kB/s, and a 16 KiB send buffer makes a stalled path drop
  the oldest sound instead of queueing it. They still count against congestion control, like
  everything on the connection.
- Mac: a Core Audio process tap (macOS 14.2 and later) takes every process's output but the
  host's own, mixed to stereo, through a private aggregate device whose IO buffer is 128 frames.
  Each buffer is resampled to 48 kHz if the output device runs at another rate, and encoded and
  sent from the tap's IO block, so the sound waits on no other thread. A tap delivers each
  buffer its length plus Core Audio's fixed safety offset of 1024 frames after capture, steadily:
  24 ms at 128 frames. ScreenCaptureKit's sound, which this replaced, arrived a median 51 ms after
  capture in bursts of two to four packets, which the PC's playout had to queue for. A tap that
  fails to open is tried again every second, and it opens again when the default output device
  or the tap's format changes. The host stamps each
  packet with when its first sample was captured, and holds at most eight packets for the
  network; past that it drops the newest and the PC makes them up.
- Permission: a tap needs System Audio Recording, which macOS asks for once, and only for an app
  whose Info.plist says why (`NSAudioCaptureUsageDescription`, written by
  `tools/install-mac.sh`). Refused, the tap delivers silence rather than an error, so the host
  logs a warning when a session's sound was silent throughout.
- Mute: `ClientMessage::Sound` turns the Mac's sending off and on within a session. The PC
  stops what it has queued at once.
- PC: a playout (`deskstream_audio::Playout`) between the network and the default output device,
  through WASAPI in shared mode. It starts once the queue's lowest point, predicted from when the
  last packet came and how much the device's read takes, would be a packet (10 ms) over the 3 ms
  target, and skips what is over that before any of it plays. The packet is headroom for a next
  packet that comes later than its cadence, as they do by up to 4.6 ms on the PC's link. After
  100 ms the playout measures where the lowest point landed and cuts what is over 3 ms, fading
  across the cut over 2 ms; with a packet overdue at that moment it measures 100 ms more. Otherwise where packets happen to land between the device's reads
  would leave up to a packet more, which the speed change would take seconds to remove. It then
  keeps the queue's lowest point, over the last two seconds, at 3 ms by playing up to 0.3% faster
  or slower through the resampler that also converts to the device's rate. At 48 kHz with
  less than one part per million of correction, decoded samples pass through directly after
  a short fade. The last packet primes the filter when correction resumes.
  That one loop absorbs jitter and follows the Mac's sample clock, which drifts
  from the PC's. The lowest point is measured as each packet arrives: what is queued, less the
  time since the device last took any. Lost packets are concealed by Opus. A device that runs dry is fed concealment and the late packet keeps its
  place, so the queue grows by what the jitter needed. When the network delivers a burst, or the
  picture it waits for gets faster, sound more than 80 ms past the target is cut the same way as
  at the start: every packet is still decoded, since Opus codes each packet against the one
  before and a skipped one leaves the next tens of milliseconds louder or quieter than sent. That
  cut, too, waits while a packet is overdue. After 60 ms with nothing the playout goes silent,
  and a jump in sequence numbers, as after a mute, starts it again.
- Sync: the picture usually trails the Mac by more than its sound, so each half second the
  client holds the sound back to the median time a frame takes from the Mac's screen to the PC's,
  up to 150 ms later than the sound alone needs. Sound is never delayed past the picture. After a
  mute or a new device, sound starts again already that far behind.
- WASAPI: the client opens each default device in shared mode, in the engine's own format, at
  the shortest period that device's engine offers (IAudioClient3, through the `wasapi` crate). On
  devices that support it, that is 2 to 3 ms instead of the default 10 ms. While the stream runs,
  the device's engine uses that period for every app. Output keeps two periods queued there
  rather than the whole buffer. A device that offers no shorter period, or no IAudioClient3,
  opens at its default period and keeps its whole buffer full, as other apps do. Before any
  sound plays, a device's first open at the shortest period moves silence for 200 ms and opens
  at the default period instead if that went more than 5% off its rate: SteelSeries Sonar's
  virtual devices take a seventh to a fifth more than their rate there, which ran the playout
  dry many times a second, while keeping their rate at the default period. The client keeps
  each device's verdict in `periods.json` and probes it again after 30 days, so a driver update
  is noticed. When the default output has no verdict, its probe starts when the client begins
  connecting, alongside the handshake and the GPU's setup, and a stream that opens before it
  finishes waits for it. Each stream runs on a thread of its own in MMCSS's "Pro Audio" class.
- The device: when Windows switches the default output or the device goes away, the client
  opens the new default, and the playout starts again at the new rate. A device that will not
  open is tried again every second (`deskstream_audio::KeepOpen`, which every device here uses).

### Microphone

The PC's microphone is to reach the Mac as an input device that any app can choose. Only an
Audio Server plug-in can add one, installed in `/Library/Audio/Plug-Ins/HAL` with an
administrator's password. DeskStream uses [BlackHole 2ch](https://existential.audio/blackhole/)
rather than a plug-in of its own: it is a small, maintained loopback device with a signed,
notarized installer, while a plug-in of our own needs a Developer ID, notarization and an
installer for very little gain. BlackHole is GPL-3.0 and installed separately; the host only plays
into it through Core Audio.

- Offer: the client offers its microphone only when the user turned it on (it is off until then,
  since it sends what the room says) and Windows has an input device. The host takes it only when
  it finds a device whose name starts with BlackHole, looked up as each session starts, so
  installing BlackHole needs no restart.
- PC: the client captures the default input device through WASAPI in shared mode, at its
  shortest period as for sound. Each block the device hands over is mixed to mono, resampled to
  48 kHz (`deskstream_audio::Capture`), encoded and sent from the stream's own thread, so the voice
  waits on no other thread. Each packet
  carries its capture time on the host's clock, so the client sends nothing until the first ping
  has related the clocks, a round trip into the session. Muting (Ctrl+Alt+Shift+N) stops sending
  on the PC alone.
- Mac: a playout like the PC's, without the picture sync, plays the voice into BlackHole's
  output at the device's rate; apps record BlackHole's input. The sound tap leaves the host's own
  process out, so the voice never comes back to the PC. The host logs the
  microphone's packets, losses and latency when the session ends.
- Echo: the PC's speakers reach its microphone, so a call on the Mac hears itself unless the PC
  uses headphones or the call app cancels echo, which works when the echo comes back within its
  window.

## Clipboard

Copying on one machine puts the copy on the other's clipboard, so a paste there pastes it. The
engine is in `deskstream-net` (`share`), the same on host and client; each machine's clipboard
plugs in through the `Clipboard` trait, which `deskstream-clipboard` implements for the Mac and
for Windows. Both hosts offer their machine's clipboard through `HostPlatform::clipboard`, and both
clients their own.

- What travels: one `ClipboardItem` per copy, holding each representation the copy had that
  both sides know: plain text (UTF-8, lines ending in `\n`), HTML (a document, as the Mac's
  `public.html` holds it), RTF and an image as PNG. The paste picks the richest its target
  takes, as it would locally. A copy of files instead holds their list, each with its path
  inside the copy and its size, and their names as text. Windows' "HTML Format" wraps the document in a header of byte
  offsets, which `deskstream-clipboard` writes and reads; its text gets `\r\n` line ends. Both
  platforms write the image first, then the richest text, for apps that paste the first
  representation they know.
- Images: Windows offers a copied image as "PNG" or, from screenshots and most apps, as a
  device-independent bitmap (`CF_DIBV5`, 24- or 32-bit), which `deskstream-clipboard` converts to
  PNG; the Mac offers `public.png` or `public.tiff`, which AppKit converts. A received PNG is
  decoded and encoded again in Rust before anything else reads it, and a copy whose image does
  not decode is refused whole, so neither the Mac's image decoders nor Windows apps parse bytes
  the other machine chose. It lands as PNG and `CF_DIBV5` on Windows, which also offers it as
  `CF_DIB` and `CF_BITMAP`, and as PNG and TIFF on the Mac. An image over 16384 pixels a side
  or 64 megapixels is left out like a representation over the limit. Windows converts a bitmap
  after closing the clipboard, so other apps never wait on it. PNGs are encoded for speed; a
  bitmap whose PNG comes out over 32 MiB is encoded again for size before it is sent, so an
  image near the limit is not lost.
- Files: only the list crosses when they are copied; a file's bytes cross when a paste on the
  other machine reads it, on a transfer stream of its own (`TransferOpening::File` with the
  copy's sequence number, the file's index in the list and where to start). The reader grants
  credit as it takes the bytes, 4 MiB at first, so a paste that stalls holds no more than that
  in flight and never holds up video; four files are read as they come at once, the rest waiting
  their turn, and a loopback test stalls more pastes than that while frames keep
  coming. The side that copied serves only the files of its latest copy, so a paste still
  running when that side copies again fails at the next file it has not asked for, and stops each file it is sending
  for good once either side stops sharing, even if sharing starts again. It opens a file, then checks that the opened file is the one copied (its
  device and inode on the Mac) with the size and modification time it had then, and checks again when it has sent it: a file that
  changed is refused (`TransferCode::Unavailable`) rather than sent as something else. The
  reader holds back a file's last byte, and the end of an empty file, until the stream ends
  cleanly, so a paste never completes with a file that changed while it was read. Nothing hashes the bytes: QUIC already
  authenticates them, and a hash of what was read would match a file changing mid-read. A copy
  of files is never skipped as one the other side already has, since its list says nothing of
  what the files hold. A copied folder is listed whole, each folder before what it holds,
  without following links inside it or taking `.DS_Store`; a copy of more than 10,000 entries
  goes as its names alone. A receiver refuses a list with a path that could leave the folder it
  is pasted into (empty names, `.`, `..`, a backslash or NUL), so the Mac lists a backslash in a
  name as `_`.
- Small files: a file waits a round trip for its first bytes, which over a VPN is most of the time
  many small ones take. So whatever reads a list in order, a paste or a delivery, has the files of
  at most 256 KiB that come next asked for before it reads them (`share::fetch`), up to the next
  larger one: at most 32 (`MAX_SMALL_FILES`), so 8 MiB, across the session. They are held in
  memory until they are read. Each may send no more than the list says it holds. A
  paste that opens a file out of order lets go of those asked for and asks for no more until it
  reads on in order from there; passing over a few files is in order. It also lets go after
  reading nothing for five seconds, and once either side stops sharing, when nothing more of that
  copy pastes. A peer from before this allows four streams, so the files then wait for one in turn,
  and a copy or a file read now competes with one of them at a time.
- Sending files: the PC sends files to the Mac now rather than when a paste asks, since Finder
  does not reliably paste files another app promises. The sender lists them as for a copy and
  opens a transfer stream with `TransferOpening::Delivery` (a sequence number shared with copies,
  and the list's length), then the list. The receiver answers on that stream with framed
  `DeliveryReply`s: `Progress` as it writes (the first at once, then at most every 200 ms),
  then `Delivered`, saying whether the files are on its clipboard, or `Refused` with a reason. It fetches each file as a paste would, with
  `TransferOpening::File` against the delivery's sequence number, so the same credit, serving
  checks and held-back last byte apply. Only a side given a `ReceivedFiles` (a folder and the
  largest delivery it takes) receives: the Mac host keeps them in `~/Downloads/deskstream`, up to
  64 GiB; the client refuses. It also refuses when sharing is off, or when the free space,
  less 1 GiB, would not hold them, and takes one delivery at a time. Each file is written to
  `.deskstream-partial/` in that folder under a name digested from the sender's identity and the
  file's path, size and modification time. Once whole it gets its modification time and the
  platform's mark (below), then is linked into place under its own name, with " 2" and on added
  when the name is taken; the link shares the mark, so only whole, marked files appear. Each name
  becomes one any system can create in that folder: control characters, bidirectional marks and
  what Windows refuses (`:`, `\`, `?` and the like) become `_`, a trailing dot or space gets a
  `_`, and device names such as `CON` get one before them, so no name can reach outside the
  folder on Windows either. A lost connection or sharing stopping on either side keeps the
  partial file, and the same file sent again continues from it; a cancel on either side deletes
  it. The sender stops the replies with `TransferCode::Cancelled` for a cancel and `Refused` when
  sharing stops on its side, so the receiver tells the two apart before it hears of the sharing
  change. A delivery starting deletes partial files left untouched for a week. Files and folders
  the sender cannot read, or whose names are not Unicode, are left out, and the sender is told
  how many.
  Small files are asked for ahead, except those with a partial file to continue. Nothing is asked
  for until the received-files folder is there and the whole list is checked, each file coming
  after the folder that holds it. Files and folders are still written one at a time in list order,
  so names that clash get their numbers in that order. A small file is written, dated, marked,
  linked and its partial file deleted in one step on a blocking thread. A delivery that ends
  early drops what it asked for and waits for the step under way, so nothing appears in the folder
  afterwards.
  Once all have arrived, the top-level files and folders go on the receiver's clipboard through
  its clipboard handle, so they do not echo back, and a paste puts them where wanted.
  `ShareStatus` carries what is being sent and received and how the last sending ended, for the
  session window and the Mac's menu.
- Limits: an encoded item may take 64 MiB. A larger copy goes as its plain text alone, and when
  that is larger too it stays where it was copied; the session window says so. The platform
  layers leave out any representation over the limit before reading it whole, and report a copy
  left with nothing as too large.
- Who decides: each side states what it allows, `Sharing`, and the session shares what both
  allow. The client says in `ClientHello` and the host in `HostHello::Accepted`, and either says
  again mid-session (`ClientMessage::Sharing`, `HostMessage::Sharing`). Sharing is on until
  turned off, files included: on the PC for every device in [Settings](#settings) or with
  `deskstream clipboard`, and for the open session with Ctrl+Alt+Shift+C; on the Mac per PC in the
  Host page or with `deskstream host clipboard`. A change on the Mac applies to a session
  already running. Pairing the same PC again, at any address, keeps the Mac's setting for it.
- When: the clipboard is opened, and watched, only while a session shares it. When sharing
  starts the client sends what its clipboard holds, so what was copied on the PC before
  connecting pastes on the Mac; the host sends only later copies, or the two would swap
  clipboards. When sharing starts again mid-session, a PC clipboard unchanged since the Mac got
  it is not sent, so a copy made on the Mac meanwhile stays.
- Transport: each copy is a transfer stream of its own, a bidirectional stream opened by the
  side that copied: a `TransferOpening::Clipboard` with the item's length and a sequence number,
  then the item in postcard. A large item never holds up input on the control stream, and
  transfer streams have a lower priority than video and control, so their bytes go out only when
  nothing else is waiting. That needs QUIC's `send_fairness`: without it, a file that always has
  more queued holds all video back on a link it fills. A newer copy resets the stream of one still in flight, and the
  receiver applies only the newest it has seen. It reads, decodes and writes one copy at a
  time, so a peer opening transfers faster than they finish holds one copy's memory, not one per
  stream. A receiver that does not share, cannot open its clipboard, gets an older copy than it
  applied or more than the limit stops the stream. A copy that arrives as sharing starts waits
  up to five seconds for the receiver's clipboard to open.
- No echo: what one side writes carries a type of DeskStream's own (`com.zanotra.deskstream.remote`
  on the Mac, `deskstream.remote` on Windows), which every other app's copy clears, so the
  watcher never reports it as a copy. The engine also keeps the SHA-256 of the last item sent or
  received and sends nothing with the same digest, which stops a clipboard manager copying the
  other machine's item again from bouncing it back.
- Privacy: copies that password managers mark private are never sent: on the Mac
  `org.nspasteboard.ConcealedType` and `TransientType`, on Windows
  `ExcludeClipboardContentFromMonitorProcessing`, or `CanIncludeInClipboardHistory` or
  `CanUploadToCloudClipboard` set to 0. One of the last two that is present but unreadable also
  keeps the copy private.
  Logs carry what kinds an item had and its size, never its contents; a loopback test checks the
  log of a session for what was copied.
- Mac: Finder's copy is read as file URLs, and goes without the file icon Finder puts beside
  them. Received files go on the pasteboard as Finder copies them, an item each with its file
  URL and name, and are quarantined as a browser marks a download (`com.apple.quarantine`
  through `NSURLQuarantinePropertiesKey`, which macOS gives the same flags as Edge's downloads,
  with no app named),
  so Gatekeeper checks them before they open. Free space is the volume's capacity for important
  use, which counts what macOS would purge. The menu shows files being received, as of when it
  opened, with Cancel. macOS sends no notice when the pasteboard changes, so a thread reads its change count,
  which reads no contents, every 250 ms, and reads the types before any data. An app copies by
  clearing the pasteboard, which changes the count, then writing, which does not, so a change
  that finds the pasteboard empty is looked at again.
- Windows: a message-only window on a thread of its own hears each change
  (`AddClipboardFormatListener`) and does the session's reads and writes, since the clipboard
  belongs to the window that empties it. It reads a change once the clipboard has been quiet for
  100 ms: an app copying through OLE (any .NET app) announces its copy before it flushes it, and a
  read in between makes that app's copy fail. The Mac's files go on the clipboard as virtual
  files (`FileGroupDescriptorW` and `FileContents` as one `IStream` per file) through
  `OleSetClipboard`, from a second thread, since OLE serves a paste on the thread that offered
  it and each read waits on the network. The offer lets the shell copy in the background
  (`IDataObjectAsyncCapability`), or the window pasted into would take no input until the last
  byte had crossed. A paste under way goes on when something newer is copied on the PC, since it
  holds the offer; one still running when the session ends fails. Files pasted this way carry no Mark of the Web, unlike
  files the Mac receives, which it quarantines: Explorer writes no `Zone.Identifier` on files
  it pastes from virtual files, and it reads the shell's `ZoneIdentifier` format
  (`CFSTR_ZONEIDENTIFIER`) but writes no mark from it. One more virtual file per file, named
  `<file>:Zone.Identifier`, would make Explorer write the mark, but a paste onto a FAT or exFAT
  drive would end in an error, Keep both would mark the file already there instead of the copy,
  and other apps reading virtual files would see the marks as files. Names Windows refuses are changed (`:` and the like to
  `_`, device names such as `CON`, `CONIN$` or `COM¹` prefixed) and a path longer than `MAX_PATH` is left out. The
  offer leaves the clipboard when the session ends, since nothing could serve it after. Files
  copied in Explorer are read as `CF_HDROP` only when Ctrl+Alt+Shift+V sends them, so a copy
  alone sends nothing; the session window
  takes dropped files (`WM_DROPFILES`) and sends them. A Windows side receiving files would put
  them on the clipboard as `CF_HDROP` with a copy drop effect, and give each file the Mark of the
  Web (a `Zone.Identifier` stream with `ZoneId=3`); folders carry no mark there.

## Displays

The host lists its displays, in `Presence` and the hello, and sends `HostMessage::Displays` on
the control stream when one is connected, removed or rearranged. Each has an id, its name, its
place in the host's arrangement, its size in pixels and refresh rate, and whether it is the main
one. The host lists them left to right, then top to bottom, at most 16, and clients number them
from 1 in that order, which `deskstream displays`, `--display` and Ctrl+Alt+Shift+1 to 9 use.

- Ids: on the Mac a display's `CGDirectDisplayID`, which macOS keeps for the same monitor across
  restarts; on Windows the number in its device name (2 for `\\.\DISPLAY2`). Names come from
  AppKit (`NSScreen.localizedName`) on the Mac and from `QueryDisplayConfig`'s monitor names on
  Windows, else "Display" and the id. Displays mirroring another are left out: they show the
  same picture.
- Changes: the Mac host hears of them through `CGDisplayRegisterReconfigurationCallback` and
  makes the list again on the main thread, which AppKit needs for the names. The Windows host uses
  a hidden top-level window for `WM_DISPLAYCHANGE` broadcasts. It checks every 2 seconds only
  if it cannot create the window.
- Switching: `ClientMessage::Show` asks for another listed display. The host moves the stream
  through `PlatformStream::show`, one switch at a time and, when asks come faster, only the
  latest: it stops the capture, finishes the encoder so its frames come first, and captures the
  other display at the size that fits the client, in the same format and at the same bitrate
  divisor, starting with a keyframe. It answers with `StreamChanged`, or `ShowRefused` with a
  reason while the stream carries on as it was. Pointer positions and the pointer's scale follow
  the display shown from then on.
- A display that goes away while it is shown stops each capture of it, and the platform says which
  display went. Stream 0 moves to the main display, as a `Show` of it would: the host waits up to
  3 seconds for its list to drop the display, so the main one is the OS's new choice, and answers
  with `StreamMoved`, which names the display that went so the client can say why the picture
  changed. The session ends with `CloseCode::DisplayGone` only when no other display is the main
  one or the move fails. Another stream closes with that reason. A stop reported for a display
  the stream no longer shows, from the capture it left, changes nothing, and neither does a move
  the client made while the host waited.
- Made displays: instead of a listed display, the hello or `Show` can carry
  `Target::Virtual(VirtualMode)`, a shape in points with a refresh rate and whether it has two
  pixels per point. Hosts say in `Presence` and the hello whether they make displays; the Mac
  host does when this macOS has CoreGraphics' private `CGVirtualDisplay` classes (looked up at
  start, each method checked, as BetterDisplay uses them), the Windows host never, and the host
  refuses the ask with a reason before any platform code runs. A session's made displays stay
  until it ends, or longer when kept (below): asking for a shape made already
  shows that one again, and showing another display leaves it in place. The host lists them like any display, so D and 1 to 9 reach them,
  each named "DeskStream for" and the client's name, with its number from the second on, and
  carrying DeskStream's vendor and product numbers and a serial number from the client's
  fingerprint plus the first number no other made display holds, since macOS needs displays that
  exist together to differ. While keeping is off the list marks them `for_session`: a hello
  naming one is refused before it replaces the session, since that would remove the display. They live beside
  BetterDisplay's screens, which keep a Mac with its lid closed awake between sessions.
- Displays made at the start: `ClientHello.make` lists shapes for the host to make as the session
  starts, at most 8. The Windows client asks for them as [Settings](#settings) say: one
  for each of the PC's monitors, sized as for Ctrl+Alt+Shift+0, those the windows open on first
  and in their order, or a set number of one shape. The host makes them one at a time and in that order
  (`Making`, `PlatformSession::make`), since each is placed right of the displays already there.
  Unless the
  hello names another display the session opens on the first one made, else the main display.
  A host that cannot make displays makes none and starts the session as if none were asked for;
  the client then says so over the picture once, as it does when fewer were made.
- A made display takes about 0.7 s, so the session does not wait for them all. Before it opens
  stream 0 the host makes only what that shows: the first that can be made, or for a hello naming
  a shape in `make`, that one and those before it, which keeps the order. For a hello naming a
  display that is there already, or a shape not in `make`, it makes none first. Stream 0 waits
  until its display is placed, since whether a capture survives that is not known. The others
  start once the client has the first picture (`Link::first_arrived`), or after a second without
  one: making a display keeps macOS's window server busy, which could hold that picture up.
- `HostHello::Accepted.made` returns the ids made by then, in the order of `make`, and a
  `HostMessage::Made` follows for each of the rest, in the same order. Both have None for one the
  host could not make or place, whose reason goes to its log; the session goes on with the next. A
  stream can show each once it is reported, even before the host lists it. A client names
  `made-later` (`CAPABILITY_MADE_LATER`) among the capabilities in its hello. An older one would
  end the session over a message it cannot decode, so for one that does not name it the host makes
  every display before it accepts the session, and `made` has them all, as an older host's does.
- A session that ends or is taken over while a display is being made stops its captures and lets go
  of the client's keys at once, waits for that display and makes no more. It then goes with the
  others, before the next session starts.
- Kept made displays: Keep made displays in Settings > Host on a Mac, or
  `deskstream host keep-displays on|off`, off at first. With it on, a session's made displays stay
  when it ends, still children of the host, so they go when it quits. The host saves each one's shape, serial number and name in `made-displays.json` in its
  data directory and makes them again when it next starts, once its control channel is bound so
  a second copy makes none; the same serial keeps macOS's settings for each. A session asking
  for shapes at the start takes kept ones of each shape first, its client's before another's, and makes only the rest, and so it
  takes one a stream asked for meanwhile (`SessionDisplays::give`). A display it has to make takes
  the place, number and name of one kept for the same client that is unused, unless the session
  opens on it or a later shape in the list needs it: otherwise each change of shape in Settings
  would add displays to those kept. One that is the Mac's main display is replaced last, and goes only
  once the new one is there with a number of its own, since it can be the only one. When the new
  one cannot be made, the old one is made again. Other kept ones
  it did not ask for stay listed and reachable. The menu lists each made display with Remove,
  then Remove All. One the session shows goes once no stream shows it: stream 0 moves to the
  main display, as the platform asks through `StreamControl::show_main`, which switches as a
  client's `Show` would and tells the client, and another stream closes, as for a display that
  went away. One that is itself the main display goes at once, and its streams are treated as
  for a display that went away. Turning keeping off removes the made displays the running
  session neither made nor showed; the rest go when it ends.
- Removing from the client: the host records which client each display was made for, and saves
  it with kept ones; one kept before it recorded that has none. In a session the list marks the
  client's own `yours`, asking the platform session for each, and `ClientMessage::Remove`
  removes one as the menu does. The host refuses any other display, before any platform code
  runs, with `RemoveRefused` and a lower-case reason; a host that makes no displays has none of
  the client's.
- Each made display lives in a child process, the unified binary run as
  `deskstream host make-display`. macOS puts a new display wherever it likes, moving the user's
  displays aside, so the child moves it right of every other display, which puts theirs back;
  but once a process has moved a display, it stays until that process exits, even when
  released. So the child makes the display, places it for itself only, writes its id on stdout
  and waits for stdin to close. The host closes it when the display goes, and the child exits,
  which removes the display and undoes the placement; if the host dies, the pipe closes and the
  child exits the same way. A child that exits on its own takes its display with it: a stream
  showing it is treated as above for a display that went away, the host forgets it, kept or
  not, and makes a new one the next time that shape is asked for. The host takes a made
  display's pixels and refresh rate from the shape it asked for rather than reading them back,
  which macOS may not report yet just after the display appears.

## Video formats

A `VideoFormat` names the codec, profile, chroma and bit depth together: HEVC Main 4:4:4 10, HEVC
Main 4:4:4, HEVC Main (4:2:0) and H.264 (4:2:0). H.264 clients that support High can
also decode the Constrained Baseline stream produced by the Mac's x264 preset.

- The client offers what its GPU decodes in hardware and its video processor can draw, full
  chroma first: `decodable_formats` checks the DXVA profile, its texture format (Y410, AYUV or
  NV12) and the processor's input support.
- The host keeps the client's formats it can encode (`HostPlatform::formats`, from the encoder's
  supported profiles), in the client's order. With none in common it refuses the session, naming
  both lists, before it captures anything or ends a session already running. The platform starts
  the first of them that works, and the host refuses a session the platform started in a format
  the client did not offer.
- 4:4:4 is captured as ScreenCaptureKit's full-range 10-bit 4:4:4 (`xf44`), which the 10-bit
  4:4:4 encoder takes as it is. 4:2:0 is captured as video-range NV12 (`420v`). The encoder
  refuses any frame in another pixel format than the one tested with its profile.
- Frames keep the display's own colours, and the stream carries the colours and range the
  captured frames carry. Converting them cost a lot of time at 2560x1440: about 1.9 ms a frame
  when the capture converted to sRGB, and about 2.4 ms more when the encoder set colours of its
  own, which made VideoToolbox convert every frame. The client's video processor converts with
  the range and matrix each decoded frame says.
- The Windows host captures BGRA and NVENC converts it to the stream's chroma and depth on the
  GPU, signalled as BT.601 video range (FFmpeg's choice for RGB input; colour bars decode within
  one level of what was captured).
- Bitrate is bits per pixel at the stream's size and frame rate: 0.37 for H.264, 0.27 for HEVC
  4:2:0, 0.4 for 4:4:4, between 8 and 400 Mbps. 3840x2160 at 60 fps in 4:4:4 is 199 Mbps,
  3840x2160 at 120 fps in 4:4:4 is 398 Mbps, and 2304x1296 at 120 fps in 4:2:0 is 97 Mbps.
  The Mac's low-latency rate control can drop frames to stay within the bitrate. At 75 Mbps
  it lost two frames of three of a busy 4K60 picture. At 200 Mbps it kept them all.
  A client's `max_bitrate` caps it, and the host's own override too; the restarts
  for frames too large halve from the capped rate.
- While a slow link holds the Mac's encoder to less than that, a frame it leaves out costs only
  itself: the next one refers to the frame before it. Asking for a keyframe each time, as for a
  frame that failed, made a picture of noise at a quarter of the bitrate take 121 Mbps instead of
  33. A busy 4K60 picture in 4:2:0 kept all its frames at a quarter.
- When only a Mac stream's frame rate and bitrate change, the host changes them in the running
  capture and encoder, with no keyframe and no new stream. Opening a new
  encoder took 15 to 25 ms, and restarting the capture too froze the picture for about 120 ms. The
  encoder only gets the new bitrate: low-latency rate control goes by the frames' times, and kept
  to it as well with the old `ExpectedFrameRate` as with the new. The level in its parameter sets
  is fixed at the first frame, so it goes no higher in place than the rate it opened at: a
  3840x2160 H.264 stream opened at 30 fps and raised to 60 still said level 5.1, and needs 5.2.
  Above that rate, without low latency, or in x264, the stream restarts.
  The keyframe retry for frames too large for the client outlasts a change in place, since only a
  new stream brings a keyframe.
- The Apple silicon host uses x264 for H.264 above 60 fps when the fitted pixel rate
  exceeds 3840×2160 at 60 fps. The automatic bitrate then tops out at 200 Mbps.
  The normal host override, client cap and restart divisor still apply. ScreenCaptureKit
  supplies video-range NV12 with the BT.709 matrix, also signalled in the stream.
  The capture callback checks the size and format, locks both planes for reading and
  feeds them directly to at most eight CPU workers encoding slices of the same frame.
  With no lookahead or frame reordering, each call returns one Annex B access unit.
  The host copies it before the next call and uses the same frame queue, keyframe
  requests and display clock as VideoToolbox. HEVC and ordinary H.264 stay on hardware.
- The Mac's hardware encoder takes time in proportion to the pixels:
  about 16 ms for a 3840x2160 frame on an M5 Pro, 8 to 9 ms for 2560x1440, one engine shared by
  every stream. A side that is not a multiple of 16 costs about 2 ms more (2400x1350 took 10.5 ms,
  2304x1296 8.2 ms). So the client asks for multiples of 16 when it scales the monitor's size
  for a mode, and a stream smaller than its display keeps the side that meets the client's size
  and rounds the other down to 16, unless it meets the client's size too; one at the display's
  size stays 1:1. Capture costs next to nothing, scaling included.
- ScreenCaptureKit gets no minimum frame interval, so it hands over every refresh that changed. A
  minimum of exactly one frame dropped about one frame in twenty at the display's own rate, and on
  a faster display handed frames over later. A stream at the display's rate encodes each frame on
  the capture's queue. A slower one picks its frames itself (`pacing::Slots`): one that is due goes
  at once, one that comes early waits for the next slot, and a newer one takes its place, so the
  last picture before the screen goes still is sent too. When picture after picture has to wait,
  as for a 60 fps video that changes on the other refreshes, the slots move onto them. It encodes on a thread of its own, or
  frames would come late behind the encoder. Runs of 4 s on an M5 Pro, 3328x2160 at 60 fps in HEVC
  4:2:0 from a 120 Hz display, by how often the picture changed:

  | Changes a second | Minimum of 1/60 s: median, p95, rate | Picking frames: median, p95, rate |
  | --- | --- | --- |
  | 60 | 14 to 19 ms, 16 to 27 ms, 56 to 58 fps | 12 to 13 ms, 14 to 21 ms, 60 fps |
  | 78 | 18 ms, 26 to 27 ms, 48 to 49 fps | 12 to 13 ms, 20 ms, 54 fps |
  | 120 | 14 to 19 ms, 17 to 27 ms, 57 to 58 fps | 12 ms, 13 to 21 ms, 60 fps |

  The times are from the display's stamp to the encoder's output. The median and the rate were
  better in every run, the 95th percentile not in every one: with the minimum it ranged from 16 to
  27 ms at 60 changes a second.

### Frames too large for the decoder

FFmpeg's D3D11VA path writes each frame into a bitstream buffer the GPU's driver sizes, and a
frame that does not fit fails to decode. The RTX 4090's driver gives max(2 MiB, about 1.5 bytes a
pixel), the same for every profile; NVDEC itself takes larger frames. The low-latency encoder
does not bound keyframes: it accepts `DataRateLimits` and `MinAllowedFrameQP` and ignores both.
Desktop pictures make keyframes of about 0.1 to 0.5 bytes a pixel in 10-bit 4:4:4, but a screen
of dense coloured text reached 1.66, which no picture of that size could decode.

- The client measures its decoder's buffer at its monitor's size for each format it offers and
  sends the smallest, shared down to the fit's size, as `Fit::max_frame_bytes`. A smaller stream
  gets a share in proportion to its pixels.
- The platform tells the `FrameSink` each encoder's picture size (`begin_stream`) before its first
  frame. The sink drops a frame over the limit, and everything after it until a keyframe, and
  reports it to the session rather than asking for a keyframe, which would be as large.
- The session then restarts the encoder through `PlatformStream::restart`: first at half the
  bitrate, which raises the keyframe's quantiser (at 2560x1440 a 6.1 MB keyframe at QP 24 became
  4.7 MB at QP 30, about 6 dB less PSNR); then, for a full-chroma stream, in the client's favourite
  4:2:0 format at its full bitrate, sent to the client as `HostMessage::StreamChanged`; after that,
  halving again down to a quarter, below which the Mac's hardware encoder drops frames instead. With no
  setting left, or when a restart fails, it asks for another keyframe each second in case the
  picture got simpler. The session never ends over it.
- A restart stops the capture, finishes the old encoder so its frames come first, and captures
  again in the new encoder's pixel format. A stopped capture passes on nothing more, not even a
  frame already arriving or a stream that failed to stop, so no frame of the old format follows. The Mac's sound has a tap of its own and plays on
  through it. The client's FFmpeg decoder follows the switch at the
  new keyframe's parameter sets, and the stats overlay names the format being sent.
- The client can ask for other video for one stream mid-session with `ClientMessage::Video`, a
  slot, formats most preferred first and a `Fit`, as in its hello. The same task that fits that
  stream's frames to the client restarts it in the first of the formats the host encodes, sized
  to the new fit and keeping the bitrate divisor it reached, and answers with `StreamChanged`, or
  with `VideoRefused` and a reason while the stream carries on at its own fit. A stream already in
  that format at that fit is left alone, and the session's other streams are untouched. Later
  fitting falls back within the new list. A stream opened later starts in the hello's formats.

## Settings

What the person chooses lives in one `settings.json` in the client's data directory, beside its
identity and paired hosts. The client owns the file (`deskstream_client::settings`): the launcher's
pages and the command line (`deskstream sound`, `deskstream microphone`, `deskstream clipboard`,
`deskstream settings`) edit it, and each session reads it as it starts, so a change applies from the next session.

- Values for every device, and per device only what differs: a nickname, the video mode, the
  format, the maximum bitrate, whether to play its sound and which displays it makes. They are keyed by the device's certificate fingerprint, so
  pairing it again at another address keeps them; forgetting it deletes them. A device that
  follows every setting keeps no entry.
- Video modes limit pixel count and frame rate. Highest quality asks
  for the sharpest format both can do, up to 3840x2160 worth of pixels. Auto limits that
  mode to 60 fps. Lowest latency asks for HEVC
  4:2:0, up to 2304x1296 worth of pixels, which Auto limits to 120 fps. An explicit rate can raise
  either to 240 fps (`control::MAX_FPS`). The host streams at the slowest of that, both displays
  and its own limit (`sizing::MAX_FPS`): 240 fps on Windows, and 120 on a Mac, whose encoder has no
  time for more. Both keep the monitor's aspect
  (3440x1440 gets 2656x1104 in Lowest latency, each side a multiple of 16). A format
  chosen in Settings replaces the mode's; the maximum bitrate and frame rate limit apply to both.
  A file from before the modes with HEVC 4:2:0 as its format loads as Lowest latency with Auto.
- The session applies the mode and format (the only format offered when one is chosen), the
  maximum bitrate (`max_bitrate`), the frame rate limit (in the fit's `max_fps`), vsync (present on the refresh instead of at once), the speaker and
  microphone (by WASAPI endpoint id, falling back to the default while the chosen one is
  missing and moving back when it returns), the sound delay (Steadier keeps 20 ms more than the
  3 ms margin queued), the stats overlay's corner and detail, the warnings, clipboard sharing,
  the lock and idle requests, the [displays to make](#displays) (`make`): none, one for each
  monitor, or a set number with the count and shape kept apart from that choice, so a device can
  choose the set number and take every device's count and shape, the windows to open at connect
  (one, one for each display, or a set number, also per device, with the number kept apart as the
  count is), and whether the session menu's
  button shows. The session writes one value itself: where its menu's button was dragged, as a
  fraction of the window, loading the file again first so nothing else changes. `--stats` and `--format` override the file for one run; a benchmark runs with the
  defaults so runs on any PC compare.
- Warnings name trouble over the picture even with the overlay hidden: frames lost on the
  network or dropped by the host (3 or more in a second), a round trip of 40 ms or more, frames
  this computer did not show (3 or more in a second), or decoding and drawing taking longer than a
  frame. Each shows for at least 3 seconds after its trouble ends.
- A file that cannot be read is an error, not silent defaults: sessions refuse to start and the
  launcher says why rather than overwriting it. The first run carries over `audio.json`'s sound
  and microphone, `launcher.json`'s stats setting and clipboard sharing from `known_hosts.json`
  (shared only if every paired device had it on), then deletes `audio.json`. Opening the paired
  devices makes the settings file first, since writing them drops their old per-device field.
- Starting at sign-in stays in Windows' Run key or the Mac's LaunchAgent, which is what each OS
  reads. The entry always passes `--background`, and the launcher then shows its window only if
  `show_window_at_sign_in` (off unless turned on) says so. It never connects at sign-in, because a
  session takes the keyboard.
- Whether to check for updates (`check_for_updates`, on unless turned off) is a general value the
  launcher reads; sessions ignore it.

## Updates

The launcher asks GitHub for the latest release at start and every 24 hours while
`check_for_updates` is on, and whenever someone presses Check now. The requests carry nothing
about the machine beyond the user agent `deskstream/<version>`. The core (`core::updates`) holds what the popup shows and an `Updater` does
the network and file work on its own threads (`updater.rs` over `deskstream-update`), so the
states and their order have unit tests with a fake updater.

- The check downloads the latest release's `SHA256SUMS.txt` and its minisign signature from
  `releases/latest/download/`, which needs no API and has no rate limit. The signature must verify
  against `crates/update/release-key.pub`, built into the app, and the sums must name exactly one
  asset for this platform, whose name gives the version. A version newer than this one by semver
  is offered; prereleases are never the latest release, so they are never offered.
- The download is hashed as it streams to a file and is used only if its SHA-256 is the signed
  one. On a Mac it is `deskstream-<version>-macos-arm64.zip`, saved beside the running copy,
  unpacked with `ditto` into `.deskstream.app-update/` and accepted only if `codesign --verify
  --deep --strict` says it meets the running bundle's designated requirement, which keeps Screen
  Recording and Accessibility granted. An ad-hoc signed copy names only its own hash there, so it
  cannot update itself. On Windows it is the portable `.exe`, saved with the sums and their
  signature in `deskstream-update` in the user's temporary folder.
- Restarting ends sessions in both directions, so the popup's button says so while one runs, and
  pressing it then allows it. They end only after the new copy is in place, the outgoing one
  through its child process and the hosted one with an ordinary close, and the restart follows once
  both are gone. The press covers the sessions of that moment. A hosted client that connects
  again meanwhile is still covered, by its fingerprint, and is disconnected again; any other new
  session holds the update until the next press.
- Installing on a Mac moves the bundle into the update folder and renames the new one into its
  place, two renames on one volume. On Windows the download is copied to `<exe>.new`, the running
  `.exe` is renamed to `<exe>.old`, which Windows allows, and `<exe>.new` takes its name.
- On Windows, when the account is denied any of that or the `DeskstreamHost` service runs that
  file, the launcher runs its own `.exe` as an administrator, `deskstream install-update <folder>`,
  behind one prompt. Any program of the user can write to that folder, so the administrator's copy
  trusts nothing in it: it verifies the signature with the key built into it, takes only a newer
  version, and checks the digest in memory before it writes those bytes to a new `<exe>.new`. It
  also restarts the service, and puts the old file and its service back if the new one does not
  start. When the prompt is declined, Windows grants no administrator's rights, or a copy with them
  is denied too, nothing changes and the popup says which.
- The launcher learns of the service's own session only when it installs: without leave to end it
  nothing is replaced and the popup asks, and with leave the command gets `--end-session`.
- The new copy starts with `--updated-from <pid>` and the same data directory, and waits up to
  30 seconds for the old one to quit before taking the single-instance lock. Every start removes
  what an update left behind: the Mac's update folder, or the download, `<exe>.old` and
  `<exe>.new`. An `<exe>.old` that only an administrator can remove goes when Windows restarts.
- A Mac copy whose account may not change its folder says that needs an administrator and points at
  the release page. One opened from the disk image or translocated by Gatekeeper is asked to move
  to Applications first.
- The signing key is the trust root: anyone with it can make every installed copy fetch their
  build, though a Mac still refuses one signed by another certificate. Losing it means installed
  copies can no longer update, so a new key ships only with a release signed by the old one.

## Session menu

A button over the picture opens a panel of the session's controls (`deskstream_client::menu`). The
menu's state, layout and what pointer and keys do to it are shared code with unit tests; each
window routes its events there before the host's, and the render thread paints the button and
panel into one more bitmap over the picture only when what they show changes.

- The button rests at 30% opacity and fades to full within 96 units of the pointer, over 120 ms
  (at once when the system asks for less motion: Windows' animation effects off, or Reduce motion
  on the Mac). The fade wakes the render thread every 16 ms while it runs, and nothing else does
  while the button is still.
- A click on the button or Ctrl+Alt+Shift+Space opens the panel: below the button, above it near
  the window's bottom, and over it when neither side has room. With the button turned off in the
  settings only the shortcut opens it, and the button shows while the panel is open. A press that
  moves 4 units drags the button instead, and its place is saved on release.
- Nothing the button or the open panel takes reaches the host, and opening the panel releases what
  the host holds, as losing focus does. Keys held as the panel opens or closes stay on the client
  until they are let go, and a release of a mouse button the host holds always reaches it.
- The panel names the device and the stream, then a dropdown of the displays, the video choice,
  the toggles and Disconnect. The dropdown's field shows the display shown and its place among
  them; it unrolls its list inline, with New last on the Windows client when the host makes
  displays, and the panel keeps its place as it grows. On the Windows client a display no window
  shows has a window icon at its row's end while a window may open, and one the host made for
  this client a trash icon, which sends `ClientMessage::Remove`: 24 by 24 each, a column per
  kind, reached with Left and Right from the row. Esc closes the list before the panel. Toggles
  do what their shortcuts do; a display or video choice and
  Disconnect close the panel.
- The video choice sends `ClientMessage::Video` for each window's stream, and for each window
  opened after, with the formats and the fit for that window's monitor this client asks for in
  that mode, and is offered only when the two modes ask for different video on this machine. The
  choice marked is the one whose first format, size and rate the stream has, the one asked for
  last when both fit, so it shows the stream as it is after a refusal or a fallback. The host
  tries the formats in order and stops without a restart at the one the stream has at the fit it
  has, saying why any before it failed. A refusal of the video, or of a display, shows as a notice
  over the picture.
- Known gap: the panel is a bitmap, so it has no UI Automation or NSAccessibility tree and screen
  readers do not see it. Every item has a shortcut except the displays by name and the video
  choice.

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
decode, refresh wait and draw+present. Decoding returns once the GPU has the work, so GPU decode
time still running shows up in draw+present. The separate `present_call` histogram measures the part
of draw+present spent acquiring a drawable with Metal's `nextDrawable` or calling DXGI
`Present`. It includes only frames that were presented.

The total runs from the host's screen showing the frame to `Present` returning on the PC. DXGI's
frame statistics then say when the PC's display started showing each present: the display stage
runs from `Present` returning to that vblank, and glass to glass from the host's screen to the PC's.
Only presents that were still the newest on screen when the client next asked get those two, so
they have fewer samples. The same statistics give the display's refresh rate. On a Mac the total
ends when the drawable is presented, and each drawable's `presentedTime` says when it reached the
screen; a drawable replaced before it showed has none. A MacBook's built-in display gave a time
for nearly every drawable, but the BetterDisplay virtual displays tested never gave one, so exact
glass to glass needs the window on a physical display. Until any drawable has a time, the client
estimates the time as the first refresh of the window's display after the GPU finished the
drawable, from the command buffer's `GPUEndTime` and a display link on the window's view. That can
be a refresh early or late, so the overlay and the summary mark the display and glass-to-glass
stages with `*` and a note, and the JSON gives them `"estimated": true`. The first reported time
replaces the estimates for the rest of the session. It also stops the display link, unless VSync is
on and needs it to time each picture.

The report also says when each step of connecting finished, from the start: the handshake, the
decoders listed, the host accepting (after its capture starts), the GPU device, that device prepared
(what it decodes measured and, on a Mac, its shaders compiled), the renderer (the window with its
swap chain or layers, and the decoder), the first frame's last byte, the first picture presented and
the first of the host's sound reaching the speaker. The device thread makes and prepares the device
while the client connects, and the window waits for the host to accept, so a refused session never
shows one.
The host logs QUIC's round trip, congestion window and losses when each session ends.

Sound's latency runs from the capture time the tap gives a packet's first sample to when
WASAPI says that sample reaches the speaker, from the same related clocks. The overlay shows its
average over the last half second; the summary gives its percentiles. `probe record --sound` takes
the same sound on Linux without a device and measures to the moment its samples are taken, and
says how long packets took from capture to arrival, which separates the Mac and the network from
the playout. The microphone's latency runs from the capture time WASAPI gives a block to when
Core Audio says the sample reaches BlackHole; the host logs it when a session ends.

## Keys

Keys travel by physical position as USB HID keyboard usages (`deskstream-proto::keys`). The client
maps Windows scan codes to usages; the host maps usages to macOS virtual key codes and posts
modifier keys as flag changes with the combined modifier state on every event. The Mac's keyboard
layout decides what each key types. The Windows key is Command, Alt is Option.

A client keyboard and a host of different systems can trade Command and Control
(`keymap::for_host`), each side for its own, when the client's `input.swap_command_control`
setting or the device's override asks. Each client's default is what it always did: off on
Windows, on on the Mac, where the settings file is the Mac's own. The session reads the setting
once as it starts, so a key's release goes out the same way as its press; a change applies from
the next session.

The client takes keys through a low-level keyboard hook, so Windows' own shortcuts reach the Mac,
and only while its window is in the foreground. The launcher runs each session as its own
`deskstream.exe`: on a thread of the launcher's process, the hook was never called once the
session's window was in front, so no key reached the Mac. The launcher passes the foreground on to
the session, which reports how it ended as one line of JSON (`connect --report`), and a job ends
the session when the launcher ends.

The Windows host maps usages back to scan codes (`keys::windows_scancode`) and injects them with
`SendInput`, so the PC's layout decides what each key types. The Mac client maps macOS virtual
key codes to usages (`keys::usage_from_mac_keycode`), and modifier flag changes to the side's key.
To a Windows host it sends Command as Ctrl, so Command+C copies on the PC, Control as the Windows
key and Option as Alt, unless the swap is off; a Mac host gets every key where it is.

The client's own shortcuts are Ctrl+Alt+Shift with a key, Control+Option+Shift on a Mac keyboard,
recognized by the keys pressed before any swap of Command and Control. Ctrl+Alt+Shift with C, V or X
stays free for the clipboard.

## Coordinates

Pointer positions are normalized to `0..=65535` across the display shown, so the client needs
neither the host's point size nor its scale factor. The host maps them to the display's bounds in
points. The Windows host maps them to the display's rectangle on the virtual desktop, in
`SendInput`'s absolute coordinates. After a switch they map onto the new display.

## Platform notes

- macOS ties Screen Recording and Accessibility permission to the app's signature. The host is a
  signed `.app` bundle with a stable identity, so permission survives rebuilds.
- The client decodes with FFmpeg's HEVC and H.264 decoders on D3D11VA, from `avcodec-63.dll` and
  `avutil-61.dll` beside the executables. It loads them at run time, so the executables start
  without them and say what is missing. Upstream FFmpeg drives only HEVC Main and Main 10 through
  DXVA; the first patch in `tools/ffmpeg/` adds the range-extension (4:4:4) profiles, and
  `tools/build-ffmpeg.sh` applies both before building. `tools/cross.sh windows` builds FFmpeg with the
  same cross toolchain as the client.
- The M5 Pro's 8-bit 4:4:4 encoder (`HEVC_Main444_AutoLevel`) stays off. It keeps 4:4:4 only when
  fed 8-bit 4:4:4 pictures, which ScreenCaptureKit cannot capture, and fed full-range 8-bit 4:4:4
  (`444f`) at 2560x1440 it hung the hardware encoder until macOS 26.7.3 panicked (a DART fault in
  `dart-ave0`), three times. Turn it on only after testing it on a Mac whose work is saved, at
  every size a session uses.
- VideoToolbox answers every question about the low-latency encoder's profiles in a process for
  the codec of the first one asked or opened, whatever codec a later one names, so asking for
  HEVC and then H.264 listed HEVC's profiles twice and the host never offered H.264. The host
  asks about the hardware encoder without low latency, which answers for each codec; the lists
  differ only in H.264's 4:2:2 and 4:4:4 profiles, which low latency lacks, and an encoder opens
  without low latency when it is not offered.
- The first low-latency encoder a process opens takes 150 to 200 ms on an M5 Pro, while macOS
  loads it. So the host opens and drops a 640x360 HEVC 4:2:0 one on a thread of its own as it
  starts, and the first session's then takes about 4 ms for HEVC and 12 ms for H.264. That needs
  no permission and encodes no picture. A session that starts before it is done waits only for
  what is left.

## The Windows host

- Capture is DXGI Desktop Duplication of the display shown, the primary one unless the client
  asks for another, in BGRA, rather than
  Windows.Graphics.Capture: it gives each frame's pointer shape and position separately, which
  is the local cursor DeskStream already sends; each frame's `LastPresentTime`, the same "behind
  the host's screen" timing the Mac sends; no capture border or consent prompt; and, run as
  SYSTEM, the UAC and sign-in screens, which the service needs. The process is per-monitor DPI
  aware, or Windows would duplicate a scaled picture.
- The Windows host saves successful NVENC probes in `encoding.json` in its data directory.
  On startup it checks the DXGI adapter and driver before reusing the formats. If opening a
  cached format fails, it probes again and updates the formats for future sessions.
- One GPU copy moves each frame out of the duplication's surface, which must be released before the
  next, into the encoder's frame pool: a plain copy at the same size, else the D3D11 video processor
  scales it. The encoder is FFmpeg's `hevc_nvenc` or `h264_nvenc` on those D3D11 textures (preset
  p1, ultra-low-latency tuning, the bitrate capped with a one-frame buffer, no B-frames, keyframes
  only on request). FFmpeg applies a changed bitrate to the running encoder with a keyframe, no
  larger than any other frame. A lower one needs it: at a quarter of the bitrate NVENC still made
  about half without. A higher one does not, and the second patch in `tools/ffmpeg/` leaves it out.
  HEVC runs at constant bitrate; H.264 at capped variable bitrate, because in constant bitrate NVENC
  pads every H.264 frame with filler data up to the bitrate (87% of a live desktop stream), which
  FFmpeg's setting does not stop. On the RTX 4090 a 2560x1440 HEVC 4:4:4 10-bit frame encodes in
  about 3.8 ms, and opening the encoder takes about 30 ms.
- Hosting needs an NVIDIA GPU because NVENC is the only encoder the Windows host has: the FFmpeg
  build carries `hevc_nvenc` and `h264_nvenc` alone, against nv-codec-headers 13.0, whose NVENC
  API needs driver 570 or later. NVENC encodes all four formats, 4:4:4 10-bit included, straight
  from the D3D11 textures the capture already holds. Nothing else in the host is NVIDIA's: another GPU needs only an encoder
  behind the same probe (AMD's AMF, Intel's Quick Sync, or x264 on the CPU as the Mac uses above
  4K60), which offers the formats that encoder supports, and a client is refused only when none
  of them is one it decodes.
- Desktop Duplication hands over a picture each time the screen changes, at the display's refresh
  rate or below it. A picture goes as soon as it comes, unless it comes within 0.85 of the
  session's frame interval of the last one sent. A screen up to 18% faster than the session then
  waits for nothing, and a much faster one sends at most 18% more often, at up to 18% over the
  bitrate; each frame's budget, which sets its time on the network, stays the same. Keeping to
  the session's rate exactly means holding pictures back, whether to a full interval from the last
  send or to a schedule advancing an interval at a time. Against a 60 fps session, modelled:

  | Gap between pictures | 64 Hz animation on a 540 Hz display: wait p50 / p95 | 540 fps game: sent |
  | --- | --- | --- |
  | a full interval, or a schedule | 7.4 / 14.8 ms | 60 fps |
  | 0.95 | 7.5 / 14.4 ms | 63 fps |
  | 0.90 | 0.19 / 0.37 ms | 67 fps |
  | 0.85 | 0 / 0 | 71 fps |
  | 0.75 | 0 / 0 | 80 fps |

  A PC whose primary display is a virtual one, as Parsec's adapter at 2560x1440 and 540 Hz stays
  after Parsec closes, streams that display rather than a monitor.
- Sessions start only while a display is attached to the session the host runs in. Started over
  SSH (session 0) the host pairs and answers presence, lists no displays, then refuses sessions,
  saying Windows lists no primary display.
- A session's stream needs a D3D11 device on the GPU of the display it shows, and starts far sooner
  on one already in use (`Devices`): a process's only device on a GPU loads the driver again, and
  NVENC sets up anew on each device. So a switch to a display on the same GPU keeps the device, and
  a session that takes over from another starts on that one's (`HostPlatform::hand_over`). On an
  RTX 4090 in a PC busy with other work, from the start to an encoder's first packet and
  without a capture, the medians of two runs were 26 and 19 ms for a switch rather than 68 and 65, and 26 and 21 ms for a takeover
  rather than 280 and 189.
  - Streams running at once would each need a device of their own. On a shared one they slow
    each other down: in a benchmark that scaled and encoded four 3840x2160 test
    pictures at 60 fps to 2560x1440, the 95th percentile of the time a frame took rose from 5.2 to 8.7 ms in HEVC 4:2:0 and
    from 7.6 to 13.1 ms in HEVC 4:4:4 10-bit. The host streams one display, so none share.
  - A capture waiting for a still display to change keeps the device's lock for up to 50 ms at a
    time, and opening an encoder makes many calls that need it. So the capture leaves the device
    alone while its stream's next encoder opens (`Device::reserve`). Without that, a switch away
    from a still display took a median of 573 ms from the ask to the new display's first keyframe
    on that PC, and with it 73 ms.
  - Windows lets a process duplicate a display only once at a time, on whichever device. So a
    capture always stops before the next one starts.
  - Nothing holds a device while no session is open or starting, since even an idle one can keep a
    laptop's GPU awake. So the first session, and any that starts after the last one ended, makes its
    own.
  - Making it as soon as the client is known would gain nothing. A client sends its certificate and
    its request together, so the host reads the request within a millisecond or so of knowing who
    asks, at a round trip of 1 ms as at 50 ms.
  - A driver update or reset leaves a device unusable, and may give the GPU another identifier. A
    device is checked for both before another stream uses it, and a new one is made if either
    changed. A display on another GPU gets a device there.
- `deskstream host` on Windows (and in-app hosting inside `deskstream.exe`) takes control commands
  through the named pipe `\\.\pipe\deskstream-host-<user SID>`, which that user owns (or
  `NT AUTHORITY\SYSTEM` owns when running as the Windows Service), whose protected DACL grants
  access only to that user (and `SYSTEM` in service mode), and which refuses remote clients. Any
  account may make a pipe of a free name, so the commands, and a host finding its name taken, use a
  pipe only when that user or `SYSTEM` owns it, and open it at identification level so its server
  cannot act as them. Its paired-client store lives in the user's
  `%APPDATA%\zanotra\deskstream\data\host`, sharing the single device identity in
  `%APPDATA%\zanotra\deskstream\data\`.
- Input from the network cannot reach the secure desktop (UAC prompts, the lock and sign-in
  screens) or windows of elevated programs (UIPI) while the host runs as a normal user: Windows
  drops those events, and the host logs the ones `SendInput` refuses at debug level. Installing the
  `DeskstreamHost` Windows Service (`deskstream host service install`, run as Administrator) lifts
  both:
  - Because Windows isolates services in Session 0 where DXGI Desktop Duplication cannot capture an
    interactive display, `DeskstreamHost` runs as a lightweight `NT AUTHORITY\SYSTEM` supervisor in
    Session 0 (`deskstream host service run`). It watches the active physical console session via
    `WTSGetActiveConsoleSessionId` and `SERVICE_CONTROL_SESSIONCHANGE`, duplicates its `SYSTEM`
    primary token with `SetTokenInformation(TokenSessionId)` for that console session, and spawns
    `deskstream host --service-worker` on `winsta0\default` via `CreateProcessAsUserW`.
  - The worker is bound to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` job object before resuming so it
    cannot outlive the supervisor, and shuts down cleanly when the supervisor signals a SYSTEM-only
    `Global\` event (on `SERVICE_CONTROL_STOP`, `SERVICE_CONTROL_SHUTDOWN`, or a console session
    change such as Fast User Switching).
  - Inside the active session, the capture thread and the dedicated input thread each hold a
    `ThreadDesktop` wrapper around `OpenInputDesktop` + `SetThreadDesktop`. On startup, on
    `DXGI_ERROR_ACCESS_LOST`, on `SendInput` refusal, and on desktop-change notifications shared
    from capture to input, both threads switch seamlessly between `Default` and `Winlogon` and
    restore/close their desktop handles cleanly on exit.
  - At install time, `deskstream host service install` records `--data-dir` pointing to the
    installing user's data folder and `--owner-sid` pointing to that user's SID in the SCM command
    line, so the `SYSTEM` service shares the same `identity.pem` and `paired-clients.json` as the
    desktop app and lets that user control it through `deskstream host status`, `pair`, `unpair`,
    and `clipboard`. When `DeskstreamHost` is active, in-app hosting and foreground
    `deskstream host` detect the running service through SCM before binding and report a clear
    conflict message instead of failing on the UDP port or pipe.

## The Mac client

- VideoToolbox decodes each access unit as it arrives, synchronously and in hardware only, after
  turning Annex B into length-prefixed units and parameter sets into a format description. A
  keyframe whose parameter sets differ remakes the session. Left to choose, the decoder outputs
  Apple's lossless-compressed layouts (`&8v0`, `&xv4`), which Metal cannot sample plane by plane,
  so the client asks for the uncompressed two-plane format of the stream's chroma and bit depth
  (`420v`, `x420`, `444v`, `x444`, or their full-range forms).
- The offer comes from asking VideoToolbox about real streams: it answers per stream, not per
  codec, so the client keeps the parameter sets NVENC wrote at the start of each format. 8-bit
  4:4:4 is never offered; see the encoder's note under [Platform notes](#platform-notes).
- Metal samples the pixel buffer's planes in place through a `CVMetalTextureCache` and converts to
  RGB with the matrix and range the buffer's attachments give, scaled into a `CAMetalLayer`
  letterboxed on black. It presents as soon as drawn unless VSync is enabled. On the PC's
  1080p test streams this matches the PC client's conversion or does better on every format.
- The window takes Command shortcuts through a local event monitor, which also catches key
  releases AppKit drops while Command is held. With Accessibility granted, a session event tap
  takes the keyboard first while the window is in front, so Command+Tab and Command+Space reach
  the host; without it those stay the Mac's and the client says so.
- The host's pointer is the window's cursor, made from the host's image at the video's scale.
- Switching the host's display keeps the window where and how big it is; the new display is
  letterboxed in it, as a resize would.
- Scrolling on the host: macOS speeds a mouse's wheel up before apps see it, but not events a
  program posts. A Windows client sends its wheel as it turned and says so with `raw-wheel`
  (`CAPABILITY_RAW_WHEEL`) in its hello, so the Mac host does it (`crates/host/src/scroll.rs`): a
  slow notch goes 40 to 120 points by the Mac's mouse scroll speed, 65 at its default, and up to
  four times that in a fast spin. Parts of a notch, as touchpads send, are never sped up. Without
  the capability, as from a Mac, which has sped its scrolling up itself, a notch is always
  `POINTS_PER_NOTCH` points.
- Scrolling on the client: a trackpad's or Magic Mouse's precise points become wheel notches at
  `POINTS_PER_NOTCH` points each, with the remainder carried; a wheel's lines are a notch each.
- `tools/install-mac.sh` builds the unified `deskstream.app` (`com.zanotra.deskstream`), signed
  with a persistent self-signed certificate so that macOS keeps its Screen Recording, Local
  Network, Accessibility and Microphone permissions across rebuilds. Its client settings and
  known hosts live in `~/Library/Application Support/com.zanotra.deskstream/client`, while host
  pairings and the single shared device identity live in
  `~/Library/Application Support/com.zanotra.deskstream/`.
