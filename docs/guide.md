# Using DeskStream

[Mac installation](#install-on-a-mac) · [Windows installation](#get-the-app-on-windows) · [Updates](#updates) · [Pairing](#pair-and-connect) · [Shortcuts](#keyboard-shortcuts) · [Displays](#displays) · [Settings](#settings) · [Sound](#sound) · [Microphone](#microphone) · [Clipboard and files](#clipboard) · [Latency](#measure-latency) · [Unpairing](#manage-pairings) · [Windows hosting](#host-on-windows-and-connect-from-a-mac)

Both apps can connect and host. The examples use a Windows PC to control a Mac unless specified. For a first connection, follow the [quick start](../README.md#get-started).

## Install on a Mac

Needs macOS 14.2 or later.

From [GitHub Releases](https://github.com/zanotra/deskstream/releases/latest), download `deskstream-<version>-macos-arm64.dmg`, open it, and drag
`deskstream.app` to `Applications`.

macOS stops the first launch because the app is not signed by Apple; [First launch](../README.md#first-launch)
shows how to open it.

To build from a checkout, install Rust (`rustup`), the Xcode command line tools and CMake
(`brew install cmake`), which builds the Opus codec. Each fresh Mac build directory downloads a
pinned copy of x264. The build verifies it and links it into the app. The packaged
app needs no separate codec install. In Terminal:

```sh
tools/install-mac.sh
open ~/Applications/deskstream.app
```

This replaces the copy in `~/Applications` and can stop it if it is running.
The script builds `deskstream.app`, signs it with a certificate kept in a keychain of its own and
installs it in `~/Applications` (removing any legacy `deskstream Host.app` in the same folder). It
asks for that keychain's password on every install and never stores it. Signing with the same
certificate each time keeps macOS's permissions across rebuilds.

To build a signed drag-to-Applications `.dmg` instead (without touching an existing install):

```sh
tools/package-mac.sh
```

That writes `dist/deskstream-<version>-macos-arm64.dmg` using the same signing keychain, and the
`.zip` of the app that [updates](#updates) install from.

An install from before DeskStream was renamed from macstream keeps its pairings: the first start
moves the old data folder to the new name's, and existing paired hosts keep hosting enabled.

On first launch, DeskStream asks whether to connect only or share this Mac too. Choosing to share
walks through Screen & System Audio Recording and Accessibility with live status checks and
direct System Settings links, resuming automatically if macOS restarts the app for Screen
Recording.

## Get the app on Windows

Windows ships as a single standalone portable `deskstream.exe` with no installer: drop
`deskstream.exe` anywhere and run it. It includes the tray icon, the device window, optional
in-app hosting, and all CLI subcommands (`connect`, `pair`, `bench`, `host`).

SmartScreen or Smart App Control may stop the first launch because `deskstream.exe` is not signed;
[First launch](../README.md#first-launch) shows how to run it.

Download `deskstream-<version>-windows-x86_64.exe` from [GitHub Releases](https://github.com/zanotra/deskstream/releases/latest) (or the
`deskstream-windows` artifact of the latest CI run), or cross-build it on Linux:

```sh
tools/cross.sh windows build --release -p deskstream-launcher -p deskstream-ffmpeg
```

The cross build writes the standalone `deskstream.exe` to
`target/x86_64-pc-windows-msvc/release/deskstream.exe`. It builds FFmpeg from source the first
time, which takes a few minutes.

`deskstream.exe` bundles FFmpeg's video codecs (`avcodec-63.dll` and `avutil-61.dll`) and their
license texts (`FFmpeg-COPYING.LGPLv2.1.txt` and `nv-codec-headers-LICENSE.txt`), extracting them
once into `%LOCALAPPDATA%\zanotra\deskstream\cache\ffmpeg\` on first use. To use your own FFmpeg
build instead, place `avcodec-63.dll` and `avutil-61.dll` beside `deskstream.exe`; adjacent DLLs
always take precedence over the bundled ones.

## Updates

DeskStream asks GitHub for a newer release when it starts and once a day after that. When one is
out, an arrow in a circle appears left of the version at the bottom of the window. Click it for
the new version's notes and **Update**, which downloads it, checks it and restarts DeskStream into
it. **Check now** under **Settings > General** asks straight away, and **Check for updates** there
turns the daily check off. Each check fetches the latest release's `SHA256SUMS.txt` and its
signature from GitHub and sends nothing else.

An update installs only when the release key signed its checksums, and on a Mac only when the new
app is signed by the same certificate as the one running, which also keeps its Screen Recording
and Accessibility permissions.

Updating restarts DeskStream, which ends a session in either direction. While one runs, the button
says **End and update**. The session goes on during the download and ends once the new
version is in place, so an update that fails before that leaves it running. You can update a device you are
controlling this way too: connect to it again once it has restarted. A session that starts after
you press **Update** holds the restart back until you press the button again.

DeskStream updates itself where it is. On Windows it asks for an administrator when your account
cannot add files to its folder, such as `C:\` or `C:\Program Files`, or when the `DeskstreamHost`
Windows Service runs the copy being updated and has to restart on the new version. Declining keeps
the old version, and the popup says that the update needs an administrator. That prompt cannot be
seen or answered from another device unless the service hosts the session, so keep a copy you update
from afar in a folder of your own. On a Mac your account must be able to write to the app's folder,
or the popup says that needs an administrator. A copy opened straight from the disk image or from
Downloads asks to be moved to Applications first.

## Pair and connect

Pair only computers you trust. A connected peer can control the desktop.
If you don’t want to share your current clipboard, turn off **Settings > Clipboard and files** before connecting.

1. On the device you want to connect to, open **Host** (from the start flow, the header status
   pill, Settings > Host, or the tray/menu bar) and turn **Allow connections to this device** on.
   Choose **Pair a device** to show a six-digit PIN for two minutes beside the device's LAN
   address.
2. On the connecting device, open `deskstream`, choose **Pair a device**, and enter that address
   and PIN.
3. The device appears in the list, with its round trip once it answers. Select it and choose
   **Connect**; that works while DeskStream is still checking it too.

Closing the window keeps DeskStream in the tray or menu bar, where a click opens it again and the
menu connects to any device that answers or opens pairing. Settings can make closing quit instead
when hosting is off.

From a terminal:

1. On the host, open pairing in the app or run
   `~/Applications/deskstream.app/Contents/MacOS/deskstream host pair` (or
   `deskstream.exe host pair` on Windows).
2. On the client, within two minutes: `deskstream pair <address> <PIN>`, for example
   `deskstream pair 192.168.1.20 740 938`.
3. Then `deskstream connect <address>`, or the host's name.

Pairing is two-way and pins each side's certificate, so a later connection to anything else fails.
Pairing once from either side records both directions: if hosting is currently turned off on the
other device, it appears as offline until hosting is switched on, and can then be connected to
without pairing a second time. Three wrong PINs close the pairing window.

A paired device that switches between Wi-Fi and Ethernet, or gets a new address from the router, is
found again without pairing it once more, as long as **Allow connections to this device** is on in
the app on both computers. Hosting through the Windows service does not count. To look for a device
straight away, select it and choose **Check again**.

## Keyboard shortcuts

On a Mac keyboard use Control+Option+Shift in place of Ctrl+Alt+Shift.

| Keys | Does |
| --- | --- |
| Ctrl+Alt+Shift+Enter | Toggle fullscreen |
| Ctrl+Alt+Shift+Q | Disconnect |
| Ctrl+Alt+Shift+S | Show or hide the stats overlay |
| Ctrl+Alt+Shift+M | Mute or unmute the Mac's sound |
| Ctrl+Alt+Shift+N | Mute or unmute this PC's microphone |
| Ctrl+Alt+Shift+C | Share the clipboard in this session, or stop |
| Ctrl+Alt+Shift+V | Send the files copied in Explorer to the Mac |
| Ctrl+Alt+Shift+X | Stop sending files |
| Ctrl+Alt+Shift+D | Show the Mac's next display |
| Ctrl+Alt+Shift+1 to 9 | Show the Mac's display with that number |
| Ctrl+Alt+Shift+0 | Show a display the Mac makes for the session, sized to this monitor |
| Ctrl+Alt+Shift+W | Open the Mac's next display that no window shows in a new window |
| Ctrl+Alt+Shift+Space | Open or close the session menu |

The small button at the top of the session window, faint until the pointer comes near, opens the
session menu: a list of the Mac's displays with a New one it makes for the session, Highest quality
or Lowest latency, fullscreen, the stats overlay, sound, the microphone, the clipboard and
Disconnect. Each toggle names its shortcut's key. Drag the button to move it; it stays there in
later sessions. While the menu is open, clicks and keys go to it, not the Mac: the arrow keys move
between its items, Enter or Space chooses one, and Esc closes the display list, then the menu.
Changing the video restarts the Mac's stream in the other mode's format, size and frame rate. Screen readers do not see the menu
yet.

The Windows key acts as Command and Alt as Option. With Swap Command and Control on, under
Keyboard in Settings, Ctrl acts as Command instead, so Ctrl+C copies on the Mac, and the Windows
key as Control. The shortcuts above stay on Ctrl+Alt+Shift either way. While the window is in
front it captures system shortcuts such as Alt+Tab, so they reach the Mac.

On a Mac host, the pointer changes shape and web links react to hover only over the app in
front: macOS sends hover to the active app alone. Over a window of another app the pointer stays an
arrow and nothing highlights; a click in that window brings its app to the front, and hover follows
from then on.

## Displays

Sessions show the Mac's main display. `deskstream displays <mac>` lists them all, numbered from 1
left to right as the Mac arranges them, and `deskstream connect <mac> --display <number or name>`
starts on another one (`bench` takes `--display` too). Within a session, Ctrl+Alt+Shift+D moves to the next display and
Ctrl+Alt+Shift+1 to 9 to the one with that number; the stats overlay names the display shown.
A window never moves to a display another window shows: Ctrl+Alt+Shift+D skips those, and a
number or session menu row naming one says it already has a window.
Virtual displays, from BetterDisplay for example, count like any other.

The Mac can also make a display for the session alone, which goes when the session ends:
`--display virtual` makes one with as many points as the PC's monitor has pixels, at its refresh
rate and two pixels per point, and `--display virtual=1920x1080@120` (add `,hidpi` for two pixels
per point) one of that shape. Ctrl+Alt+Shift+0 asks for the monitor-sized one mid-session. Made
displays are numbered after the Mac's own, so Ctrl+Alt+Shift+D and the numbers reach them too, and
they stay until the session ends. Settings > Displays can have the Mac make them as each session
starts: one for each of this PC's monitors, at its size and refresh rate, or a set number of up
to 8 of one size; the session opens on the one for the monitor its window opens on, and the Mac
makes the others, about one a second, once that shows. A Windows host
cannot make displays; the session then shows its own and says so once.

With **Keep made displays** on under Settings > Host on the Mac (or
`deskstream host keep-displays on`), made displays stay when a session ends, until removed or
DeskStream quits, and the host makes them again when it next starts. A session that asks for
displays as it starts takes kept ones of the same shape first. For a new size or refresh rate it
replaces ones kept for the same PC that it has no use for, rather than adding more. Asking for
fewer displays leaves the rest there until you remove them. Removing the display a session shows
moves the session to the Mac's main display.

Up to 4 of the Mac's displays show at once, each in its own window on the PC. They share what
the Mac can capture: when together they would pass one 4K display at 60 fps, each runs at the
same lower frame rate, down to 30 fps, and a window that would take them below that does not
open. Ctrl+Alt+Shift+W opens the next display no window shows, and the window icon beside a
display in the session menu opens that one. Windows at connect in Settings > Displays opens
more as the session starts, with or without made displays: One for each display, or a set number
from 2 to 4 counting the first window. They show the displays made as the session starts, each as
the Mac makes it, then the Mac's others in its order. Closing the first window ends the session;
closing another closes only its display's stream. The trash icon beside a display the Mac made for this PC, kept ones included,
removes it: the first window moves to the Mac's main display, and another window showing it
closes.

DeskStream remembers where you leave each window, for each device. The first time, the session
opens full screen on this computer's main monitor and any other window on top of it, at 1280x720.
Drag that where you want it, and make it full screen there if you like: the next session opens
each window on the monitor you left it on, full screen or not as it was. While a monitor is not
connected, its window opens as the first time, and goes back once the monitor is there again.
A window moved to another monitor changes to a picture that fits that one.

## Settings

This guide follows the main branch. Release builds may have different labels or fewer options.

The gear in the launcher's title bar opens Settings, in sections:

- General: start at sign-in, and whether that shows the window or waits in the tray or menu bar
  (the default), what closing the window does, light or dark or following the OS,
  whether starting the app connects to the device used last once it answers (starting it
  again while it waits in the tray counts; starting at sign-in and opening it from the tray do
  not), and whether to [check for updates](#updates) daily, with Check now beside the version.
- Host: turn hosting on or off on this computer, copy this computer's LAN address, generate a
  6-digit pairing PIN, manage paired devices (clipboard sharing and unpair), set the advertised
  device name, UDP port and maximum bitrate, and on macOS keep made displays and review permissions.
- Video offers Highest quality for sharp text up to 4K or Lowest latency for faster motion
  up to 1296p. You can set a format, bitrate and frame rate limit. VSync synchronizes
  presentation to the display to prevent tearing.
- Sound: the device's sound and the speaker it plays on, this PC's microphone and which one, and
  Steadier sound, 20 ms later, for Wi-Fi.
- Keyboard: swap Command and Control, so Ctrl acts as Command on a Mac and the Windows key as
  Control. The swap defaults to on for Mac clients and off for Windows clients. It only
  applies when the two computers use different operating systems.
- Session: lock the device when a session ends (a Mac host does; a Windows host not yet), end
  a session after 15 minutes to an hour without input, and whether the session menu's button
  shows (Ctrl+Alt+Shift+Space opens the menu either way).
- Displays: none, one for each monitor or a set number of [displays the Mac makes](#displays) as
  each session starts.
- Stats overlay: show it at the start of each session, its corner, Compact or Full, and warnings
  over the picture when the network or this PC is in trouble, even with the overlay hidden.
- Clipboard and files: whether sessions share the [clipboard](#clipboard).

The sliders button on a device's card gives it a nickname and a video mode, format, maximum
bitrate, sound, Command and Control swap or made displays of its own; the card then says what differs, and the arrow beside a setting puts it back. Changes
apply from the next session. Forgetting a device forgets its own settings too.

Everything lives in one `settings.json` beside the client's identity, which Open settings file
opens. `deskstream settings` prints where it is and every value, defaults included.

### 4K at 120 Hz

In **Settings → Video**, choose **Highest quality** and set **Frame rate limit** to
**120**. For a **Mac host**, set **Format** to **H.264 4:2:0**. Connect again.

Both displays need to run at 3840×2160 and 120 Hz or higher for full 4K120.
A virtual display on the host also needs a matching size and refresh rate. Check
the stats overlay during motion. A still desktop sends few frames.

The Mac uses the CPU for H.264 above 60 fps when the stream exceeds the pixel
rate of 4K60. That uses more power and can soften fine coloured text. Automatic
bitrate tops out at 200 Mbps on this path. See the [Mac measurements](benchmarks.md#mac-4k120-encoding).

For sharper text or lower CPU use, leave **Format** and **Frame rate limit** on
**Auto**. Highest quality then requests up to 60 fps. With HEVC, the M5 Pro took
about 15 ms to encode a 4K frame, exceeding the 8.33 ms interval at 120 Hz.
**Lowest latency** keeps hardware encoding with Auto format and requests up to
2304×1296 at 120 fps. Both modes preserve the monitor's aspect ratio.
For example, a 3440×1440 monitor gets up to 2656×1104 in Lowest latency. When scaling
down, the Mac's hardware encoder can save about 2 ms with both dimensions divisible by 16.

Opening more windows can lower the frame rate. A USB 2.0 Ethernet adapter can
bottleneck even a busy 4K60 stream at 200 Mbps. On a slower link, try
a lower bitrate. If motion still stutters, try 60 fps.
Start with VSync off for low latency and turn it on if you see tearing.

### Above 120 fps

With a **Windows host**, set **Frame rate limit** to **144** or **240**. Both displays need to
refresh at least that often. A Mac host stops at 120. More frames take more of the network: Auto
bitrate asks for up to 212 Mbps at 2560×1440 and 144 fps in Highest quality, and 354 Mbps at 240.

The host aims for the limit and can run a few frames over it. In a test at 2560×1440 in Highest
quality, a PC with an RTX 4090 that was also busy with other work sent 148 fps at the 144 setting
and about 190 at the 240 one.

## Sound

Sessions play the device's sound on the output chosen in Settings, or by default on the PC's
default output device, following Windows when it switches devices. The Mac's own sound keeps playing too; turn the Mac's volume down if it is in
the same room. The first session with sound asks to let DeskStream record the system's audio;
allow it once. Refused, sessions get silence, and the host's log says so when the session ends.
To change it later, see "System Audio Recording Only" under Screen & System Audio Recording.

`deskstream sound off` turns sound off for the sessions after it, as Settings does, and
`deskstream sound on` turns it back on; `deskstream sound` says which it is. Ctrl+Alt+Shift+M mutes only the open session, and
the Mac stops sending while it is muted.

## Microphone

Sessions can send the PC's microphone to the Mac, where any app can record it by choosing
BlackHole 2ch as its microphone. It is off until turned on in Settings or with
`deskstream microphone on`; `deskstream microphone off` turns it off again and `deskstream
microphone` says which it is. Ctrl+Alt+Shift+N mutes it
in the open session.

The Mac needs [BlackHole 2ch](https://existential.audio/blackhole/), a free virtual audio device,
installed once with an administrator's password: `brew install blackhole-2ch`. The next session
finds it. In a call, use headphones on the PC unless the call app cancels echo, since the PC's
speakers reach its microphone.

## Clipboard

Sessions share the clipboard: copy on the Mac and paste on the PC, or the other way round. Plain
text, rich text (HTML and RTF, from browsers, Word, Pages or TextEdit) and images, such as
screenshots, go across. Files and folders copied in Finder paste in Explorer, crossing as the
paste reads them, while the session lasts. Files pasted this way carry no Mark of the Web, so
Windows does not warn before opening them as it does for downloads.

To send files and folders from the PC to the Mac, drop them on the session window, or copy them
in Explorer and press Ctrl+Alt+Shift+V. They land in `Downloads/deskstream` on the Mac, marked as
downloaded, and go on the Mac's clipboard, so Cmd+V in Finder puts them where you want. The
session window shows how far they got; Ctrl+Alt+Shift+X cancels, as does Cancel Receiving Files
in the Mac's menu bar item. A send cut off by a lost connection continues where it stopped when
you send the same files again.
Images over 16384 pixels a side or 64 megapixels stay behind. When a session starts, what the PC's clipboard holds goes to the Mac.
A copy over 64 MiB goes as its plain text alone, or stays where it was copied. DeskStream skips recognized private clipboard formats. For sensitive work, disable sharing before connecting.

Sharing, files included, is on until you turn it off, on either side:

- On the PC, for every device in the launcher's Settings, under Clipboard and files (from the next
  session), or with `deskstream clipboard off`; `deskstream clipboard` says which it is.
  Ctrl+Alt+Shift+C turns it off or on for the open session.
- On the host, in Settings > Host beside each paired device, or with
  `deskstream host clipboard <client> off`. This applies to a session already running.

macOS 26 lets DeskStream read copies without asking. If a macOS version asks whether it may
paste from other apps, allow it, or copies made on the Mac stay there.

## Measure latency

The stats overlay shows the frame rate, bitrate, round trip and the median time each frame spends
in every stage over the last second, from the Mac's screen showing a frame to the PC's screen.
`deskstream connect <mac> --stats` starts with it showing, whatever Settings say. Its last lines are the sound: how long it
takes from the Mac capturing it to the PC's speaker, how much is queued at the lowest point, how
many packets were lost and how often the speaker ran dry, then whether the microphone is on. When a session ends, the client prints the same stages for
the whole session with their 95th and 99th percentiles, sound included.

For numbers that compare between runs, play the same video full screen on the Mac, such as
Big Buck Bunny at 60 fps, and run `deskstream bench <mac> --seconds 30 --json report.json`. It opens
the session, closes it after the time given, and prints and saves the report: the stages, the time
from the PC presenting a frame to its display showing it, the display's refresh rate, and how long
each step of connecting took. A run that ends early, because the window was closed, the host went
away or DeskStream was stopped with Ctrl+C or SIGTERM, still prints and saves what it measured, says
why in the report's `ended_early`, and exits with an error.
Benchmarks use default settings unless you pass an option. Add `--fps 120` to request
the higher rate and `--format h264` for the Mac CPU path at 4K120. In JSON, `requested_fps` is the configured ceiling and `fps` counts
software presentations per second. Add `--display-sync` to wait
for display refresh and compare the same scene with sync off and on. JSON records the
choice in `display_sync`. The `present_call` timing is part of draw+present. It measures
how long the Mac spends acquiring a drawable or Windows spends in DXGI Present.

Sessions use the sharpest video format both machines support: HEVC 4:4:4 10-bit when they can,
else HEVC or H.264 at 4:2:0, unless Settings choose one. `--format hevc-444-10`, `hevc-444`,
`hevc` or `h264` on `connect` or `bench` asks for one format only, to compare them.

## Manage pairings

Paired devices appear both on the home screen and in Settings > Host (where you can toggle
clipboard sharing or unpair them). Forgetting a device on the home screen or unpairing it in
Settings > Host removes both directions on that computer. From a terminal,
`deskstream host status` lists paired clients and the current session, `deskstream host unpair
<name or fingerprint start>` forgets a client and ends its session (on a Mac the binary lives at
`~/Applications/deskstream.app/Contents/MacOS/deskstream`), and `deskstream hosts` lists outgoing
paired hosts.

The host listens on UDP 7420 by default. You can change the port in Settings > Host (or pass
`deskstream host --port <port>` for a headless host) and pair with `<address>:<port>`.
Allow the port through any firewall between the two machines.

## Host on Windows and connect from a Mac

Hosting works on Windows PCs with an NVIDIA GPU (driver 570 or later): turn **Allow connections to
this device** on in Settings > Host inside `deskstream.exe`, run the headless host from a terminal,
or install the Windows Service so hosting works across UAC prompts, lock screens, sign-in screens,
and elevated apps:

```powershell
deskstream.exe host                       # runs until stopped, listening on UDP 7420
deskstream.exe host pair                  # in another terminal: shows a PIN for two minutes
deskstream.exe host status                # paired clients and the current session
deskstream.exe host clipboard <client> off   # stop sharing the clipboard with a client
```

To host across UAC prompts, lock screens, sign-in screens, and Administrator windows, install and
start the `DeskstreamHost` Windows Service from an elevated PowerShell or Command Prompt (Run as
administrator):

```powershell
deskstream.exe host service install       # registers DeskstreamHost (starts automatically at boot)
deskstream.exe host service start         # starts the service right away
deskstream.exe host service status        # shows service state and PID (no elevation needed)
deskstream.exe host service stop          # stops the service
deskstream.exe host service restart       # stops it if it runs, then starts it (not during a session)
deskstream.exe host service uninstall     # stops and removes the service
```

`install` accepts `--port`, `--name`, `--bitrate-mbps`, and global `--data-dir`, and records the
installing user's data folder so the service shares the same identity and paired clients as
`deskstream.exe`. While the service is running, `deskstream.exe host status`, `pair`, `unpair`, and
`clipboard` talk directly to it; turn off in-app hosting in `deskstream.exe` if you switch to the
service so they do not compete for the same UDP port.

Allow inbound UDP 7420 in Windows Firewall for the network the PC is on. If no rule names
`deskstream.exe`, Windows asks the first time hosting starts whether it may use the network: allow
it as an administrator, or the rules Windows adds for it block the host even where the port is
open. An allow rule for `deskstream.exe` itself avoids the prompt.

On a Mac, the same `deskstream.app` installed by `tools/install-mac.sh` connects to Windows PCs or
other Macs from its window (or from a terminal with `deskstream pair <address> <PIN>` and
`open -a ~/Applications/deskstream.app --args connect <address>`).

The first session asks whether DeskStream may find devices on the local network; allow it. With
DeskStream switched on under Accessibility in System Settings > Privacy & Security, the window
also takes system shortcuts such as Command+Tab while it is in front. Command acts as Ctrl on the
PC, so Command+C copies there, Control as the Windows key and Option as Alt. That is the Mac's
`swap_command_control` setting under `input` in its `settings.json`, on unless you turn it off;
off, each key sends the one in its place, Command the Windows key and Control Ctrl. A device's
entry under `devices` can set it for that device alone. The window's own shortcuts are
Control+Option+Shift with the keys in the table above, whichever way the keys go.
