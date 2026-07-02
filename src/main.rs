#[cfg(all(feature = "splice", not(target_os = "linux")))]
compile_error!("Cannot enable splice feature on non-Linux targets");

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use eyre::{Context, ContextCompat, Result, bail, eyre};
use listenfd::ListenFd;
use tokio::io::AsyncWriteExt;
use tokio::net::UdpSocket;
use tokio::signal;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep};
use tokio_tfo::{TfoListener, TfoStream};
use tracing::{debug, error, info, trace, warn};

mod addr;

use crate::addr::{TargetAddr, normalize_addr};

/// Maximum size of a single UDP datagram payload.
const UDP_BUF_SIZE: usize = 65535;

async fn get_listener() -> Result<TfoListener> {
    let mut listenfd = ListenFd::from_env();

    let listener = listenfd
        .take_tcp_listener(0)
        .wrap_err("failed to get listener")?
        .wrap_err("listener not available")?;

    Ok(TfoListener::from_std(listener)?)
}

fn get_udp_socket() -> Result<UdpSocket> {
    let mut listenfd = ListenFd::from_env();

    let socket = listenfd
        .take_udp_socket(0)
        .wrap_err("failed to get udp socket")?
        .wrap_err("udp socket not available")?;

    socket
        .set_nonblocking(true)
        .wrap_err("failed to set udp socket non-blocking")?;

    Ok(UdpSocket::from_std(socket)?)
}

pub struct TargetConnection {
    pub stream: TfoStream,
    pub target: SocketAddr,
    pub normalized_target: SocketAddr,
}

async fn establish_proxy_connection(
    addr: SocketAddr,
    normalized_client: SocketAddr,
    normalized_target: SocketAddr,
    use_v2_header: bool,
) -> eyre::Result<TfoStream> {
    let mut stream = TfoStream::connect(addr).await?;
    stream.set_nodelay(true).wrap_err("failed to set nodelay")?;

    trace!(?addr, ?normalized_client, "initial connection set up");

    if use_v2_header {
        let header = ppp::v2::Builder::with_addresses(
            ppp::v2::Version::Two | ppp::v2::Command::Proxy,
            ppp::v2::Protocol::Stream,
            (normalized_client, normalized_target),
        )
        .build()
        .wrap_err("failed to build PROXY protocol v2 header")?;

        stream
            .write_all(&header)
            .await
            .wrap_err("failed to write PROXY header")?;
    } else {
        let addresses = match ppp::v1::Addresses::from((normalized_client, normalized_target)) {
            ppp::v1::Addresses::Unknown => bail!(
                "source & destination ip version mismatch: {} != {}",
                normalized_client,
                normalized_target,
            ),
            v => v,
        };

        stream
            .write_all(format!("{}", addresses).as_bytes())
            .await
            .wrap_err("failed to write PROXY header")?;
    };

    trace!(
        ?addr,
        ?normalized_client,
        use_v2_header,
        "wrote proxy header"
    );

    Ok(stream)
}

async fn connect_to_target(
    filtered_targets: &[SocketAddr],
    normalized_client: SocketAddr,
    use_v2_header: bool,
) -> Result<TargetConnection> {
    let mut result = None;
    let mut last_error = None;

    for addr in filtered_targets {
        let normalized_target = normalize_addr(*addr);

        match establish_proxy_connection(*addr, normalized_client, normalized_target, use_v2_header)
            .await
        {
            Ok(stream) => {
                debug!(?addr, "connection established");
                result = Some(TargetConnection {
                    stream,
                    target: *addr,
                    normalized_target,
                });
                break;
            }
            Err(err) => {
                debug!(?addr, ?err, "failed to establish connection, trying next");
                last_error = Some(err);
            }
        }
    }

    result.ok_or_else(|| {
        last_error
            .map(|err| eyre!("failed to connect to any target address: {:?}", err))
            .unwrap_or_else(|| eyre!("no target addresses to connect to"))
    })
}

