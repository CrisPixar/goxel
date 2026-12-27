//! QUIC session to an e4mc relay: broker lookup, control stream, and one
//! bridged TCP connection to the local server per guest stream.

use crate::proto::{self, ControlMessage, RelayInfo};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    Connecting,
    Online { domain: String, relay: String },
    Reconnecting { attempt: u32, error: String },
    Failed(String),
}

impl Status {
    pub fn label(&self) -> String {
        match self {
            Status::Idle => "tunnel: off".into(),
            Status::Connecting => "tunnel: connecting to e4mc relay...".into(),
            Status::Online { domain, .. } => format!("tunnel: {domain}"),
            Status::Reconnecting { attempt, error } => {
                format!("tunnel: reconnecting ({attempt}) - {error}")
            }
            Status::Failed(e) => format!("tunnel: failed - {e}"),
        }
    }
}

pub struct Shared {
    pub status: Mutex<Status>,
    pub stop: AtomicBool,
    pub guests: AtomicUsize,
    /// Chat lines the session wants shown; drained by the client tick.
    pub notices: Mutex<Vec<String>>,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            status: Mutex::new(Status::Idle),
            stop: AtomicBool::new(false),
            guests: AtomicUsize::new(0),
            notices: Mutex::new(Vec::new()),
        }
    }
    fn set(&self, status: Status) {
        *self.status.lock().unwrap() = status;
    }
    fn notice(&self, line: String) {
        self.notices.lock().unwrap().push(line);
    }
}

pub struct Config {
    /// Local Minecraft server port to publish (the LAN/integrated server).
    pub local_port: u16,
    /// Explicit relay host; None means ask the broker.
    pub relay_host: Option<String>,
    pub relay_port: u16,
}

/// Start the tunnel on its own thread with a small tokio runtime.
/// Reconnects with backoff until `shared.stop` is set; the assigned domain
/// may change after a reconnect.
pub fn start(shared: Arc<Shared>, config: Config) {
    shared.stop.store(false, Ordering::SeqCst);
    std::thread::Builder::new()
        .name("starling-tunnel".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    shared.set(Status::Failed(format!("runtime: {e}")));
                    return;
                }
            };
            let _ = rustls::crypto::ring::default_provider().install_default();
            runtime.block_on(async move {
                let mut attempt = 0u32;
                loop {
                    if shared.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    shared.set(if attempt == 0 {
                        Status::Connecting
                    } else {
                        Status::Reconnecting {
                            attempt,
                            error: "retrying".into(),
                        }
                    });
                    match run_once(&shared, &config).await {
                        Ok(()) => break, // stopped cleanly
                        Err(e) => {
                            if shared.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            attempt += 1;
                            log::warn!("[starling_tunnel] session error: {e}");
                            shared.set(Status::Reconnecting {
                                attempt,
                                error: e.to_string(),
                            });
                            if attempt == 1 {
                                shared.notice(format!(
                                    "[tunnel] connection lost ({e}), reconnecting; the address may change"
                                ));
                            }
                            let backoff = Duration::from_secs((2u64 << attempt.min(4)).min(30));
                            tokio::time::sleep(backoff).await;
                        }
                    }
                }
                shared.set(Status::Idle);
            });
        })
        .ok();
}

