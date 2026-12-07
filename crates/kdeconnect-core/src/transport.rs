use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use rustls::pki_types::ServerName;
use socket2::TcpKeepalive;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt, BufReader, split},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::{debug, error, info, warn};

use crate::{
    device::DeviceId,
    filetransfer::{FileTransfer, copy_payload},
    plugin_config,
    protocol::{DeviceType, Identity, PacketType, ProtocolPacket},
    trust::TrustStore,
};

pub const DEFAULT_LISTEN_PORT: u16 = 1716;
pub const DEFAULT_LISTEN_ADDR: SocketAddr = SocketAddr::V4(SocketAddrV4::new(
    Ipv4Addr::UNSPECIFIED,
    DEFAULT_LISTEN_PORT,
));
pub const BROADCAST_ADDR: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, DEFAULT_LISTEN_PORT));

trait AsyncReadWrite: tokio::io::AsyncRead + tokio::io::AsyncWrite {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + ?Sized> AsyncReadWrite for T {}

/// Monotonically increasing counter — each accepted/initiated connection gets
/// a unique ID so that `Disconnected` events can be matched to the exact
/// connection that generated them, preventing stale disconnects from
/// incorrectly wiping a newer live connection out of `writer_map`.
static CONN_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum TransportEvent {
    IncomingPacket {
        addr: SocketAddr,
        id: DeviceId,
        raw: String,
    },
    NewConnection {
        addr: SocketAddr,
        id: DeviceId,
        name: String,
        device_type: DeviceType,
        protocol_version: usize,
        /// Peer certificate (DER) presented in this TLS session.
        certificate: Vec<u8>,
        write_tx: mpsc::UnboundedSender<crate::Sendable>,
        /// Unique ID for this connection instance.
        conn_id: u64,
    },
    /// Emitted when either half of the connection ends.
    /// `conn_id` must match the stored value for this device before core
    /// removes the writer_map entry; a mismatch means a newer connection
    /// has already replaced this one.
    Disconnected { id: DeviceId, conn_id: u64 },
}

/// Build a raw `kdeconnect.identity` packet ready to write to a socket.
/// Used for both pre-TLS and post-TLS identity exchange on both transports.
fn identity_raw(identity: &Identity) -> anyhow::Result<Vec<u8>> {
    ProtocolPacket::from_body(PacketType::Identity, identity).as_raw()
}

/// A peer must present a certificate whose common name is its device ID,
/// and a paired peer must present the certificate stored at pairing time.
/// Returns the DER certificate on success.
fn check_peer_certificate(
    id: &DeviceId,
    certs: Option<&[rustls::pki_types::CertificateDer<'_>]>,
    trust: &TrustStore,
) -> Result<Vec<u8>, String> {
    let cert = certs
        .and_then(|c| c.first())
        .ok_or("peer sent no certificate")?;
    if crate::crypto::common_name(cert).as_deref() != Some(id.0.as_str()) {
        return Err("certificate common name does not match device ID".into());
    }
    match trust.certificate(id) {
        Some(stored) if stored.as_ref() != cert.as_ref() => {
            Err("certificate does not match the one stored for the paired device".into())
        }
        _ => Ok(cert.to_vec()),
    }
}

/// Completes the identity/TLS handshake once a TCP stream to the peer exists.
/// KDE Connect makes the TCP initiator the TLS server, so the TLS role depends
/// on whether this stream was accepted or initiated locally.
///
/// Callers should spawn this rather than awaiting it inline, so a slow or
/// stalled peer can't block the accept/recv loop from handling others.
/// The parts of a transport every handshake needs.
#[derive(Clone)]
struct Handshake {
    identity: Arc<Identity>,
    client_config: Arc<rustls::ClientConfig>,
    server_config: Arc<rustls::ServerConfig>,
    trust: TrustStore,
    event_tx: mpsc::UnboundedSender<TransportEvent>,
}

impl Handshake {
    fn new(
        config: &crate::config::Config,
        trust: TrustStore,
        event_tx: &mpsc::UnboundedSender<TransportEvent>,
    ) -> Self {
        Self {
            identity: Arc::new(config.identity.clone()),
            client_config: config.key_store.client_config.clone(),
            server_config: config.key_store.server_config.clone(),
            trust,
            event_tx: event_tx.clone(),
        }
    }
}

async fn complete_handshake(
    mut stream: TcpStream,
    hs: Handshake,
    tls_server: bool,
    peer: SocketAddr,
    peer_identity: Identity,
) {
    let Handshake {
        identity: our_identity,
        client_config,
        server_config,
        trust,
        event_tx,
    } = hs;
    let id = DeviceId(peer_identity.device_id.clone());
    // The TCP initiator sends its identity before TLS. The accepted side has
    // already received that identity and must start TLS immediately.
    if tls_server {
        let sent = match identity_raw(&our_identity) {
            Ok(raw) => stream.write_all(&raw).await.map_err(anyhow::Error::from),
            Err(e) => Err(e),
        };
        if let Err(e) = sent {
            warn!(peer = ?peer, "[handshake] failed to send pre-TLS identity: {}", e);
            return;
        }
        let _ = stream.flush().await;
    }

    let (mut tls_stream, certificate): (Pin<Box<dyn AsyncReadWrite + Send>>, _) = if tls_server {
        match TlsAcceptor::from(server_config).accept(stream).await {
            Ok(s) => {
                let cert = check_peer_certificate(&id, s.get_ref().1.peer_certificates(), &trust);
                (Box::pin(s), cert)
            }
            Err(e) => {
                warn!(peer = ?peer, "[handshake] TLS handshake failed: {}", e);
                return;
            }
        }
    } else {
        let server_name = match ServerName::try_from(id.0.clone()) {
            Ok(server_name) => server_name,
            Err(e) => {
                warn!(peer = ?peer, "[handshake] invalid peer device ID for TLS: {}", e);
                return;
            }
        };
        match TlsConnector::from(client_config)
            .connect(server_name, stream)
            .await
        {
            Ok(s) => {
                let cert = check_peer_certificate(&id, s.get_ref().1.peer_certificates(), &trust);
                (Box::pin(s), cert)
            }
            Err(e) => {
                warn!(peer = ?peer, "[handshake] TLS handshake failed: {}", e);
                return;
            }
        }
    };
    let certificate = match certificate {
        Ok(cert) => cert,
        Err(reason) => {
            warn!(peer = ?peer, device_id = ?id, "[handshake] rejected: {reason}");
            let _ = tls_stream.shutdown().await;
            return;
        }
    };
    info!(peer = ?peer, device_id = ?id, "[handshake] TLS established");

    // Filter capabilities based on per-device disabled plugins so the phone
    // immediately knows which packet types to stop sending.
    let disabled = plugin_config::load_disabled_plugins(&id.0).await;
    let identity = without_disabled(&our_identity, &disabled);
    let sent = match identity_raw(&identity) {
        Ok(raw) => tls_stream
            .write_all(&raw)
            .await
            .map_err(anyhow::Error::from),
        Err(e) => Err(e),
    };
    if let Err(e) = sent {
        warn!(peer = ?peer, "[handshake] failed to send post-TLS identity: {}", e);
        return;
    }
    let _ = tls_stream.flush().await;

    let (reader, writer) = split(tls_stream);
    let (write_tx, write_rx) = mpsc::unbounded_channel::<crate::Sendable>();

    let conn_id = CONN_COUNTER.fetch_add(1, Ordering::Relaxed);
    if let Err(e) = event_tx.send(TransportEvent::NewConnection {
        addr: peer,
        id: id.clone(),
        name: peer_identity.device_name,
        device_type: peer_identity.device_type,
        protocol_version: peer_identity.protocol_version,
        certificate,
        write_tx,
        conn_id,
    }) {
        error!(peer = ?peer, "[handshake] transport event channel closed: {}", e);
        return;
    }

    // Register the connection before either half can report that it closed.
    tokio::spawn(handle_connection(
        event_tx, reader, writer, write_rx, peer, id, conn_id,
    ));
}

/// How long a phone may stay silent before it shows as offline. Lower notices a
/// lost phone sooner; too low marks it offline during a short Wi-Fi stall (it
/// reconnects by itself once the network is back).
#[cfg(target_os = "linux")]
const LINK_TIMEOUT: Duration = Duration::from_secs(8);

/// The heartbeat: probe idle sockets without sending a KDE Connect ping (a ping
/// shows a notification on the phone). An idle but reachable peer stays online; a
/// silent network failure times out after about 8 seconds.
fn apply_keepalive(stream: &TcpStream) {
    // Checked every 2 s: 2 s idle + 3 unanswered probes 2 s apart = 8 s.
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(2))
        .with_interval(Duration::from_secs(2))
        .with_retries(3);
    let sock_ref = socket2::SockRef::from(stream);
    if let Err(e) = sock_ref.set_tcp_keepalive(&keepalive) {
        warn!("Failed to set TCP keepalive: {}", e);
    }
    // Keepalive only probes an idle socket. Lasso sends media updates all the time,
    // and unacknowledged data makes Linux retry for about 15 minutes instead
    // (tcp_retries2), so a phone that left Wi-Fi stayed "connected". Give up after
    // the same time without an acknowledgement.
    #[cfg(target_os = "linux")]
    if let Err(e) = sock_ref.set_tcp_user_timeout(Some(LINK_TIMEOUT)) {
        warn!("Failed to set TCP user timeout: {}", e);
    }
}

pub struct TcpTransport {
    listener: TcpListener,
    hs: Handshake,
}

impl TcpTransport {
    pub fn bind(
        config: &crate::config::Config,
        trust: TrustStore,
        event_tx: &mpsc::UnboundedSender<TransportEvent>,
    ) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        use socket2::{Domain, Protocol, Socket, Type};
        let addr = config.listen_addr;

