# DeskStream benchmarks

A desktop benchmark measures the software path from screen capture through presentation. The file benchmark measures transport under load. The two timers start and stop at different points.

## Wired LAN under load

On 21 December 2026 we ran the [file benchmark](../crates/clipboard/examples/files_bench.rs) five times with the transport from `73f519a`. The Windows 11 Pro PC (Ryzen 7 9800X3D, 2.5 GbE) sent a 256 MiB file to an Apple M5 Pro Mac (macOS 26.7.3, 1 GbE). The Mac sent synthetic video frames in the opposite direction throughout.

| Run | File rate | Before copy p50 | Before p99 | During copy p50 | During p99 | Frames skipped during copy |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 27.8 MB/s | 2.87 ms | 9.47 ms | 3.76 ms | 4.16 ms | 0 |
| 2 | 27.5 MB/s | 2.88 ms | 3.65 ms | 3.75 ms | 4.16 ms | 0 |
| 3 | 27.6 MB/s | 2.84 ms | 3.59 ms | 3.67 ms | 4.09 ms | 0 |
| 4 | 27.3 MB/s | 2.87 ms | 3.59 ms | 3.78 ms | 4.14 ms | 0 |
| 5 | 27.5 MB/s | 2.82 ms | 3.45 ms | 3.71 ms | 4.20 ms | 0 |
| **Median of runs** | **27.5 MB/s** | **2.87 ms** | **3.59 ms** | **3.75 ms** | **4.16 ms** | **0** |

Each run starts with a 1 MB keyframe, then sends 100,000-byte frames at 120 fps (about 96 Mbit/s). After three seconds of video alone, the file transfer starts. The receiver timed 5,853 frames across the five transfers. All five files arrived at the expected size with the same SHA-256 digest.

Frame time here runs from the host’s send timestamp to receipt on the client. It depends on clock alignment. The benchmark bypasses capture, codecs, display and physical input.

### Many small files

Sending 1,024 files of 4 KiB each took **2.30 seconds** with the new receiver, down from
**3.92 seconds** with sequential requests. The receiver can request the next small file
while the OS marks the previous one as a download and places it in the destination folder.
Files still appear in order.

We alternated three pairs of runs on the same machines with the same synthetic video.
The sequential runs took 3.99, 3.92 and 3.92 seconds. The new runs took 2.30, 2.26 and
2.39 seconds. Median video p99 was 3.50 ms before and 3.56 ms after, with zero gaps in
both groups. We verified the size and SHA-256 of every file.

For a single 256 MiB file, the median of three new runs was **27.7 MB/s** with video
and **39.9 MB/s** without it. There were no gaps in 3,495 frames during the copies.
The Mac's gigabit Ethernet adapter was connected through a USB 2.0 hub, which may limit
throughput. The large-file result with video is close to the earlier five-run baseline.

### Resource use during the file test

| Process | Workload | CPU, one core = 100% | Resident memory |
| --- | --- | ---: | ---: |
| Mac host | Listening, no client | Below sampling resolution | 12 MiB |
| Windows client | Connected, no video or copy | Below sampling resolution | 10.5 MiB |
| Mac host | Receiving a file and sending video | 14% | 20.0 MiB |
| Windows client | Sending a file and receiving video | 12% | 15.4 MiB |

These are estimates for the release-mode benchmark processes only. The desktop apps
also run the UI, capture, codecs and renderer. We sampled process CPU time and memory
about twice a second, using macOS RSS and Windows working set. Values are medians
across the runs, using short quiet windows before transfer and about five seconds
mid-copy. The quiet samples were too short to measure rare wakeups.

### Repeat the transfer

Build the example in release mode on both machines. Use an empty temporary folder on the Mac. Replace the example address with the Mac’s LAN address.

```sh
bench_dir="$(mktemp -d)"
cargo run --release --locked -p deskstream-clipboard --example files_bench -- host 192.0.2.21:7421 "$bench_dir"
```

On Windows, replace the address and example PIN with the values shown by the host. The positional argument is visible in shell history, so use only the disposable benchmark host.

```powershell
cargo run --release --locked -p deskstream-clipboard --example files_bench -- send 192.0.2.21:7421 "123 456" 256
```

For the small-file test, replace `256` with `4 1024` (total MiB and file count).
To measure file traffic alone, add `--no-video` to the host command.

Stop the host with Ctrl+C after each run. Delete its temporary folder (`$bench_dir`), which contains a benchmark identity and the received file. To check the transport on one machine without opening a network listener on the LAN, use loopback with an added round-trip delay in milliseconds.

