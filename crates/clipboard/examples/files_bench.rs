//! Measures how fast files go from a client to a host, or from a host to a paste on a client, and
//! how the video fares meanwhile.
//!
//! cargo run --release -p deskstream-clipboard --example files_bench -- loopback <MiB> [round trip ms] [file count]
//! cargo run --release -p deskstream-clipboard --example files_bench -- paste <MiB> [round trip ms] [file count]
//! cargo run --release -p deskstream-clipboard --example files_bench -- host <listen address> <folder> [--no-video]
//! cargo run --release -p deskstream-clipboard --example files_bench -- send <host address> <PIN> <MiB> [file count]
//!
//! The host streams made-up frames of `FRAME_BYTES` at `FPS`, smaller while the session is held to
//! less than their bitrate, and keeps its identity and the files it receives in the folder, marked
//! as this machine marks downloads; it never touches the clipboard. The sender sends a file of
//! made-up bytes, deleted afterwards, and reports the transfer's rate, the bitrate the video is
//! held to and each frame's latency, from the host starting to send it to its last byte arriving,
//! before and during the transfer. `loopback` runs both here, the client going through a relay that
//! holds each packet for half the round trip; the round trip it reports adds what the two ends
//! take. `paste` does the same with files the host copied, which the client reads in order, one
//! after the other, as a paste would; what the pasting app and its disk take is not in it. Pass
//! --no-video on the host to measure a file transfer without competing video traffic.

use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use deskstream_net::client::{self, SessionOptions};
use deskstream_net::host::{
    Host, HostPlatform, PlatformSession, PlatformStream, SessionRequest, View,
};
use deskstream_net::identity::Identity;
use deskstream_net::store::PairedClients;
use deskstream_net::transport::SessionEndpoint;
use deskstream_net::{
    AudioSink, Clipboard, ClipboardChanges, Copied, CursorSink, EncodedFrame, FilesOutcome,
    FrameSink, LocalClipboard, MicrophonePacket, ReceivedFiles, RemoteFiles, pair, transport,
};
use deskstream_proto::audio::{ClientAudio, HostAudio};
use deskstream_proto::control::{
    Display, DisplayBounds, DisplayId, Fit, Machine, Os, SessionRequests, Slot, StreamInfo, Target,
    VideoFormat,
};
use deskstream_proto::input::InputEvent;
use deskstream_proto::share::{ClipboardItem, MAX_FILES, Sharing};

const FPS: u32 = 120;
/// About 100 Mbit/s at `FPS`, as a busy desktop at 4K takes.
const FRAME_BYTES: usize = 100_000;
const BITRATE: u32 = FRAME_BYTES as u32 * 8 * FPS;
const KEYFRAME_BYTES: usize = 1_000_000;
const SIZE: (u32, u32) = (3840, 2160);
/// How long the video runs alone before the transfer, to compare with.
const IDLE: Duration = Duration::from_secs(3);

