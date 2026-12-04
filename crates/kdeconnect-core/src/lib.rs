use std::{collections::HashMap, sync::Arc};
use tokio::{
    select,
    sync::{mpsc, oneshot},
};
use tracing::{debug, info};

use crate::{
    device::{Device, DeviceId, DeviceManager},
    event::{AppEvent, ConnectionEvent, CoreEvent},
    filetransfer::{FileTransfer, TransferAdapter, TransferDirection},
    plugin_config::PluginId,
    plugin_interface::PluginRegistry,
    plugins::{
        notification::{NotificationAction, NotificationReply, NotificationRequest},
        ping::Ping,
        share::ShareRequest,
    },
    protocol::{DeviceFile, Pair},
    transport::{TcpTransport, TransportEvent, UdpTransport},
};

pub mod config;
pub mod contacts;
pub(crate) mod crypto;
pub mod device;
pub mod event;
pub mod filetransfer;
pub(crate) mod pairing;
pub mod plugin_config;
pub(crate) mod plugin_interface;
pub mod plugins;
pub(crate) mod protocol;
pub mod qsettings;
pub(crate) mod transport;
pub mod trust;

// Re-export commonly used protocol types for external crates
pub use protocol::{PacketType, ProtocolPacket};

/// A desktop notification. On Windows it is shown as "Lasso"; without a
/// registered AppUserModelID, notify-rust shows it as Windows PowerShell.
pub(crate) fn toast() -> notify_rust::Notification {
    #[allow(unused_mut)]
    let mut notification = notify_rust::Notification::new();
    #[cfg(target_os = "linux")]
    notification.hint(notify_rust::Hint::CustomInt(
        plugins::notification::LASSO_TOAST_HINT.into(),
        1,
    ));
    #[cfg(windows)]
    notification.app_id(windows_app_id());
    notification
}

/// Registers Lasso's AppUserModelID once, so toasts show as "Lasso".
#[cfg(windows)]
pub(crate) fn windows_app_id() -> &'static str {
    const APP_ID: &str = "Lasso";
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{APP_ID}");
        let status = std::process::Command::new("reg")
            .args(["add", &key, "/v", "DisplayName", "/d", APP_ID, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if !status.is_ok_and(|o| o.status.success()) {
            tracing::warn!("cannot register the notification app ID");
        }
    });
    APP_ID
}

pub struct KdeConnectCore {
    device_manager: DeviceManager,
    plugin_registry: PluginRegistry,
    transport_rx: mpsc::UnboundedReceiver<TransportEvent>,
    /// The live connection per device. Owned by the event loop, so no lock.
    links: HashMap<DeviceId, Link>,
    event_tx: mpsc::UnboundedSender<CoreEvent>,
    event_rx: mpsc::UnboundedReceiver<CoreEvent>,
    udp_transport: Arc<UdpTransport>,
    out_tx: Arc<mpsc::UnboundedSender<AppEvent>>,
    in_rx: mpsc::UnboundedReceiver<AppEvent>,
    conn_tx: mpsc::UnboundedSender<ConnectionEvent>,
    mpris_conn_tx: mpsc::UnboundedSender<ConnectionEvent>,
    trust: trust::TrustStore,
}

