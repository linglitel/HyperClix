//! Public flat session handle, domain summary types, and LAN / BLE / BLE->LAN / BLE->P2P entry points.
mod actor;
pub mod channel;
mod device;
pub(crate) mod handshake;
mod logical;
pub mod upgrade;

use self::actor::{ActorCmd, SessionActor};
pub use self::channel::{Channel, ChannelEvent};
use crate::{
    account::Account,
    features::{
        calling::CallSnapshot,
        clipboard::ClipboardContent,
        hardware::HardwareService,
        mishare::{TransferDirection, TransferEvent},
        relay::{RelayApp, RelayContent},
    },
    net::{LanAdapter, NetBindTarget},
    transport::{
        discovery::{BleDevice, LanEndpoint},
        link::{IpLink, Link, LinkKind},
    },
};
use anyhow::{Context, Result, anyhow};
use hyperclix_proto::{
    capabilities::CastCapabilities,
    messages::{
        device::{NetworkDevice, NetworkDeviceExt},
        mirror,
        phone::Battery,
    },
    service,
};
use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

fn sdk_client_options(service: String) -> channel::ClientOptions {
    let cast = service == service::CAST;
    channel::ClientOptions {
        service,
        // Physical link heartbeats do not keep an idle CAST channel open.
        heartbeat: cast.then(|| channel::Heartbeat {
            interval: Duration::from_secs(3),
            payload: mirror::frame(mirror::TYPE_HEARTBEAT, &[]),
        }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Connecting,
    Authenticating,
    Ready,
    Upgrading,
    Disconnected,
}

/// Live session summary exposed directly to the UI (zero `*Dto`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    /// Stable key shared by every event for the lifetime of this connection.
    pub session_id: String,
    /// Peer short ID, empty until learned during the handshake.
    pub device_id: String,
    pub display_name: String,
    pub market_name: String,
    pub device_type: u32,
    pub link_kind: LinkKind,
    pub bind_target: Option<NetBindTarget>,
    pub local_ip: Option<Ipv4Addr>,
    pub peer_ip: Option<Ipv4Addr>,
    pub peer_port: Option<u16>,
    pub ble_address: Option<String>,
    pub wifi_ssid: Option<String>,
    pub services: Vec<String>,
    pub battery: Option<Battery>,
    /// Unknown until the phone confirms that its ringer can be controlled.
    pub ringing: Option<bool>,
    pub state: SessionState,
    pub clipboard_enabled: bool,
    pub relay_enabled: bool,
    pub calling_enabled: bool,
    pub supports_calling: bool,
}

impl SessionSummary {
    fn new(link: &Link, display_name: String, device_type: u32) -> Self {
        Self {
            session_id: uuid::Uuid::new_v4().simple().to_string(),
            device_id: String::new(),
            display_name,
            market_name: String::new(),
            device_type,
            link_kind: link.kind(),
            bind_target: link.ip().map(|path| path.bind_target.clone()),
            local_ip: link.ip().map(|path| path.local_ip),
            peer_ip: link.ip().map(|path| path.peer_ip),
            peer_port: None,
            ble_address: None,
            wifi_ssid: None,
            services: Vec::new(),
            battery: None,
            ringing: None,
            state: SessionState::Connecting,
            clipboard_enabled: false,
            relay_enabled: false,
            calling_enabled: false,
            supports_calling: false,
        }
    }
}

/// Single flat event stream emitted by the session engine to the app shell and feature layers.
#[derive(Clone, Debug)]
pub enum CoreEvent {
    SessionUpdated(SessionSummary),
    LinkChanged {
        session_id: String,
        link_kind: LinkKind,
        local_ip: Option<Ipv4Addr>,
        peer_ip: Option<Ipv4Addr>,
    },
    NetworkingData {
        session_id: String,
        module: u8,
        payload: Vec<u8>,
    },
    RelayAppChanged {
        session_id: String,
        app: Option<RelayApp>,
    },
    RelayContentReceived {
        session_id: String,
        content: RelayContent,
    },
    RelayScreenRequested {
        session_id: String,
        mirror_session_id: u64,
        attach: bool,
    },
    TransferUpdated {
        session_id: String,
        task_id: String,
        direction: TransferDirection,
        event: TransferEvent,
    },
    ClipboardReceived {
        session_id: String,
        content: ClipboardContent,
    },
    CallUpdated {
        session_id: String,
        call: Option<CallSnapshot>,
    },
    Disconnected {
        session_id: String,
        reason: String,
    },
}

#[derive(Clone, Debug)]
pub struct ConnectOptions {
    pub name: String,
    pub capabilities: CastCapabilities,
    pub services: Vec<(String, String, Vec<u8>)>,
    /// OS adapter IDs explicitly chosen for each transport. None disables that transport.
    pub lan_adapter_id: Option<String>,
    pub wifi_adapter_id: Option<String>,
    pub timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        let name = hostname::get()
            .ok()
            .and_then(|s| s.into_string().ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "HyperClix".into());
        Self {
            name,
            capabilities: CastCapabilities::default(),
            services: Vec::new(),
            lan_adapter_id: None,
            wifi_adapter_id: None,
            timeout: Duration::from_secs(15),
        }
    }
}

