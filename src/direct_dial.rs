//! The client's direct (raw QUIC) connection to a host, dialled here so the
//! client reports the host's own reason when the host ends the session.
//!
//! `moq_native::Client::connect` hands the moq session a
//! `web_transport_quinn::Session`. When the host closes the connection, the
//! client's moq driver notices the dead streams and closes the session
//! itself ("session terminated"): in raw QUIC mode that calls
//! `quinn::Connection::close`, which replaces the connection's error (the
//! host's `ApplicationClosed` with its reason) with `LocallyClosed`, and
//! web-transport-quinn records `LocallyClosed` as the session's error too.
//! Whoever reads the reason after that sees only "connection error: closed";
//! whether the reader or the driver ran first decided it (about one close in
//! seven in a loopback measurement).
//!
//! [`KeepPeerClose`] removes that ordering: a close asked for after the
//! connection has already closed does nothing, so the first close (the
//! host's) stays the connection's error. The driver only closes after it has
//! seen the connection fail, so its close always comes after the host's.
//! Upstream: web-transport-quinn's raw-QUIC `close` could skip an already
//! closed connection the same way.

use anyhow::{Context, Result};
use moq_native::quinn::web_transport_quinn;
use web_transport_quinn::{generic as transport, quinn};

/// A `web_transport_quinn::Session` whose `close` leaves an already closed
/// connection (and its peer's reason) alone.
#[derive(Clone)]
pub struct KeepPeerClose(pub web_transport_quinn::Session);

impl transport::Session for KeepPeerClose {
    type SendStream = web_transport_quinn::SendStream;
    type RecvStream = web_transport_quinn::RecvStream;
    type Error = web_transport_quinn::SessionError;

    async fn accept_uni(&self) -> Result<Self::RecvStream, Self::Error> {
        transport::Session::accept_uni(&self.0).await
    }

    async fn accept_bi(&self) -> Result<(Self::SendStream, Self::RecvStream), Self::Error> {
        transport::Session::accept_bi(&self.0).await
    }

    async fn open_bi(&self) -> Result<(Self::SendStream, Self::RecvStream), Self::Error> {
        transport::Session::open_bi(&self.0).await
    }

    async fn open_uni(&self) -> Result<Self::SendStream, Self::Error> {
        transport::Session::open_uni(&self.0).await
    }

    fn send_datagram(&self, payload: bytes::Bytes) -> Result<(), Self::Error> {
        transport::Session::send_datagram(&self.0, payload)
    }

    async fn recv_datagram(&self) -> Result<bytes::Bytes, Self::Error> {
        transport::Session::recv_datagram(&self.0).await
    }

    fn max_datagram_size(&self) -> usize {
        transport::Session::max_datagram_size(&self.0)
    }

    fn protocol(&self) -> Option<&str> {
        transport::Session::protocol(&self.0)
    }

    fn close(&self, code: u32, reason: &str) {
        // Checked under quinn's state lock; once set, a connection's error
        // only changes by a local close, which this skips.
        if self.0.close_reason().is_none() {
            transport::Session::close(&self.0, code, reason);
        }
    }

    async fn closed(&self) -> Self::Error {
        transport::Session::closed(&self.0).await
    }

    fn stats(&self) -> impl transport::Stats {
        transport::Session::stats(&self.0)
    }
}

/// The host answered with another certificate than the one approved for
/// this desktop: most often it was reinstalled (a new identity), otherwise
/// something else answers at its address. Never trusted; the user pairs
/// again, which approves the new identity knowingly.
#[derive(Debug, Clone, Copy)]
pub struct IdentityChanged;

impl std::fmt::Display for IdentityChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the host's identity does not match the one approved for this desktop")
    }
}