#[tokio::main]
async fn main() -> Result<()> {
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::prelude::*;
    let filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.parse::<Targets>().ok())
        .unwrap_or_else(|| {
            Targets::new()
                .with_default(LevelFilter::WARN)
                .with_target("deskstream_net", LevelFilter::INFO)
        });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [mode @ ("loopback" | "paste"), mib, rest @ ..] => {
            let ms = rest
                .first()
                .unwrap_or(&"0")
                .parse::<f64>()
                .context("ms is a number")?;
            let round_trip = Duration::try_from_secs_f64(ms / 1e3)?;
            let batch = Batch::parse(mib, rest.get(1..).unwrap_or_default())?;
            loopback(batch, round_trip, *mode == "paste").await
        }
        ["host", listen, folder, flags @ ..] => {
            let video = match flags {
                [] => true,
                ["--no-video"] => false,
                _ => bail!("host <listen> <folder> [--no-video]"),
            };
            let listen: SocketAddr = listen.parse().context("listen address is IP:port")?;
            let dir = PathBuf::from(folder);
            std::fs::create_dir_all(&dir)?;
            let received = dir.join("received");
            let (host, endpoint) = start_host(&dir, listen, received, video, Board::default())?;
            println!(
                "listening on {}; pairing PIN {}",
                endpoint.local_addr()?,
                host.open_pairing()
            );
            host.serve(endpoint).await;
            Ok(())
        }
        ["send", address, pin, mib, rest @ ..] => {
            let batch = Batch::parse(mib, rest)?;
            let pin = pin
                .parse()
                .map_err(|_| anyhow::anyhow!("the PIN is 6 digits"))?;
            let temp = tempfile::tempdir()?;
            let dir = temp.path();
            let paths = batch.write(dir)?;
            let identity = Identity::generate()?;
            let known = pair(&identity, address, "files bench", None, &pin).await?;
            let (session, incoming) =
                client::connect(&SessionEndpoint::default(), &identity, &known, None)
                    .await?
                    .start(options(Board::default()))
                    .await?;
            let sending = send_files(&session, paths);
            let result = measure(&session, incoming, sending, batch.bytes).await;
            temp.close()?;
            result
        }
        _ => bail!(
            "loopback|paste <MiB> [round trip ms] [file count] | host <listen> <folder> [--no-video] | send <host> <PIN> <MiB> [file count]"
        ),
    }
}

struct Batch {
    bytes: u64,
    count: usize,
}

impl Batch {
    fn parse(mib: &str, args: &[&str]) -> Result<Self> {
        let bytes = mib
            .parse::<u64>()?
            .checked_mul(1 << 20)
            .context("file size overflow")?;
        let count = match args {
            [] => 1,
            [n] => n.parse::<usize>()?,
            _ => bail!("expected one file count"),
        };
        anyhow::ensure!(
            (1..=MAX_FILES).contains(&count),
            "expected 1 to {MAX_FILES} files"
        );
        Ok(Self { bytes, count })
    }

    fn write(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::with_capacity(self.count);
        for i in 0..self.count {
            let path = if i == 0 {
                dir.join("sent.bin")
            } else {
                dir.join(format!("sent-{i}.bin"))
            };
            let len = self.bytes / self.count as u64
                + u64::from((i as u64) < self.bytes % self.count as u64);
            write_file(&path, len)?;
            paths.push(path);
        }
        Ok(paths)
    }
}

async fn loopback(batch: Batch, round_trip: Duration, paste: bool) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let received = dir.join("received");
    let (mac, pc) = (Board::default(), Board::default());
    let listen = SocketAddr::from(([127, 0, 0, 1], 0));
    let (host, endpoint) = start_host(dir, listen, received, true, mac.clone())?;
    let address = endpoint.local_addr()?;
    let serving = host.clone();
    tokio::spawn(async move { serving.serve(endpoint).await });

    let paths = batch.write(dir)?;
    let identity = Identity::generate()?;
    let mut known = pair(
        &identity,
        &address.to_string(),
        "files bench",
        None,
        &host.open_pairing(),
    )
    .await?;
    if !round_trip.is_zero() {
        known.address = relay(address, round_trip / 2)?.to_string();
    }
    let (session, incoming) = client::connect(&SessionEndpoint::default(), &identity, &known, None)
        .await?
        .start(options(pc.clone()))
        .await?;
    if paste {
        let files = copy_across(&mac, &pc, &paths).await?;
        let sizes = files.entries().iter().map(|entry| entry.size).collect();
        measure(&session, incoming, read_in_order(files, sizes), batch.bytes).await?;
        temp.close()?;
        return Ok(());
    }
    let sending = send_files(&session, paths.clone());
    measure(&session, incoming, sending, batch.bytes).await?;
    for path in paths {
        let kept = dir
            .join("received")
            .join(path.file_name().context("missing file name")?);
        anyhow::ensure!(
            kept.metadata()?.len() == path.metadata()?.len(),
            "wrong size for {}",
            kept.display()
        );
    }

    // Let the host log the session's path statistics.
    tokio::time::sleep(Duration::from_millis(500)).await;
    temp.close()?;
    Ok(())
}