        // SO_REUSEADDR prevents "address already in use" when the service
        // restarts before the OS has released the port from the previous instance.
        // Unix only, like std's `TcpListener::bind`: on Windows it can let a socket
        // bind a port another program is listening on, and restarts work without it.
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        #[cfg(unix)]
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket
            .bind(&addr.into())
            .with_context(|| format!("binding TCP listener on {addr}"))?;
        socket
            .listen(128)
            .with_context(|| format!("starting TCP listener on {addr}"))?;
        Ok(Self {
            listener: TcpListener::from_std(std::net::TcpListener::from(socket))?,
            hs: Handshake::new(config, trust, event_tx),
        })
    }

    pub async fn listen(&self) -> anyhow::Result<()> {
        info!("TCP listener bound to {}", self.listener.local_addr()?);

        loop {
            match self.listener.accept().await {
                Ok((mut stream, peer)) => {
                    info!(peer = ?peer, "[tcp] new connection");
                    apply_keepalive(&stream);

                    // Read phone's pre-TLS identity. Read byte-by-byte to avoid
                    // BufReader consuming TLS ClientHello bytes into its internal
                    // buffer, which would cause "tls handshake eof".
                    debug!(peer = ?peer, "[tcp] reading pre-TLS identity");
                    let buffer = {
                        let mut raw = Vec::new();
                        let mut byte = [0u8; 1];
                        loop {
                            match stream.read(&mut byte).await {
                                Ok(0) => {
                                    warn!(peer = ?peer, "[tcp] connection closed while reading the peer identity");
                                    break;
                                }
                                Ok(_) => {
                                    raw.push(byte[0]);
                                    if byte[0] == b'\n' {
                                        break;
                                    }
                                    if raw.len() > 65536 {
                                        warn!(peer = ?peer, "[tcp] identity line too long");
                                        break;
                                    }
                                }
                                Err(e) => {
                                    warn!(peer = ?peer, "[tcp] failed to read identity line: {}", e);
                                    break;
                                }
                            }
                        }
                        String::from_utf8_lossy(&raw).into_owned()
                    };
                    debug!(peer = ?peer, "[tcp] read {} bytes", buffer.len());

                    let packet = match serde_json::from_str::<ProtocolPacket>(&buffer) {
                        Ok(p) => p,
                        Err(e) => {
                            warn!(peer = ?peer, "[tcp] failed to parse identity packet: {}", e);
                            continue;
                        }
                    };
                    let peer_identity = match serde_json::from_value::<Identity>(packet.body) {
                        Ok(i) => i,
                        Err(e) => {
                            warn!(peer = ?peer, "[tcp] failed to parse identity body: {}", e);
                            // Complete the TLS handshake gracefully so the phone doesn't see
                            // an abrupt TCP drop and retry aggressively causing connection churn.
                            match TlsAcceptor::from(self.hs.server_config.clone())
                                .accept(stream)
                                .await
                            {
                                Ok(mut tls_stream) => {
                                    let _ = tls_stream.shutdown().await;
                                }
                                Err(tls_e) => {
                                    warn!(peer = ?peer, "[tcp] TLS cleanup after identity error failed: {}", tls_e);
                                }
                            }
                            continue;
                        }
                    };

                    let name = peer_identity.device_name.clone();
                    let id = peer_identity.device_id.clone();
                    info!(peer = ?peer, device_id = ?id, device_name = name, "[tcp] identified peer");

                    if self.hs.identity.device_id == peer_identity.device_id {
                        warn!(peer = ?peer, device_id = ?id, "ignoring a connection from this device");
                        continue;
                    }

                    // Identity exchange + TLS is spawned so a slow or stalled
                    // peer can't block the accept loop from handling others.
                    tokio::spawn(complete_handshake(
                        stream,
                        self.hs.clone(),
                        false,
                        peer,
                        peer_identity,
                    ));
                }
                Err(e) => {
                    warn!("[tcp] could not accept a connection: {e}");
                }
            }
        }
    }
}