/// A QUIC endpoint configured as `moq_native` configures its quinn client
/// (transport settings from `config.quic`, a dual-stack socket on
/// `config.bind` with enlarged buffers). Its connections keep it running.
/// With one pinned fingerprint, the returned flag turns true once a host
/// presents another certificate ([`IdentityChanged`]).
fn endpoint(
    config: &moq_native::ClientConfig,
) -> Result<(
    quinn::Endpoint,
    bool,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
)> {
    let socket = moq_native::bind::udp(config.bind)?;
    // `bind::udp` makes a v6 socket dual-stack where the platform allows.
    let dual_stack = socket.local_addr()?.is_ipv6();
    let quic = config.quic.resolve();
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(quic.idle_timeout.try_into()?));
    transport.keep_alive_interval(quic.keep_alive);
    if !quic.mtu_discovery {
        transport.mtu_discovery_config(None);
    }
    let streams = quinn::VarInt::from_u64(quic.max_streams).unwrap_or(quinn::VarInt::MAX);
    transport.max_concurrent_bidi_streams(streams);
    transport.max_concurrent_uni_streams(streams);
    if let Some(gso) = quic.gso {
        transport.enable_segmentation_offload(gso);
    }
    // moq_native's default family (delay-based: BBR).
    transport.congestion_controller_factory(match quic.congestion_control {
        Some(moq_native::quic::CongestionControl::Loss) => {
            std::sync::Arc::new(quinn::congestion::CubicConfig::default())
                as std::sync::Arc<dyn quinn::congestion::ControllerFactory + Send + Sync>
        }
        _ => std::sync::Arc::new(quinn::congestion::BbrConfig::default()),
    });
    let mismatch = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut client = quinn::ClientConfig::new(std::sync::Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from({
            let mut tls = config.tls.build()?;
            // The same check as `moq_native`'s pin, which only says
            // "fingerprint mismatch" in a string: this one says so in a flag.
            if let [pinned] = config.tls.fingerprint.as_slice() {
                let provider = crate::p2p::crypto_provider();
                tls.dangerous()
                    .set_certificate_verifier(std::sync::Arc::new(crate::p2p::Pinned {
                        fingerprint: moq_native::tls::parse_fingerprint(pinned)?,
                        provider,
                        mismatch: Some(mismatch.clone()),
                    }));
            }
            tls.alpn_protocols = config
                .versions()
                .alpns()
                .iter()
                .map(|alpn| alpn.as_bytes().to_vec())
                .collect();
            tls
        })?,
    ));
    client.transport_config(std::sync::Arc::new(transport));
    let runtime = quinn::default_runtime().context("no async runtime for QUIC")?;
    let mut endpoint = quinn::Endpoint::new(Default::default(), None, socket, runtime)?;
    endpoint.set_default_client_config(client);
    Ok((endpoint, dual_stack, mismatch))
}