impl KdeConnectCore {
    /// Bind both transports and spawn their listeners on the current Tokio runtime.
    /// The caller must shut down that runtime to release the listeners.
    ///
    /// `trust` is the app's `trusted_devices` store; engine and app share its cache.
    pub async fn new(
        trust: trust::TrustStore,
    ) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<ConnectionEvent>)> {
        let config = config::Config::load().await?;
        Self::start(trust, config).await
    }

    async fn start(
        trust: trust::TrustStore,
        config: config::Config,
    ) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<ConnectionEvent>)> {
        let (out_tx, in_rx) = mpsc::unbounded_channel();
        let (conn_tx, conn_rx) = mpsc::unbounded_channel();
        let (mpris_conn_tx, mpris_conn_rx) = mpsc::unbounded_channel();

        let (transport_tx, transport_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let device_manager = DeviceManager::new(event_tx.clone(), trust.clone());

        let tcp_transport = TcpTransport::bind(&config, trust.clone(), &transport_tx)?;
        let udp_transport =
            Arc::new(UdpTransport::new(&config, trust.clone(), &transport_tx).await?);

        tokio::spawn(async move {
            if let Err(e) = tcp_transport.listen().await {
                tracing::error!("TCP listener failed: {}", e);
            }
        });

        let udp = Arc::clone(&udp_transport);
        tokio::spawn(async move {
            let _ = udp.listen().await;
        });

        plugins::mpris::expose_phone_mpris(mpris_conn_rx, event_tx.clone());

        Ok((
            Self {
                device_manager,
                plugin_registry: PluginRegistry::new(config.key_store),
                transport_rx,
                links: HashMap::new(),
                event_tx,
                event_rx,
                udp_transport,
                out_tx: Arc::new(out_tx),
                in_rx,
                conn_tx,
                mpris_conn_tx,
                trust,
            },
            conn_rx,
        ))
    }

    /// Dispatch events until stopped. A stop signal requests transfer cancellation;
    /// it does not wait for transfers or stop the transport listeners.
    pub async fn run_event_loop(&mut self, mut stop: oneshot::Receiver<()>) {
        let transfers = self.plugin_registry.transfers.clone();
        select! {
            biased;
            _ = &mut stop => transfers.cancel_all(),
            () = self.dispatch_events() => {},
        }
    }

    async fn dispatch_events(&mut self) {
        info!("Starting KdeConnect event loop");

        #[cfg(target_os = "linux")]
        {
            self.plugin_registry.call = Some(plugins::mpris::monitor_mpris(
                self.event_tx.clone(),
                self.plugin_registry.art.clone(),
            ));
        }

        loop {
            select! {
                event = self.event_rx.recv() => match event {
                    Some(event) => self.core_events(event).await,
                    None => break,
                },
                event = self.transport_rx.recv() => match event {
                    Some(event) => self.transport_events(event).await,
                    None => break,
                },
                event = self.in_rx.recv() => match event {
                    Some(event) => self.kde_events(event).await,
                    None => break,
                },
            }
        }
    }

    async fn core_events(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::PacketReceived { device, packet } => {
                info!("[core] packet received from device: {}", device);
                match self.device_manager.get_device(&device).cloned() {
                    // As in KDE Connect: only paired devices reach plugins.
                    Some(device_obj)
                        if device_obj.pair_state == crate::device::PairState::Paired =>
                    {
                        self.plugin_registry
                            .dispatch(
                                device_obj,
                                packet,
                                self.event_tx.clone(),
                                self.conn_tx.clone(),
                                self.mpris_conn_tx.clone(),
                            )
                            .await;
                    }
                    Some(_) => debug!(
                        "[core] dropped {:?} from unpaired {}",
                        packet.packet_type, device
                    ),
                    None => {}
                }
            }
            CoreEvent::DeviceDiscovered(_device) => {
                debug!("[core] device discovered.");
            }
            CoreEvent::DevicePaired((device_id, device)) => {
                info!("[core] device paired: {}", device_id);
                self.request_phone_state(&device_id);

                #[cfg(target_os = "linux")]
                if self.links.contains_key(&device_id)
                    && self
                        .plugin_registry
                        .is_plugin_enabled(&device_id, PluginId::SystemVolume)
                {
                    self.plugin_registry
                        .start_volume(&device_id, self.event_tx.clone());
                }

                let conn_event = ConnectionEvent::DevicePaired((device_id, device));
                self.broadcast_conn_event(conn_event);
            }
            CoreEvent::DevicePairCancelled(device_id) => {
                info!("[core] device pair cancelled.");
                let conn_event = ConnectionEvent::PairStateChanged((
                    device_id,
                    crate::device::PairState::NotPaired,
                ));
                self.broadcast_conn_event(conn_event);
            }
            CoreEvent::DevicePairStateChanged((device_id, pair_state)) => {
                let conn_event = ConnectionEvent::PairStateChanged((device_id, pair_state));
                self.broadcast_conn_event(conn_event);
            }
            CoreEvent::SendPacket { device, packet } => self.send_or_log(&device, packet),
            CoreEvent::Broadcast(packet) => {
                for device in self.links.keys() {
                    self.send_or_log(device, packet.clone());
                }
            }
            CoreEvent::SendPaylod {
                device,
                packet,
                payload,
                payload_size,
            } => {
                let (packet, writer) = match self.clear_payload(&device, packet) {
                    Ok(cleared) => cleared,
                    Err(e) => {
                        tracing::warn!("[core] payload not sent: {e}");
                        return;
                    }
                };
                info!("[core] sending packet w/ payload");
                let transfer_adapter =
                    TransferAdapter::new(payload, payload_size, self.conn_tx.clone());
                self.plugin_registry
                    .send_payload(packet, &writer, transfer_adapter, payload_size, None)
                    .await;
            }
            CoreEvent::Error(msg) => {
                tracing::error!("{}", msg);
            }
        };
    }

    async fn transport_events(&mut self, event: TransportEvent) {
        match event {
            TransportEvent::NewConnection {
                addr,
                id,
                name,
                device_type,
                protocol_version,
                certificate,
                write_tx,
                conn_id,
            } => {
                debug!("[core] new connection from: {}", addr);

                let trusted = self.trust.is_trusted(&id);
                let mut device = Device::new(id.0.clone(), name, addr, trusted);
                device.device_type = device_type;
                device.protocol_version = protocol_version;
                device.certificate = certificate;
                if trusted
                    && let Err(e) = self.trust.update_info(
                        &id,
                        &device.name,
                        &device.device_type,
                        protocol_version,
                    )
                {
                    tracing::warn!("[core] cannot refresh trusted device {}: {e:#}", id);
                }

                self.device_manager.add_or_update_device(device.clone());

                // Always replace: a reconnect supersedes the old connection. Dropping
                // the old writer ends its task; its late `Disconnected` carries the old
                // conn_id and is ignored below.
                self.links.insert(
                    id.clone(),
                    Link {
                        conn_id,
                        writer: write_tx,
                    },
                );
                // Load on every connect: with no entry, every plugin counts as on.
                let disabled = plugin_config::load_disabled_plugins(&id.0).await;
                self.plugin_registry.set_device_disabled(&id, disabled);

                if device.pair_state == crate::device::PairState::Paired {
                    self.request_phone_state(&id);
                    // Send our local command list so the Android app shows
                    // the Run Command option (requires canAddCommand: true).
                    plugins::run_command::send_command_list(&id, self.event_tx.clone()).await;

                    #[cfg(target_os = "linux")]
                    if self
                        .plugin_registry
                        .is_plugin_enabled(&id, PluginId::SystemVolume)
                    {
                        self.plugin_registry
                            .start_volume(&id, self.event_tx.clone());
                    }
                }

                let conn_event = ConnectionEvent::Connected((id.clone(), device.clone()));
                self.broadcast_conn_event(conn_event);
            }
            TransportEvent::IncomingPacket { addr, id, raw } => {
                info!("[core] incoming packet.");
                match serde_json::from_str::<ProtocolPacket>(&raw) {
                    Ok(pkt) => {
                        if let PacketType::Pair = pkt.packet_type {
                            if let Ok(pair_body) = serde_json::from_value::<Pair>(pkt.body.clone())
                                && let Some(device) = self.device_manager.get_device(&id).cloned()
                            {
                                if !pair_body.pair {
                                    // Phone sent pair:false — either it's unpairing from us, or
                                    // it's a fresh device announcing it doesn't know us yet.
                                    // Fresh discovery announcements leave NotPaired unchanged.
                                    if device.pair_state == crate::device::PairState::Paired {
                                        info!(
                                            "[core] Phone unpairing from us — cleaning up {}",
                                            id
                                        );
                                        self.device_manager.update_pair_state(
                                            &id,
                                            crate::device::PairState::NotPaired,
                                        );
                                        self.cleanup_device_data(&id);
                                        let conn_event = ConnectionEvent::PairStateChanged((
                                            id.clone(),
                                            crate::device::PairState::NotPaired,
                                        ));
                                        self.broadcast_conn_event(conn_event);
                                    } else if device.pair_state
                                        != crate::device::PairState::NotPaired
                                    {
                                        self.device_manager.update_pair_state(
                                            &id,
                                            crate::device::PairState::NotPaired,
                                        );
                                    } else {
                                        info!(
                                            "[core] pair:false from {} — device not paired, ignoring",
                                            id
                                        );
                                    }
                                } else {
                                    if pairing::handle_pair_request(&mut self.device_manager, &id) {
                                        let ev = ConnectionEvent::PairingRequested((
                                            id.clone(),
                                            device.name,
                                        ));
                                        self.broadcast_conn_event(ev);
                                    }
                                }
                            }
                        } else {
                            let _ = self.event_tx.send(CoreEvent::PacketReceived {
                                device: id.clone(),
                                packet: pkt.clone(),
                            });
                        }
                    }
                    Err(e) => {
                        let _ = self.event_tx.send(CoreEvent::Error(format!(
                            "Invalid packet from {}: {}",
                            addr, e
                        )));
                    }
                }
            }
            TransportEvent::Disconnected { id, conn_id } => {
                // A different conn_id means a newer connection already took over; this
                // event is stale and must not remove the live link. No link at all is
                // treated as current, so cleanup still runs.
                if is_stale(self.links.get(&id), conn_id) {
                    info!(
                        "[core] stale Disconnected for {} (conn_id {} != current) — ignoring",
                        id, conn_id
                    );
                    return;
                }

                self.links.remove(&id);
                self.plugin_registry.device_gone(&id);
                info!("[core] removed dead connection for {}", id);
                self.broadcast_conn_event(ConnectionEvent::Disconnected(id));
            }
        }
    }

    async fn announce(&self, to: std::net::SocketAddr) {
        if let Err(e) = self.udp_transport.send_identity(to).await {
            tracing::warn!("cannot send our identity to {to}: {e:#}");
        }
    }

    async fn kde_events(&mut self, event: AppEvent) {
        match event {
            AppEvent::Broadcasting => self.announce(crate::transport::BROADCAST_ADDR).await,
            AppEvent::LocalArt { player, cover } => {
                if self.plugin_registry.art.set(&player, cover.as_deref()) {
                    // The phone may already hold this player's status: send it the new URL.
                    #[cfg(target_os = "linux")]
                    if let Ok(info) =
                        plugins::mpris::MprisPlayer::new(Some(&player), &self.plugin_registry.art)
                    {
                        let packet = ProtocolPacket::from_body(
                            PacketType::Mpris,
                            &plugins::mpris::Mpris::Info(info),
                        );
                        for device in self.links.keys() {
                            self.send_or_log(device, packet.clone());
                        }
                    }
                }
            }
            AppEvent::ListPhoneFolder { device, path } => {
                let Some((phone, ask)) = self.phone_storage(&device) else {
                    return;
                };
                let storage = self.plugin_registry.storage.clone();
                let events = self.conn_tx.clone();
                tokio::spawn(async move {
                    let entries = storage
                        .list(&phone, &path, ask)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = events.send(ConnectionEvent::PhoneFolder {
                        device,
                        path,
                        entries,
                    });
                });
            }
            AppEvent::DownloadPhoneFile { device, path } => {
                let Some((phone, ask)) = self.phone_storage(&device) else {
                    return;
                };
                let name = path.rsplit('/').next().unwrap_or_default();
                let mut progress = FileTransfer::new(
                    &device.0,
                    name,
                    TransferDirection::Download,
                    0,
                    Some(&path),
                    self.conn_tx.clone(),
                    &self.plugin_registry.transfers,
                );
                let storage = self.plugin_registry.storage.clone();
                tokio::spawn(async move {
                    let result = storage.download(&phone, &path, &mut progress, ask).await;
                    if let Ok(saved) = &result {
                        progress.set_path(saved);
                    }
                    progress.finish(&result);
                });
            }
            AppEvent::Scan(on) => {
                self.udp_transport.set_discovering(on);
                if on {
                    self.announce(crate::transport::BROADCAST_ADDR).await;
                }
            }
            AppEvent::ConnectTo(addr) => {
                // The user chose this device, so its reply may be accepted.
                self.udp_transport.set_discovering(true);
                self.announce(addr).await;
            }
            AppEvent::Pair(device_id) => {
                info!("frontend sent pair event to device: {}", device_id);
                self.send_pair_packet(&device_id, true);
                self.device_manager
                    .update_pair_state(&device_id, crate::device::PairState::Requesting);
            }
            AppEvent::Ping((device_id, msg)) => {
                info!("frontend sent ping event to device: {}", device_id);
                let packet =
                    ProtocolPacket::from_body(PacketType::Ping, &Ping { message: Some(msg) });
                self.queue(device_id, packet);
            }
            AppEvent::SendSms {
                device,
                number,
                message,
            } => {
                // Android uses its default SIM when no subID is supplied.
                let body = plugins::sms::SmsSend::new(&number, &message);
                self.send_or_log(
                    &device,
                    ProtocolPacket::from_body(PacketType::SmsRequest, &body),
                );
            }
            AppEvent::RequestSmsHistory {
                device,
                thread,
                before,
                count,
                queued,
            } => {
                let body = plugins::sms::SmsConversationRequest {
                    thread_id: thread,
                    range_start_timestamp: before,
                    number_to_request: count,
                };
                let result = self.send(
                    &device,
                    ProtocolPacket::from_body(PacketType::SmsRequestConversation, &body),
                );
                let _ = queued.send(result);
            }
            AppEvent::DismissNotification(device, id) => self.send_or_log(
                &device,
                ProtocolPacket::from_body(
                    PacketType::NotificationRequest,
                    &NotificationRequest::Dismiss(id),
                ),
            ),
            AppEvent::ReplyToNotification {
                device,
                reply_id,
                message,
            } => self.send_or_log(
                &device,
                ProtocolPacket::from_body(
                    PacketType::NotificationReply,
                    &NotificationReply {
                        request_reply_id: reply_id,
                        message,
                    },
                ),
            ),
            AppEvent::ActivateNotification { device, id, action } => self.send_or_log(
                &device,
                ProtocolPacket::from_body(
                    PacketType::NotificationAction,
                    &NotificationAction { key: id, action },
                ),
            ),
            AppEvent::FindMyPhone(device) => self.send_or_log(
                &device,
                ProtocolPacket::empty(PacketType::FindMyPhoneRequest),
            ),
            AppEvent::SendPacket(device_id, packet) => {
                info!("Sending packet to device: {}", device_id);
                self.send_or_log(&device_id, packet);
            }
            AppEvent::SendPacketWithReply(device_id, packet, reply) => {
                info!("Sending acknowledged packet to device: {}", device_id);
                let _ = reply.send(self.send(&device_id, packet));
            }
            AppEvent::PushLocalCommands(device_id) => {
                plugins::run_command::send_command_list(&device_id, self.event_tx.clone()).await;
            }
            AppEvent::SendFiles((device_id, files_list)) => {
                info!("frontend trying to sent files to device: {}", device_id);

                // One gate check for all files: every packet below is a ShareRequest.
                let probe = ProtocolPacket::empty(PacketType::ShareRequest);
                let cleared = self.clear_payload(&device_id, probe);
                if let Ok((_, sender)) = cleared {
                    let pkts = match ShareRequest::share_files(files_list).await {
                        Ok(pkts) => pkts,
                        Err(error) => {
                            tracing::warn!("Could not prepare shared files: {error}");
                            return;
                        }
                    };
                    for (pkt_body, path) in pkts {
                        let ShareRequest::File(ref request) = pkt_body else {
                            continue;
                        };
                        let file = match DeviceFile::open(&path).await {
                            Ok(file) => file,
                            Err(error) => {
                                FileTransfer::new(
                                    &device_id.0,
                                    &request.filename,
                                    TransferDirection::Upload,
                                    0,
                                    None,
                                    self.conn_tx.clone(),
                                    &self.plugin_registry.transfers,
                                )
                                .finish(&Err::<(), _>(error));
                                continue;
                            }
                        };
                        let mut progress = FileTransfer::new(
                            &device_id.0,
                            &request.filename,
                            TransferDirection::Upload,
                            file.size,
                            None,
                            self.conn_tx.clone(),
                            &self.plugin_registry.transfers,
                        );
                        progress.set_path(std::path::Path::new(&path));
                        let packet = ProtocolPacket::from_body(PacketType::ShareRequest, &pkt_body);
                        let Ok((packet, _)) = self.clear_payload(&device_id, packet) else {
                            continue;
                        };
                        self.plugin_registry
                            .send_payload(packet, &sender, file.buf, file.size, Some(progress))
                            .await;
                    }

                    debug!("file transfer tasks spawned.");
                } else {
                    for path in files_list {
                        let filename = std::path::Path::new(&path)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or(&path);
                        FileTransfer::new(
                            &device_id.0,
                            filename,
                            TransferDirection::Upload,
                            0,
                            None,
                            self.conn_tx.clone(),
                            &self.plugin_registry.transfers,
                        )
                        .finish(&Err::<(), _>(anyhow::anyhow!(
                            "Device is offline or unpaired"
                        )));
                    }
                }
            }
            AppEvent::ShareClipboard(content) => {
                let packet = ProtocolPacket::from_body(
                    PacketType::Clipboard,
                    &plugins::clipboard::Clipboard {
                        content,
                        timestamp: None,
                    },
                );
                for device in self.links.keys() {
                    self.send_or_log(device, packet.clone());
                }
            }
            AppEvent::CancelTransfer(transfer_id) => {
                if !self.plugin_registry.transfers.cancel(&transfer_id) {
                    debug!("[core] transfer {transfer_id} already ended");
                }
            }
            AppEvent::SendMprisRequest((device_id, request)) => {
                info!("frontend sent mpris request to device: {}", device_id);
                let packet = ProtocolPacket::from_body(PacketType::MprisRequest, &request);
                self.queue(device_id, packet);
            }
            AppEvent::Unpair(device_id) => {
                info!("frontend sent unpair event to device: {}", device_id);

                // Send pair:false to the phone so it knows we've unpaired.
                self.send_pair_packet(&device_id, false);

                self.device_manager.set_paired(&device_id, false);
                self.cleanup_device_data(&device_id);

                self.broadcast_conn_event(ConnectionEvent::PairStateChanged((
                    device_id,
                    crate::device::PairState::NotPaired,
                )));
            }
            AppEvent::AcceptPairing(device_id) => {
                info!("User accepted pairing from {}", device_id);
                // Send pair:true to the phone — it is waiting for our response.
                self.send_pair_packet(&device_id, true);
                self.device_manager.set_paired(&device_id, true);
            }
            AppEvent::RejectPairing(device_id) => {
                info!("User rejected pairing from {}", device_id);
                // Send pair:false to the phone so it knows we declined.
                self.send_pair_packet(&device_id, false);
                self.device_manager
                    .update_pair_state(&device_id, crate::device::PairState::NotPaired);
            }
            AppEvent::Disconnect(device_id) => {
                info!("frontend sent disconnect event to device: {}", device_id);
                if self.links.remove(&device_id).is_some() {
                    self.plugin_registry.device_gone(&device_id);
                    self.broadcast_conn_event(ConnectionEvent::Disconnected(device_id));
                    info!("Connection closed.");
                }
            }
            AppEvent::SetPluginEnabled {
                device_id,
                plugin_id,
                enabled,
            } => {
                info!(
                    "[plugin] {} plugin '{}' for device {}",
                    if enabled { "enabling" } else { "disabling" },
                    plugin_id,
                    device_id
                );
                let mut disabled = plugin_config::load_disabled_plugins(&device_id.0).await;
                if enabled {
                    disabled.remove(&plugin_id);
                } else {
                    disabled.insert(plugin_id);
                }
                plugin_config::save_disabled_plugins(&device_id.0, &disabled).await;
                self.plugin_registry
                    .set_device_disabled(&device_id, disabled.clone());

                // Drop the connection so the phone reconnects. On reconnect the
                // transport sends a filtered identity at handshake time, which is the
                // correct mechanism for telling the phone which plugins are disabled.
                // The phone processes capabilities only during connection setup.
                if self.links.remove(&device_id).is_some() {
                    self.plugin_registry.device_gone(&device_id);
                    info!(
                        "[plugin] dropped connection to {} — phone will reconnect with updated capabilities",
                        device_id
                    );
                }
            }
        }
    }

    pub fn take_events(&self) -> Arc<mpsc::UnboundedSender<AppEvent>> {
        self.out_tx.clone()
    }

    /// Send through the core event loop, so the outgoing gate applies.
    fn queue(&self, device: DeviceId, packet: ProtocolPacket) {
        let _ = self.event_tx.send(CoreEvent::SendPacket { device, packet });
    }

    /// The only way to a device's writer: `Sendable` exists only for a packet
    /// that passed the gate, so the compiler rejects any ungated write.
    fn clear(&self, device: &DeviceId, packet: ProtocolPacket) -> Result<Sendable, String> {
        let plugin = match outgoing_gate(&packet.packet_type) {
            Gate::Handshake => return Ok(Sendable(packet)),
            Gate::Deny => return Err(format!("no plugin owns {:?}", packet.packet_type)),
            Gate::PairedWith(plugin) => plugin,
        };
        if !self.device_manager.is_paired(device) {
            return Err(format!("{device} is not paired"));
        }
        if !self.plugin_registry.is_plugin_enabled(device, plugin) {
            return Err(format!("plugin '{plugin}' is off for {device}"));
        }
        Ok(Sendable(packet))
    }

    /// Gate and queue one packet on a device's connection.
    fn send(&self, device: &DeviceId, packet: ProtocolPacket) -> Result<(), String> {
        let packet = self.clear(device, packet)?;
        let link = self
            .links
            .get(device)
            .ok_or_else(|| format!("no active connection for {device}"))?;
        link.writer
            .send(packet)
            .map_err(|_| format!("connection writer is closed for {device}"))
    }

    /// Gate a payload packet; on success, also the writer to announce it on.
    /// A payload always belongs to a plugin, so `Handshake` types are refused.
    fn clear_payload(
        &self,
        device: &DeviceId,
        packet: ProtocolPacket,
    ) -> Result<(Sendable, mpsc::UnboundedSender<Sendable>), String> {
        if outgoing_gate(&packet.packet_type) == Gate::Handshake {
            return Err(format!("{:?} cannot carry a payload", packet.packet_type));
        }
        let packet = self.clear(device, packet)?;
        let writer = self
            .links
            .get(device)
            .ok_or_else(|| format!("no active connection for {device}"))?;
        Ok((packet, writer.writer.clone()))
    }

    /// `send` for packets the engine sends on its own; a refusal is only logged.
    fn send_or_log(&self, device: &DeviceId, packet: ProtocolPacket) {
        if let Err(e) = self.send(device, packet) {
            debug!("[core] not sent: {e}");
        }
    }

    /// Forget a device on unpair. Like KDE Connect, only its `trusted_devices`
    /// entry goes; per-device files in `~/.config/kdeconnect/<id>/` stay.
    fn cleanup_device_data(&mut self, device_id: &DeviceId) {
        self.plugin_registry.device_gone(device_id);
        if let Err(e) = self.trust.untrust(device_id) {
            tracing::warn!("[cleanup] cannot remove {device_id} from trusted_devices: {e:#}");
        }
    }

    /// What a storage session needs for a connected, paired phone with the SFTP
    /// plugin on: its address and certificate, and a way to send the start
    /// request (only called when no session is open). The request goes through
    /// the gate like every packet.
    fn phone_storage(
        &self,
        device: &DeviceId,
    ) -> Option<(plugins::sftp::Phone, impl FnOnce() + Send + 'static)> {
        let found = self.device_manager.get_device(device);
        let usable = found.is_some_and(|_| {
            self.links.contains_key(device)
                && self.device_manager.is_paired(device)
                && self
                    .plugin_registry
                    .is_plugin_enabled(device, plugin_config::PluginId::Sftp)
        });
        let Some(found) = found.filter(|_| usable) else {
            let _ = self.conn_tx.send(ConnectionEvent::PhoneFolder {
                device: device.clone(),
                path: String::new(),
                entries: Err("The phone is not connected, or file access is off.".into()),
            });
            return None;
        };
        let phone = plugins::sftp::Phone {
            id: device.clone(),
            ip: found.address.ip(),
            certificate: found.certificate.clone(),
        };
        let packet = ProtocolPacket::from_body(
            PacketType::SftpRequest,
            &plugins::sftp::SftpRequest {
                start_browsing: true,
            },
        );
        let events = self.event_tx.clone();
        let id = device.clone();
        let ask = move || {
            let _ = events.send(CoreEvent::SendPacket { device: id, packet });
        };
        Some((phone, ask))
    }

    /// Broadcasts a connection-state event to the app and the MPRIS D-Bus bridge.
    fn broadcast_conn_event(&self, event: ConnectionEvent) {
        let _ = self.conn_tx.send(event.clone());
        let _ = self.mpris_conn_tx.send(event);
    }

    /// Ask a paired phone for its state. Each request is dropped by the gate when
    /// its plugin is off, so there is no per-plugin check here.
    fn request_phone_state(&self, device: &DeviceId) {
        let requests = [
            ProtocolPacket::from_body(
                PacketType::MprisRequest,
                &crate::plugins::mpris::MprisRequest {
                    request_player_list: Some(true),
                    ..Default::default()
                },
            ),
            ProtocolPacket::empty(PacketType::ContactsRequestAllUidsTimestamps),
            // The phone sends new messages only after this request.
            ProtocolPacket::empty(PacketType::SmsRequestConversations),
            ProtocolPacket::from_body(
                PacketType::NotificationRequest,
                &NotificationRequest::All(true),
            ),
        ];
        for packet in requests {
            self.send_or_log(device, packet);
        }
    }

    /// Sends `kdeconnect.pair` (request, accept, reject or unpair).
    fn send_pair_packet(&self, device_id: &DeviceId, pair: bool) {
        let pkt = ProtocolPacket::from_body(PacketType::Pair, &Pair::new(pair));
        match self.send(device_id, pkt) {
            Ok(()) => info!("[core] sent pair:{} to {}", pair, device_id),
            Err(e) => debug!("[core] pair:{pair} not sent: {e}"),
        }
    }
}