/// Sends `paths` to the host, until it has them all.
async fn send_files(session: &client::ClientSession, paths: Vec<PathBuf>) -> Result<()> {
    let count = paths.len();
    let mut status = session.sharing.watch();
    session.sharing.send_files(paths);
    let ended = status.wait_for(|status| status.files_sent > 0);
    let outcome = ended.await.context("the session ended")?.last_sent;
    println!("outcome: {outcome:?}");
    match outcome {
        Some(FilesOutcome::Delivered {
            files, left_out: 0, ..
        }) if files as usize == count => Ok(()),
        _ => bail!("the files did not arrive"),
    }
}

/// Copies `paths` on the host, and waits for the client to have what a paste of them reads.
async fn copy_across(mac: &Board, pc: &Board, paths: &[PathBuf]) -> Result<Arc<dyn RemoteFiles>> {
    let lock = |board: &Board| -> (Option<ClipboardChanges>, Option<Arc<dyn RemoteFiles>>) {
        let held = board.0.lock().unwrap_or_else(PoisonError::into_inner);
        (held.changes.clone(), held.files.clone())
    };
    let started = Instant::now();
    let mut copied = false;
    loop {
        anyhow::ensure!(
            started.elapsed() < Duration::from_secs(30),
            "the copy did not reach the client"
        );
        if let (Some(changes), Some(_), false) = (lock(mac).0, lock(pc).0, copied) {
            changes.copied(Copied::Files {
                paths: paths.to_vec(),
                text: None,
            });
            copied = true;
        }
        if let Some(files) = lock(pc).1 {
            return Ok(files);
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Reads each file to its end before opening the next.
async fn read_in_order(files: Arc<dyn RemoteFiles>, sizes: Vec<u64>) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let mut buffer = vec![0; 256 << 10];
        for (index, size) in (0u32..).zip(sizes) {
            let mut reader = files.open(index, 0);
            let mut read = 0;
            loop {
                match std::io::Read::read(&mut reader, &mut buffer)? {
                    0 => break,
                    len => read += len as u64,
                }
            }
            anyhow::ensure!(read == size, "file {index} came as {read} bytes of {size}");
        }
        Ok(())
    })
    .await?
}

/// Which part of the run a frame arrived in.
const BEFORE: u8 = 0;
const DURING: u8 = 1;
const AFTER: u8 = 2;