/// QUIC handshakes with every address at once; the first to complete wins
/// and the others are dropped (which closes them). A dead address (an
/// IPv6 route that goes nowhere, a stale DNS entry) then costs nothing
/// while another answers, where trying in turn spent the whole attempt's
/// bound on it. Only the QUIC handshake is raced: the MoQ session (and
/// with it the sign-in) is set up on the winner alone, so the host never
/// sees two sessions from one attempt.
async fn first_connection(
    endpoint: &quinn::Endpoint,
    addresses: &[std::net::SocketAddr],
    server_name: &str,
) -> Result<(std::net::SocketAddr, quinn::Connection)> {
    use futures_util::StreamExt;
    let mut attempts: futures_util::stream::FuturesUnordered<_> = addresses
        .iter()
        .map(|&address| async move {
            let result = async { anyhow::Ok(endpoint.connect(address, server_name)?.await?) };
            (address, result.await)
        })
        .collect();
    let mut last = None;
    while let Some((address, result)) = attempts.next().await {
        match result {
            Ok(connection) => return Ok((address, connection)),
            Err(error) => last = Some(error.context(format!("{address}"))),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no reachable address")))
}

/// Dial `url` (`moqt://host:port/path?query`) and complete the MoQ
/// handshake, publishing `publish` and receiving the host's broadcasts into
/// `subscribe`; the session's driver runs on the current runtime. As
/// `moq_native::Client::connect` does for raw QUIC, except that the session
/// keeps the host's close reason ([`KeepPeerClose`]), the resolved
/// addresses are raced ([`first_connection`]) and a host with another
/// certificate fails with [`IdentityChanged`].
pub async fn connect(
    config: &moq_native::ClientConfig,
    url: url::Url,
    publish: &moq_net::origin::Producer,
    subscribe: moq_net::origin::Producer,
) -> Result<moq_net::Session> {
    anyhow::ensure!(
        url.scheme() == "moqt",
        "direct connections use moqt:// URLs"
    );
    let host = url.host_str().context("no host in the address")?.to_owned();
    let port = url.port().context("no port in the address")?;
    let versions = config.versions();
    // Raw QUIC carries no request URI: the path and query go in the SETUP.
    let target = match url.query().filter(|query| !query.is_empty()) {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let moq = moq_net::Client::new()
        .with_versions(versions)
        .with_publisher(publish)
        .with_subscriber(subscribe)
        .with_path(target);
    let (endpoint, dual_stack, mismatch) = endpoint(config)?;
    let local_v6 = endpoint.local_addr()?.is_ipv6();
    let server_name = config.tls.host_name.clone().unwrap_or_else(|| {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned()
    });
    let attempt = async {
        let lookup = host.trim_start_matches('[').trim_end_matches(']');
        let mut addresses = Vec::new();
        for address in tokio::net::lookup_host((lookup, port)).await? {
            // A v6 socket reaches IPv4 only when dual-stack (as mapped
            // addresses); a v4 socket never reaches IPv6.
            let address = match (address, local_v6) {
                (std::net::SocketAddr::V4(v4), true) if dual_stack => {
                    std::net::SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
                }
                (std::net::SocketAddr::V4(_), true) | (std::net::SocketAddr::V6(_), false) => {
                    continue;
                }
                (address, _) => address,
            };
            if !addresses.contains(&address) {
                addresses.push(address);
            }
        }
        anyhow::ensure!(!addresses.is_empty(), "{host} has no reachable address");
        let (address, connection) = first_connection(&endpoint, &addresses, &server_name).await?;
        let transport = web_transport_quinn::Session::raw(connection);
        let (session, driver) = moq.connect(KeepPeerClose(transport)).await?;
        tracing::debug!(version = %session.version(), %address, "connected");
        tokio::spawn(driver);
        anyhow::Ok(session)
    };
    // The bound moq_native puts on a dial and its handshake.
    let result = tokio::time::timeout(config.resolved_connect_timeout(), attempt)
        .await
        .context("connection timed out")
        .and_then(|result| result);
    // Whatever else failed, a host with another certificate is the reason.
    result.map_err(|error| {
        if mismatch.load(std::sync::atomic::Ordering::Relaxed) {
            error.context(IdentityChanged)
        } else {
            error
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host on the loopback interface and a client dialled to it with
    /// `dial`: the host's moq session and what the client dialled.
    async fn pair<T>(
        dial: impl AsyncFnOnce(moq_native::ClientConfig, url::Url) -> T,
    ) -> (moq_native::Server, moq_net::Session, T) {
        let version: moq_net::Version = crate::protocol::WIRE_VERSION.parse().unwrap();
        let mut server = moq_native::ServerConfig::default();
        server.bind = Some("127.0.0.1:0".into());
        server.version = vec![version];
        server.tls.generate = vec!["teleport.local".into()];
        let mut server = server.init().unwrap();
        let mut client = moq_native::ClientConfig::default();
        client.tls.fingerprint = vec![server.certificates().fingerprints()[0].clone()];
        client.version = vec![version];
        let url = format!("moqt://{}/teleport/test", server.local_addr().unwrap())
            .parse()
            .unwrap();
        let (accepted, dialled) = tokio::join!(
            async {
                let request = server.accept().await.unwrap();
                request
                    .with_publisher(moq_net::Origin::random().produce())
                    .with_subscriber(moq_net::Origin::random().produce())
                    .ok()
                    .await
                    .unwrap()
            },
            dial(client, url)
        );
        (server, accepted, dialled)
    }

    /// A MoQ connection over `web_transport_quinn`, wrapped by `wrap`: its
    /// transport, the wrapped transport, its session and its driver's task,
    /// which `stop` ends once the handshake is done (so nothing but the test
    /// closes the session).
    async fn undriven<S: transport::Session>(
        config: moq_native::ClientConfig,
        url: url::Url,
        wrap: impl FnOnce(web_transport_quinn::Session) -> S,
    ) -> (
        web_transport_quinn::Session,
        S,
        moq_net::Session,
        tokio::task::JoinHandle<std::result::Result<(), moq_net::Error>>,
    ) {
        let (endpoint, _, _) = endpoint(&config).unwrap();
        let address = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
        let connection = endpoint
            .connect(address.parse().unwrap(), "teleport.local")
            .unwrap()
            .await
            .unwrap();
        let plain = web_transport_quinn::Session::raw(connection);
        let wrapped = wrap(plain.clone());
        let (session, driver) = moq_net::Client::new()
            .with_versions(config.versions())
            .with_path(url.path())
            .connect(wrapped.clone())
            .await
            .unwrap();
        // The handshake (SETUP) runs in the driver.
        (plain, wrapped, session, tokio::spawn(driver))
    }

    /// Stop a client's driver: from here only the test closes its session.
    /// The host has completed the handshake (`pair` returned), so the
    /// connection is established; awaiting the cancelled task is the signal
    /// that the driver will not run again.
    async fn stop(driver: tokio::task::JoinHandle<std::result::Result<(), moq_net::Error>>) {
        driver.abort();
        assert!(driver.await.unwrap_err().is_cancelled());
    }

    /// The interleaving that lost the reason, in order: the host closes,
    /// the client's connection sees it, then the client closes its session
    /// itself (as its moq driver does, "session terminated"). Returns what
    /// the client then reads as the reason.
    async fn host_close_then_local_close<S: transport::Session>(
        host: &moq_net::Session,
        plain: &web_transport_quinn::Session,
        client: &S,
    ) -> String {
        host.abort(moq_net::Error::Transport(
            "host session failed: capture unavailable".into(),
        ));
        // Nothing on this side has closed yet: this is the host's close.
        let first = plain.closed().await;
        assert!(first.to_string().contains("capture unavailable"), "{first}");
        client.close(1, "");
        client.closed().await.to_string()
    }

    /// Without [`KeepPeerClose`] the client's own close replaces the host's
    /// reason: the dependency behaviour this module works around.
    #[tokio::test]
    async fn a_plain_session_loses_the_hosts_reason() {
        let (_server, host, (plain, client, _session, driver)) =
            pair(async |config, url| undriven(config, url, |plain| plain).await).await;
        stop(driver).await;
        let seen = host_close_then_local_close(&host, &plain, &client).await;
        assert_eq!(seen, "connection error: closed");
    }

    #[tokio::test]
    async fn the_hosts_reason_survives_the_clients_own_close() {
        let (_server, host, (plain, client, _session, driver)) =
            pair(async |config, url| undriven(config, url, KeepPeerClose).await).await;
        stop(driver).await;
        let seen = host_close_then_local_close(&host, &plain, &client).await;
        assert!(
            seen.contains("closed by peer: transport: host session failed: capture unavailable"),
            "{seen}"
        );
    }

    /// End to end through [`connect`] and the moq session the client
    /// reads: the host's reason, never "closed".
    #[tokio::test]
    async fn a_connected_client_reads_the_hosts_reason() {
        let outgoing = moq_net::Origin::random().produce();
        let (_server, host, client) = pair(async |config, url| {
            connect(&config, url, &outgoing, moq_net::Origin::random().produce())
                .await
                .unwrap()
        })
        .await;
        host.abort(moq_net::Error::Transport(
            "host session failed: capture unavailable".into(),
        ));
        let seen = client.closed().await.to_string();
        assert!(
            seen.contains("host session failed: capture unavailable"),
            "{seen}"
        );
    }

    /// A host reinstalled at the same address: another certificate. The
    /// dial says so in a type (not only in rustls's words), and the card
    /// asks to pair again instead of retrying every few seconds forever.
    #[tokio::test]
    async fn another_certificate_at_the_address_is_an_identity_change() {
        use crate::connection::{Action, Command, Context, Failure, Kind, Machine, State};
        let version: moq_net::Version = crate::protocol::WIRE_VERSION.parse().unwrap();
        let mut server = moq_native::ServerConfig::default();
        server.bind = Some("127.0.0.1:0".into());
        server.version = vec![version];
        server.tls.generate = vec!["teleport.local".into()];
        let mut server = server.init().unwrap();
        let mut client = moq_native::ClientConfig::default();
        // The identity approved before the reinstall.
        client.tls.fingerprint = vec!["ab".repeat(32)];
        client.version = vec![version];
        let url = format!("moqt://{}/teleport/test", server.local_addr().unwrap())
            .parse()
            .unwrap();
        // The host side never completes; the handshake fails on the client.
        let _accepting = tokio::spawn(async move { server.accept().await.map(|_| ()) });
        let error = connect(
            &client,
            url,
            &moq_net::Origin::random().produce(),
            moq_net::Origin::random().produce(),
        )
        .await
        .err()
        .expect("another certificate must not connect");
        assert!(
            error.downcast_ref::<IdentityChanged>().is_some(),
            "{error:#}"
        );
        let (mut machine, _) = Machine::start(Kind {
            auto: true,
            single_use: false,
            agent: false,
        });
        machine.failed(
            Some(Failure::IdentityChanged),
            format!("{error:#}"),
            std::time::Instant::now(),
        );
        assert_eq!(machine.state(), &State::IdentityChanged);
        // No signal retries it: only the user, knowingly.
        assert_eq!(
            machine.signal(
                crate::connection::Signal::NetworkChanged,
                std::time::Instant::now()
            ),
            Command::Nothing
        );
        let view = machine.view(&Context {
            name: "Studio".into(),
            wake: false,
            relay: false,
        });
        assert!(view.title.contains("identity changed"), "{}", view.title);
        let primary = view.buttons.iter().find(|button| button.primary).unwrap();
        assert_eq!(primary.action, Action::SignIn);
        assert_eq!(primary.label, "Pair again…");
        assert_eq!(machine.act(Action::SignIn), Command::SignIn);
    }

    /// Every resolved address is dialled at once: a dead first address (an
    /// IPv6 route to nowhere) does not hold up the one that answers. Its
    /// handshake would only end at the idle timeout, set to a day here, so
    /// trying in turn would not finish; the dead address being dialled at
    /// all is read from its socket, not assumed.
    #[tokio::test]
    async fn a_dead_address_does_not_hold_up_a_live_one() {
        let (_server, _host, (dead, winner, _session)) = pair(async |mut config, url| {
            config.quic.idle_timeout = Some(std::time::Duration::from_secs(24 * 3600));
            let dead = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let live: std::net::SocketAddr =
                format!("{}:{}", url.host_str().unwrap(), url.port().unwrap())
                    .parse()
                    .unwrap();
            let (endpoint, _, _) = endpoint(&config).unwrap();
            let addresses = [dead.local_addr().unwrap(), live];
            let (winner, connection) = first_connection(&endpoint, &addresses, "teleport.local")
                .await
                .unwrap();
            // The host's side of `pair` completes the MoQ handshake.
            let transport = web_transport_quinn::Session::raw(connection);
            let (session, driver) = moq_net::Client::new()
                .with_versions(config.versions())
                .with_path(url.path())
                .connect(KeepPeerClose(transport))
                .await
                .unwrap();
            tokio::spawn(driver);
            (dead, winner, session)
        })
        .await;
        assert_ne!(winner, dead.local_addr().unwrap());
        // The dead address got the same handshake, at the same time.
        let mut datagram = [0; 2048];
        dead.recv_from(&mut datagram).await.unwrap();
    }
}