/// One device's live connection: the writer task's queue, and the ID that tells
/// this connection's `Disconnected` apart from a superseded one's.
struct Link {
    conn_id: u64,
    writer: mpsc::UnboundedSender<Sendable>,
}

/// A packet that passed the outgoing gate. The field is private to this module and
/// only `KdeConnectCore::clear` builds one, so nothing else can reach a writer.
///
/// ```compile_fail
/// // Outside the gate, a packet cannot become sendable.
/// let packet = kdeconnect_core::ProtocolPacket::empty(kdeconnect_core::PacketType::Ping);
/// let _ = kdeconnect_core::Sendable(packet);
/// ```
pub struct Sendable(ProtocolPacket);

impl Sendable {
    pub(crate) fn into_packet(self) -> ProtocolPacket {
        self.0
    }

    /// Where the receiver fetches the payload. Not part of the gate decision.
    pub(crate) fn set_payload(
        &mut self,
        info: crate::protocol::PacketPayloadTransferInfo,
        size: u64,
    ) {
        self.0.payload_transfer_info = Some(info);
        self.0.payload_size = Some(size);
    }

    /// Transport tests drive a writer without an engine.
    #[cfg(test)]
    pub(crate) fn for_test(packet: ProtocolPacket) -> Self {
        Self(packet)
    }
}

