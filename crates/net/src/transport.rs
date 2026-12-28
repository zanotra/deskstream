//! QUIC endpoints tuned for one interactive video session on a LAN or VPN.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use deskstream_proto::CloseCode;
use deskstream_proto::share::{FILE_CREDIT, MAX_TRANSFERS, SMALL_FILES_BYTES};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use socket2::{Domain, Protocol, Socket, Type};
use tracing::warn;

use crate::error::{NetError, Result};
use crate::identity::{Fingerprint, Identity};
use crate::store::KnownHost;
use crate::tls;
use crate::tokens::{self, Tokens};

/// The name every client connects to. Certificates are pinned by fingerprint, so it is never
/// checked; it only has to be a valid DNS name for the TLS handshake.
const SERVER_NAME: &str = "deskstream";

/// How long the end of a session may wait for the host to hear it. The close leaves at once; the
/// rest lets a lost one go again when the host's next packet comes. The window is gone by then.
const FAREWELL: Duration = Duration::from_millis(300);

/// Room in each endpoint socket for packets the network task has not read yet.
const SOCKET_BUFFER: usize = 4 << 20;

/// About the most memory a host spends on which tokens were used.
const TOKEN_LOG: usize = 1 << 20;

/// What the host lets a paired client in session have on the way at once: every transfer's
/// credit, the small files asked for ahead, and the control stream's window beside them. It
/// follows the bytes agreed on, not the number of streams.
pub(crate) const SESSION_RECEIVE_WINDOW: u32 =
    (1 + MAX_TRANSFERS) * FILE_CREDIT + SMALL_FILES_BYTES;

/// How much the host sends before the client's first acknowledgement says anything of the path.
/// QUIC's usual 14 KB makes an opening keyframe of 1 MB wait six round trips. This saves four of
/// them. More of it would save up to two more on a fast path, but on a slow one with a short queue
/// most of a larger burst is lost, and the first picture comes later than it would have.
const INITIAL_WINDOW: u64 = 256 << 10;

/// QUIC stream priority for the control stream (input, keyframe requests, pings/pongs, cursor
/// updates), above video frames.
pub(crate) const CONTROL_PRIORITY: i32 = 1;

/// QUIC stream priority for the session's video frame `number`: older ones first. Lost packets of
/// a frame go to the back of their priority's queue, where the frames behind it, which cannot be
/// decoded without it, would otherwise all go before them.
pub(crate) fn video_priority(number: u64) -> i32 {
    // Starts over after months of video, when it matters for one round trip.
    -((number % (1 << 30)) as i32)
}

/// QUIC stream priority for background clipboard and file transfers, below both control messages
/// and video frames.
pub(crate) const TRANSFER_PRIORITY: i32 = i32::MIN;

fn common_config() -> quinn::TransportConfig {
    let mut config = quinn::TransportConfig::default();
    // Keep-alives let a client notice a vanished host within the idle timeout, and keep NAT and
    // VPN mappings warm while the screen is still.
    config.keep_alive_interval(Some(Duration::from_secs(1)));
    // Milliseconds.
    config.max_idle_timeout(Some(quinn::VarInt::from_u32(8_000).into()));
    // Datagrams carry pointer moves and sound, both worthless once late. When congestion holds
    // them back, quinn drops the oldest past this much, about 100 ms of sound, instead of
    // queueing the default megabyte.
    config.datagram_send_buffer_size(16 << 10);
    config
}