async fn handle_client(
    client_stream: TfoStream,
    client_addr: SocketAddr,
    target_addr: Arc<TargetAddr>,
    strict_ip_version_mapping: bool,
    use_v2_header: bool,
) -> Result<()> {
    let normalized_client = normalize_addr(client_addr);
    debug!(?client_addr, ?normalized_client, "new inbound connection");

    client_stream.set_nodelay(true)?;

    let filtered_targets = target_addr
        .resolve(strict_ip_version_mapping.then_some(normalized_client))
        .await
        .wrap_err("failed to resolve target address")?;

    debug!(
        ?filtered_targets,
        ?target_addr.host,
        ?target_addr.port,
        "resolved target addresses"
    );

    let TargetConnection {
        stream: target_stream,
        target,
        normalized_target,
    } = connect_to_target(&filtered_targets, normalized_client, use_v2_header).await?;

    debug!(?target, ?client_addr, "connection established");

    bidirectional_copy(client_stream, target_stream).await?;

    debug!(?normalized_client, ?normalized_target, "connection closed");
    Ok(())
}

#[cfg(feature = "splice")]
async fn bidirectional_copy(mut a: TfoStream, mut b: TfoStream) -> eyre::Result<()> {
    tokio_splice2::copy_bidirectional(&mut a, &mut b).await?;
    Ok(())
}

#[cfg(not(feature = "splice"))]
async fn bidirectional_copy(mut a: TfoStream, mut b: TfoStream) -> eyre::Result<()> {
    let (a_to_b, b_to_a) = tokio::io::copy_bidirectional(&mut a, &mut b).await?;
    trace!(a_to_b, b_to_a, "copy finished");
    Ok(())
}

/// Handle for an active UDP client session. Datagrams received from the client on the shared
/// listening socket are forwarded to the session task via this channel.
struct UdpSession {
    tx: mpsc::UnboundedSender<Box<[u8]>>,
}

fn build_udp_proxy_header(
    normalized_client: SocketAddr,
    normalized_target: SocketAddr,
) -> Result<Vec<u8>> {
    ppp::v2::Builder::with_addresses(
        ppp::v2::Version::Two | ppp::v2::Command::Proxy,
        ppp::v2::Protocol::Datagram,
        (normalized_client, normalized_target),
    )
    .build()
    .wrap_err("failed to build PROXY protocol v2 header")
}

/// Drives a single UDP client session: resolves and connects to a target, forwards client
/// datagrams (prepending a PROXY v2 header to the first one), and relays backend replies back
/// to the client through the shared listening socket. Exits when idle for `idle_timeout` or when
/// the listening loop drops the sender.
async fn run_udp_session(
    listener: Arc<UdpSocket>,
    client_addr: SocketAddr,
    target_addr: Arc<TargetAddr>,
    mut rx: mpsc::UnboundedReceiver<Box<[u8]>>,
    idle_timeout: Duration,
    strict_ip_version_mapping: bool,
    header_mode: UdpHeaderMode,
) -> Result<()> {
    let normalized_client = normalize_addr(client_addr);
    debug!(?client_addr, ?normalized_client, "new udp session");

    let filtered_targets = target_addr
        .resolve(strict_ip_version_mapping.then_some(normalized_client))
        .await
        .wrap_err("failed to resolve target address")?;

    let target = *filtered_targets
        .first()
        .wrap_err("no target addresses to connect to")?;
    let normalized_target = normalize_addr(target);

    let bind_addr: SocketAddr = if target.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let backend = UdpSocket::bind(bind_addr)
        .await
        .wrap_err("failed to bind backend udp socket")?;
    backend
        .connect(target)
        .await
        .wrap_err("failed to connect backend udp socket")?;

    debug!(?target, ?client_addr, "udp session established");

    let header = build_udp_proxy_header(normalized_client, normalized_target)?;
    // In `First` mode the header is prepended once, then this flips true.
    let mut header_sent = false;

    let mut buf = vec![0u8; UDP_BUF_SIZE];
    let idle = sleep(idle_timeout);
    tokio::pin!(idle);

    loop {
        tokio::select! {
            maybe_payload = rx.recv() => {
                let Some(payload) = maybe_payload else {
                    // Listening loop dropped the sender; the session was evicted.
                    break;
                };
                idle.as_mut().reset(Instant::now() + idle_timeout);

                let prepend = match header_mode {
                    UdpHeaderMode::Every => true,
                    UdpHeaderMode::First => !header_sent,
                };

                if prepend {
                    let mut datagram = Vec::with_capacity(header.len() + payload.len());
                    datagram.extend_from_slice(&header);
                    datagram.extend_from_slice(&payload);
                    backend
                        .send(&datagram)
                        .await
                        .wrap_err("failed to forward datagram to target")?;
                    header_sent = true;
                } else {
                    backend
                        .send(&payload)
                        .await
                        .wrap_err("failed to forward datagram to target")?;
                }
            }

            result = backend.recv(&mut buf) => {
                let n = result.wrap_err("failed to receive datagram from target")?;
                idle.as_mut().reset(Instant::now() + idle_timeout);
                listener
                    .send_to(&buf[..n], client_addr)
                    .await
                    .wrap_err("failed to send datagram to client")?;
            }

            _ = &mut idle => {
                debug!(?client_addr, "udp session idle timeout");
                break;
            }
        }
    }

    debug!(?client_addr, ?normalized_target, "udp session closed");
    Ok(())
}