impl ConnectOptions {
    fn lan_adapter(&self) -> Option<&str> {
        self.lan_adapter_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn wifi_adapter(&self) -> Option<&str> {
        self.wifi_adapter_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

pub(super) struct SessionShared {
    pub id: String,
    pub account: Account,
    pub state: RwLock<(SessionSummary, Option<NetworkDevice>)>,
    pub cast: tokio::sync::Mutex<Option<Channel>>,
    hardware: Arc<HardwareService>,
    pub events: broadcast::Sender<CoreEvent>,
    pub inbound_channels: Mutex<VecDeque<Channel>>,
    pub inbound_notify: Notify,
}

impl SessionShared {
    fn new(
        account: Account,
        summary: SessionSummary,
        events: broadcast::Sender<CoreEvent>,
        local_name: String,
    ) -> Self {
        Self {
            id: summary.session_id.clone(),
            hardware: HardwareService::new(account.short_id(), local_name),
            account,
            state: RwLock::new((summary, None)),
            cast: tokio::sync::Mutex::new(None),
            events,
            inbound_channels: Mutex::new(VecDeque::new()),
            inbound_notify: Notify::new(),
        }
    }

    fn deliver_inbound(&self, channel: Channel) {
        if self.hardware.accept(&channel) {
            return;
        }
        self.inbound_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(channel);
        self.inbound_notify.notify_waiters();
    }

    pub(super) fn update(&self, f: impl FnOnce(&mut SessionSummary)) {
        let summary = {
            let mut g = self.state.write().unwrap_or_else(|e| e.into_inner());
            f(&mut g.0);
            g.0.clone()
        };
        let _ = self.events.send(CoreEvent::SessionUpdated(summary));
    }

    pub(super) fn apply_peer_device(&self, dev: NetworkDevice) {
        let summary = {
            let mut g = self.state.write().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = dev.name.as_deref().filter(|s| !s.is_empty()) {
                g.0.display_name = n.to_owned();
            }
            if let Some(m) = dev.market_name.as_deref().filter(|s| !s.is_empty()) {
                g.0.market_name = m.to_owned();
            }
            if let Some(id) = dev.short_id.as_deref().filter(|s| !s.is_empty()) {
                g.0.device_id = id.to_owned();
            } else if let Some(full) = dev
                .full_id
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .filter(|s| s.len() >= 8 && s.is_ascii())
            {
                g.0.device_id = full[..8].to_owned();
            }
            if let Some(dt) = dev.device_type {
                g.0.device_type = dt as u32;
            }
            g.0.wifi_ssid = dev.wifi_ssid_str();
            let services_map = dev.services_map();
            g.0.supports_calling = services_map.iter().any(|(k, _)| {
                k.contains(service::RELAY_CALL_NAME) || k.contains(service::METADATA_VERSION_NAME)
            });
            g.0.services = services_map.into_iter().map(|(k, _)| k).collect();
            g.1 = Some(dev);
            g.0.clone()
        };
        let _ = self.events.send(CoreEvent::SessionUpdated(summary));
    }
}

/// Cloneable handle to a live peer session.
#[derive(Clone)]
pub struct Session {
    shared: Arc<SessionShared>,
    cmd_tx: mpsc::Sender<ActorCmd>,
}

impl Session {
    pub async fn connect_lan(
        account: Account,
        ep: LanEndpoint,
        opts: ConnectOptions,
        events: broadcast::Sender<CoreEvent>,
    ) -> Result<Self> {
        let id = opts.lan_adapter().context("no LAN adapter selected")?;
        let adapter = LanAdapter::resolve(id).await?;
        Self::start_lan(account, adapter, ep, opts, events).await
    }

    async fn start_lan(
        account: Account,
        adapter: LanAdapter,
        ep: LanEndpoint,
        opts: ConnectOptions,
        events: broadcast::Sender<CoreEvent>,
    ) -> Result<Self> {
        let link = Link::open_ip(IpLink::lan(adapter, ep.ip), ep.port).await?;
        let mut summary = SessionSummary::new(&link, ep.name, ep.device_type);
        summary.peer_port = Some(ep.port);
        Self::spawn(account, link, summary, opts, events).await
    }

    pub async fn connect_ble(
        account: Account,
        dev: BleDevice,
        opts: ConnectOptions,
        events: broadcast::Sender<CoreEvent>,
    ) -> Result<Self> {
        let link = Link::open_ble(&dev, opts.timeout).await?;
        let mut summary = SessionSummary::new(&link, dev.name, u32::from(dev.device_type));
        summary.ble_address = Some(dev.address);
        Self::spawn(account, link, summary, opts, events).await
    }

    pub async fn connect_ble_to_lan(
        account: Account,
        dev: BleDevice,
        opts: ConnectOptions,
        events: broadcast::Sender<CoreEvent>,
    ) -> Result<Self> {
        let id = opts.lan_adapter().context("no LAN adapter selected")?;
        let adapter = LanAdapter::resolve(id).await?;
        let (ble_ev, _) = broadcast::channel(32);
        let ble = Self::connect_ble(account.clone(), dev, opts.clone(), ble_ev).await?;
        let ep = resolve_peer_lan(ble.peer_network_device().as_ref(), adapter.gateway);
        let _ = ble.close().await;
        Self::start_lan(account, adapter, ep?, opts, events).await
    }

    pub async fn connect_ble_to_p2p(
        account: Account,
        dev: BleDevice,
        opts: ConnectOptions,
        events: broadcast::Sender<CoreEvent>,
    ) -> Result<Self> {
        opts.wifi_adapter()
            .context("no Wi-Fi Direct adapter selected")?;
        let session = Self::connect_ble(account, dev, opts, events).await?;
        if let Err(err) = session.upgrade_to_p2p().await {
            let _ = session.close().await;
            return Err(err);
        }
        Ok(session)
    }

    async fn spawn(
        account: Account,
        link: Link,
        summary: SessionSummary,
        opts: ConnectOptions,
        events: broadcast::Sender<CoreEvent>,
    ) -> Result<Self> {
        let timeout = opts.timeout;
        let _ = events.send(CoreEvent::SessionUpdated(summary.clone()));
        let shared = Arc::new(SessionShared::new(
            account,
            summary,
            events,
            opts.name.clone(),
        ));
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (ready_tx, ready_rx) = oneshot::channel();
        tokio::spawn(SessionActor::new(shared.clone(), opts, link, cmd_rx, ready_tx).run());
        let handle = Self { shared, cmd_tx };
        match tokio::time::timeout(timeout, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(handle),
            Ok(Ok(Err(err))) => {
                let _ = handle.close().await;
                Err(err)
            }
            Ok(Err(_)) => Err(anyhow!("session stopped before becoming ready")),
            Err(_) => {
                let _ = handle.close().await;
                Err(anyhow!("timed out waiting for peer handshake"))
            }
        }
    }

    pub fn id(&self) -> &str {
        &self.shared.id
    }
    pub fn account(&self) -> &Account {
        &self.shared.account
    }
    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.shared.events.subscribe()
    }
    pub fn summary(&self) -> SessionSummary {
        self.shared
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }
    pub(crate) fn hardware(&self) -> &Arc<HardwareService> {
        &self.shared.hardware
    }
    pub fn peer_network_device(&self) -> Option<NetworkDevice> {
        self.shared
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .clone()
    }
    pub fn link_kind(&self) -> LinkKind {
        self.summary().link_kind
    }
    pub fn local_ip(&self) -> Option<Ipv4Addr> {
        self.summary().local_ip
    }
    pub fn peer_ip(&self) -> Option<Ipv4Addr> {
        self.summary().peer_ip
    }
    pub fn bind_target(&self) -> Option<NetBindTarget> {
        self.shared
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .bind_target
            .clone()
    }
    pub fn peer_service_data(&self, full_service: &str) -> Option<Vec<u8>> {
        self.peer_network_device()?
            .services_map()
            .into_iter()
            .find_map(|(k, v)| (k == full_service).then_some(v))
    }
    pub(crate) fn emit(&self, event: CoreEvent) {
        let _ = self.shared.events.send(event);
    }
    pub(crate) fn update_summary(&self, f: impl FnOnce(&mut SessionSummary)) {
        self.shared.update(f);
    }

    /// Reuse or open the session's shared CAST SDK channel (`com.xiaomi.mirror:cast`).
    pub async fn open_cast(&self) -> Result<Channel> {
        let mut slot = self.shared.cast.lock().await;
        let active = self.link_kind();
        if let Some(ch) = slot
            .as_ref()
            .filter(|c| !c.is_closed() && c.link_kind() == active)
        {
            return Ok(ch.clone());
        }
        if let Some(old) = slot.take() {
            old.close();
        }
        let ch = self
            .open_channel(service::CAST, service::TRUST_PAIR, "")
            .await?;
        *slot = Some(ch.clone());
        Ok(ch)
    }

    /// Close the shared CAST channel so the peer clears mirror-active state.
    pub async fn close_cast(&self) {
        if let Some(ch) = self.shared.cast.lock().await.take() {
            ch.close();
        }
    }

    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T>>) -> ActorCmd,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(make(tx))
            .await
            .map_err(|_| anyhow!("session closed"))?;
        rx.await.map_err(|_| anyhow!("session closed"))?
    }