async fn measure(
    session: &client::ClientSession,
    incoming: client::Incoming,
    transfer: impl Future<Output = Result<()>>,
    size: u64,
) -> Result<()> {
    let phase = Arc::new(AtomicU8::new(BEFORE));
    let latencies: Arc<Mutex<[Vec<i64>; 2]>> = Arc::default();
    let rates: Arc<Mutex<[Vec<f64>; 2]>> = Arc::default();
    let skipped = Arc::new(Mutex::new([0u64; 2]));
    let mut frames = incoming.frames;
    let clock = Arc::clone(&session.clock);
    let (seen, seen_rates, seen_phase, seen_skipped) = (
        Arc::clone(&latencies),
        Arc::clone(&rates),
        Arc::clone(&phase),
        Arc::clone(&skipped),
    );
    tokio::spawn(async move {
        let mut last: Option<u64> = None;
        while let Some(frame) = frames.recv().await {
            let at = seen_phase.load(Ordering::Acquire);
            // Frames that arrive once the transfer ended belong to neither part.
            if at > DURING {
                break;
            }
            let at = usize::from(at);
            if let Some(last) = last {
                seen_skipped.lock().unwrap_or_else(PoisonError::into_inner)[at] +=
                    frame.number.saturating_sub(last.saturating_add(1));
            }
            last = Some(frame.number);
            if !frame.keyframe {
                let bits = frame.data.len() as f64 * 8.0;
                seen_rates.lock().unwrap_or_else(PoisonError::into_inner)[at]
                    .push(bits * f64::from(FPS) / 1e6);
            }
            if let Some(sent) = clock.from_host(frame.timing.sent_us) {
                seen.lock().unwrap_or_else(PoisonError::into_inner)[at]
                    .push(frame.timing.received_us as i64 - sent);
            }
        }
    });

    tokio::time::sleep(IDLE).await;
    let idle_round_trip = session.clock.round_trip_us();
    phase.store(DURING, Ordering::Release);
    let started = Instant::now();
    tokio::pin!(transfer);
    let mut loaded_round_trip = Vec::new();
    let every = Duration::from_millis(500);
    let mut sampling = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    let ended = loop {
        tokio::select! {
            ended = &mut transfer => break ended,
            _ = sampling.tick() => {
                loaded_round_trip.extend(session.clock.round_trip_us());
            }
        }
    };
    let elapsed = started.elapsed();
    phase.store(AFTER, Ordering::Release);
    session.close();

    ended?;
    println!(
        "{size} bytes in {:.2} s: {:.1} MB/s ({:.0} Mbit/s)",
        elapsed.as_secs_f64(),
        size as f64 / elapsed.as_secs_f64() / 1e6,
        size as f64 * 8.0 / elapsed.as_secs_f64() / 1e6
    );
    let ms = |us: u64| us as f64 / 1e3;
    println!(
        "round trip: idle {:?} ms; during {:?} ms",
        idle_round_trip.map(ms),
        loaded_round_trip.into_iter().map(ms).collect::<Vec<_>>()
    );
    let latencies = latencies
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let skipped = *skipped.lock().unwrap_or_else(PoisonError::into_inner);
    let rates = rates.lock().unwrap_or_else(PoisonError::into_inner).clone();
    for (name, rates) in ["before", "during"].into_iter().zip(rates) {
        println!(
            "bitrate {name}: mean {:.1} Mbit/s, lowest {:.1} Mbit/s",
            rates.iter().sum::<f64>() / rates.len() as f64,
            rates.iter().copied().fold(f64::NAN, f64::min)
        );
    }
    for (name, (mut latency, skipped)) in ["before", "during"]
        .into_iter()
        .zip(latencies.into_iter().zip(skipped))
    {
        if latency.is_empty() {
            println!("frames {name}: no timing samples");
            continue;
        }
        latency.sort_unstable();
        let at = |quantile: f64| {
            latency
                .get(((latency.len() as f64 - 1.0) * quantile).round() as usize)
                .map_or(f64::NAN, |&us| us as f64 / 1e3)
        };
        println!(
            "frames {name}: {} received, {skipped} skipped; latency median {:.2} ms, p99 {:.2} ms, max {:.2} ms",
            latency.len(),
            at(0.5),
            at(0.99),
            at(1.0)
        );
    }
    Ok(())
}

fn options(board: Board) -> SessionOptions {
    SessionOptions {
        formats: VideoFormat::ALL.to_vec(),
        fit: Fit {
            max_width: SIZE.0,
            max_height: SIZE.1,
            max_fps: FPS,
            max_frame_bytes: None,
        },
        audio: ClientAudio {
            sound: false,
            microphone: false,
        },
        sharing: Sharing { clipboard: true },
        clipboard: Some(Arc::new(board)),
        show: None,
        make: Vec::new(),
        max_bitrate: None,
        requests: SessionRequests::default(),
    }
}