pub struct UdpTransport {
    socket: Arc<UdpSocket>,
    hs: Handshake,
    /// While false, broadcasts from unpaired devices are ignored, so the app
    /// only connects to strangers when the user looks for a device to pair.
    discovering: AtomicBool,
}

impl UdpTransport {
    pub async fn new(
        config: &crate::config::Config,
        trust: TrustStore,
        event_tx: &mpsc::UnboundedSender<TransportEvent>,
    ) -> anyhow::Result<Self> {
        let socket = {
            let mut attempts = 0u32;
            loop {
                match UdpSocket::bind(config.listen_addr).await {
                    Ok(s) => break s,
                    Err(e) => {
                        attempts += 1;
                        if attempts >= 10 {
                            // Port still held: KDE Connect or another instance owns it.
                            anyhow::bail!(
                                "UDP port {} is in use; quit KDE Connect or the other instance first ({e})",
                                config.listen_addr.port()
                            );
                        }
                        tracing::warn!(
                            "UDP bind failed (attempt {}), retrying in 1s: {}",
                            attempts,
                            e
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                }
            }
        };
        let _ = socket.set_broadcast(true);
        let socket = Arc::new(socket);

        Ok(Self {
            socket,
            hs: Handshake::new(config, trust, event_tx),
            discovering: AtomicBool::new(false),
        })
    }

    pub fn set_discovering(&self, on: bool) {
        self.discovering.store(on, Ordering::Relaxed);
    }

    /// Send our identity once: to `BROADCAST_ADDR` to be found, or to one
    /// address to reach a device that broadcasts cannot (KDE Connect's
    /// "add device by IP"). That device then connects to our TCP port.
    pub async fn send_identity(&self, to: SocketAddr) -> anyhow::Result<()> {
        if to == BROADCAST_ADDR && std::env::var("KDECONNECT_DISABLE_UDP_BROADCAST").is_ok() {
            warn!("UDP broadcast disabled by environment variable");
            return Ok(());
        }
        let packet = identity_raw(&self.hs.identity)?;
        let size = self.socket.send_to(packet.as_slice(), to).await?;
        debug!(addr = ?to, packet.size = size, "Sent UDP identity");
        Ok(())
    }

    pub async fn listen(&self) -> anyhow::Result<()> {
        loop {
            let mut buf = vec![0u8; 8192];

            match self.socket.recv_from(&mut buf).await {
                Ok((len, mut peer)) => {
                    let raw = &buf[..len];
                    let packet = match ProtocolPacket::from_raw(raw) {
                        Ok(p) => p,
                        Err(e) => {
                            warn!("[udp] Failed to parse UDP packet: {}", e);
                            continue;
                        }
                    };

                    let Ok(peer_identity) = serde_json::from_value::<Identity>(packet.body) else {
                        continue;
                    };

                    if self.hs.identity.device_id == peer_identity.device_id {
                        debug!("[udp] skipping our own broadcast");
                        continue;
                    }
                    // Paired devices always reconnect; others only while the user
                    // is looking for a device to pair.
                    if !self.discovering.load(Ordering::Relaxed)
                        && !self
                            .hs
                            .trust
                            .is_trusted(&DeviceId(peer_identity.device_id.clone()))
                    {
                        continue;
                    }

                    let id = DeviceId(peer_identity.device_id.clone());
                    let name = peer_identity.device_name.clone();

                    if let Some(new_port) = peer_identity.tcp_port {
                        peer.set_port(new_port);
                        info!(peer = ?peer, device_id = ?id, device_name = name, "Device supports TCP");
                    }

                    // Connecting and the handshake are spawned so a slow or
                    // unreachable peer can't block the UDP recv loop.
                    let hs = self.hs.clone();
                    tokio::spawn(async move {
                        let stream = match TcpStream::connect(peer).await {
                            Ok(s) => {
                                apply_keepalive(&s);
                                s
                            }
                            Err(e) => {
                                warn!(peer = ?peer, "[udp] TCP connect failed: {}", e);
                                return;
                            }
                        };
                        complete_handshake(stream, hs, true, peer, peer_identity).await;
                    });
                }
                Err(e) => {
                    warn!("[udp] could not receive a datagram: {e}");
                }
            }
        }
    }
}

/// Longest packet line accepted. Contacts and SMS batches are the largest packets;
/// binary data travels as payloads, not in the line.
// ponytail: 16 MiB per connection; raise if a phone sends larger contact/SMS batches.
const MAX_PACKET_LINE: u64 = 16 * 1024 * 1024;

/// Reads one newline-terminated packet into `buffer`. `Ok(false)` at end of stream.
/// A line longer than `max` is an error, so a peer cannot grow `buffer` without bound.
async fn read_packet_line<R>(reader: &mut R, buffer: &mut String, max: u64) -> std::io::Result<bool>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let read = reader.take(max).read_line(buffer).await?;
    if read == 0 {
        return Ok(false);
    }
    if !buffer.ends_with('\n') && u64::try_from(read).is_ok_and(|n| n >= max) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("packet line longer than {max} bytes"),
        ));
    }
    Ok(true)
}