/// Controls how the PROXY protocol header is applied to forwarded UDP datagrams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum UdpHeaderMode {
    /// Prepend a PROXY v2 header to every datagram. Required by the PROXY protocol spec
    /// (2026/04/27 clarification) and robust to datagram loss/reordering.
    Every,
    /// Prepend a PROXY v2 header only to the first datagram of each client session. Lighter, but
    /// not spec-compliant; only for backends that read the client identity from the first datagram.
    First,
}

#[derive(Parser)]
#[command(name = "sd-proxy")]
#[command(about = "A simple TCP/UDP proxy with systemd socket activation and PROXY protocol support")]
struct Args {
    /// Target address to proxy to (HOST:PORT or HOST__PORT for systemd unit instances)
    #[arg(long, env = "TARGET", default_value = "127.0.0.1:8080")]
    target: TargetAddr,

    /// Whether to match client ip version with target ip version. Setting this option requires dual-stack support
    /// on backend services as well, and implies --target is DNS which will resolve both A and AAAA records.
    #[arg(long, env = "STRICT_IP_VERSION_MAPPING", default_value_t = false)]
    strict_ip_version_mapping: bool,

    /// Whether to use v2 PROXY header or not.
    #[arg(long, env = "USE_V2_HEADER", default_value_t = true)]
    use_v2_header: bool,

    /// Proxy UDP datagrams instead of TCP. The systemd socket must be a datagram socket
    /// (ListenDatagram=). See --udp-header-mode for how the PROXY header is applied.
    #[arg(long, env = "UDP", default_value_t = false)]
    udp: bool,

    /// How to apply the PROXY v2 header to forwarded UDP datagrams: `every` (spec-compliant,
    /// default) prepends it to every datagram; `first` prepends it only to the first datagram of
    /// each client session.
    #[arg(long, env = "UDP_HEADER_MODE", value_enum, default_value_t = UdpHeaderMode::Every)]
    udp_header_mode: UdpHeaderMode,

    /// UDP session idle timeout in seconds. A client's mapping is evicted after this much
    /// inactivity in either direction.
    #[arg(long, env = "UDP_TIMEOUT", default_value_t = 120)]
    udp_timeout: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "sd_proxy=info".into()),
        )
        .init();

    let args = Args::parse();
    let target_addr = Arc::new(args.target.clone());
    info!(?target_addr.host, ?target_addr.port, "target address");

    let mut sigint = signal::unix::signal(signal::unix::SignalKind::interrupt())?;

    if args.udp {
        if !args.use_v2_header {
            bail!("PROXY protocol v1 is not supported for UDP; --use-v2-header must be enabled");
        }
        run_udp(&args, target_addr, &mut sigint).await?;
    } else {
        run_tcp(&args, target_addr, &mut sigint).await?;
    }

    info!("proxy stopped");
    Ok(())
}