/// What the host lets a client send: one control stream, and datagrams with pointer moves and the
/// microphone. The connection's window is small, so a stranger that has not proven anything yet
/// cannot make the host buffer much; a paired client's session gets [`SESSION_RECEIVE_WINDOW`].
fn host_transport() -> quinn::TransportConfig {
    let mut config = common_config();
    // Clients drive keep-alives: active sessions send 1 s keep-alives (and 500 ms pings) with an
    // 8 s idle timeout, while idle presence watches use 5 s keep-alives with a 20 s idle timeout.
    // Leaving host keep-alives off avoids waking an idle host every second per watching launcher,
    // while QUIC negotiates min(host, client) for the effective idle timeout.
    config.keep_alive_interval(None);
    config.max_idle_timeout(Some(quinn::VarInt::from_u32(20_000).into()));
    config.max_concurrent_bidi_streams(quinn::VarInt::from_u32(1));
    config.max_concurrent_uni_streams(quinn::VarInt::from_u32(0));
    // A file's credit, not this window, bounds what a transfer has on the way: a transfer moves
    // at most one window each round trip, so a smaller one would slow files to the host.
    config.stream_receive_window(quinn::VarInt::from_u32(FILE_CREDIT));
    config.receive_window(quinn::VarInt::from_u32(512 << 10));
    config.datagram_receive_buffer_size(Some(64 << 10));
    // Room for several keyframes in flight to the client.
    config.send_window(64 << 20);
    // On Windows a virtual adapter can accept segmented UDP sends yet lose the
    // first keyframe, even at the minimum MTU. Send individual video packets.
    #[cfg(windows)]
    config.enable_segmentation_offload(false);
    // Without fairness QUIC finishes what a stream has queued before it looks at priorities again,
    // and a large file always has more queued: on a link it fills, no video would go until the
    // file is sent. Frames still go one after another, as each has a priority of its own.
    config.send_fairness(true);
    let mut congestion = quinn::congestion::CubicConfig::default();
    congestion.initial_window(INITIAL_WINDOW);
    config.congestion_controller_factory(Arc::new(congestion));
    config
}

/// What the client lets the host send: video, one stream per frame, and a keyframe can be
/// several megabytes, and sound as datagrams.
fn client_transport() -> quinn::TransportConfig {
    let mut config = common_config();
    config.max_concurrent_bidi_streams(quinn::VarInt::from_u32(0));
    config.max_concurrent_uni_streams(quinn::VarInt::from_u32(256));
    config.stream_receive_window(quinn::VarInt::from_u32(16 << 20));
    config.receive_window(quinn::VarInt::from_u32(64 << 20));
    // Sound arrives about every 10 ms and the player takes it at once; this covers a stall of
    // the network task.
    config.datagram_receive_buffer_size(Some(64 << 10));
    config
}

/// A UDP socket on `addr`. An unspecified IPv6 address also accepts IPv4, so one host endpoint
/// serves both.
fn bind(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    bind_with_buffer(addr, SOCKET_BUFFER)
}

fn bind_with_buffer(addr: SocketAddr, size: usize) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    // Linux's default, about 200 KB, holds under 2 ms of a gigabit transfer: packets arriving
    // while the network task is busy for longer are dropped, and the sender takes each drop as
    // congestion. Systems may cap the size lower, which only costs speed.
    if let Err(error) = socket.set_recv_buffer_size(size) {
        warn!(%error, "could not set the socket's receive buffer");
    }
    if let Err(error) = socket.set_send_buffer_size(size) {
        warn!(%error, "could not set the socket's send buffer");
    }
    #[cfg(target_os = "macos")]
    if size == SOCKET_BUFFER {
        set_interactive_video_service_type(&socket);
    }
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// Marks the socket as interactive video (`NET_SERVICE_TYPE_VI`) so macOS Skywalk / DriverKit
/// interfaces schedule video bursts ahead of best-effort traffic.
#[cfg(target_os = "macos")]
fn set_interactive_video_service_type(socket: &Socket) {
    use std::os::fd::AsRawFd;

    // From macOS <sys/socket.h>: not exported by the libc crate.
    const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
    const NET_SERVICE_TYPE_VI: libc::c_int = 3;

    let value = NET_SERVICE_TYPE_VI;
    // SAFETY: `socket` is a live UDP fd and `value` is a valid c_int with matching size.
    let status = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_NET_SERVICE_TYPE,
            (&raw const value).cast(),
            std::mem::size_of_val(&value) as libc::socklen_t,
        )
    };
    if status != 0 {
        let error = std::io::Error::last_os_error();
        warn!(%error, "could not set SO_NET_SERVICE_TYPE to interactive video");
    }
}

/// The address a host listens on by default: every interface, IPv4 and IPv6.
pub fn default_listen_addr() -> SocketAddr {
    SocketAddr::new(
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        deskstream_proto::DEFAULT_PORT,
    )
}

/// The tokens a host gives each client, for one later connection to skip the retry. quinn seals
/// them with a key it makes for the endpoint, and remembers the used ones in memory, so both are
/// gone together when the host stops and no token works twice.
fn host_tokens() -> quinn::ValidationTokenConfig {
    let mut config = quinn::ValidationTokenConfig::default();
    // Each connection uses at most one, so one each keeps a client supplied.
    config.sent(1);
    config.lifetime(tokens::LIFETIME);
    // Past the memory, a filter takes some unused tokens for used ones, which costs those clients
    // the retry.
    config.log(Arc::new(quinn::BloomTokenLog::new_expected_items(
        TOKEN_LOG, 100_000,
    )));
    config
}