    pub async fn upgrade_to_p2p(&self) -> Result<()> {
        self.request(ActorCmd::StartUpgrade).await
    }

    pub async fn open_channel(
        &self,
        service: &str,
        trust: u32,
        user_data: &str,
    ) -> Result<Channel> {
        self.request(|reply| ActorCmd::OpenChannel {
            service: service.to_owned(),
            trust,
            user_data: user_data.to_owned(),
            reply,
        })
        .await
    }

    pub async fn accept_channel(&self, service: &str) -> Result<Channel> {
        self.accept_any_channel(&[service]).await
    }

    pub async fn accept_any_channel(&self, services: &[&str]) -> Result<Channel> {
        loop {
            let notified = self.shared.inbound_notify.notified();
            {
                let mut q = self
                    .shared
                    .inbound_channels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                q.retain(|c| !c.is_closed());
                if let Some(i) = q.iter().position(|c| services.contains(&c.service())) {
                    return Ok(q.remove(i).unwrap());
                }
            }
            if self.summary().state == SessionState::Disconnected {
                return Err(anyhow!("session closed"));
            }
            notified.await;
        }
    }

    pub async fn send_networking(&self, module: u8, payload: Vec<u8>) -> Result<()> {
        self.request(|reply| ActorCmd::SendNetworking {
            module,
            payload,
            reply,
        })
        .await
    }