fn start_host(
    dir: &Path,
    listen: SocketAddr,
    folder: PathBuf,
    video: bool,
    board: Board,
) -> Result<(Host, quinn::Endpoint)> {
    let identity = Identity::generate()?;
    let clients = PairedClients::load(dir.join("clients.json"))?;
    let host = Host::new(
        "Files bench".into(),
        Os::MacOs,
        Some(Machine::Laptop),
        clients,
        Arc::new(Bench {
            folder,
            video,
            board,
        }),
        tokio::runtime::Handle::current(),
    );
    host.set_displays(vec![Display {
        id: DisplayId(1),
        name: "Bench".to_owned(),
        bounds: DisplayBounds {
            x: 0,
            y: 0,
            width: SIZE.0,
            height: SIZE.1,
        },
        pixels: SIZE,
        refresh_hz: FPS,
        main: true,
        for_session: false,
        yours: false,
    }]);
    let endpoint = transport::host_endpoint(&identity, listen)?;
    Ok((host, endpoint))
}

struct Bench {
    video: bool,
    folder: PathBuf,
    board: Board,
}

impl HostPlatform for Bench {
    fn formats(&self) -> Vec<VideoFormat> {
        VideoFormat::ALL.to_vec()
    }

    fn makes_displays(&self) -> bool {
        false
    }

    fn start_session(
        &self,
        request: &SessionRequest,
        _cursor: CursorSink,
        _sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        Ok(Box::new(Session {
            video: self.video,
            format: request.formats[0],
        }))
    }

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        Some(Arc::new(self.board.clone()))
    }

    fn lock_screen(&self) -> Result<(), String> {
        Ok(())
    }

    fn received_files(&self) -> Option<ReceivedFiles> {
        Some(ReceivedFiles {
            folder: self.folder.clone(),
            largest: 1 << 40,
        })
    }
}

struct Session {
    video: bool,
    format: VideoFormat,
}

impl PlatformSession for Session {
    fn audio(&self) -> HostAudio {
        HostAudio::default()
    }

    fn input(&self, _: Slot, _: InputEvent) {}

    fn microphone(&self, _: MicrophonePacket) {}

    fn made(&self) -> Vec<Option<DisplayId>> {
        Vec::new()
    }

    fn open(&self, _: Slot, _: &View, sink: FrameSink) -> Result<Box<dyn PlatformStream>, String> {
        let format = self.format;
        sink.begin_stream(SIZE.0, SIZE.1);
        let stop = Arc::new(AtomicBool::new(false));
        if self.video {
            let stopped = Arc::clone(&stop);
            let frame = Bytes::from(vec![0u8; FRAME_BYTES]);
            let keyframe = Bytes::from(vec![0u8; KEYFRAME_BYTES]);
            std::thread::spawn(move || {
                let started = Instant::now();
                let mut sent = 0u64;
                while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
                    let key = sink.take_keyframe_request();
                    // As large as an encoder makes them at the bitrate the session is held to.
                    let len = sink.bitrate(BITRATE) / 8 / FPS;
                    sink.push(EncodedFrame {
                        codec: format.codec(),
                        data: if key {
                            keyframe.clone()
                        } else {
                            frame.slice(..len as usize)
                        },
                        keyframe: key,
                        encode_us: 0,
                        encoded_at: Instant::now(),
                    });
                    sent += 1;
                    let due = started + Duration::from_secs_f64(sent as f64 / f64::from(FPS));
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                }
            });
        }
        Ok(Box::new(Streaming {
            stop,
            info: StreamInfo {
                format,
                width: SIZE.0,
                height: SIZE.1,
                fps: FPS,
                display: DisplayId(1),
                bitrate: BITRATE,
            },
        }))
    }
}

struct Streaming {
    stop: Arc<AtomicBool>,
    info: StreamInfo,
}

impl Drop for Streaming {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl PlatformStream for Streaming {
    fn info(&self) -> StreamInfo {
        self.info
    }

    fn restart(&self, _: VideoFormat, _: Fit, _: u32) -> Result<StreamInfo, String> {
        Ok(self.info)
    }

    fn show(&self, _: Target) -> Result<StreamInfo, String> {
        Ok(self.info)
    }