```sh
cargo run --release --locked -p deskstream-clipboard --example files_bench -- loopback 256 1
```

## Mac 4K120 encoding

With [Highest quality, 120 fps and H.264](guide.md#4k-at-120-hz), an M5 Pro Mac
encoded 3840 × 2160 frames as they were sent over a wired LAN to a Windows PC
with an RTX 4090. The Windows hardware decoder returned all 16,200 pictures with
zero sequence gaps. Each scene ran three times for 1,800 frames per run.

| Generated scene | Encode p50 | p95 | p99 | Over 8.33 ms out of 5,400 | Mac CPU cores |
| --- | ---: | ---: | ---: | ---: | ---: |
| Scrolling pattern | 3.29 ms | 7.88 ms | 9.62 ms | 231 | 2.5 |
| Coloured text and moving bar | 3.52 ms | 4.24 ms | 4.91 ms | 0 | 2.6 |
| Rapidly changing detail | 4.94 ms | 5.96 ms | 6.15 ms | 3 | 4.0 |

Times are medians of the three runs' percentiles, from handing the host encoder
a video-range NV12 buffer through queueing the encoded packet. The test cycled
through 16 pre-generated buffers at 120 Hz. CPU estimates use process CPU time
sampled about every half second during streaming, including networking. A few
frames finished late even when the stream averaged 120 fps. The slowest took
11.91 ms. These tests excluded live screen capture, rendering and scanout.

The automatic x264 target tops out at 200 Mbps. On the busy pattern, an earlier
368 Mbps trial delivered only 87 fps. Individual trials at 120, 160, 200 and
240 Mbps all delivered 120 fps. The tradeoff is CPU use and 4:2:0 chroma, which
can soften coloured text. In a separate hardware-only HEVC 4:2:0 test on the
same Mac, VideoToolbox encoded about 64 fps at 4K with a median of 15.46 ms.

## HEVC replay at 60 and 120 fps

Can the LAN carry a busy 4K stream? We replayed pre-encoded video from the Mac to
the Windows PC through a paired DeskStream session. The receiver timed each frame
from the host's send timestamp until its last byte arrived. The probe discarded
the video after timing it. There was no live capture, decode or display.

| Replay | Video rate | Received fps | p50 | p95 | p99 | Frames over 3 runs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2560 × 1440 at 120 Hz | 96 Mbit/s | 120.03 | 2.87 ms | 4.34 ms | 4.67 ms | 5,400 |
| 3840 × 2160 at 60 Hz | 88 Mbit/s | 60.05 | 4.90 ms | 7.93 ms | 8.93 ms | 2,700 |
| 3840 × 2160 at 120 Hz | 183 Mbit/s | 120.13 | 5.06 ms | 7.86 ms | 9.51 ms | 5,400 |

Each value is the median of three 15-second runs, including keyframes. All nine runs
had zero reported host drops and zero sequence gaps between the first and last
received frames. One-way timing depends on clock alignment. At 4K120 the p99 exceeded
the 8.33 ms frame interval. Keeping the entire video in memory for later saving yielded
0, 32 and 31 skipped frames in a separate set of 4K120 runs. These tests do not establish
smooth 4K120 playback. See [4K at 120 Hz](guide.md#4k-at-120-hz) for the settings
and the limits of the host encoder.

### 4K120 replay with hardware decoding

We also requested 3840 × 2160 at 120 fps through the client using a simulated monitor
and a real hardware decoder. Each run stopped after 1,800 decoded frames. The ranges
cover three runs per row. Gaps count missing frame numbers between the first and last
frames. The clips were pre-encoded, with no live capture or display.

| Sender to receiver | HEVC clip | Decoded fps | Gaps per run |
| --- | --- | ---: | ---: |
| Mac to Windows PC | 4:2:0 | 120.17 to 120.23 | 0 |
| Mac to Windows PC | 4:4:4 10-bit | 120.20 to 120.21 | 1 |
| Windows VM to Mac | 4:4:4 10-bit | 105.12 to 111.50 | 143 to 261 |

The Windows VM used a virtual network adapter and needed UDP segmentation offload
disabled in the host transport to get past the first keyframe. That configuration
still fell short of 120 fps. The two directions used different Windows machines.

### Codec cost

We separately timed the Windows RTX 4090 encoding a scrolling desktop pattern and the
Mac M5 Pro decoding that file. Each run processed three seconds of HEVC 4:2:0 video
as fast as possible, with two keyframes. Times are medians of three runs per mode.

| Mode | Encode p50 | Encode p95 | Encode p99 | Decode p50 | Decode p95 | Decode p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1440p120 | 2.69 ms | 3.18 ms | 3.57 ms | 1.65 ms | 2.01 ms | 2.15 ms |
| 4K60 | 3.90 ms | 4.55 ms | 4.98 ms | 3.43 ms | 3.85 ms | 4.01 ms |
| 4K120 | 3.83 ms | 4.52 ms | 4.96 ms | 3.19 ms | 3.73 ms | 3.91 ms |

In one separate 4K120 HEVC 4:4:4 10-bit run, the RTX 4090 encoded 360 frames in
5.33 ms per frame at the median and 6.62 ms at p99. The Mac decoded them in 3.26 ms
at the median and 4.67 ms at p99. Adding codec percentiles to transport time would
give a misleading estimate of desktop latency.

### Repeat the replay

Build the release examples `fake_host` from `deskstream-client` and `probe` from
`deskstream-net`. Generate a clip on Windows, then copy it to the Mac. Use disposable
directories on both machines and replace the address and PIN with the host's output.

```powershell
deskstream host encode-test hevc scroll.hevc --pattern scroll --width 2560 --height 1440 --fps 120 --frames 360
```

On the Mac, run the decoder check and then start the replay.

```sh
deskstream decode-test scroll.hevc --codec hevc
fake_host scroll.hevc 2560x1440@120 192.0.2.21:7421
```

On Windows, pair and measure delivery. Omit the video output path to avoid buffering
the recording. Use 180 clip frames and 900 received frames for 60 Hz.

```powershell
probe --dir .\test-client pair 192.0.2.21:7421 "123 456"
probe --dir .\test-client record 192.0.2.21:7421 1800 --format hevc --fit 2560x1440@120 --seconds 18
```

## Desktop latency

These are historical development measurements at 2560 × 1440 on a LAN, one roughly 20-second session per row. They predate v0.2.1. The client’s `total` measures from the capture timestamp to the client presenting a frame. It excludes physical input and display scanout. The p95 value is the time at or below which 95% of the measured frames completed.

| Host to client | Codec | Client fps | p50 | p95 | p99 | Client drops |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Mac to Windows | HEVC | 57.8 | 5.48 ms | 12.97 ms | 16.48 ms | 1 |
| Windows to Mac | HEVC 4:2:0 | 63.9 | 5.31 ms | 9.31 ms | 10.65 ms | 2 |
| Windows to Mac | H.264 4:2:0 | 63.9 | 5.14 ms | 9.18 ms | 10.55 ms | 3 |
| Windows to Mac | HEVC 4:4:4 10-bit | 63.9 | 6.12 ms | 10.21 ms | 11.71 ms | 3 |
| Windows to Mac | HEVC 4:4:4 10-bit with display sync | 56.9 | 25.63 ms | 34.11 ms | 38.59 ms | 84 |

The Mac (M5 Pro) streamed full-screen Big Buck Bunny to a Windows PC (RTX 4090) on 15 December 2026. Another remote desktop application was running during that test. The reverse tests on 16 December used build `4eb47ad` and a scrolling pattern driven by a 64 Hz timer. The Mac display ran at 60 Hz. Client fps counts software presentations, so it can exceed the physical refresh rate. The workloads differ between directions.

### What changed with display sync?

In the last two rows, enabling sync raised median draw+present from 0.11 to 14.55 ms
and client queue time from 0.02 to 4.34 ms. Capture+encode remained near 3.5 ms and
decode near 2 ms. The extra delay was concentrated on the client. Those runs did
not time individual display calls, so they cannot identify the exact wait.

The Mac client now continues decoding while a synced picture waits for the display, and
keeps the newest one. That wait has a timing of its own, `refresh wait`. On a display at a
fixed rate each picture goes for a refresh of its own, and on one at a variable rate it
waits for the last one to show. The [latency rules](architecture.md#latency-rules) give the
measured effect at 60 Hz.

### Measure your own desktop

Use two paired devices and the same moving scene for each run. This opens a real session and captures keyboard shortcuts while focused. Run it only with permission on both computers.

```sh
deskstream bench <address> --seconds 30 --json report.json
```

For 120 Hz, add `--fps 120` to both runs. Repeat with `--display-sync` and a different
output path. Compare total latency, draw+present, client queue and drops at the same
resolution, refresh rate, format and network conditions. Record the version, hardware
and whether the run ended early. See [the measurement guide](guide.md#measure-latency)
for codec selection.