fn host_config(identity: &Identity) -> Result<quinn::ServerConfig> {
    let crypto = QuicServerConfig::try_from(tls::server_config(identity)?)
        .map_err(|_| NetError::Protocol("TLS configuration has no QUIC cipher suite"))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(host_transport()));
    // Connections waiting for the host to accept them. The host accepts as fast as they arrive and
    // bounds handshakes itself, so this only caps a burst.
    config.max_incoming(64);
    config.validation_token_config(host_tokens());
    Ok(config)
}

pub fn host_endpoint(identity: &Identity, listen: SocketAddr) -> Result<quinn::Endpoint> {
    let runtime = quinn::default_runtime()
        .ok_or(NetError::Protocol("no async runtime for the QUIC endpoint"))?;
    Ok(quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(host_config(identity)?),
        bind(listen)?,
        runtime,
    )?)
}

/// One socket per address family, bound on first use.
#[derive(Default)]
struct Sockets {
    v4: Mutex<Option<quinn::Endpoint>>,
    v6: Mutex<Option<quinn::Endpoint>>,
}

impl Sockets {
    /// The endpoint that reaches `remote`, on a socket `bind` makes.
    fn toward(
        &self,
        remote: SocketAddr,
        bind: impl FnOnce(SocketAddr) -> std::io::Result<UdpSocket>,
    ) -> Result<quinn::Endpoint> {
        let (slot, local) = match remote {
            SocketAddr::V4(_) => (&self.v4, SocketAddr::from(([0, 0, 0, 0], 0))),
            SocketAddr::V6(_) => (&self.v6, SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))),
        };
        let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(endpoint) = &*slot {
            return Ok(endpoint.clone());
        }
        let runtime = quinn::default_runtime()
            .ok_or(NetError::Protocol("no async runtime for the QUIC endpoint"))?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            bind(local)?,
            runtime,
        )?;
        Ok(slot.insert(endpoint).clone())
    }

    fn bound(&self) -> impl Iterator<Item = quinn::Endpoint> {
        [&self.v4, &self.v6]
            .into_iter()
            .filter_map(|slot| slot.lock().unwrap_or_else(PoisonError::into_inner).clone())
    }

    /// Lets go of the sockets, so the next connection binds new ones. Connections on the old ones
    /// keep them until they end.
    fn release(&self) {
        for slot in [&self.v4, &self.v6] {
            slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        }
    }
}

/// Connects to `address` (`host`, `host:port`, an IP or `[v6]:port`). With `expected`, the
/// handshake fails unless the host presents that certificate.
pub async fn connect(
    identity: &Identity,
    address: &str,
    expected: Option<Fingerprint>,
) -> Result<quinn::Connection> {
    let endpoint = SessionEndpoint::default();
    let token = Arc::new(quinn::NoneTokenStore);
    endpoint.dial(identity, address, expected, token).await
}

/// What a client's sessions connect through. It outlives them, so that however one ends,
/// [`SessionEndpoint::close`] can see to it that the host hears.
#[derive(Default)]
pub struct SessionEndpoint {
    sockets: Sockets,
}

impl SessionEndpoint {
    /// Closes every connection and gives the hosts a moment to hear it. The runtime must not end
    /// before: a connection only sends its close from a task there, and a host that misses it
    /// keeps the session until its idle timeout.
    pub async fn close(&self) {
        for endpoint in self.sockets.bound() {
            endpoint.close((CloseCode::Normal as u32).into(), b"");
        }
        let heard = async {
            for endpoint in self.sockets.bound() {
                endpoint.wait_idle().await;
            }
        };
        if tokio::time::timeout(FAREWELL, heard).await.is_err() {
            tracing::debug!("a host may not have heard its session end");
        }
    }

    /// Connects to a paired host for a session, using the token it gave last.
    pub(crate) async fn connect(
        &self,
        identity: &Identity,
        host: &KnownHost,
        tokens: Option<&Tokens>,
    ) -> Result<quinn::Connection> {
        let token: Arc<dyn quinn::TokenStore> = match tokens {
            Some(tokens) => tokens.spend(host).await,
            None => Arc::new(quinn::NoneTokenStore),
        };
        self.dial(identity, &host.address, Some(host.fingerprint), token)
            .await
    }