    fn set_paused(&self, _: bool) {}
}

/// Stands in for a machine's clipboard, which it leaves alone, but marks received files as the
/// machine marks downloads.
#[derive(Clone, Default)]
struct Board(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    /// Where to report copies. Dropped, it would tell the engine the clipboard stopped.
    changes: Option<ClipboardChanges>,
    /// The files of the other machine's copy.
    files: Option<Arc<dyn RemoteFiles>>,
}

impl Clipboard for Board {
    fn open(&self, changes: ClipboardChanges) -> Result<Box<dyn LocalClipboard>, String> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.changes = Some(changes);
        Ok(Box::new(self.clone()))
    }

    fn mark_received(&self, path: &Path) -> std::io::Result<()> {
        deskstream_clipboard::system().map_or(Ok(()), |system| system.mark_received(path))
    }

    fn free_space(&self, folder: &Path) -> std::io::Result<u64> {
        deskstream_clipboard::system().map_or(Ok(u64::MAX), |system| system.free_space(folder))
    }
}

impl LocalClipboard for Board {
    fn read(&self) -> Option<Copied> {
        None
    }

    fn write(&self, _: &ClipboardItem, files: Option<Arc<dyn RemoteFiles>>) -> Result<(), String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).files = files;
        Ok(())
    }

    fn write_files(&self, _: &[PathBuf]) -> Result<(), String> {
        Ok(())
    }
}

/// A relay on loopback to `host` that holds each packet for `one_way` in each direction. On threads
/// of its own, as the runtime's timers only tell milliseconds, which would make a short round trip
/// several times longer than asked.
fn relay(host: SocketAddr, one_way: Duration) -> Result<SocketAddr> {
    let (front, back) = (relay_socket()?, relay_socket()?);
    back.connect(host)?;
    let address = front.local_addr()?;
    let client = Arc::new(Mutex::new(None::<SocketAddr>));

    let (from_client, to_host) = (front.try_clone()?, back.try_clone()?);
    let known = Arc::clone(&client);
    hold(
        one_way,
        move |buffer| {
            let (len, from) = from_client.recv_from(buffer)?;
            *known.lock().unwrap_or_else(PoisonError::into_inner) = Some(from);
            Ok(len)
        },
        move |packet| to_host.send(packet),
    );
    hold(
        one_way,
        move |buffer| back.recv(buffer),
        move |packet| match *client.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(to) => front.send_to(packet, to),
            None => Ok(0),
        },
    );
    Ok(address)
}

/// Passes each packet `receive` gives to `send` once it was held for `one_way`, until the process
/// ends.
fn hold(
    one_way: Duration,
    receive: impl Fn(&mut [u8]) -> std::io::Result<usize> + Send + 'static,
    send: impl Fn(&[u8]) -> std::io::Result<usize> + Send + 'static,
) {
    let (held, due) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
    std::thread::spawn(move || {
        let mut buffer = vec![0u8; 65536];
        loop {
            // A socket reports an earlier send nobody took as an error; the next packet is fine.
            let Ok(len) = receive(&mut buffer) else {
                continue;
            };
            if held
                .send((Instant::now() + one_way, buffer[..len].to_vec()))
                .is_err()
            {
                return;
            }
        }
    });
    std::thread::spawn(move || {
        while let Ok((at, packet)) = due.recv() {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            // Lost, as a network may lose it.
            let _ = send(&packet);
        }
    });
}

/// A socket with room for bursts, so the relay delays packets without losing them.
fn relay_socket() -> Result<UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    socket.set_recv_buffer_size(4 << 20)?;
    socket.set_send_buffer_size(4 << 20)?;
    socket.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())?;
    Ok(socket.into())
}

/// A file of `len` bytes that does not compress, so no layer can make it smaller.
fn write_file(path: &Path, len: u64) -> Result<()> {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut block = vec![0u8; len.clamp(8, 1 << 20).next_multiple_of(8) as usize];
    let mut left = len;
    while left > 0 {
        for chunk in block.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let take = left.min(block.len() as u64) as usize;
        std::io::Write::write_all(&mut file, &block[..take])?;
        left -= take as u64;
    }
    std::io::Write::flush(&mut file)?;
    Ok(())
}