async fn run_once(shared: &Arc<Shared>, config: &Config) -> io::Result<()> {
    let relay = match &config.relay_host {
        Some(host) => RelayInfo {
            id: "custom".into(),
            host: host.clone(),
            port: config.relay_port,
        },
        None => broker_relay().await.unwrap_or_else(|e| {
            log::warn!("[starling_tunnel] broker failed ({e}), using fallback relay");
            RelayInfo {
                id: "fallback".into(),
                host: proto::FALLBACK_RELAY_HOST.into(),
                port: proto::FALLBACK_RELAY_PORT,
            }
        }),
    };
    log::info!("[starling_tunnel] using relay {} ({}:{})", relay.id, relay.host, relay.port);

    let remote: SocketAddr = (relay.host.as_str(), relay.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "relay host did not resolve"))?;

    let mut endpoint = quinn::Endpoint::client("[::]:0".parse().unwrap())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    endpoint.set_default_client_config(client_config()?);
    let connection = endpoint
        .connect(remote, &relay.host)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, e.to_string()))?;

    // Control stream: probe + request a domain, like the Java mod.
    let (mut send, mut recv) = connection
        .open_bi()
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    send.write_all(&proto::probe_capabilities())
        .await
        .map_err(io::Error::from)?;
    send.write_all(&proto::request_domain_assignment())
        .await
        .map_err(io::Error::from)?;

    let shared_ctl = shared.clone();
    let relay_label = format!("{}:{}", relay.host, relay.port);
    let control = tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match recv.read(&mut chunk).await {
                Ok(Some(n)) => {
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some((len, used)) = proto::decode_varint(&buf) {
                        if buf.len() < used + len as usize {
                            break;
                        }
                        let json = String::from_utf8_lossy(&buf[used..used + len as usize])
                            .into_owned();
                        buf.drain(..used + len as usize);
                        match proto::parse_control_message(&json) {
                            ControlMessage::DomainAssignmentComplete { domain } => {
                                log::info!("[starling_tunnel] domain assigned: {domain}");
                                shared_ctl.notice(format!(
                                    "[tunnel] your world is public at {domain} - friends join with this address, no mods needed"
                                ));
                                shared_ctl.set(Status::Online {
                                    domain,
                                    relay: relay_label.clone(),
                                });
                            }
                            ControlMessage::RequestMessageBroadcast { message } => {
                                shared_ctl.notice(format!("[tunnel] {message}"));
                            }
                            other => {
                                log::debug!("[starling_tunnel] control message: {other:?}");
                            }
                        }
                    }
                }
                _ => break,
            }
        }
    });

    // Guest streams: the relay opens one bidi stream per joining player;
    // bridge each to the local server byte for byte.
    let local_port = config.local_port;
    let guests = shared.clone();
    let accept_loop = async move {
        loop {
            match connection.accept_bi().await {
                Ok((mut send, mut recv)) => {
                    let guests = guests.clone();
                    tokio::spawn(async move {
                        guests.guests.fetch_add(1, Ordering::SeqCst);
                        let result = bridge(send, recv, local_port).await;
                        guests.guests.fetch_sub(1, Ordering::SeqCst);
                        if let Err(e) = result {
                            log::debug!("[starling_tunnel] guest bridge ended: {e}");
                        }
                    });
                }
                Err(e) => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, e.to_string())),
            }
        }
    };

    // No tokio macros: the on-device compiler's vendored registry has no
    // tokio-macros, so poll the accept task instead of select!.
    let mut accept_task = tokio::spawn(accept_loop);
    let result = loop {
        if shared.stop.load(Ordering::SeqCst) {
            accept_task.abort();
            break Ok(());
        }
        if accept_task.is_finished() {
            break match (&mut accept_task).await {
                Ok(r) => r,
                Err(e) => Err(io::Error::new(io::ErrorKind::Other, e.to_string())),
            };
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    control.abort();
    endpoint.close(0u32.into(), b"starling tunnel stop");
    result
}

async fn bridge(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    local_port: u16,
) -> io::Result<()> {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", local_port)).await?;
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let up = async move {
        tokio::io::copy(&mut recv, &mut tcp_write).await?;
        tokio::io::AsyncWriteExt::shutdown(&mut tcp_write).await
    };
    let down = async move {
        tokio::io::copy(&mut tcp_read, &mut send).await?;
        let _ = send.finish();
        Ok::<(), io::Error>(())
    };
    let up_task = tokio::spawn(up);
    let down_result = down.await;
    let up_result = up_task.await.map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    up_result?;
    down_result
}

fn client_config() -> io::Result<quinn::ClientConfig> {
    let roots = rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    );
    let mut crypto = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    crypto.alpn_protocols = vec![proto::ALPN.to_vec()];
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(crypto)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let mut config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(
        Duration::from_secs(10)
            .try_into()
            .map_err(|e: quinn::VarIntBoundsExceeded| {
                io::Error::new(io::ErrorKind::Other, e.to_string())
            })?,
    ));
    transport.keep_alive_interval(Some(Duration::from_secs(3)));
    // Guests arrive as relay-opened bidirectional streams; without this the
    // relay cannot open any (the Java mod sets 512 too).
    transport.max_concurrent_bidi_streams(512u32.into());
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// Ask the e4mc broker for the nearest relay over HTTPS. Minimal HTTP/1.1
/// over rustls; no HTTP client dependency.
async fn broker_relay() -> io::Result<RelayInfo> {
    let host = proto::BROKER_URL
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("broker.e4mc.link");
    let addr: SocketAddr = (host, 443)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "broker did not resolve"))?;
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let crypto = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let mut conn = rustls::ClientConnection::new(Arc::new(crypto), server_name)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let mut sock = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);
    use std::io::{Read, Write};
    tls.write_all(
        format!(
            "GET /getBestRelay HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )?;
    let mut response = String::new();
    tls.read_to_string(&mut response)?;
    let body = response
        .split("\r\n\r\n")
        .nth(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "broker response had no body"))?;
    proto::parse_broker_response(body)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "broker response unparseable"))
}