    async fn dial(
        &self,
        identity: &Identity,
        address: &str,
        expected: Option<Fingerprint>,
        token: Arc<dyn quinn::TokenStore>,
    ) -> Result<quinn::Connection> {
        let remote = resolve(address).await?;
        let endpoint = self.sockets.toward(remote, bind)?;
        let transport = client_transport();
        dial(&endpoint, identity, remote, expected, transport, token).await
    }
}

fn presence_transport() -> quinn::TransportConfig {
    let mut config = quinn::TransportConfig::default();
    config.max_concurrent_bidi_streams(1u32.into());
    config.max_concurrent_uni_streams(0u32.into());
    config.receive_window((64u32 << 10).into());
    config.stream_receive_window((64u32 << 10).into());
    config.datagram_receive_buffer_size(None);
    config.keep_alive_interval(Some(Duration::from_secs(5)));
    config.max_idle_timeout(Some(quinn::VarInt::from_u32(20_000).into()));
    config
}

/// Watches share one small socket per address family, bound on first use.
#[derive(Default)]
pub struct PresenceEndpoint {
    tokens: Option<Tokens>,
    sockets: Sockets,
}

impl PresenceEndpoint {
    /// Watches collect the hosts' tokens in `tokens` for the sessions that follow, and use none:
    /// one tried every second or so on a device that is off would use up its token.
    pub fn collecting(tokens: Tokens) -> Self {
        Self {
            tokens: Some(tokens),
            ..Self::default()
        }
    }

    /// Moves the watches opened from here on to new sockets, as after this computer's addresses
    /// changed. Those already open stay on the old ones.
    pub fn renew(&self) {
        self.sockets.release();
    }

    pub(crate) async fn connect(
        &self,
        identity: &Identity,
        remote: SocketAddr,
        host: &KnownHost,
    ) -> Result<quinn::Connection> {
        match self.dial(identity, remote, host).await {
            // quinn gives up on an endpoint for good once its socket fails, and every watch
            // shares this one.
            Err(NetError::Connect(quinn::ConnectError::EndpointStopping)) => {
                warn!("the socket for checking devices failed; opening a new one");
                self.renew();
                self.dial(identity, remote, host).await
            }
            dialed => dialed,
        }
    }

    async fn dial(
        &self,
        identity: &Identity,
        remote: SocketAddr,
        host: &KnownHost,
    ) -> Result<quinn::Connection> {
        let bind = |local| bind_with_buffer(local, 64 << 10);
        let endpoint = self.sockets.toward(remote, bind)?;
        let token: Arc<dyn quinn::TokenStore> = match &self.tokens {
            Some(tokens) => tokens.collect(host),
            None => Arc::new(quinn::NoneTokenStore),
        };
        let expected = Some(host.fingerprint);
        let transport = presence_transport();
        dial(&endpoint, identity, remote, expected, transport, token).await
    }
}

async fn dial(
    endpoint: &quinn::Endpoint,
    identity: &Identity,
    remote: SocketAddr,
    expected: Option<Fingerprint>,
    transport: quinn::TransportConfig,
    token: Arc<dyn quinn::TokenStore>,
) -> Result<quinn::Connection> {
    let crypto = QuicClientConfig::try_from(tls::client_config(identity, expected)?)
        .map_err(|_| NetError::Protocol("TLS configuration has no QUIC cipher suite"))?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(Arc::new(transport));
    config.token_store(token);
    let connecting = endpoint.connect_with(config, remote, SERVER_NAME)?;
    connecting.await.map_err(NetError::from_connection)
}

/// The IP and port a user-typed address spells out, with the default port when it has none. None
/// for a name.
pub(crate) fn literal(address: &str) -> Option<SocketAddr> {
    let address = address.trim();
    address.parse().ok().or_else(|| {
        let ip = address.trim_matches(['[', ']']).parse::<IpAddr>().ok()?;
        Some(SocketAddr::new(ip, deskstream_proto::DEFAULT_PORT))
    })
}