async fn handle_connection<R, W>(
    event_tx: mpsc::UnboundedSender<TransportEvent>,
    reader: R,
    mut writer: W,
    mut write_rx: mpsc::UnboundedReceiver<crate::Sendable>,
    peer: SocketAddr,
    id: DeviceId,
    conn_id: u64,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(reader);
    let mut buffer = String::new();

    let read = async {
        loop {
            buffer.clear();
            match read_packet_line(&mut reader, &mut buffer, MAX_PACKET_LINE).await {
                Ok(false) => {
                    warn!(peer = ?peer, "[reader loop] connection closed");
                    break;
                }
                Ok(true) => {
                    let trimmed = buffer.trim();
                    if !trimmed.is_empty()
                        && event_tx
                            .send(TransportEvent::IncomingPacket {
                                addr: peer,
                                id: id.clone(),
                                raw: trimmed.to_owned(),
                            })
                            .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    error!(peer = ?peer, "[reader loop] could not read from the connection: {e}");
                    break;
                }
            }
        }
    };

    let write = async {
        while let Some(msg) = write_rx.recv().await {
            let msg = msg.into_packet();
            debug!(peer = ?peer, packet_type = ?msg.packet_type, "writing");

            let raw = match msg.as_raw() {
                Ok(raw) => raw,
                Err(e) => {
                    error!(peer = ?peer, "Cannot encode packet: {}", e);
                    continue;
                }
            };
            if let Err(e) = writer.write_all(&raw).await {
                error!(peer = ?peer, "could not write to the connection: {e}");
                break;
            }
            if let Err(e) = writer.flush().await {
                error!(peer = ?peer, "could not flush the connection: {e}");
                break;
            }
        }
    };

    // Close both halves when either fails; don't wait for a read after a failed write.
    tokio::select! {
        () = read => {},
        () = write => {},
    }
    let _ = event_tx.send(TransportEvent::Disconnected { id, conn_id });
}