/// A `Disconnected` is stale when a newer connection already holds the link.
fn is_stale(link: Option<&Link>, conn_id: u64) -> bool {
    link.is_some_and(|link| link.conn_id != conn_id)
}

/// What may go to a device, decided by its packet type alone.
#[derive(Debug, PartialEq, Eq)]
enum Gate {
    /// Pairing and identity: to any connected device. Nothing else.
    Handshake,
    /// Plugin data: only to a paired device with this plugin on.
    PairedWith(PluginId),
    /// Data no plugin owns (or an unknown type): never sent.
    Deny,
}

/// Fail closed: only pairing and identity skip the paired check, matching the
/// Android app, which drops every non-pair packet from an unpaired device.
fn outgoing_gate(packet_type: &PacketType) -> Gate {
    match packet_type {
        PacketType::Pair | PacketType::Identity => Gate::Handshake,
        other => PluginId::of(other).map_or(Gate::Deny, Gate::PairedWith),
    }
}

#[cfg(test)]
mod tests {
    use super::{Gate, Link, PacketType, PluginId, is_stale, outgoing_gate};

    #[tokio::test]
    async fn engines_announce_their_own_configured_identity() {
        use tokio::{
            net::UdpSocket,
            time::{Duration, timeout},
        };

        let addr = "127.0.0.1:0".parse().unwrap();
        let (_dir_a, mut config_a, trust_a) = fixture(addr).await;
        let (_dir_b, mut config_b, trust_b) = fixture(addr).await;
        config_a.identity.device_name = "Engine A".into();
        config_b.identity.device_name = "Engine B".into();
        let (a, _events_a) = super::KdeConnectCore::start(trust_a, config_a)
            .await
            .unwrap();
        let (b, _events_b) = super::KdeConnectCore::start(trust_b, config_b)
            .await
            .unwrap();
        let receiver = UdpSocket::bind(addr).await.unwrap();
        let mut buffer = [0; 1024];
        for (engine, name) in [(a, "Engine A"), (b, "Engine B")] {
            engine
                .udp_transport
                .send_identity(receiver.local_addr().unwrap())
                .await
                .unwrap();
            let size = timeout(Duration::from_secs(2), receiver.recv(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            let packet: super::ProtocolPacket = serde_json::from_slice(&buffer[..size]).unwrap();
            assert_eq!(packet.packet_type, PacketType::Identity);
            assert_eq!(packet.body["deviceName"], name);
        }
    }

    async fn fixture(
        addr: std::net::SocketAddr,
    ) -> (
        tempfile::TempDir,
        super::config::Config,
        super::trust::TrustStore,
    ) {
        use super::{config::Config, crypto, protocol, trust::TrustStore};
        let dir = tempfile::tempdir().unwrap();
        crypto::generate_identity_files(dir.path()).await.unwrap();
        let cert = std::fs::read(dir.path().join("certificate.pem")).unwrap();
        let key = std::fs::read(dir.path().join("privateKey.pem")).unwrap();
        let config = Config {
            device_name: "test".into(),
            listen_addr: addr,
            key_store: crypto::KeyStore::load(&cert, &key).unwrap(),
            identity: protocol::Identity {
                device_id: "test".into(),
                device_name: "test".into(),
                device_type: protocol::DeviceType::Desktop,
                protocol_version: 8,
                tcp_port: Some(addr.port()),
                incoming_capabilities: vec![],
                outgoing_capabilities: vec![],
            },
        };
        let trust = TrustStore::load(dir.path().join("trusted_devices")).unwrap();
        (dir, config, trust)
    }

    #[tokio::test]
    async fn engine_start_fails_if_tcp_port_is_busy() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let (_dir, config, trust) = fixture(listener.local_addr().unwrap()).await;
        let Err(error) = super::KdeConnectCore::start(trust, config).await else {
            panic!("engine reported ready with its TCP port occupied");
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::AddrInUse
        );
    }

    #[tokio::test]
    async fn typed_phone_actions_keep_their_wire_packets_and_use_the_gate() {
        use super::{AppEvent, Device, DeviceId, KdeConnectCore};
        use serde_json::json;
        use tokio::sync::mpsc;

        let addr = "127.0.0.1:0".parse().unwrap();
        let (_dir, config, trust) = fixture(addr).await;
        let (mut core, _events) = KdeConnectCore::start(trust, config).await.unwrap();
        let id = DeviceId("phone".into());
        let (writer, mut packets) = mpsc::unbounded_channel();
        core.links.insert(id.clone(), Link { conn_id: 1, writer });
        let actions = || {
            [
                (
                    AppEvent::SendSms {
                        device: id.clone(),
                        number: "+62".into(),
                        message: "hi".into(),
                    },
                    PacketType::SmsRequest,
                    json!({"sendSms": true, "addresses": [{"address": "+62"}], "messageBody": "hi", "version": 2}),
                ),
                (
                    AppEvent::DismissNotification(id.clone(), "n1".into()),
                    PacketType::NotificationRequest,
                    json!({"cancel": "n1"}),
                ),
                (
                    AppEvent::ReplyToNotification {
                        device: id.clone(),
                        reply_id: "r".into(),
                        message: "hi".into(),
                    },
                    PacketType::NotificationReply,
                    json!({"requestReplyId": "r", "message": "hi"}),
                ),
                (
                    AppEvent::ActivateNotification {
                        device: id.clone(),
                        id: "n1".into(),
                        action: "Read".into(),
                    },
                    PacketType::NotificationAction,
                    json!({"key": "n1", "action": "Read"}),
                ),
                (
                    AppEvent::FindMyPhone(id.clone()),
                    PacketType::FindMyPhoneRequest,
                    json!({}),
                ),
            ]
        };
        for (paired, disabled) in [(false, false), (true, true), (true, false)] {
            core.device_manager.add_or_update_device(Device::new(
                id.0.clone(),
                "Phone".into(),
                addr,
                paired,
            ));
            core.plugin_registry.set_device_disabled(
                &id,
                if disabled {
                    actions()
                        .iter()
                        .filter_map(|(_, kind, _)| PluginId::of(kind))
                        .collect()
                } else {
                    Default::default()
                },
            );
            let (queued, result) = tokio::sync::oneshot::channel();
            let thread = i64::from(i32::MAX) + 1;
            core.kde_events(AppEvent::RequestSmsHistory {
                device: id.clone(),
                thread,
                before: Some(100),
                count: 50,
                queued,
            })
            .await;
            assert_eq!(result.await.unwrap().is_ok(), paired && !disabled);
            if paired && !disabled {
                let packet = packets.try_recv().unwrap().into_packet();
                assert_eq!(packet.packet_type, PacketType::SmsRequestConversation);
                assert_eq!(
                    packet.body,
                    json!({"threadID": thread, "rangeStartTimestamp": 100, "numberToRequest": 50})
                );
            }
            for (action, kind, body) in actions() {
                core.kde_events(action).await;
                if paired && !disabled {
                    let packet = packets.try_recv().unwrap().into_packet();
                    assert_eq!(packet.packet_type, kind);
                    assert_eq!(packet.body, body);
                } else {
                    assert!(matches!(
                        packets.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                }
            }
        }
    }

    #[tokio::test]
    async fn outgoing_gate_allows_handshakes_but_requires_an_enabled_paired_plugin_for_payloads() {
        use super::{Device, DeviceId, KdeConnectCore, ProtocolPacket};

        let addr = "127.0.0.1:0".parse().unwrap();
        let (_dir, config, trust) = fixture(addr).await;
        let (mut core, _events) = KdeConnectCore::start(trust, config).await.unwrap();
        let id = DeviceId("phone".into());
        let (writer, mut packets) = tokio::sync::mpsc::unbounded_channel();
        core.links.insert(id.clone(), Link { conn_id: 1, writer });

        for (paired, disabled) in [(false, false), (true, true), (true, false)] {
            core.device_manager.add_or_update_device(Device::new(
                id.0.clone(),
                "Phone".into(),
                addr,
                paired,
            ));
            core.plugin_registry.set_device_disabled(
                &id,
                if disabled {
                    [PluginId::Share].into()
                } else {
                    Default::default()
                },
            );

            for kind in [PacketType::Identity, PacketType::Pair] {
                core.send(&id, ProtocolPacket::empty(kind.clone())).unwrap();
                assert_eq!(packets.try_recv().unwrap().into_packet().packet_type, kind);
                assert!(
                    core.clear_payload(&id, ProtocolPacket::empty(kind))
                        .is_err()
                );
            }

            let payload = ProtocolPacket::from_body_with_payload(
                PacketType::ShareRequest,
                &serde_json::json!({"filename": "file.txt"}),
                1,
            );
            let cleared = core.clear_payload(&id, payload);
            if paired && !disabled {
                let (packet, writer) =
                    cleared.expect("enabled paired plugin can announce a payload");
                writer.send(packet).unwrap();
                let packet = packets.try_recv().unwrap().into_packet();
                assert_eq!(packet.packet_type, PacketType::ShareRequest);
                assert_eq!(packet.payload_size, Some(1));
            } else {
                assert!(
                    cleared.is_err(),
                    "payload authorized for paired={paired}, disabled={disabled}"
                );
            }
            assert!(matches!(
                packets.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
        }
    }

    #[test]
    fn stop_signals_transfer_cancellation_before_runtime_releases_ports() {
        use super::{
            KdeConnectCore,
            event::ConnectionEvent,
            filetransfer::{FileTransfer, TransferDirection, TransferState},
        };
        use std::{
            net::{Ipv4Addr, TcpListener, UdpSocket},
            time::Duration,
        };
        use tokio::sync::oneshot;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (_dir, config, trust) = runtime.block_on(fixture(addr));
        drop(listener);
        let mut events = runtime.block_on(async {
            let (mut core, events) = KdeConnectCore::start(trust, config).await.unwrap();
            let transfer = FileTransfer::new(
                "phone",
                "pending",
                TransferDirection::Download,
                1,
                None,
                core.conn_tx.clone(),
                &core.plugin_registry.transfers,
            );
            let cancel = transfer.cancel_signal();
            tokio::spawn(async move {
                let _transfer = transfer;
                std::future::pending::<()>().await;
            });
            let (stop, stopping) = oneshot::channel();
            let engine = tokio::spawn(async move { core.run_event_loop(stopping).await });
            tokio::task::yield_now().await;
            stop.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(2), engine)
                .await
                .unwrap()
                .unwrap();
            assert!(
                *cancel.borrow(),
                "stop must signal cancellation before runtime teardown"
            );
            events
        });
        runtime.shutdown_timeout(Duration::from_secs(1));
        let mut states = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let ConnectionEvent::FileTransferProgress(info) = event {
                states.push(info.state);
            }
        }
        assert_eq!(
            states,
            [TransferState::Transferring, TransferState::Cancelled]
        );
        assert!(TcpListener::bind(addr).is_ok());
        assert!(UdpSocket::bind(addr).is_ok());
    }

    #[test]
    fn only_the_current_connection_may_end_a_link() {
        let (writer, _rx) = tokio::sync::mpsc::unbounded_channel();
        let link = Link { conn_id: 7, writer };
        assert!(!is_stale(Some(&link), 7), "current connection");
        assert!(is_stale(Some(&link), 6), "superseded connection");
        assert!(!is_stale(None, 6), "no link: clean up anyway");
    }

    #[test]
    fn only_pairing_and_identity_skip_the_paired_check() {
        assert_eq!(outgoing_gate(&PacketType::Pair), Gate::Handshake);
        assert_eq!(outgoing_gate(&PacketType::Identity), Gate::Handshake);
        assert_eq!(
            outgoing_gate(&PacketType::Mpris),
            Gate::PairedWith(PluginId::Mpris)
        );
        assert_eq!(
            outgoing_gate(&PacketType::ShareRequest),
            Gate::PairedWith(PluginId::Share)
        );
    }

    /// The app's own sends (SMS, clipboard, find my phone, notification replies)
    /// used to bypass the gate entirely and reach an unpaired phone.
    #[test]
    fn app_requests_need_a_paired_device() {
        for packet in [
            PacketType::SmsRequest,
            PacketType::Clipboard,
            PacketType::FindMyPhoneRequest,
            PacketType::NotificationReply,
            PacketType::RunCommandRequest,
            PacketType::SftpRequest,
            PacketType::Ping,
        ] {
            assert!(
                matches!(outgoing_gate(&packet), Gate::PairedWith(_)),
                "{packet:?}"
            );
        }
    }

    #[test]
    fn unowned_types_are_never_sent() {
        for packet in [
            PacketType::Unknown("kdeconnect.x".into()),
            PacketType::MousePadRequest,
            PacketType::Presenter,
            PacketType::Lock,
        ] {
            assert_eq!(outgoing_gate(&packet), Gate::Deny, "{packet:?}");
        }
    }
}