/// Resolves a user-typed address, adding the default port when it has none.
pub async fn resolve(address: &str) -> Result<SocketAddr> {
    let address = address.trim();
    if let Some(addr) = literal(address) {
        return Ok(addr);
    }
    let with_port = match address.rsplit_once(':') {
        Some((_, port)) if port.parse::<u16>().is_ok() => address.to_owned(),
        _ => format!("{address}:{}", deskstream_proto::DEFAULT_PORT),
    };
    let resolve_error = |reason: String| NetError::Resolve {
        address: address.to_owned(),
        reason,
    };
    let mut addrs = tokio::net::lookup_host(&with_port)
        .await
        .map_err(|error| resolve_error(error.to_string()))?
        .collect::<Vec<_>>();
    // Prefer IPv4: VPN and LAN routes for it are the ones people configure.
    addrs.sort_by_key(|addr| addr.is_ipv6());
    addrs
        .into_iter()
        .next()
        .ok_or_else(|| resolve_error("no addresses".to_owned()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::SystemTime;

    use deskstream_proto::CloseCode;
    use tokio::net::UdpSocket;
    use tokio::sync::{mpsc, watch};
    use tokio::time::Instant;

    use super::*;

    fn known(host: &Identity, endpoint: &quinn::Endpoint) -> KnownHost {
        KnownHost {
            name: "Host".into(),
            address: endpoint.local_addr().unwrap().to_string(),
            fingerprint: host.fingerprint(),
        }
    }

    #[tokio::test]
    async fn presence_connections_share_a_source_port() {
        let host = Identity::generate().unwrap();
        let client = Identity::generate().unwrap();
        let server = host_endpoint(&host, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let address = server.local_addr().unwrap();
        let known = known(&host, &server);
        let endpoint = PresenceEndpoint::default();
        let connect = || endpoint.connect(&client, address, &known);
        let accept = || async { server.accept().await.unwrap().await.unwrap() };
        let (one, first) = tokio::join!(connect(), accept());
        let _one = one.unwrap();
        let (two, second) = tokio::join!(connect(), accept());
        let _two = two.unwrap();
        assert_eq!(first.remote_address(), second.remote_address());
        assert_ne!(first.stable_id(), second.stable_id());
    }

    #[tokio::test]
    async fn presence_outlives_its_socket_and_renews_it_when_asked() {
        let host = Identity::generate().unwrap();
        let client = Identity::generate().unwrap();
        let server = host_endpoint(&host, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let address = server.local_addr().unwrap();
        let known = known(&host, &server);
        let endpoint = PresenceEndpoint::default();
        let port = || async {
            let (opened, seen) = tokio::join!(endpoint.connect(&client, address, &known), async {
                server.accept().await.unwrap().await.unwrap()
            });
            let port = seen.remote_address().port();
            // Dropping either side would close the connection.
            ((opened.unwrap(), seen), port)
        };
        let (_first, first) = port().await;
        // An endpoint whose socket failed refuses connections just as a closed one does.
        for bound in endpoint.sockets.bound() {
            bound.close(0u32.into(), b"");
        }
        let (second, healed) = port().await;
        assert_ne!(first, healed);
        endpoint.renew();
        let (_third, renewed) = port().await;
        assert_ne!(healed, renewed);
        assert!(
            second.0.close_reason().is_none(),
            "an open watch stays open"
        );
    }

    /// The real time and some more.
    #[derive(Default)]
    struct Ahead(std::sync::atomic::AtomicU64);

    impl quinn::TimeSource for Ahead {
        fn now(&self) -> SystemTime {
            SystemTime::now() + Duration::from_secs(self.0.load(Ordering::Acquire))
        }
    }

    #[tokio::test]
    async fn an_expired_token_only_costs_the_retry() {
        let host = Identity::generate().unwrap();
        let client = Identity::generate().unwrap();
        let clock = Arc::new(Ahead::default());
        let mut config = host_config(&host).unwrap();
        config.time_source(Arc::clone(&clock) as Arc<dyn quinn::TimeSource>);
        let endpoint =
            quinn::Endpoint::server(config, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let known = known(&host, &endpoint);
        let dir = tempfile::tempdir().unwrap();
        let tokens = Tokens::new(dir.path().to_owned());
        // Connects as `Host::serve` accepts, and says whether that took a retry.
        let retried = async || {
            let accept = async {
                let mut retried = false;
                loop {
                    let incoming = endpoint.accept().await.unwrap();
                    if incoming.remote_address_validated() {
                        return (incoming.await.unwrap(), retried);
                    }
                    incoming.retry().unwrap();
                    retried = true;
                }
            };
            let sessions = SessionEndpoint::default();
            let connect = sessions.connect(&client, &known, Some(&tokens));
            let (connection, (_accepted, retried)) = tokio::join!(connect, accept);
            let _connection = connection.unwrap();
            // Kept on a blocking thread once it arrives, under another name while it is written.
            let kept = |entry: std::io::Result<std::fs::DirEntry>| {
                entry.unwrap().path().extension().is_none()
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                while !std::fs::read_dir(dir.path()).unwrap().any(kept) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the host's token is kept");
            retried
        };
        let lifetime = tokens::LIFETIME.as_secs();
        assert!(retried().await, "a new client");
        clock.0.fetch_add(lifetime - 60, Ordering::AcqRel);
        assert!(!retried().await, "a minute before the token expires");
        clock.0.fetch_add(lifetime + 60, Ordering::AcqRel);
        assert!(retried().await, "a minute after");
    }

    #[tokio::test]
    async fn addresses_get_the_default_port() {
        let port = deskstream_proto::DEFAULT_PORT;
        assert_eq!(
            resolve("10.1.2.3").await.unwrap(),
            SocketAddr::from(([10, 1, 2, 3], port))
        );
        assert_eq!(
            resolve("10.1.2.3:99").await.unwrap(),
            SocketAddr::from(([10, 1, 2, 3], 99))
        );
        assert_eq!(
            resolve("[::1]").await.unwrap(),
            SocketAddr::from((Ipv6Addr::LOCALHOST, port))
        );
        assert_eq!(resolve("localhost").await.unwrap().port(), port);
    }

    #[tokio::test]
    async fn a_host_on_another_alpn_reads_as_another_protocol_version() {
        let host = Identity::generate().unwrap();
        let mut tls = tls::server_config(&host).unwrap();
        tls.alpn_protocols = vec![b"elsewhere/1".to_vec()];
        let crypto = QuicServerConfig::try_from(tls).unwrap();
        let endpoint = quinn::Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(crypto)),
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap().to_string();
        let accepting = tokio::spawn(async move {
            let incoming = endpoint.accept().await.unwrap();
            assert!(incoming.await.is_err());
        });
        let client = Identity::generate().unwrap();
        let error = connect(&client, &address, Some(host.fingerprint()))
            .await
            .unwrap_err();
        assert!(
            matches!(error, NetError::Closed(CloseCode::VersionMismatch)),
            "{error}"
        );
        accepting.await.unwrap();
    }

    #[test]
    fn stream_priorities_order_control_above_video_above_transfers() {
        let frames = [0, 1, 2, (1 << 30) - 1].map(video_priority);
        assert!(CONTROL_PRIORITY > frames[0]);
        assert!(frames.is_sorted_by(|older, newer| older > newer));
        assert!(TRANSFER_PRIORITY < frames[3]);
    }

    #[tokio::test]
    async fn host_drains_frames_in_write_order_and_preempts_for_control() {
        let host_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let endpoint = host_endpoint(&host_id, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = endpoint.local_addr().unwrap().to_string();

        let server = tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            // The large earlier frame must complete before the small later one, while the control
            // stream, queued last, goes before that one too.
            let mut first = conn.open_uni().await.unwrap();
            first.set_priority(video_priority(0)).unwrap();
            let mut second = conn.open_uni().await.unwrap();
            second.set_priority(video_priority(1)).unwrap();
            let mut control = conn.open_uni().await.unwrap();
            control.set_priority(CONTROL_PRIORITY).unwrap();

            let mut big = vec![1u8; 256 << 10];
            big[0] = 1;
            let mut small = vec![2u8; 16 << 10];
            small[0] = 2;
            let ctrl = vec![3u8; 64];

            first.write_all(&big).await.unwrap();
            first.finish().unwrap();
            second.write_all(&small).await.unwrap();
            second.finish().unwrap();
            control.write_all(&ctrl).await.unwrap();
            control.finish().unwrap();

            // Keep the connection alive until the client finishes reading.
            conn.closed().await;
        });

        let conn = connect(&client_id, &addr, Some(host_id.fingerprint()))
            .await
            .unwrap();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::channel::<u8>(3);
        for _ in 0..3 {
            let mut stream = conn.accept_uni().await.unwrap();
            let done_tx = done_tx.clone();
            tokio::spawn(async move {
                let data = stream.read_to_end(1 << 20).await.unwrap();
                let _ = done_tx.send(data[0]).await;
            });
        }
        let mut order = Vec::with_capacity(3);
        for _ in 0..3 {
            order.push(
                tokio::time::timeout(Duration::from_secs(5), done_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        conn.close(quinn::VarInt::from_u32(CloseCode::Normal as u32), b"");
        server.await.unwrap();

        let first_pos = order.iter().position(|&id| id == 1).unwrap();
        let second_pos = order.iter().position(|&id| id == 2).unwrap();
        let control_pos = order.iter().position(|&id| id == 3).unwrap();
        assert!(
            first_pos < second_pos,
            "earlier larger video frame must finish before later smaller frame (order: {order:?})"
        );
        assert!(
            control_pos < second_pos,
            "higher-priority control stream must preempt later video frame (order: {order:?})"
        );
    }

    /// Passes packets on to `host`, and the host's back at 200 Mb/s, dropping them once 5 ms of
    /// them wait, as a switch does. Returns where the client connects.
    async fn limited(host: SocketAddr) -> SocketAddr {
        let near = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let far = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        far.connect(host).await.unwrap();
        let address = near.local_addr().unwrap();
        let (client, mut known) = watch::channel(None);
        let (carry, mut carried) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
        let (from_client, to_host) = (Arc::clone(&near), Arc::clone(&far));
        // Each ends with the test's runtime. A socket error here only loses a packet, as links do.
        tokio::spawn(async move {
            let mut packet = [0; 65_536];
            loop {
                if let Ok((len, from)) = from_client.recv_from(&mut packet).await {
                    client.send_replace(Some(from));
                    let _ = to_host.send(&packet[..len]).await;
                }
            }
        });
        tokio::spawn(async move {
            let mut packet = [0; 65_536];
            let mut free = Instant::now();
            loop {
                if let Ok(len) = far.recv(&mut packet).await {
                    let now = Instant::now();
                    free = free.max(now);
                    if free - now < Duration::from_millis(5) {
                        free += Duration::from_secs_f64(len as f64 * 8.0 / 200e6);
                        let _ = carry.send((free, packet[..len].to_vec()));
                    }
                }
            }
        });
        tokio::spawn(async move {
            while let Some((due, packet)) = carried.recv().await {
                tokio::time::sleep_until(due).await;
                let client = known.wait_for(Option::is_some).await.unwrap().unwrap();
                let _ = near.send_to(&packet, client).await;
            }
        });
        address
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn video_goes_ahead_of_a_file_that_fills_the_link() {
        const FRAMES: u64 = 40;
        let host_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let endpoint = host_endpoint(&host_id, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = limited(endpoint.local_addr().unwrap()).await.to_string();
        let server = tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            let mut file = conn.open_uni().await.unwrap();
            file.set_priority(TRANSFER_PRIORITY).unwrap();
            // Always has more queued, until the connection closes.
            tokio::spawn(async move { while file.write_all(&[0; 256 << 10]).await.is_ok() {} });
            // Long enough for the file to fill the link.
            tokio::time::sleep(Duration::from_millis(300)).await;
            for number in 0..FRAMES {
                let mut frame = conn.open_uni().await.unwrap();
                frame.set_priority(video_priority(number)).unwrap();
                frame.write_all(&[1; 30_000]).await.unwrap();
                frame.finish().unwrap();
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
            conn.closed().await;
        });
        let conn = connect(&client_id, &addr, Some(host_id.fingerprint()))
            .await
            .unwrap();
        let mut file = conn.accept_uni().await.unwrap();
        tokio::spawn(
            async move { while let Ok(Some(_)) = file.read_chunk(1 << 20, true).await {} },
        );
        let all = async {
            for _ in 0..FRAMES {
                let mut frame = conn.accept_uni().await.unwrap();
                assert_eq!(frame.read_to_end(1 << 20).await.unwrap().len(), 30_000);
            }
        };
        // They take about a second. Behind the file, none ever comes.
        tokio::time::timeout(Duration::from_secs(8), all)
            .await
            .expect("video arrives while a file is sent");
        conn.close(quinn::VarInt::from_u32(CloseCode::Normal as u32), b"");
        server.await.unwrap();
    }
}