/// `identity` minus every capability whose plugin is in `disabled`.
fn without_disabled(
    identity: &Identity,
    disabled: &std::collections::HashSet<plugin_config::PluginId>,
) -> Identity {
    let keep = |caps: &[String]| -> Vec<String> {
        caps.iter()
            .filter(|cap| {
                plugin_config::PluginId::of(&PacketType::from((*cap).clone()))
                    .is_none_or(|plugin| !disabled.contains(&plugin))
            })
            .cloned()
            .collect()
    };
    Identity {
        incoming_capabilities: keep(&identity.incoming_capabilities),
        outgoing_capabilities: keep(&identity.outgoing_capabilities),
        ..identity.clone()
    }
}

pub(crate) async fn prepare_listener_for_payload() -> Result<TcpListener, String> {
    for port in 1739..1769 {
        if let Ok(listener) =
            TcpListener::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)).await
        {
            return Ok(listener);
        }
    }
    Err("no port is available for the file transfer".to_string())
}

pub(crate) async fn receive_payload(
    client_config: Arc<rustls::ClientConfig>,
    domain: &DeviceId,
    addr: &SocketAddr,
    temp_file: &PathBuf,
    expected_size: Option<u64>,
    progress: Option<&mut FileTransfer>,
) -> anyhow::Result<()> {
    let stream = tokio::time::timeout(Duration::from_secs(30), TcpStream::connect(addr)).await??;

    let domain = ServerName::try_from(domain.0.as_str())?.to_owned();

    let connector = tokio_rustls::TlsConnector::from(client_config);
    let mut stream =
        tokio::time::timeout(Duration::from_secs(30), connector.connect(domain, stream)).await??;

    debug!("connected");

    let mut save_path = tokio::fs::File::create(temp_file).await?;
    copy_payload(&mut stream, &mut save_path, expected_size, progress).await?;

    info!("successfully received payload");

    Ok(())
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    #[test]
    fn a_disabled_plugin_drops_exactly_its_capabilities() {
        use plugin_config::PluginId;
        let caps = |list: &[&str]| list.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>();
        let identity = Identity {
            device_id: "me".into(),
            device_name: "PC".into(),
            device_type: crate::protocol::DeviceType::Desktop,
            protocol_version: 8,
            tcp_port: Some(DEFAULT_LISTEN_PORT),
            incoming_capabilities: caps(&[
                "kdeconnect.battery",
                "kdeconnect.connectivity_report",
                "kdeconnect.ping",
                "kdeconnect.sftp",
                "kdeconnect.sms.messages",
                "kdeconnect.sms.attachment_file",
            ]),
            outgoing_capabilities: caps(&[
                "kdeconnect.battery.request",
                "kdeconnect.findmyphone.request",
                "kdeconnect.sftp.request",
                "kdeconnect.sms.request",
                "kdeconnect.share.request",
                "kdeconnect.share.request.update",
            ]),
        };

        let unchanged = without_disabled(&identity, &Default::default());
        assert_eq!(
            unchanged.incoming_capabilities,
            identity.incoming_capabilities
        );
        assert_eq!(
            unchanged.outgoing_capabilities,
            identity.outgoing_capabilities
        );

        let off = [
            PluginId::Sms,
            PluginId::Sftp,
            PluginId::Share,
            PluginId::ConnectivityReport,
        ]
        .into_iter()
        .collect();
        let filtered = without_disabled(&identity, &off);
        assert_eq!(
            filtered.incoming_capabilities,
            caps(&["kdeconnect.battery", "kdeconnect.ping"])
        );
        assert_eq!(
            filtered.outgoing_capabilities,
            caps(&[
                "kdeconnect.battery.request",
                "kdeconnect.findmyphone.request"
            ])
        );
        assert_eq!(filtered.device_id, "me");
    }

    #[tokio::test]
    async fn a_failed_write_marks_the_connection_offline_even_with_a_pending_read() {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        #[cfg(target_os = "linux")]
        {
            let listener = TcpListener::bind(addr).await.unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            apply_keepalive(&socket);
            let socket = socket2::SockRef::from(&socket);
            assert!(socket.keepalive().unwrap());
            assert_eq!(
                socket.tcp_user_timeout().unwrap(),
                Some(LINK_TIMEOUT),
                "unacknowledged data must not hold a dead link for minutes"
            );
            assert_eq!(socket.tcp_keepalive_time().unwrap(), Duration::from_secs(2));
            assert_eq!(
                socket.tcp_keepalive_interval().unwrap(),
                Duration::from_secs(2)
            );
            assert_eq!(socket.tcp_keepalive_retries().unwrap(), 3);
        }

        let (reader, _idle_peer) = tokio::io::duplex(64);
        let (writer, closed_peer) = tokio::io::duplex(64);
        drop(closed_peer);
        let (events, mut incoming) = mpsc::unbounded_channel();
        let (outgoing, packets) = mpsc::unbounded_channel();
        outgoing
            .send(crate::Sendable::for_test(ProtocolPacket::empty(
                PacketType::Identity,
            )))
            .unwrap();
        let id = DeviceId("phone".into());
        tokio::time::timeout(
            Duration::from_secs(1),
            handle_connection(events, reader, writer, packets, addr, id.clone(), 7),
        )
        .await
        .unwrap();
        assert!(
            matches!(incoming.recv().await, Some(TransportEvent::Disconnected { id: closed, conn_id: 7 }) if closed == id)
        );
        assert!(incoming.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_line_over_the_limit_is_rejected() {
        let mut buffer = String::new();
        let mut ok = &b"{\"a\":1}\nrest"[..];
        assert!(read_packet_line(&mut ok, &mut buffer, 16).await.unwrap());
        assert_eq!(buffer, "{\"a\":1}\n");

        buffer.clear();
        let mut long = &b"0123456789abcdefXYZ\n"[..];
        assert!(read_packet_line(&mut long, &mut buffer, 16).await.is_err());
        assert_eq!(buffer.len(), 16, "reads stop at the limit");

        buffer.clear();
        let mut last = &b"tail"[..];
        assert!(read_packet_line(&mut last, &mut buffer, 16).await.unwrap());
        buffer.clear();
        assert!(!read_packet_line(&mut last, &mut buffer, 16).await.unwrap());
    }
}

#[cfg(test)]
mod payload_tests {
    use super::copy_payload;

    #[tokio::test]
    async fn incomplete_payload_is_not_reported_as_saved() {
        assert!(
            copy_payload(&b"abc"[..], &mut Vec::new(), Some(4), None)
                .await
                .is_err()
        );
        let temporary = tempfile::NamedTempFile::new().unwrap();
        let mut read_only = tokio::fs::File::open(temporary.path()).await.unwrap();
        assert!(
            copy_payload(&b"abc"[..], &mut read_only, Some(3), None)
                .await
                .is_err()
        );
        let mut saved = Vec::new();
        copy_payload(&b"abc"[..], &mut saved, Some(3), None)
            .await
            .unwrap();
        assert_eq!(saved, b"abc");
    }
}