async fn run_tcp(
    args: &Args,
    target_addr: Arc<TargetAddr>,
    sigint: &mut signal::unix::Signal,
) -> Result<()> {
    let listener = get_listener().await?;
    let local_addr = listener.local_addr()?;
    info!(?local_addr, "listening (tcp)");

    loop {
        tokio::select! {
            _ = sigint.recv() => {
                info!("sigint received");
                break;
            }

            result = listener.accept() => {
                match result {
                    Ok((stream, addr)) => {
                        let target_addr = Arc::clone(&target_addr);
                        let strict_ip_version_mapping = args.strict_ip_version_mapping;
                        let use_v2_header = args.use_v2_header;
                        tokio::spawn(async move {
                            if let Err(err) = handle_client(stream, addr, target_addr, strict_ip_version_mapping, use_v2_header).await {
                                error!(?err, ?addr, "failed to handle client");
                            }
                        });
                    }
                    Err(err) => {
                        error!(?err, "failed to accept");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    Ok(())
}

async fn run_udp(
    args: &Args,
    target_addr: Arc<TargetAddr>,
    sigint: &mut signal::unix::Signal,
) -> Result<()> {
    let listener = Arc::new(get_udp_socket()?);
    let local_addr = listener.local_addr()?;
    let idle_timeout = Duration::from_secs(args.udp_timeout);
    let header_mode = args.udp_header_mode;
    info!(?local_addr, ?idle_timeout, ?header_mode, "listening (udp)");

    let mut sessions: HashMap<SocketAddr, UdpSession> = HashMap::new();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<SocketAddr>();
    let mut buf = vec![0u8; UDP_BUF_SIZE];

    loop {
        tokio::select! {
            _ = sigint.recv() => {
                info!("sigint received");
                break;
            }

            // A session task finished (idle timeout or error); drop its mapping.
            Some(client_addr) = done_rx.recv() => {
                sessions.remove(&client_addr);
                trace!(?client_addr, active_sessions = sessions.len(), "udp session removed");
            }

            result = listener.recv_from(&mut buf) => {
                let (n, client_addr) = match result {
                    Ok(pair) => pair,
                    Err(err) => {
                        error!(?err, "failed to receive udp datagram");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        continue;
                    }
                };

                let mut payload: Box<[u8]> = Box::from(&buf[..n]);

                // Try to deliver to an existing session; if its task has already exited, drop the
                // stale mapping and fall through to create a fresh one.
                if let Some(session) = sessions.get(&client_addr) {
                    match session.tx.send(payload) {
                        Ok(()) => continue,
                        Err(err) => {
                            sessions.remove(&client_addr);
                            payload = err.0;
                        }
                    }
                }

                let (tx, rx) = mpsc::unbounded_channel::<Box<[u8]>>();
                // Cannot fail: the receiver is live and owned by the task we spawn below.
                let _ = tx.send(payload);
                sessions.insert(client_addr, UdpSession { tx });

                let listener = Arc::clone(&listener);
                let target_addr = Arc::clone(&target_addr);
                let done_tx = done_tx.clone();
                let strict_ip_version_mapping = args.strict_ip_version_mapping;
                tokio::spawn(async move {
                    if let Err(err) = run_udp_session(
                        listener,
                        client_addr,
                        target_addr,
                        rx,
                        idle_timeout,
                        strict_ip_version_mapping,
                        header_mode,
                    )
                    .await
                    {
                        warn!(?err, ?client_addr, "udp session failed");
                    }
                    let _ = done_tx.send(client_addr);
                });

                trace!(?client_addr, active_sessions = sessions.len(), "udp session created");
            }
        }
    }

    Ok(())
}
