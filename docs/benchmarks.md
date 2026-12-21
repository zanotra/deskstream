# deskstream benchmarks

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

Stop the host with Ctrl+C after each run. Delete its temporary folder (`$bench_dir`), which contains a benchmark identity and the received file. To check the transport on one machine without opening a network listener on the LAN, use loopback with an added round-trip delay in milliseconds.

```sh
cargo run --release --locked -p deskstream-clipboard --example files_bench -- loopback 256 1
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

### Measure your own desktop

Use two paired devices and the same moving scene for each run. This opens a real session and captures keyboard shortcuts while focused. Run it only with permission on both computers.

```sh
deskstream bench <address> --seconds 30 --json report.json
```

Compare runs at the same resolution, refresh rate, mode and network conditions. Record the app version, hardware, frame drops and whether the run ended early. See [the measurement guide](guide.md#measure-latency) for codec selection.