    pub async fn set_service(&self, app: &str, name: &str, data: Option<Vec<u8>>) -> Result<()> {
        self.request(|reply| ActorCmd::SetService {
            app: app.to_owned(),
            name: name.to_owned(),
            data,
            reply,
        })
        .await
    }

    pub async fn close(&self) -> Result<()> {
        // Include waiting for command capacity in the shutdown deadline.
        let closed = tokio::time::timeout(Duration::from_secs(3), async {
            let (tx, rx) = oneshot::channel();
            if self.cmd_tx.send(ActorCmd::Close(tx)).await.is_ok() {
                let _ = rx.await;
            }
        })
        .await;
        // A caller may still hold the CAST lock inside a suspended open.
        if let Ok(mut slot) = self.shared.cast.try_lock()
            && let Some(ch) = slot.take()
        {
            ch.close();
        }
        closed.context("session close timed out")
    }
}

fn resolve_peer_lan(
    peer: Option<&NetworkDevice>,
    gateway: Option<Ipv4Addr>,
) -> Result<LanEndpoint> {
    let dev = peer.context("peer did not advertise LAN details over BLE")?;
    let port = dev
        .lan_port_u16()
        .context("peer did not advertise a LAN KCP port")?;
    let ip = dev
        .lan_ip_addr()
        .or(gateway)
        .context("no advertised LAN IP or gateway on the selected adapter")?;
    Ok(LanEndpoint {
        ip,
        port,
        name: dev.name.clone().unwrap_or_else(|| ip.to_string()),
        device_type: dev.device_type.unwrap_or(1) as u32,
        instance: String::new(),
        advertising_id: None,
        same_account: None,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        account::{
            LOCAL_DEVICE_TYPE,
            tests::{test_account, test_ca},
        },
        session::handshake::PeerAuth,
        transport::kcp_socket::KcpSocket,
    };
    use hyperclix_proto::{
        aes_decrypt, aes_encrypt, epoch_ms,
        messages::{
            data::{DataFrame, NetworkingPayload},
            device::{NetworkDevice, NetworkingMessage, PhysicalDevice, encode_networking_reply},
            lyra::{
                AuthExchange, LogicalBody, LogicalEnvelope, LogicalFrame, LogicalSync,
                PhysicalBody, PhysicalFrame, PhysicalSyncReply, make_service_response,
            },
        },
        wire,
    };

    #[test]
    fn only_cast_clients_send_heartbeats() {
        let cast = sdk_client_options(service::CAST.into());
        assert_eq!(cast.heartbeat.unwrap().interval, Duration::from_secs(3));
        for id in [
            service::RECENT_APPS,
            service::CAMERA_METADATA,
            service::CAMERA_COMMAND,
        ] {
            assert!(sdk_client_options(id.into()).heartbeat.is_none());
        }
    }

    #[test]
    fn ble_to_lan_prefers_the_advertised_ip_to_the_selected_gateway() -> Result<()> {
        let advertised = Ipv4Addr::new(192, 0, 2, 2);
        let gateway = Ipv4Addr::new(192, 0, 2, 1);
        let mut peer = NetworkDevice {
            lan_ip: Some(advertised.to_string().into_bytes()),
            lan_port: Some(1234),
            ..Default::default()
        };
        assert_eq!(resolve_peer_lan(Some(&peer), Some(gateway))?.ip, advertised);
        peer.lan_ip = None;
        assert_eq!(resolve_peer_lan(Some(&peer), Some(gateway))?.ip, gateway);
        assert!(resolve_peer_lan(Some(&peer), None).is_err());
        peer.lan_port = None;
        assert!(resolve_peer_lan(Some(&peer), Some(gateway)).is_err());
        Ok(())
    }

    pub(crate) async fn queue_inbound(
        session: &Session,
        service: &str,
        kind: LinkKind,
        peer_ip: Ipv4Addr,
    ) -> Result<Channel> {
        let mut path = channel::loopback_path();
        path.kind = kind;
        path.peer_ip = peer_ip;
        path.bind_target = NetBindTarget::from_name(crate::sys::net::loopback_adapter());
        let sdk =
            Channel::spawn_server(path, zeroize::Zeroizing::new([42; 32]), service.into()).await?;
        session.shared.deliver_inbound(sdk.channel.clone());
        Ok(sdk.channel)
    }

    pub(crate) async fn ready_lan_pair() -> (Session, KcpSocket) {
        let pc_dir =
            std::env::temp_dir().join(format!("hc-s-pc-{}", uuid::Uuid::new_v4().simple()));
        let ph_dir =
            std::env::temp_dir().join(format!("hc-s-ph-{}", uuid::Uuid::new_v4().simple()));
        let (ca_key, ca_cert) = test_ca();
        let pc = test_account(
            pc_dir.clone(),
            "77001",
            "pc-dev",
            LOCAL_DEVICE_TYPE,
            &ca_key,
            &ca_cert,
        );
        let phone = test_account(ph_dir.clone(), "77001", "phone-dev", 1, &ca_key, &ca_cert);
        let phone_short = phone.short_id();
        let pc_short = pc.short_id();

        let local = Ipv4Addr::LOCALHOST;
        let mut peer = KcpSocket::listen(local, &NetBindTarget::default(), local)
            .await
            .unwrap();
        let port = peer.local_port().unwrap();
        let peer_task = tokio::spawn(async move {
            let mut auth: Option<PeerAuth> = None;
            let mut key: Option<zeroize::Zeroizing<[u8; 32]>> = None;
            let mut client_slot = 0u8;
            let mut replied = false;

            while !replied {
                tokio::time::timeout(Duration::from_secs(5), peer.recv_datagram())
                    .await
                    .unwrap()
                    .unwrap();
                while let Some(raw) = peer.try_recv().unwrap() {
                    match wire::unmesh(&raw).unwrap().0 {
                        1 => {
                            let pf = PhysicalFrame::decode(&raw).unwrap();
                            if let PhysicalBody::SyncRequest(_) = pf.body {
                                let reply = PhysicalFrame {
                                    id: 1,
                                    body: PhysicalBody::SyncReply(PhysicalSyncReply {
                                        timestamp: Some(epoch_ms()),
                                        device: Some(PhysicalDevice {
                                            short_id: Some(phone.short_id().into_bytes()),
                                            version: Some(1),
                                            account_id: Some(
                                                phone.account_id().as_bytes()[..4].to_vec(),
                                            ),
                                            device_type: Some(1),
                                            name: Some("MockPhone".into()),
                                            supported_medium: Some(128),
                                            wifi_proto: None,
                                        }),
                                        medium: Some(128),
                                    }),
                                };
                                peer.queue(&reply.encode()).unwrap();
                            }
                        }
                        2 => {
                            let env = LogicalEnvelope::decode(&raw).unwrap();
                            let clear = if env.encrypted {
                                aes_decrypt(key.as_deref().unwrap(), &env.body).unwrap()
                            } else {
                                env.body
                            };
                            match LogicalBody::decode_inner(&clear).unwrap() {
                                LogicalBody::Sync(s) => {
                                    client_slot = env.local;
                                    let reply = LogicalFrame {
                                        local: 1,
                                        remote: client_slot,
                                        full: env.full,
                                        encrypted: false,
                                        body: LogicalBody::Sync(LogicalSync {
                                            timeout_ms: Some(10_000),
                                            trust: s.trust,
                                            key_index: None,
                                            service: s.service,
                                            uid_feature: None,
                                            cache: None,
                                        }),
                                    };
                                    peer.queue(&reply.encode()).unwrap();
                                }
                                LogicalBody::Auth(ex) => {
                                    let payload = ex.payload.unwrap();
                                    let a = auth.get_or_insert_with(|| {
                                        PeerAuth::start_server(&payload).unwrap()
                                    });
                                    let out = a
                                        .step(&phone, LOCAL_DEVICE_TYPE, Some(&pc_short), &payload)
                                        .await
                                        .unwrap();
                                    if let Some(reply) = out.reply {
                                        let frame = LogicalFrame {
                                            local: 1,
                                            remote: client_slot,
                                            full: env.full,
                                            encrypted: false,
                                            body: LogicalBody::Auth(AuthExchange {
                                                kind: ex.kind,
                                                payload: Some(reply),
                                            }),
                                        };
                                        peer.queue(&frame.encode()).unwrap();
                                    }
                                    if let Some(k) = out.key {
                                        key = Some(k);
                                    }
                                }
                                LogicalBody::ServiceRequest { .. } => {
                                    let body = LogicalBody::ServiceResponse {
                                        response: make_service_response(0, Vec::new(), Some(1)),
                                        upgrade: None,
                                    }
                                    .encode_inner();
                                    let env = LogicalEnvelope {
                                        local: 1,
                                        remote: client_slot,
                                        full: env.full,
                                        encrypted: true,
                                        body: aes_encrypt(key.as_deref().unwrap(), &body).unwrap(),
                                    };
                                    peer.queue(&env.encode()).unwrap();
                                }
                                _ => {}
                            }
                        }
                        4 | 5 => {
                            let df = DataFrame::decode(&raw).unwrap();
                            let plain = aes_decrypt(key.as_deref().unwrap(), &df.payload).unwrap();
                            let np = NetworkingPayload::decode(&plain).unwrap();
                            if let NetworkingMessage::Sync { version, .. } =
                                NetworkingMessage::decode(&np.body).unwrap()
                                && !replied
                            {
                                replied = true;
                                assert_eq!(version, 1, "NetworkingSync protocol version must be 1");
                                let dev = NetworkDevice {
                                    name: Some("MockPhone".into()),
                                    device_type: Some(1),
                                    full_id: Some(phone.full_id().into_bytes()),
                                    account_id: Some(phone.account_id().into_bytes()),
                                    service_version: Some(1),
                                    services: {
                                        let (app, name) = service::parts(service::CLIPBOARD_PHONE);
                                        vec![hyperclix_proto::messages::device::device_service(
                                            app,
                                            name,
                                            vec![1],
                                        )]
                                    },
                                    group: None,
                                    region: Some("cn".into()),
                                    market_name: Some("Xiaomi Test".into()),
                                    supported_medium: Some(128),
                                    short_id: None,
                                    lan_port: Some(port as u32),
                                    lan_ip: Some(b"127.0.0.1".to_vec()),
                                    wifi_ssid: Some(b"TestWiFi".to_vec()),
                                };
                                let reply_body = encode_networking_reply(0, 1, &dev);
                                let payload = NetworkingPayload {
                                    module: 0,
                                    body: reply_body,
                                }
                                .encode();
                                let enc = aes_encrypt(key.as_deref().unwrap(), &payload).unwrap();
                                // Real phones deliver Networking replies inside mesh kind 5 (`DataKind::Sdk`).
                                peer.queue(&DataFrame::encode_sdk(client_slot, true, &enc))
                                    .unwrap();
                            }
                        }
                        _ => {}
                    }
                }
                peer.flush().await.unwrap();
            }
            peer
        });

        let (events, mut updates) = broadcast::channel(32);
        let ep = LanEndpoint::manual(Ipv4Addr::LOCALHOST, port);
        assert!(
            Session::connect_lan(
                pc.clone(),
                ep.clone(),
                ConnectOptions::default(),
                events.clone()
            )
            .await
            .is_err()
        );
        let loopback = crate::sys::net::loopback_adapter();
        let opts = ConnectOptions {
            lan_adapter_id: Some(loopback.clone()),
            timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let session = Session::connect_lan(pc, ep, opts, events).await.unwrap();
        let summary = session.summary();
        assert_eq!(summary.state, SessionState::Ready);
        assert_eq!(summary.device_id, phone_short);
        assert_eq!(summary.display_name, "MockPhone");
        assert_eq!(summary.market_name, "Xiaomi Test");
        assert_eq!(summary.session_id, session.id());
        assert_eq!(
            session.bind_target().unwrap().name.as_deref(),
            Some(loopback.as_str())
        );
        assert!(session.upgrade_to_p2p().await.is_err());
        assert_eq!(session.summary().state, SessionState::Ready);
        let first = updates.try_recv().unwrap();
        let CoreEvent::SessionUpdated(initial) = first else {
            panic!("expected initial session state")
        };
        assert_eq!(initial.state, SessionState::Connecting);
        assert_eq!(initial.session_id, session.id());
        assert!(initial.device_id.is_empty());
        let mut saw_ready = false;
        while let Ok(update) = updates.try_recv() {
            if let CoreEvent::SessionUpdated(s) = update {
                assert_eq!(s.session_id, session.id());
                assert!(s.device_id.is_empty() || s.device_id == phone_short);
                saw_ready |= s.state == SessionState::Ready;
            }
        }
        assert!(saw_ready);
        let _ = std::fs::remove_dir_all(&pc_dir);
        let _ = std::fs::remove_dir_all(&ph_dir);
        (session, peer_task.await.unwrap())
    }

    #[tokio::test]
    async fn lan_handshake_completes_when_networking_reply_arrives_on_sdk_mesh_kind() {
        let (session, _peer) = ready_lan_pair().await;
        let waiting = session.accept_channel("unavailable");
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        session.close().await.unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap();
        assert!(closed.is_err());
    }

    #[tokio::test]
    async fn close_preempts_an_unanswered_cast_open() {
        let (session, _peer) = ready_lan_pair().await;
        let mut opening = std::pin::pin!(session.open_cast());
        assert!(futures_util::poll!(&mut opening).is_pending());
        let start = std::time::Instant::now();
        session.close().await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(opening.await.is_err());
    }

    #[tokio::test]
    async fn concurrent_cast_opens_issue_one_command_and_close_bounds_a_full_queue() -> Result<()> {
        let (session, _peer) = ready_lan_pair().await;
        let (cmd_tx, mut commands) = mpsc::channel(1);
        let handle = Session {
            shared: session.shared.clone(),
            cmd_tx,
        };
        let (ch, _server) = channel::loopback_pair().await?;
        let mut first = std::pin::pin!(handle.open_cast());
        let mut second = std::pin::pin!(handle.open_cast());
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        let ActorCmd::OpenChannel { reply, .. } = commands.try_recv()? else {
            panic!("expected CAST command")
        };
        assert!(reply.send(Ok(ch.clone())).is_ok());
        assert_eq!(first.await?.id(), ch.id());
        assert_eq!(second.await?.id(), ch.id());
        assert!(commands.try_recv().is_err());

        let mut blocked = std::pin::pin!(handle.send_networking(1, vec![]));
        assert!(futures_util::poll!(&mut blocked).is_pending());
        let result = tokio::time::timeout(Duration::from_secs(4), handle.close()).await?;
        assert_eq!(result.unwrap_err().to_string(), "session close timed out");
        assert!(ch.is_closed());
        session.close().await
    }

    #[tokio::test]
    async fn cancelled_channel_opens_are_reaped_before_slot_wraparound() {
        let (session, _peer) = ready_lan_pair().await;
        for _ in 0..130 {
            let result = tokio::time::timeout(
                Duration::from_millis(5),
                session.open_channel(service::CAST, service::TRUST_PAIR, ""),
            )
            .await;
            assert!(result.is_err(), "unanswered channel unexpectedly completed");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let result = tokio::time::timeout(
            Duration::from_millis(50),
            session.open_channel(service::CAST, service::TRUST_PAIR, ""),
        )
        .await;
        assert!(result.is_err(), "reopened channel unexpectedly completed");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn peer_close_is_acknowledged_and_wakes_channel_waiters() -> Result<()> {
        let (session, mut peer) = ready_lan_pair().await;
        let mut events = session.subscribe();
        let waiting = session.accept_channel("unavailable");
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        peer.queue(&PhysicalFrame::close(123).encode())?;
        peer.flush().await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let raw = peer.recv().await?;
                if wire::unmesh(&raw)?.0 == 1 {
                    assert_eq!(PhysicalFrame::decode(&raw)?, PhysicalFrame::close_ack(123));
                    break;
                }
            }
            assert!(waiting.await.is_err());
            assert_eq!(session.summary().state, SessionState::Disconnected);
            loop {
                if let CoreEvent::Disconnected { session_id, .. } = events.recv().await? {
                    assert_eq!(session_id, session.id());
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[tokio::test]
    async fn peer_device_refresh_does_not_finish_an_upgrade() {
        let (session, _peer) = ready_lan_pair().await;
        session.shared.update(|s| s.state = SessionState::Upgrading);
        session.shared.apply_peer_device(NetworkDevice {
            name: Some("refreshed".into()),
            ..Default::default()
        });
        assert_eq!(session.summary().state, SessionState::Upgrading);
    }

    #[tokio::test]
    async fn desktop_receives_screen_configuration_while_relay_shares_cast() -> Result<()> {
        use crate::features::{desktop::Screen, relay::RelayMonitor};
        use hyperclix_proto::messages::mirror::{
            ScreenCommand, ScreenUpdate, TYPE_SCREEN, frame_msg,
        };

        let (session, _peer) = ready_lan_pair().await;
        let (client, server) = channel::loopback_pair().await?;
        *session.shared.cast.lock().await = Some(client);
        let mut requests = server.subscribe();
        let relay = RelayMonitor::start(&session).await?;
        let phone = async {
            for (expected, configuration) in [
                (ScreenCommand::Desktop, 0),
                (
                    ScreenCommand::Close {
                        session_id: 7,
                        screen_id: 0,
                    },
                    3,
                ),
            ] {
                let ChannelEvent::Data(bytes) = requests.recv().await? else {
                    anyhow::bail!("CAST closed before desktop command");
                };
                assert_eq!(bytes, expected.encode());
                let update = ScreenUpdate {
                    session_id: Some(7),
                    configuration: Some(configuration),
                    port: (configuration == 0).then_some(7236),
                    ..Default::default()
                };
                server.send(&frame_msg(TYPE_SCREEN, &update)).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let desktop = async {
            let screen = Screen::open_desktop(&session).await?;
            assert_eq!(screen.config().port, 7236);
            screen.close().await?;
            assert_eq!(screen.config().configuration, 3);
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(desktop, phone)
        })
        .await??;
        relay.stop().await;
        session.close().await
    }

    #[tokio::test]
    async fn relay_receives_first_frame_and_stops_once_on_shared_cast() -> Result<()> {
        use hyperclix_proto::messages::mirror::{RelayApplication, TYPE_RELAY_APP, frame_msg};
        let (session, _peer) = ready_lan_pair().await;
        let (client, server) = channel::loopback_pair().await?;
        *session.shared.cast.lock().await = Some(client);
        let mut events = session.subscribe();
        let first = session.open_cast().await?;
        let monitor = crate::RelayMonitor::start(&session).await?;
        server
            .send(&frame_msg(
                TYPE_RELAY_APP,
                &RelayApplication {
                    process_name: Some("app.a".into()),
                    is_relay: Some(true),
                    ..Default::default()
                },
            ))
            .await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                events.recv().await.unwrap(),
                CoreEvent::RelayAppChanged { .. }
            ) {}
        })
        .await?;
        assert_eq!(monitor.snapshot().app.unwrap().package, "app.a");
        monitor.stop().await;
        assert!(matches!(events.try_recv()?, CoreEvent::SessionUpdated(s) if !s.relay_enabled));
        assert!(events.try_recv().is_err());
        assert!(!first.is_closed());
        session.close().await
    }
}
