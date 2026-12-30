//! Cohesive async session actor: physical framing, logical auth/services, Networking/SDK data, and P2P upgrade.
use super::{
    ConnectOptions, CoreEvent, SessionShared, SessionState,
    channel::Channel,
    device::{
        add_ip_services, build_network_device, build_physical_sync, init_services,
        next_service_version, upsert_service,
    },
    handshake::PeerAuth,
    logical::{ChannelTable, LogicalChannel, LogicalPhase, LogicalWaiter, PhysicalSlot},
    upgrade::{SecondaryLink, StagingLink, StagingRole, UpgradeOutcome, close_link},
};
use crate::{
    sys::p2p::{P2pAdapterInfo, P2pLease},
    transport::{
        kcp_socket::KcpSocket,
        link::{Link, LinkKind},
    },
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use hyperclix_proto::{
    aes_decrypt, aes_encrypt, epoch_ms,
    messages::{
        data::{DataFrame, DataKind, NetworkingPayload},
        device::{
            DeviceService, NetworkingMessage, encode_networking_reply, encode_networking_sync,
        },
        lyra::{
            AuthExchange, LogicalBody, LogicalEnvelope, LogicalSync, MEDIUM_BLE, MEDIUM_LAN1,
            MEDIUM_P2P, PhysicalBody, PhysicalFrame, PhysicalHeartbeatAck, ServiceRequest,
            decode_quick_peer_port, encode_user_info, make_service_request, make_service_response,
            uid_feature,
        },
        sdk::{self, ChannelBody, ChannelControl},
        upgrade::{self, UpgradeOffer},
    },
    service, wire,
};
use rand::RngCore;
use std::{
    ops::ControlFlow,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroizing;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const PEER_IDLE_TIMEOUT: Duration = Duration::from_secs(35);
const SDK_PLATFORM_PC: u32 = 2;
const NETWORKING_PROTO_VERSION: u64 = 1;

pub(super) enum ActorCmd {
    OpenChannel {
        service: String,
        trust: u32,
        user_data: String,
        reply: oneshot::Sender<Result<Channel>>,
    },
    StartUpgrade(oneshot::Sender<Result<()>>),
    SendNetworking {
        module: u8,
        payload: Vec<u8>,
        reply: oneshot::Sender<Result<()>>,
    },
    SetService {
        app: String,
        name: String,
        data: Option<Vec<u8>>,
        reply: oneshot::Sender<Result<()>>,
    },
    Close(oneshot::Sender<Result<()>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameSource {
    Primary,
    Secondary,
    Staging,
}

impl FrameSource {
    fn slot(self) -> Option<PhysicalSlot> {
        match self {
            Self::Primary => Some(PhysicalSlot::Primary),
            Self::Secondary => Some(PhysicalSlot::Secondary),
            Self::Staging => None,
        }
    }
}

pub(super) struct SessionActor {
    shared: Arc<SessionShared>,
    opts: ConnectOptions,
    primary: Link,
    secondary: Option<SecondaryLink>,
    staging: Option<StagingLink>,
    active_lease: Option<P2pLease>,
    peer_short: Option<String>,
    peer_type: u32,
    peer_region: Option<String>,
    physical_ready: bool,
    own_services: Vec<DeviceService>,
    service_version: u64,
    channels: ChannelTable,
    networking_full: Option<u32>,
    started: Instant,
    ready_tx: Option<oneshot::Sender<Result<()>>>,
    cmd_rx: mpsc::Receiver<ActorCmd>,
    upgrade_tx: mpsc::Sender<UpgradeOutcome>,
    upgrade_rx: mpsc::Receiver<UpgradeOutcome>,
}

impl SessionActor {
    pub(super) fn new(
        shared: Arc<SessionShared>,
        opts: ConnectOptions,
        primary: Link,
        cmd_rx: mpsc::Receiver<ActorCmd>,
        ready_tx: oneshot::Sender<Result<()>>,
    ) -> Self {
        let own_services = init_services(&opts);
        let (upgrade_tx, upgrade_rx) = mpsc::channel(4);
        Self {
            shared,
            channels: ChannelTable::new(opts.timeout),
            opts,
            primary,
            secondary: None,
            staging: None,
            active_lease: None,
            peer_short: None,
            peer_type: 1,
            peer_region: None,
            physical_ready: false,
            own_services,
            service_version: next_service_version(),
            networking_full: None,
            started: Instant::now(),
            ready_tx: Some(ready_tx),
            cmd_rx,
            upgrade_tx,
            upgrade_rx,
        }
    }

    pub(super) async fn run(mut self) {
        let sync = build_physical_sync(&self.shared.account, &self.opts, self.primary.medium());
        if let Err(err) = self.primary.queue(&sync.encode()) {
            self.shutdown(format!("queue initial sync: {err}")).await;
            return;
        }
        if let Err(err) = self.primary.flush().await {
            self.shutdown(format!("send initial sync: {err}")).await;
            return;
        }
        let mut kcp_tick = KcpSocket::ticker();
        let mut hb_tick = tokio::time::interval(HEARTBEAT_INTERVAL);
        hb_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        hb_tick.tick().await;

        let reason = loop {
            tokio::select! {
                _ = kcp_tick.tick() => {
                    self.reap_abandoned_requests();
                    if let Err(err) = self.primary.flush().await
                        && let Some(fatal) = self.handle_primary_loss(format!("primary link flush failed: {err}")).await
                    {
                        break fatal;
                    }
                    self.flush_secondary().await;
                    self.flush_staging().await;
                }
                _ = hb_tick.tick() => {
                    if self.primary.last_received().elapsed() > PEER_IDLE_TIMEOUT
                        && let Some(fatal) = self.handle_primary_loss("peer heartbeat timeout".into()).await
                    {
                        break fatal;
                    }
                    if self.secondary.as_ref().is_some_and(|s| s.link.last_received().elapsed() > PEER_IDLE_TIMEOUT) {
                        self.retire_secondary("secondary peer heartbeat timeout").await;
                    }
                    let uptime = self.started.elapsed().as_millis() as u64;
                    if self.physical_ready {
                        let hb = PhysicalFrame::heartbeat(uptime, 1);
                        if let Err(err) = self.primary.queue(&hb.encode())
                            && let Some(fatal) = self.handle_primary_loss(format!("queue heartbeat failed: {err}")).await
                        {
                            break fatal;
                        }
                    }
                    if let Some(sec) = self.secondary.as_mut() {
                        let hb = PhysicalFrame::heartbeat(uptime, 1);
                        if let Err(err) = sec.link.queue(&hb.encode()) {
                            self.retire_secondary(&format!("queue secondary heartbeat failed: {err}")).await;
                        }
                    }
                }
                recv = self.primary.recv() => match recv {
                    Ok(raw) => {
                        match self.dispatch_frame(&raw, FrameSource::Primary).await {
                            Ok(ControlFlow::Break(())) => {
                                let _ = self.primary.flush().await;
                                if let Some(fatal) = self.handle_primary_loss("peer closed physical session".into()).await {
                                    break fatal;
                                }
                            }
                            Ok(ControlFlow::Continue(())) => {}
                            Err(err) if self.ready_tx.is_some() => break format!("handshake failed: {err}"),
                            Err(err) => tracing::warn!(session = %self.shared.id, "primary frame error: {err:#}"),
                        }
                        if let Err(err) = self.primary.flush().await
                            && let Some(fatal) = self.handle_primary_loss(format!("primary link flush failed: {err}")).await
                        {
                            break fatal;
                        }
                        self.flush_secondary().await;
                    }
                    Err(err) => {
                        if let Some(fatal) = self.handle_primary_loss(format!("primary link closed: {err}")).await {
                            break fatal;
                        }
                    }
                },
                recv = recv_secondary(&mut self.secondary) => match recv {
                    Ok(raw) => match self.dispatch_frame(&raw, FrameSource::Secondary).await {
                        Ok(ControlFlow::Break(())) => {
                            if let Some(sec) = self.secondary.as_mut() {
                                let _ = sec.link.flush().await;
                            }
                            self.retire_secondary("peer closed secondary link").await;
                        }
                        Ok(ControlFlow::Continue(())) => {
                            self.flush_secondary().await;
                            if let Err(err) = self.primary.flush().await
                                && let Some(fatal) = self.handle_primary_loss(format!("primary link flush failed: {err}")).await
                            {
                                break fatal;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(session = %self.shared.id, "secondary frame error: {err:#}");
                            self.flush_secondary().await;
                        }
                    },
                    Err(err) => self.retire_secondary(&format!("secondary link closed: {err}")).await,
                },
                recv = recv_staging(&mut self.staging) => match recv {
                    Ok(raw) => match self.dispatch_frame(&raw, FrameSource::Staging).await {
                        Ok(ControlFlow::Break(())) => self.fail_staging("peer closed upgrade link".into()).await,
                        Ok(ControlFlow::Continue(())) => {
                            self.flush_staging().await;
                            self.flush_secondary().await;
                            if let Err(err) = self.primary.flush().await
                                && let Some(fatal) = self.handle_primary_loss(format!("primary link flush failed: {err}")).await
                            {
                                break fatal;
                            }
                        }
                        Err(err) => self.fail_staging(format!("upgrade sync error: {err}")).await,
                    },
                    Err(err) => self.fail_staging(format!("upgrade link closed: {err}")).await,
                },
                Some(outcome) = self.upgrade_rx.recv() => {
                    self.handle_upgrade_outcome(outcome).await;
                    if let Err(err) = self.primary.flush().await
                        && let Some(fatal) = self.handle_primary_loss(format!("primary link flush failed: {err}")).await
                    {
                        break fatal;
                    }
                    self.flush_staging().await;
                }
                cmd = self.cmd_rx.recv() => match cmd {
                    Some(ActorCmd::Close(reply)) => {
                        let close_frame = PhysicalFrame::close(epoch_ms()).encode();
                        let _ = self.primary.queue(&close_frame);
                        let _ = self.primary.flush().await;
                        if let Some(sec) = self.secondary.as_mut() {
                            let _ = sec.link.queue(&close_frame);
                            let _ = sec.link.flush().await;
                        }
                        let _ = reply.send(Ok(()));
                        break "closed by user".into();
                    }
                    Some(other) => {
                        self.handle_cmd(other).await;
                        if let Err(err) = self.primary.flush().await
                            && let Some(fatal) = self.handle_primary_loss(format!("primary link flush failed: {err}")).await
                        {
                            break fatal;
                        }
                        self.flush_secondary().await;
                    }
                    None => break "session handle dropped".into(),
                }
            }
        };
        self.shutdown(reason).await;
    }

    async fn handle_cmd(&mut self, cmd: ActorCmd) {
        match cmd {
            ActorCmd::OpenChannel {
                service,
                trust,
                user_data,
                reply,
            } => {
                let ud = encode_user_info(SDK_PLATFORM_PC, &user_data);
                if let Err(err) = self.open_outbound(
                    service,
                    trust,
                    ud,
                    None,
                    None,
                    Some(LogicalWaiter::Channel(reply)),
                ) {
                    tracing::warn!(session = %self.shared.id, "open channel failed: {err}");
                }
            }
            ActorCmd::StartUpgrade(reply) => {
                if self.primary.kind() == LinkKind::Direct {
                    let _ = reply.send(Ok(()));
                    return;
                }
                let upgrading_state = self
                    .shared
                    .state
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .0
                    .state
                    == SessionState::Upgrading;
                if self.channels.upgrading()
                    || self.secondary.is_some()
                    || self.staging.is_some()
                    || upgrading_state
                {
                    let _ = reply.send(Err(anyhow!("link upgrade already in progress")));
                    return;
                }
                #[cfg(target_os = "linux")]
                match super::upgrade::prepare_query(self.opts.wifi_adapter()).await {
                    Ok((info, query)) => {
                        self.set_state(SessionState::Upgrading);
                        if let Err(err) = self.open_outbound(
                            service::NETWORKING.into(),
                            service::TRUST_PAIR,
                            Vec::new(),
                            Some(query),
                            Some(info),
                            Some(LogicalWaiter::Upgrade(reply)),
                        ) {
                            self.set_state(SessionState::Ready);
                            tracing::warn!(session = %self.shared.id, "start upgrade failed: {err}");
                        }
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
                #[cfg(target_os = "windows")]
                {
                    if self.opts.wifi_adapter().is_none() {
                        let _ = reply.send(Err(anyhow!("no Wi-Fi Direct adapter selected")));
                        return;
                    }
                    self.set_state(SessionState::Upgrading);
                    StagingLink::host_outbound(&self.opts, reply, self.upgrade_tx.clone());
                }
            }
            ActorCmd::SendNetworking {
                module,
                payload,
                reply,
            } => {
                let _ = reply.send(self.send_networking_payload(module, payload));
            }
            ActorCmd::SetService {
                app,
                name,
                data,
                reply,
            } => {
                upsert_service(&mut self.own_services, &app, &name, data);
                let _ = reply.send(self.sync_services());
            }
            ActorCmd::Close(_) => {}
        }
    }

    async fn dispatch_frame(&mut self, raw: &[u8], source: FrameSource) -> Result<ControlFlow<()>> {
        match wire::unmesh(raw)?.0 {
            1 => return self.handle_physical(PhysicalFrame::decode(raw)?, source),
            2 => {
                self.handle_logical(LogicalEnvelope::decode(raw)?, source)
                    .await?;
            }
            4 | 5 => {
                if let Some(physical) = source.slot() {
                    self.handle_data(DataFrame::decode(raw)?, physical).await?;
                }
            }
            _ => {}
        }
        Ok(ControlFlow::Continue(()))
    }

    fn handle_physical(
        &mut self,
        frame: PhysicalFrame,
        source: FrameSource,
    ) -> Result<ControlFlow<()>> {
        match frame.body {
            PhysicalBody::SyncRequest(_) if source == FrameSource::Staging => {
                self.on_staging_sync_request()?
            }
            PhysicalBody::SyncReply(_) if source == FrameSource::Staging => {
                self.on_staging_sync_reply()?
            }
            PhysicalBody::SyncReply(reply) if source == FrameSource::Primary => {
                self.physical_ready = true;
                if let Some(dev) = reply.device {
                    if let Some(short) = dev
                        .short_id
                        .and_then(|b| String::from_utf8(b).ok())
                        .filter(|s| !s.is_empty())
                    {
                        self.peer_short = Some(short.clone());
                        self.shared.update(|s| s.device_id = short);
                    }
                    if let Some(dt) = dev.device_type.filter(|&dt| dt != 0) {
                        self.peer_type = dt as u32;
                        self.shared.update(|s| s.device_type = dt as u32);
                    }
                    if let Some(name) = dev.name.filter(|n| !n.is_empty()) {
                        self.shared.update(|s| s.display_name = name);
                    }
                }
                tracing::info!(
                    session = %self.shared.id,
                    link = %self.primary.kind(),
                    peer_type = self.peer_type,
                    "physical sync complete, starting peer authentication"
                );
                self.set_state(SessionState::Authenticating);
                if self.networking_full.is_none() {
                    let full = self.open_outbound(
                        service::NETWORKING.into(),
                        service::TRUST_PAIR,
                        Vec::new(),
                        None,
                        None,
                        None,
                    )?;
                    self.networking_full = Some(full);
                }
            }
            PhysicalBody::Heartbeat(hb) => {
                if let Some(slot) = source.slot() {
                    let ack = PhysicalFrame::heartbeat_ack(PhysicalHeartbeatAck {
                        uptime_ms: Some(self.started.elapsed().as_millis() as u64),
                        request_status: hb.status,
                        request_uptime_ms: hb.uptime_ms,
                        request_field4: Some(0),
                    });
                    self.link_for_mut(slot)?.queue(&ack.encode())?;
                }
            }
            PhysicalBody::Close(close) => {
                if let Some(slot) = source.slot()
                    && let Ok(link) = self.link_for_mut(slot)
                {
                    let _ = link.queue(&PhysicalFrame::close_ack(close.timestamp()).encode());
                }
                return Ok(ControlFlow::Break(()));
            }
            _ => {}
        }
        Ok(ControlFlow::Continue(()))
    }

    async fn handle_logical(&mut self, env: LogicalEnvelope, source: FrameSource) -> Result<()> {
        let full = env.full;
        if source == FrameSource::Staging {
            ensure!(
                env.encrypted,
                "unauthenticated logical frame on staging link"
            );
            let raw = aes_decrypt(self.channels.get(full)?.key()?, &env.body)?;
            let body = LogicalBody::decode_inner(&raw)?;
            let frame = body
                .upgrade_frame()
                .context("staging logical frame missing upgrade frame")?;
            let st = self.staging.as_mut().context("no staging link")?;
            ensure!(st.full == full, "unexpected upgrade channel");
            if let StagingRole::Server { server_id, .. } = &st.role {
                let intro = upgrade::decode_client_introduction(frame)?
                    .context("expected ClientIntroduction on server staging link")?;
                if let Some(echo) = &intro.server_id {
                    ensure!(echo == server_id, "ClientIntroduction server_id mismatch");
                } else {
                    // Some P2P clients identify the authenticated peer without echoing the offer ID.
                    let peer = self
                        .peer_short
                        .as_deref()
                        .context("missing authenticated peer ID")?;
                    ensure!(
                        intro.medium == Some(st.medium.value()),
                        "ClientIntroduction medium mismatch"
                    );
                    ensure!(
                        !peer.is_empty() && intro.device_id == peer.as_bytes(),
                        "ClientIntroduction device_id mismatch"
                    );
                }
                tracing::debug!(
                    session = %self.shared.id,
                    server_id_echoed = intro.server_id.is_some(),
                    address = %intro.address,
                    peer_ip = ?st.link.ip().map(|p| p.peer_ip),
                    "peer authenticated on GO staging link"
                );
                st.ack_introduction(self.channels.get(full)?, env.local)?;
            } else {
                ensure!(
                    upgrade::is_client_introduction_ack(frame)?,
                    "unexpected upgrade frame on client staging link"
                );
            }
            return self.complete_upgrade_swap(env.local).await;
        }
        let physical = source.slot().unwrap_or(PhysicalSlot::Primary);
        if self.channels.get(full).is_err() {
            if env.encrypted {
                bail!("encrypted logical frame for unknown channel full={full}");
            }
            if let LogicalBody::Sync(sync) = LogicalBody::decode_inner(&env.body)? {
                self.accept_inbound(physical, env.local, full, sync).await?;
            }
            return Ok(());
        }
        let raw = if env.encrypted {
            aes_decrypt(self.channels.get(full)?.key()?, &env.body)?
        } else {
            env.body
        };
        let has_key = self.channels.get(full).is_ok_and(|c| c.key.is_some());
        match LogicalBody::decode_inner(&raw)? {
            LogicalBody::Sync(_) => {
                let should_start = self
                    .channels
                    .get(full)
                    .is_ok_and(|c| c.outbound && matches!(c.phase, LogicalPhase::Syncing));
                if should_start {
                    let (auth, notify) = PeerAuth::start_client();
                    let ch = self.channels.get_mut(full)?;
                    ch.remote = if env.local != 0 {
                        env.local
                    } else {
                        env.remote
                    };
                    ch.phase = LogicalPhase::Authing(Box::new(auth));
                    self.send_auth(full, Some(1), notify)?;
                }
            }
            LogicalBody::Auth(ex) => self.handle_auth(full, ex).await?,
            LogicalBody::ServiceRequest {
                request,
                upgrade_query,
            } => {
                ensure!(
                    env.encrypted && has_key,
                    "rejected unauthenticated ServiceRequest"
                );
                self.handle_service_request(full, request, upgrade_query)
                    .await?;
            }
            LogicalBody::ServiceResponse { response, upgrade } => {
                ensure!(
                    env.encrypted && has_key,
                    "rejected unauthenticated ServiceResponse"
                );
                self.handle_service_response(full, response.status(), upgrade)?;
            }
            LogicalBody::Ack {
                status_code: Some(status),
                ..
            } if status != 0 && env.encrypted && self.channels.get(full)?.upgrade_ctx.is_some() => {
                tracing::warn!(
                    session = %self.shared.id,
                    full,
                    status,
                    "peer rejected link upgrade"
                );
                self.fail_upgrade_channel(
                    full,
                    format!("peer rejected link upgrade (status={status})"),
                );
            }
            LogicalBody::Ack {
                upgrade: Some(raw), ..
            }
            | LogicalBody::Upgrade(raw) => {
                ensure!(
                    env.encrypted && has_key,
                    "rejected unauthenticated upgrade frame"
                );
                self.handle_upgrade_frame(full, &raw)?;
            }
            LogicalBody::Close(close) => {
                if self.channels.get(full)?.upgrade_ctx.is_some() {
                    tracing::debug!(reason = close.reason(), "peer closed upgrade channel");
                    self.fail_upgrade_channel(
                        full,
                        format!("peer closed upgrade channel (reason={})", close.reason()),
                    );
                } else {
                    self.channels.fail(full, "peer closed logical channel");
                }
                if self.ready_tx.is_some() && self.networking_full == Some(full) {
                    bail!("peer closed networking channel during handshake");
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_auth(&mut self, full: u32, exchange: AuthExchange) -> Result<()> {
        let payload = exchange.payload.as_deref().context("empty auth payload")?;
        let (outbound, outcome) = {
            let ch = self.channels.get_mut(full)?;
            if matches!(ch.phase, LogicalPhase::Syncing) && !ch.outbound {
                ch.phase = LogicalPhase::Authing(Box::new(PeerAuth::start_server(payload)?));
            }
            let LogicalPhase::Authing(auth) = &mut ch.phase else {
                bail!("auth frame outside Authing phase");
            };
            let res = auth
                .step(
                    &self.shared.account,
                    self.peer_type,
                    self.peer_short.as_deref(),
                    payload,
                )
                .await?;
            (ch.outbound, res)
        };
        if let Some(reply) = outcome.reply {
            self.send_auth(full, exchange.kind.or(Some(1)), reply)?;
        }
        let Some(key) = outcome.key else {
            return Ok(());
        };
        if let Some(short) = outcome.peer_short {
            self.peer_short = Some(short.clone());
            self.shared.update(|s| s.device_id = short);
        }
        let (svc, trust, pending, quick_req) = {
            let ch = self.channels.get_mut(full)?;
            ch.key = Some(key);
            if !outbound {
                ch.phase = LogicalPhase::Active;
            }
            (
                ch.service.clone(),
                ch.trust,
                ch.pending_request.take(),
                outcome.private_data.or_else(|| ch.quick_request.take()),
            )
        };
        tracing::debug!(outbound, "peer key handshake complete");
        if outbound {
            let (user_data, upgrade_query) = pending.unwrap_or_default();
            let requested_medium = upgrade_query.as_deref().and_then(upgrade::query_medium);
            let request = make_service_request(
                svc,
                user_data,
                trust,
                self.opts.timeout.as_millis() as u64,
                requested_medium,
            );
            self.send_logical(
                full,
                &LogicalBody::ServiceRequest {
                    request,
                    upgrade_query,
                },
                true,
            )?;
        } else if let Some(embedded) = quick_req
            && let LogicalBody::ServiceRequest {
                request,
                upgrade_query,
            } = LogicalBody::decode_inner(&embedded)?
        {
            self.handle_service_request(full, request, upgrade_query)
                .await?;
        }
        Ok(())
    }

    async fn handle_service_request(
        &mut self,
        full: u32,
        request: ServiceRequest,
        upgrade_query: Option<Vec<u8>>,
    ) -> Result<()> {
        let svc = match request.service {
            Some(service) => service,
            None => self.channels.get(full)?.service.clone(),
        };
        let feature = match svc.as_str() {
            service::MISHARE_TRANSFER | service::PC_MISHARE_TRANSFER => "transfer",
            service::PC_MISHARE_BASIC | service::MISHARE_BASIC => "share discovery",
            service::CLIPBOARD_LOCAL => "clipboard",
            service::NETWORKING => "networking",
            _ => "other",
        };
        tracing::debug!(feature, "inbound service request");
        if svc == service::CLIPBOARD_LOCAL
            && !self
                .shared
                .state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .0
                .clipboard_enabled
        {
            return self.send_logical(
                full,
                &LogicalBody::ServiceResponse {
                    response: make_service_response(1, Vec::new(), Some(1)),
                    upgrade: None,
                },
                true,
            );
        }
        let physical = self.channels.get(full)?.physical;
        let current_medium = self.link_for(physical)?.medium();
        let wants_upgrade = physical == PhysicalSlot::Primary
            && self.secondary.is_none()
            && !self.channels.upgrading()
            && requests_p2p(
                current_medium,
                &svc,
                request.medium,
                upgrade_query.as_deref(),
            );
        let user_data = if svc == service::NETWORKING {
            Vec::new()
        } else {
            encode_user_info(SDK_PLATFORM_PC, "")
        };
        let peer_query = upgrade_query
            .as_deref()
            .and_then(|raw| upgrade::decode_server_query(raw).ok().flatten());
        if let Some(q) = &peer_query {
            tracing::debug!(
                session = %self.shared.id,
                medium = q.medium,
                can_be_server = q.can_be_server,
                can_be_client = q.can_be_client,
                role_pair_types = ?q.role_pair_types,
                "inbound ServiceRequest ServerQuery received"
            );
        }
        #[cfg(target_os = "windows")]
        if wants_upgrade {
            let Some(station) = self.opts.wifi_adapter().map(str::to_owned) else {
                tracing::warn!("cannot host Wi-Fi Direct GO: no Wi-Fi Direct adapter selected");
                return self.send_logical(
                    full,
                    &LogicalBody::ServiceResponse {
                        response: make_service_response(1, Vec::new(), Some(1)),
                        upgrade: None,
                    },
                    true,
                );
            };
            {
                let ch = self.channels.get_mut(full)?;
                ch.service = svc;
                ch.phase = LogicalPhase::Active;
                ch.upgrade_ctx = Some(P2pAdapterInfo {
                    station,
                    device_address: String::new(),
                });
            }
            self.set_state(SessionState::Upgrading);
            if let Some(raw) = request.user_data
                && let Ok(Some(quick)) = decode_quick_peer_port(&raw)
            {
                let (req_id, key) = sdk::decode_quick_peer_port(&quick)?;
                self.spawn_inbound_sdk(full, req_id, &key).await?;
            }
            return StagingLink::host(
                self.channels.get(full)?,
                &self.opts,
                peer_query,
                Some(user_data),
                self.upgrade_tx.clone(),
            );
        }
        #[cfg(target_os = "linux")]
        let upgrade = if wants_upgrade {
            match super::upgrade::prepare_query(self.opts.wifi_adapter()).await {
                Ok((info, query)) => {
                    self.channels.get_mut(full)?.upgrade_ctx = Some(info);
                    self.set_state(SessionState::Upgrading);
                    Some(query)
                }
                Err(_) => {
                    tracing::warn!("cannot prepare selected Wi-Fi Direct adapter");
                    return self.send_logical(
                        full,
                        &LogicalBody::ServiceResponse {
                            response: make_service_response(1, Vec::new(), Some(1)),
                            upgrade: None,
                        },
                        true,
                    );
                }
            }
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let upgrade = None;
        let ch = self.channels.get_mut(full)?;
        ch.service = svc;
        ch.phase = LogicalPhase::Active;
        self.send_logical(
            full,
            &LogicalBody::ServiceResponse {
                response: make_service_response(0, user_data, Some(1)),
                upgrade,
            },
            true,
        )?;
        if let Some(raw) = request.user_data
            && let Ok(Some(quick)) = decode_quick_peer_port(&raw)
        {
            let (req_id, key) = sdk::decode_quick_peer_port(&quick)?;
            self.spawn_inbound_sdk(full, req_id, &key).await?;
        }
        Ok(())
    }

    fn handle_service_response(
        &mut self,
        full: u32,
        status: u64,
        upgrade: Option<Vec<u8>>,
    ) -> Result<()> {
        let is_upgrade = self
            .channels
            .get(full)
            .is_ok_and(|c| c.upgrade_ctx.is_some());
        if status != 0 {
            if is_upgrade {
                self.fail_upgrade_channel(
                    full,
                    format!("peer rejected upgrade service (status={status})"),
                );
                return Ok(());
            }
            self.channels
                .fail(full, &format!("peer rejected service (status={status})"));
            if self.ready_tx.is_some() && self.networking_full == Some(full) {
                bail!("peer rejected networking service (status={status})");
            }
            return Ok(());
        }
        if let Some(raw) = upgrade {
            return self.handle_upgrade_frame(full, &raw);
        }
        if is_upgrade {
            return Ok(());
        }
        self.send_logical(full, &LogicalBody::ack_ok(), true)?;
        let svc = {
            let ch = self.channels.get_mut(full)?;
            ch.phase = LogicalPhase::Active;
            ch.service.clone()
        };
        if svc == service::NETWORKING {
            let dev = self.own_network_device()?;
            self.send_networking_payload(
                0,
                encode_networking_sync(NETWORKING_PROTO_VERSION, &dev),
            )?;
        } else {
            let mut key = Zeroizing::new([0u8; 32]);
            rand::thread_rng().fill_bytes(&mut *key);
            let req = ChannelControl::peer_port_request(epoch_ms(), full, key.to_vec()).encode();
            self.channels.get_mut(full)?.sdk_key = Some(key);
            self.send_sdk_data(full, &req)?;
        }
        Ok(())
    }

    fn handle_upgrade_frame(&mut self, full: u32, raw: &[u8]) -> Result<()> {
        if let Some(query) = upgrade::decode_server_query(raw)? {
            tracing::debug!(
                session = %self.shared.id,
                medium = query.medium,
                can_be_server = query.can_be_server,
                can_be_client = query.can_be_client,
                role_pair_types = ?query.role_pair_types,
                "peer ServerQuery received during upgrade"
            );
            #[cfg(target_os = "windows")]
            {
                if let Some(offer_frame) = self.staging.as_ref().and_then(|st| match &st.role {
                    StagingRole::Server { offer_frame, .. } if st.full == full => {
                        Some(offer_frame.clone())
                    }
                    _ => None,
                }) {
                    self.send_logical(
                        full,
                        &LogicalBody::Ack {
                            status_code: Some(0),
                            user_data: Vec::new(),
                            tunnel_port: None,
                            upgrade: Some(offer_frame),
                        },
                        true,
                    )?;
                    tracing::debug!(
                        session = %self.shared.id,
                        full,
                        "sent LogicalAck with GO ServerAvailable"
                    );
                    return Ok(());
                }
                return StagingLink::host(
                    self.channels.get(full)?,
                    &self.opts,
                    Some(query),
                    None,
                    self.upgrade_tx.clone(),
                );
            }
            #[cfg(target_os = "linux")]
            {
                self.fail_upgrade_channel(
                    full,
                    "peer requested PC to host P2P GO (unsupported on Linux GC-only mode)".into(),
                );
                return Ok(());
            }
        }
        let Some(offer) = UpgradeOffer::decode(raw)? else {
            return Ok(());
        };
        tracing::debug!(
            session = %self.shared.id,
            medium = ?offer.medium,
            role_pair = ?offer.role_pair,
            kcp_ip = %offer.wifi.kcp_ip,
            kcp_port = offer.wifi.kcp_port,
            "upgrade ServerAvailable offer received"
        );
        StagingLink::join(
            self.channels.get(full)?,
            &self.opts,
            offer,
            self.upgrade_tx.clone(),
        )
    }

    async fn handle_upgrade_outcome(&mut self, out: UpgradeOutcome) {
        match out {
            UpgradeOutcome::Joined { full, result } => {
                // A cancelled request can complete after its logical slot was reclaimed.
                let pending = self
                    .channels
                    .get(full)
                    .is_ok_and(|ch| ch.upgrade_ctx.is_some());
                match result {
                    Ok(stale) if !pending || self.staging.is_some() => stale.close().await,
                    Ok(mut staging) => {
                        if let Err(err) = staging.sync(&self.shared.account, &self.opts) {
                            staging.close().await;
                            self.fail_upgrade_channel(full, format!("queue upgrade sync: {err}"));
                            return;
                        }
                        self.staging = Some(staging);
                    }
                    Err(err) if pending && self.staging.is_none() => {
                        self.fail_upgrade_channel(full, format!("join upgrade group: {err}"));
                    }
                    Err(_) => {}
                }
            }
            UpgradeOutcome::Hosted {
                full,
                inbound_user_data,
                result,
            } => {
                let pending = self
                    .channels
                    .get(full)
                    .is_ok_and(|ch| ch.upgrade_ctx.is_some());
                match result {
                    Ok((stale, _)) if !pending || self.staging.is_some() => stale.close().await,
                    Ok((staging, offer_frame)) => {
                        let send_res = if let Some(user_data) = inbound_user_data {
                            self.send_logical(
                                full,
                                &LogicalBody::ServiceResponse {
                                    response: make_service_response(0, user_data, Some(1)),
                                    upgrade: Some(offer_frame),
                                },
                                true,
                            )
                        } else {
                            self.send_logical(full, &LogicalBody::Upgrade(offer_frame), true)
                        };
                        if let Err(err) = send_res {
                            staging.close().await;
                            self.fail_upgrade_channel(full, format!("send GO server offer: {err}"));
                            return;
                        }
                        self.staging = Some(staging);
                    }
                    Err(err) if pending && self.staging.is_none() => {
                        tracing::warn!(
                            session = %self.shared.id,
                            "start Wi-Fi Direct GO failed: {err:#}"
                        );
                        if inbound_user_data.is_some() {
                            let _ = self.send_logical(
                                full,
                                &LogicalBody::ServiceResponse {
                                    response: make_service_response(1, Vec::new(), Some(1)),
                                    upgrade: None,
                                },
                                true,
                            );
                        }
                        self.fail_upgrade_channel(full, format!("start Wi-Fi Direct GO: {err}"));
                    }
                    Err(_) => {}
                }
            }
            UpgradeOutcome::OutboundHosted { reply, result } => match result {
                Ok((mut staging, offer_frame)) => {
                    if self.primary.kind() == LinkKind::Direct
                        || self.channels.upgrading()
                        || self.secondary.is_some()
                        || self.staging.is_some()
                    {
                        staging.close().await;
                        self.set_state(SessionState::Ready);
                        let _ = reply.send(Err(anyhow!("link upgrade already in progress")));
                        return;
                    }
                    let info = P2pAdapterInfo {
                        station: self.opts.wifi_adapter().unwrap_or_default().to_owned(),
                        device_address: String::new(),
                    };
                    match self.open_outbound(
                        service::NETWORKING.into(),
                        service::TRUST_PAIR,
                        Vec::new(),
                        Some(offer_frame),
                        Some(info),
                        Some(LogicalWaiter::Upgrade(reply)),
                    ) {
                        Ok(full) => {
                            staging.full = full;
                            tracing::debug!(
                                session = %self.shared.id,
                                full,
                                "opened outbound upgrade channel with Windows GO offer"
                            );
                            self.staging = Some(staging);
                        }
                        Err(err) => {
                            staging.close().await;
                            self.set_state(SessionState::Ready);
                            tracing::warn!(session = %self.shared.id, "start upgrade failed: {err}");
                        }
                    }
                }
                Err(err) => {
                    self.set_state(SessionState::Ready);
                    let _ = reply.send(Err(err));
                }
            },
        }
    }

    fn on_staging_sync_request(&mut self) -> Result<()> {
        let st = self.staging.as_mut().context("no staging link")?;
        st.respond_sync(&self.shared.account, &self.opts)
    }

    fn on_staging_sync_reply(&mut self) -> Result<()> {
        let st = self.staging.as_mut().context("no staging link")?;
        st.introduce(&self.shared.account, self.channels.get(st.full)?)
    }

    async fn complete_upgrade_swap(&mut self, peer_slot: u8) -> Result<()> {
        let st = self.staging.take().context("no staging link")?;
        let (full, outbound) = (st.full, st.outbound);
        if outbound {
            st.activate(&mut self.primary, &mut self.active_lease, &self.shared)?;
            // The authenticated introduction ACK assigns the peer slot on Direct.
            let ch = self.channels.get_mut(full)?;
            if peer_slot != 0 {
                ch.remote = peer_slot;
            }
            ch.physical = PhysicalSlot::Primary;
            ch.upgrade_ctx = None;
            ch.phase = LogicalPhase::Active;
            add_ip_services(&mut self.own_services);
            // Service updates and replies travel over the upgraded networking channel.
            if let Some(old) = self.networking_full.replace(full) {
                self.channels.fail(old, "networking channel replaced");
            }
            let result = self.sync_services();
            self.channels.finish_upgrade(full, result);
        } else {
            // Keep the primary link alive for phone-initiated temporary P2P links (e.g. MiShare)
            // so tearing down P2P after transfer completes never drops the main device session.
            if self.secondary.is_some() {
                self.retire_secondary("replaced by new secondary link")
                    .await;
            }
            self.secondary = Some(st.into_secondary());
            let pending = {
                let ch = self.channels.get_mut(full)?;
                if peer_slot != 0 {
                    ch.remote = peer_slot;
                }
                ch.physical = PhysicalSlot::Secondary;
                ch.upgrade_ctx = None;
                ch.phase = LogicalPhase::Active;
                ch.pending_port.take().map(|id| (id, ch.sdk_key.take()))
            };
            self.set_state(SessionState::Ready);
            if let Some((id, key)) = pending {
                let key = key.context("missing inbound SDK key")?;
                self.spawn_inbound_sdk(full, id, &*key).await?;
            }
        }
        Ok(())
    }

    async fn handle_data(&mut self, frame: DataFrame, physical: PhysicalSlot) -> Result<()> {
        let logical = self.channels.by_slot(physical, frame.slot)?;
        let (full, service, outbound) = (logical.full, logical.service.clone(), logical.outbound);
        let plain = if frame.kind == DataKind::Networking || frame.encrypted {
            aes_decrypt(self.channels.get(full)?.key()?, &frame.payload)?
        } else {
            frame.payload
        };
        // Peers deliver Networking replies inside either mesh kind 4 or mesh kind 5;
        // always route by the logical channel's service name rather than `frame.kind`.
        if service == service::NETWORKING {
            let np = NetworkingPayload::decode(&plain)?;
            if np.module != 0 {
                let _ = self.shared.events.send(CoreEvent::NetworkingData {
                    session_id: self.shared.id.clone(),
                    module: np.module,
                    payload: np.body,
                });
                return Ok(());
            }
            let (peer, is_sync) = match NetworkingMessage::decode(&np.body)? {
                NetworkingMessage::Sync { device, .. } => (device, true),
                NetworkingMessage::Reply { status, device, .. } => {
                    ensure!(status == 0, "Networking sync rejected: {status}");
                    (device, false)
                }
                NetworkingMessage::Unknown(_) => return Ok(()),
            };
            let learned_region = peer
                .region
                .as_deref()
                .filter(|r| !is_sync && !r.is_empty())
                .filter(|r| self.peer_region.as_deref() != Some(*r))
                .map(str::to_owned);
            self.shared.apply_peer_device(peer);
            if is_sync {
                let own = self.own_network_device()?;
                self.send_networking_on(
                    full,
                    0,
                    encode_networking_reply(0, NETWORKING_PROTO_VERSION, &own),
                )?;
            }
            let initial = self.ready_tx.is_some() && (!is_sync || !outbound);
            let ip_ready = initial && self.primary.ip().is_some();
            if ip_ready {
                add_ip_services(&mut self.own_services);
            }
            if ip_ready || learned_region.is_some() {
                if let Some(region) = learned_region {
                    self.peer_region = Some(region);
                }
                self.sync_services()?;
            }
            if initial && let Some(tx) = self.ready_tx.take() {
                tracing::info!(session = %self.shared.id, outbound, "networking sync ready");
                self.set_state(SessionState::Ready);
                let _ = tx.send(Ok(()));
            }
            return Ok(());
        }
        match ChannelControl::decode(&plain)?.body {
            ChannelBody::PeerPortRequest { id, key, .. } => {
                self.spawn_inbound_sdk(full, id, &key).await?;
            }
            ChannelBody::PeerPortResponse { sdk_id, port, .. } => {
                let (ch_physical, key) = {
                    let ch = self.channels.get_mut(full)?;
                    (ch.physical, ch.sdk_key.take().context("missing SDK key")?)
                };
                let result = match self.link_for(ch_physical).ok().and_then(Link::ip) {
                    Some(path) => {
                        let options = super::sdk_client_options(service);
                        Channel::spawn_client(path.clone(), port, sdk_id, key, options).await
                    }
                    None => Err(anyhow!("SDK needs IP link")),
                };
                self.channels.finish_sdk(full, result);
            }
            ChannelBody::Unknown(_) => {}
        }
        Ok(())
    }

    async fn spawn_inbound_sdk(&mut self, full: u32, req_id: u64, raw_key: &[u8]) -> Result<()> {
        ensure!(raw_key.len() == 32, "peer SDK key must be 32 bytes");
        let logical = self.channels.get_mut(full)?;
        // The phone can repeat the embedded request after the link upgrade.
        // The receiver is already waiting on the first listener.
        if let Some(sdk) = &logical.inbound_sdk {
            ensure!(!sdk.channel.is_closed(), "inbound SDK channel closed");
            let resp = sdk.port_response(req_id);
            return self.send_sdk_data(full, &resp);
        }
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(raw_key);
        // Bind only after the new IP link is authenticated.
        if logical.upgrade_ctx.is_some() {
            logical.sdk_key = Some(key);
            logical.pending_port = Some(req_id);
            return Ok(());
        }
        let (ch_physical, ch_service) = (logical.physical, logical.service.clone());
        let path = self
            .link_for(ch_physical)?
            .ip()
            .context("SDK needs IP link")?
            .clone();
        let sdk = Channel::spawn_server(path, key, ch_service).await?;
        let resp = sdk.port_response(req_id);
        let ch = sdk.channel.clone();
        self.send_sdk_data(full, &resp)?;
        self.channels.get_mut(full)?.inbound_sdk = Some(sdk);
        tracing::debug!("inbound SDK port response queued");
        self.shared.deliver_inbound(ch);
        Ok(())
    }

    fn open_outbound(
        &mut self,
        service: String,
        trust: u32,
        user_data: Vec<u8>,
        upgrade_query: Option<Vec<u8>>,
        upgrade_ctx: Option<P2pAdapterInfo>,
        waiter: Option<LogicalWaiter>,
    ) -> Result<u32> {
        let full = self.channels.outbound(
            service.clone(),
            trust,
            user_data,
            upgrade_query,
            upgrade_ctx,
            waiter,
        )?;
        let sync = LogicalSync {
            timeout_ms: Some(self.opts.timeout.as_millis() as u64),
            trust: Some(trust),
            key_index: None,
            service: Some(service),
            uid_feature: Some(uid_feature(&self.shared.account.uid)),
            cache: None,
        };
        if let Err(err) = self.send_logical(full, &LogicalBody::Sync(sync), false) {
            self.channels.fail(full, &err.to_string());
            return Err(err);
        }
        Ok(full)
    }

    fn reap_abandoned_requests(&mut self) {
        for (full, reason) in self.channels.abandoned(Instant::now()) {
            if let Ok(ch) = self.channels.get(full) {
                let upgrading = ch.upgrade_ctx.is_some();
                if ch.key.is_some() {
                    let _ = self.send_logical(full, &LogicalBody::Close(Default::default()), true);
                }
                if upgrading {
                    self.fail_upgrade_channel(full, reason.into());
                } else {
                    self.channels.fail(full, reason);
                }
            }
        }
    }

    async fn accept_inbound(
        &mut self,
        physical: PhysicalSlot,
        remote: u8,
        full: u32,
        sync: LogicalSync,
    ) -> Result<()> {
        tracing::debug!("inbound logical sync");
        let local = self.channels.alloc_inbound_slot()?;
        let svc = sync.service.unwrap_or_default();
        let trust = sync.trust.unwrap_or(service::TRUST_PAIR);
        let cache = sync.cache.filter(|b| !b.is_empty());
        let cache_kind = cache
            .as_deref()
            .filter(|_| sync.key_index.unwrap_or(0) == 0)
            .and_then(|raw| LogicalBody::decode_kind(raw).ok());
        let reply = LogicalSync {
            timeout_ms: sync.timeout_ms.or(Some(10_000)),
            trust: Some(service::TRUST_PAIR),
            key_index: None,
            service: Some(svc.clone()),
            uid_feature: Some(uid_feature(&self.shared.account.uid)),
            cache: None,
        };
        if physical == PhysicalSlot::Primary
            && svc == service::NETWORKING
            && self.networking_full.is_none()
        {
            self.networking_full = Some(full);
        }
        let mut ch = LogicalChannel::new(physical, local, remote, full, svc, trust, false);
        if cache_kind == Some(1) {
            ch.quick_request = cache.clone();
        }
        self.channels.insert(ch);
        if let Err(err) = self.send_logical(full, &LogicalBody::Sync(reply), false) {
            self.channels.fail(full, &err.to_string());
            return Err(err);
        }
        if cache_kind == Some(6)
            && let Some(raw) = cache
            && let LogicalBody::Auth(ex) = LogicalBody::decode_inner(&raw)?
        {
            self.handle_auth(full, ex).await?;
        }
        Ok(())
    }

    fn send_auth(&mut self, full: u32, kind: Option<u64>, payload: Vec<u8>) -> Result<()> {
        self.send_logical(
            full,
            &LogicalBody::Auth(AuthExchange {
                kind,
                payload: Some(payload),
            }),
            false,
        )
    }

    fn link_for(&self, slot: PhysicalSlot) -> Result<&Link> {
        match slot {
            PhysicalSlot::Primary => Ok(&self.primary),
            PhysicalSlot::Secondary => self
                .secondary
                .as_ref()
                .map(|s| &s.link)
                .context("secondary link not connected"),
        }
    }

    fn link_for_mut(&mut self, slot: PhysicalSlot) -> Result<&mut Link> {
        match slot {
            PhysicalSlot::Primary => Ok(&mut self.primary),
            PhysicalSlot::Secondary => self
                .secondary
                .as_mut()
                .map(|s| &mut s.link)
                .context("secondary link not connected"),
        }
    }

    fn send_logical(&mut self, full: u32, body: &LogicalBody, encrypted: bool) -> Result<()> {
        let ch = self.channels.get(full)?;
        let slot = ch.physical;
        let encoded = ch.encode(body, encrypted)?;
        self.link_for_mut(slot)?.queue(&encoded)
    }

    fn sync_services(&mut self) -> Result<()> {
        self.service_version = next_service_version();
        let dev = self.own_network_device()?;
        self.send_networking_payload(0, encode_networking_sync(NETWORKING_PROTO_VERSION, &dev))
    }

    fn send_networking_payload(&mut self, module: u8, body: Vec<u8>) -> Result<()> {
        let full = self
            .networking_full
            .context("networking channel not established")?;
        self.send_networking_on(full, module, body)
    }

    fn send_networking_on(&mut self, full: u32, module: u8, body: Vec<u8>) -> Result<()> {
        let ch = self.channels.get(full)?;
        let physical = ch.physical;
        let slot = ch.remote;
        let payload = aes_encrypt(ch.key()?, &NetworkingPayload { module, body }.encode())?;
        self.link_for_mut(physical)?.queue(
            &DataFrame {
                kind: DataKind::Networking,
                slot,
                encrypted: true,
                payload,
            }
            .encode(),
        )
    }

    fn send_sdk_data(&mut self, full: u32, plain: &[u8]) -> Result<()> {
        let ch = self.channels.get(full)?;
        let physical = ch.physical;
        let remote = ch.remote;
        let enc = aes_encrypt(ch.key()?, plain)?;
        self.link_for_mut(physical)?
            .queue(&DataFrame::encode_sdk(remote, true, &enc))
    }

    fn own_network_device(&self) -> Result<hyperclix_proto::messages::device::NetworkDevice> {
        build_network_device(
            &self.shared.account,
            &self.opts,
            self.service_version,
            self.peer_region.as_deref(),
            &self.own_services,
        )
    }

    fn set_state(&self, state: SessionState) {
        self.shared.update(|s| s.state = state);
    }

    async fn flush_secondary(&mut self) {
        let err = match self.secondary.as_mut() {
            Some(sec) => sec.link.flush().await.err(),
            None => None,
        };
        if let Some(err) = err {
            self.retire_secondary(&format!("secondary link flush failed: {err}"))
                .await;
        }
    }

    async fn retire_secondary(&mut self, reason: &str) {
        let Some(sec) = self.secondary.take() else {
            return;
        };
        let retired = self
            .channels
            .retire_physical(PhysicalSlot::Secondary, reason);
        if self
            .networking_full
            .is_some_and(|id| self.channels.get(id).is_err())
        {
            self.networking_full = self.channels.find_networking();
        }
        tracing::info!(
            session = %self.shared.id,
            retired_channels = retired,
            %reason,
            "retired secondary physical link; primary session remains active"
        );
        sec.close().await;
    }

    async fn handle_primary_loss(&mut self, reason: String) -> Option<String> {
        if self.secondary.is_none() {
            return Some(reason);
        }
        match self.promote_secondary(&reason).await {
            Ok(()) => None,
            Err(err) => Some(format!("{reason}; secondary promotion failed: {err}")),
        }
    }

    async fn promote_secondary(&mut self, reason: &str) -> Result<()> {
        let sec = self
            .secondary
            .take()
            .context("no secondary link available to promote")?;
        let retired = self.channels.retire_physical(PhysicalSlot::Primary, reason);
        self.channels.promote_secondary();
        sec.promote_to_primary(&mut self.primary, &mut self.active_lease, &self.shared)?;
        self.physical_ready = true;
        if self
            .networking_full
            .is_none_or(|id| self.channels.get(id).is_err())
        {
            self.networking_full = self.channels.find_networking();
        }
        add_ip_services(&mut self.own_services);
        if self.networking_full.is_some() {
            let _ = self.sync_services();
        }
        tracing::info!(
            session = %self.shared.id,
            retired_channels = retired,
            link = %self.primary.kind(),
            %reason,
            "promoted secondary physical link to primary"
        );
        Ok(())
    }

    async fn flush_staging(&mut self) {
        let err = match self.staging.as_mut() {
            Some(st) => st.link.flush().await.err(),
            None => None,
        };
        if let Some(err) = err {
            self.fail_staging(format!("upgrade link flush failed: {err}"))
                .await;
        }
    }

    async fn fail_staging(&mut self, reason: String) {
        if let Some(st) = self.staging.take() {
            let full = st.full;
            st.close().await;
            self.fail_upgrade_channel(full, reason);
        }
    }

    fn fail_upgrade_channel(&mut self, full: u32, reason: String) {
        tracing::warn!(session = %self.shared.id, full, %reason, "link upgrade failed");
        if self.staging.as_ref().is_some_and(|st| st.full == full)
            && let Some(st) = self.staging.take()
        {
            tokio::spawn(st.close());
        }
        self.channels.fail(full, &reason);
        self.set_state(SessionState::Ready);
    }

    async fn shutdown(mut self, reason: String) {
        tracing::info!(session = %self.shared.id, %reason, "session disconnected");
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Err(anyhow!("{reason}")));
        }
        self.channels.close_all(&reason);
        self.upgrade_rx.close();
        while let Some(out) = self.upgrade_rx.recv().await {
            match out {
                UpgradeOutcome::Joined {
                    result: Ok(stale), ..
                }
                | UpgradeOutcome::Hosted {
                    result: Ok((stale, _)),
                    ..
                } => stale.close().await,
                UpgradeOutcome::OutboundHosted { reply, result } => {
                    if let Ok((stale, _)) = result {
                        stale.close().await;
                    }
                    let _ = reply.send(Err(anyhow!("{reason}")));
                }
                _ => {}
            }
        }
        if let Some(st) = self.staging.take() {
            st.close().await;
        }
        if let Some(sec) = self.secondary.take() {
            sec.close().await;
        }
        self.set_state(SessionState::Disconnected);
        self.shared
            .inbound_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.shared.inbound_notify.notify_waiters();
        let (shared, primary, lease) = (self.shared, self.primary, self.active_lease);
        close_link(primary, lease).await;
        let _ = shared.events.send(CoreEvent::Disconnected {
            session_id: shared.id.clone(),
            reason,
        });
    }
}

fn requests_p2p(current: u64, service: &str, medium: Option<u64>, query: Option<&[u8]>) -> bool {
    match (current, service) {
        (MEDIUM_P2P, _) => false,
        _ if query.and_then(upgrade::query_medium) == Some(MEDIUM_P2P) => true,
        // MiShare can satisfy a P2P request by reusing the phone's hotspot.
        (MEDIUM_LAN1, service::PC_MISHARE_TRANSFER | service::MISHARE_TRANSFER) => false,
        (MEDIUM_BLE, service::PC_MISHARE_TRANSFER) if medium.is_none() => true,
        _ => medium == Some(MEDIUM_P2P),
    }
}

async fn recv_secondary(secondary: &mut Option<SecondaryLink>) -> Result<Vec<u8>> {
    match secondary.as_mut() {
        Some(sec) => sec.link.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_staging(staging: &mut Option<StagingLink>) -> Result<Vec<u8>> {
    match staging.as_mut() {
        Some(st) => st.link.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    use hyperclix_proto::messages::lyra::MEDIUM_LAN;

    async fn staged_actor(full: u32, outbound: bool) -> Result<(SessionActor, Session, KcpSocket)> {
        use crate::{
            account::{
                LOCAL_DEVICE_TYPE,
                tests::{test_account, test_ca},
            },
            session::{SessionSummary, channel::loopback_path},
        };

        let mut path = loopback_path();
        let ip = path.peer_ip;
        let peer = KcpSocket::listen(ip, &path.bind_target, ip).await?;
        let port = peer.local_port()?;
        let primary = Link::open_ip(path.clone(), port).await?;
        let summary = SessionSummary::new(&primary, String::new(), 1);
        let (ca, cert) = test_ca();
        let account = test_account(Default::default(), "1", "pc", LOCAL_DEVICE_TYPE, &ca, &cert);
        let shared = Arc::new(SessionShared::new(
            account,
            summary,
            tokio::sync::broadcast::channel(8).0,
            "Computer".into(),
        ));
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let session = Session {
            shared: shared.clone(),
            cmd_tx,
        };
        let mut actor = SessionActor::new(
            shared,
            ConnectOptions::default(),
            primary,
            cmd_rx,
            oneshot::channel().0,
        );

        path.kind = LinkKind::Direct;
        actor.staging = Some(StagingLink {
            link: Link::open_ip(path, port).await?,
            full,
            lease: None,
            medium: upgrade::UpgradeMedium::P2p,
            role: StagingRole::Client {
                server_id: Vec::new(),
                device_addr: String::new(),
            },
            peer_port: port,
            outbound,
        });
        Ok((actor, session, peer))
    }

    #[tokio::test]
    async fn closing_camera_metadata_releases_the_peers_reply_path() -> Result<()> {
        let (mut actor, _session, mut peer) = staged_actor(123, true).await?;
        let (tx, rx) = oneshot::channel();
        let full = actor.channels.outbound(
            service::CAMERA_METADATA.into(),
            service::TRUST_PAIR,
            vec![],
            None,
            None,
            Some(LogicalWaiter::Channel(tx)),
        )?;
        let key = [15; 32];
        let entry = actor.channels.get_mut(full)?;
        entry.key = Some(Zeroizing::new(key));
        entry.remote = 7;
        let (client, _phone) = crate::session::channel::loopback_pair().await?;
        actor.channels.finish_sdk(full, Ok(client));
        let channel = rx.await??;
        actor.reap_abandoned_requests();
        assert!(actor.channels.get(full).is_ok());
        channel.close();
        actor.reap_abandoned_requests();
        assert!(actor.channels.get(full).is_err());
        actor.primary.flush().await?;
        let raw = tokio::time::timeout(Duration::from_secs(2), peer.recv()).await??;
        let close = LogicalEnvelope::decode(&raw)?;
        assert_eq!((close.remote, close.full), (7, full));
        assert!(close.encrypted);
        assert!(matches!(
            LogicalBody::decode_inner(&aes_decrypt(&key, &close.body)?)?,
            LogicalBody::Close(_)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn outbound_upgrade_keeps_the_networking_slot_for_camera_discovery() -> Result<()> {
        use hyperclix_proto::messages::device::NetworkDeviceExt as _;
        let full = 123;
        let (mut actor, _session, mut peer) = staged_actor(full, true).await?;
        let network = |id, slot| {
            LogicalChannel::new(
                PhysicalSlot::Primary,
                slot,
                7,
                id,
                service::NETWORKING.into(),
                service::TRUST_PAIR,
                true,
            )
        };
        actor.networking_full = Some(1);
        actor.channels.insert(network(1, 1));
        let mut upgrade = network(full, 2);
        let key = [14; 32];
        upgrade.key = Some(Zeroizing::new(key));
        actor.channels.insert(upgrade);
        actor.complete_upgrade_swap(9).await?;
        assert!(actor.channels.get(1).is_err());
        assert_eq!(actor.channels.by_slot(PhysicalSlot::Primary, 2)?.full, full);
        actor.primary.flush().await?;
        let raw = tokio::time::timeout(Duration::from_secs(2), peer.recv()).await??;
        let frame = DataFrame::decode(&raw)?;
        assert_eq!(frame.slot, 9);
        let payload = NetworkingPayload::decode(&aes_decrypt(&key, &frame.payload)?)?;
        let NetworkingMessage::Sync { device, .. } = NetworkingMessage::decode(&payload.body)?
        else {
            bail!("expected service update after upgrade");
        };
        let services = device.services_map();
        assert!(services.contains(&(service::CAMERA_METADATA.into(), vec![])));
        assert!(services.contains(&(service::CAMERA_COMMAND.into(), vec![1; 4])));
        Ok(())
    }

    #[tokio::test]
    async fn upgraded_transfer_replies_on_the_new_slot_and_reuses_one_listener() -> Result<()> {
        use hyperclix_proto::wire::lyra::LinkUpgradeFrame;
        use prost::Message as _;

        let full = 123;
        let (mut actor, session, mut peer) = staged_actor(full, false).await?;
        let service = service::PC_MISHARE_TRANSFER;
        let mut logical = LogicalChannel::new(
            PhysicalSlot::Primary,
            128,
            7,
            full,
            service.into(),
            service::TRUST_PAIR,
            false,
        );
        let key = [13; 32];
        logical.key = Some(Zeroizing::new(key));
        logical.upgrade_ctx = Some(P2pAdapterInfo {
            station: String::new(),
            device_address: String::new(),
        });
        actor.channels.insert(logical);
        // Existing primary networking channel must stay alive across inbound P2P transfer + teardown.
        let mut primary_net = LogicalChannel::new(
            PhysicalSlot::Primary,
            1,
            2,
            999,
            service::NETWORKING.into(),
            service::TRUST_PAIR,
            true,
        );
        primary_net.phase = LogicalPhase::Active;
        actor.networking_full = Some(999);
        actor.channels.insert(primary_net);

        actor.spawn_inbound_sdk(full, 40, &[5; 32]).await?;
        assert!(actor.channels.get(full)?.inbound_sdk.is_none());
        let ack = LinkUpgradeFrame {
            upgrade_type: Some(upgrade::UpgradeFrameKind::ClientIntroductionAck as u64),
            ..Default::default()
        };
        let body = LogicalBody::Upgrade(ack.encode_to_vec()).encode_inner();
        let mut env = LogicalEnvelope {
            full,
            local: 9,
            remote: 128,
            encrypted: false,
            body: body.clone(),
        };
        assert!(
            actor
                .handle_logical(env.clone(), FrameSource::Staging)
                .await
                .is_err()
        );
        assert_eq!(actor.channels.get(full)?.remote, 7);
        env.encrypted = true;
        env.body = aes_encrypt(&key, &body)?;
        actor
            .handle_logical(env.clone(), FrameSource::Staging)
            .await?;
        assert!(actor.secondary.is_some());
        assert_eq!(actor.primary.kind(), LinkKind::Lan);
        assert_eq!(actor.channels.get(full)?.physical, PhysicalSlot::Secondary);
        let request = ChannelControl::peer_port_request(41, full, vec![5; 32]).encode();
        actor
            .handle_data(
                DataFrame {
                    slot: 128,
                    kind: DataKind::Sdk,
                    encrypted: true,
                    payload: aes_encrypt(&key, &request)?,
                },
                PhysicalSlot::Secondary,
            )
            .await?;
        actor.flush_secondary().await;

        tokio::time::timeout(Duration::from_secs(2), async {
            let server = session.accept_channel(service).await?;
            assert_eq!(server.link_kind(), LinkKind::Direct);
            let mut listener = None;
            for expected in [40, 41] {
                let frame = DataFrame::decode(&peer.recv().await?)?;
                assert_eq!(frame.slot, 9);
                assert!(frame.encrypted);
                let reply = ChannelControl::decode(&aes_decrypt(&key, &frame.payload)?)?;
                let ChannelBody::PeerPortResponse {
                    request_id,
                    sdk_id,
                    port,
                    ..
                } = reply.body
                else {
                    bail!("expected SDK port response");
                };
                assert_eq!(request_id, expected);
                assert_eq!(sdk_id, server.id());
                assert_eq!(*listener.get_or_insert(port), port);
            }
            let duplicate = std::pin::pin!(session.accept_channel(service));
            assert!(futures_util::poll!(duplicate).is_pending());
            // Peer closing the temporary secondary P2P physical link after transfer must retire
            // only secondary channels while preserving the primary LAN session and networking.
            let close_phys = PhysicalFrame::close(epoch_ms()).encode();
            let flow = actor
                .dispatch_frame(&close_phys, FrameSource::Secondary)
                .await?;
            assert!(matches!(flow, ControlFlow::Break(())));
            actor.retire_secondary("peer closed secondary link").await;
            assert!(actor.secondary.is_none());
            assert!(server.is_closed());
            assert!(actor.channels.get(full).is_err());
            assert!(actor.channels.get(999).is_ok());
            assert_eq!(actor.networking_full, Some(999));
            assert_eq!(session.summary().link_kind, LinkKind::Lan);
            assert_eq!(session.summary().state, SessionState::Ready);
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[tokio::test]
    async fn primary_loss_promotes_active_secondary_without_disconnecting() -> Result<()> {
        let full = 456;
        let (mut actor, session, _peer) = staged_actor(full, false).await?;
        let sec = actor.staging.take().unwrap().into_secondary();
        actor.secondary = Some(sec);
        let mut net = LogicalChannel::new(
            PhysicalSlot::Secondary,
            129,
            8,
            full,
            service::NETWORKING.into(),
            service::TRUST_PAIR,
            false,
        );
        net.phase = LogicalPhase::Active;
        net.key = Some(Zeroizing::new([7; 32]));
        actor.channels.insert(net);

        let fatal = actor
            .handle_primary_loss("peer closed physical session".into())
            .await;
        assert!(fatal.is_none());
        assert!(actor.secondary.is_none());
        assert_eq!(actor.primary.kind(), LinkKind::Direct);
        assert_eq!(actor.channels.get(full)?.physical, PhysicalSlot::Primary);
        assert_eq!(actor.networking_full, Some(full));
        assert_eq!(session.summary().link_kind, LinkKind::Direct);
        assert_eq!(session.summary().state, SessionState::Ready);
        Ok(())
    }

    #[test]
    fn inbound_upgrade_uses_the_requested_medium_or_ble_transfer_default() {
        let transfer = service::PC_MISHARE_TRANSFER;
        let query = upgrade::query("test", upgrade::UpgradeMedium::P2p);
        assert!(requests_p2p(MEDIUM_LAN, transfer, Some(MEDIUM_P2P), None));
        assert!(requests_p2p(MEDIUM_LAN, transfer, None, Some(&query)));
        assert!(!requests_p2p(MEDIUM_LAN1, transfer, Some(MEDIUM_P2P), None));
        assert!(requests_p2p(
            MEDIUM_LAN1,
            service::CAMERA_P2P,
            Some(MEDIUM_P2P),
            None
        ));
        assert!(requests_p2p(
            MEDIUM_LAN1,
            transfer,
            Some(MEDIUM_P2P),
            Some(&query)
        ));
        assert!(requests_p2p(MEDIUM_BLE, transfer, None, None));
        assert!(!requests_p2p(MEDIUM_BLE, transfer, Some(MEDIUM_LAN), None));
        assert!(!requests_p2p(
            MEDIUM_BLE,
            service::CLIPBOARD_LOCAL,
            None,
            None
        ));
        assert!(!requests_p2p(MEDIUM_LAN, transfer, None, None));
        assert!(!requests_p2p(
            MEDIUM_P2P,
            transfer,
            Some(MEDIUM_P2P),
            Some(&query)
        ));
    }

    #[tokio::test]
    async fn server_go_staging_mounts_secondary_and_retires_without_dropping_primary_lan()
    -> Result<()> {
        go_transfer_roundtrip(true).await?;
        go_transfer_roundtrip(false).await
    }

    async fn go_transfer_roundtrip(echo_server_id: bool) -> Result<()> {
        use crate::session::channel::loopback_path;
        use hyperclix_proto::messages::device::PhysicalDevice;
        use prost::Message as _;
        use std::net::Ipv4Addr;

        const SERVER_ID: &[u8] = b"go-server-123456";
        let full = 789;
        let (mut actor, session, _primary_peer) = staged_actor(full, false).await?;
        let mut go_path = loopback_path();
        go_path.kind = LinkKind::Direct;
        go_path.peer_ip = Ipv4Addr::UNSPECIFIED;
        let (go_link, go_port) = Link::listen_ip(go_path).await?;
        actor.staging = Some(StagingLink {
            full,
            link: go_link,
            lease: None,
            medium: upgrade::UpgradeMedium::P2p,
            role: StagingRole::Server {
                server_id: SERVER_ID.to_vec(),
                offer_frame: Vec::new(),
            },
            peer_port: 0,
            outbound: false,
        });

        let key = [21u8; 32];
        let mut logical = LogicalChannel::new(
            PhysicalSlot::Primary,
            128,
            7,
            full,
            service::PC_MISHARE_TRANSFER.into(),
            service::TRUST_PAIR,
            false,
        );
        logical.key = Some(Zeroizing::new(key));
        logical.upgrade_ctx = Some(P2pAdapterInfo {
            station: String::new(),
            device_address: String::new(),
        });
        actor.channels.insert(logical);

        let mut primary_net = LogicalChannel::new(
            PhysicalSlot::Primary,
            1,
            2,
            999,
            service::NETWORKING.into(),
            service::TRUST_PAIR,
            true,
        );
        primary_net.phase = LogicalPhase::Active;
        actor.networking_full = Some(999);
        actor.channels.insert(primary_net);

        // Defer inbound SDK until GO authentication completes.
        actor.spawn_inbound_sdk(full, 50, &[9; 32]).await?;
        assert!(actor.channels.get(full)?.inbound_sdk.is_none());

        // Phone joins Windows GO KCP listener and sends PhysicalSync.
        let mut phone_go = KcpSocket::connect(
            Ipv4Addr::LOCALHOST,
            &crate::net::NetBindTarget::default(),
            (Ipv4Addr::LOCALHOST, go_port).into(),
        )
        .await?;
        let sync = PhysicalFrame::sync_request(
            epoch_ms(),
            PhysicalDevice {
                short_id: Some(b"phone1".to_vec()),
                version: Some(1),
                ..Default::default()
            },
            MEDIUM_P2P,
        );
        phone_go.queue(&sync.encode())?;
        phone_go.flush().await?;

        let raw_sync =
            tokio::time::timeout(Duration::from_secs(2), recv_staging(&mut actor.staging))
                .await??;
        let flow = actor
            .dispatch_frame(&raw_sync, FrameSource::Staging)
            .await?;
        assert!(matches!(flow, ControlFlow::Continue(())));
        // Peer DHCP IP is learned as soon as PhysicalSync arrives.
        assert_eq!(
            actor.staging.as_ref().unwrap().link.ip().unwrap().peer_ip,
            Ipv4Addr::LOCALHOST
        );
        actor.flush_staging().await;

        let raw_reply = tokio::time::timeout(Duration::from_secs(2), phone_go.recv()).await??;
        assert!(matches!(
            PhysicalFrame::decode(&raw_reply)?.body,
            PhysicalBody::SyncReply(_)
        ));

        let introduction =
            |device: &[u8], echo: Option<&[u8]>, medium| -> Result<LogicalEnvelope> {
                let frame = wire::lyra::LinkUpgradeFrame {
                    upgrade_type: Some(upgrade::UpgradeFrameKind::ClientIntroduction as u64),
                    client_introduction: Some(wire::lyra::ClientIntroduction {
                        device_id: Some(device.to_vec()),
                        server_id: echo.map(<[u8]>::to_vec),
                        version: Some(1),
                        config: Some(wire::lyra::ClientConfig {
                            medium: Some(medium),
                            address: Some("de:ad:be:ef:00:01".into()),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let body = LogicalBody::Upgrade(frame.encode_to_vec()).encode_inner();
                Ok(LogicalEnvelope {
                    local: 11,
                    remote: 0,
                    full,
                    encrypted: true,
                    body: aes_encrypt(&key, &body)?,
                })
            };

        // PhysicalSync alone cannot establish the peer identity for an omitted echo.
        assert!(
            actor
                .handle_logical(
                    introduction(b"phone1", None, MEDIUM_P2P)?,
                    FrameSource::Staging
                )
                .await
                .is_err()
        );
        actor.peer_short = Some("phone1".into());
        for bad in [
            introduction(b"phone1", Some(b"wrong-server-id!"), MEDIUM_P2P)?,
            introduction(b"phone1", Some(b""), MEDIUM_P2P)?,
            introduction(b"other", None, MEDIUM_P2P)?,
            introduction(b"phone1", None, MEDIUM_LAN)?,
        ] {
            assert!(
                actor
                    .handle_logical(bad, FrameSource::Staging)
                    .await
                    .is_err()
            );
            assert!(actor.secondary.is_none());
        }

        let good_env = introduction(b"phone1", echo_server_id.then_some(SERVER_ID), MEDIUM_P2P)?;
        phone_go.queue(&good_env.encode())?;
        phone_go.flush().await?;

        let raw_intro =
            tokio::time::timeout(Duration::from_secs(2), recv_staging(&mut actor.staging))
                .await??;
        let flow = actor
            .dispatch_frame(&raw_intro, FrameSource::Staging)
            .await?;
        assert!(matches!(flow, ControlFlow::Continue(())));
        actor.flush_secondary().await;

        assert!(actor.staging.is_none());
        assert!(actor.secondary.is_some());
        assert_eq!(actor.primary.kind(), LinkKind::Lan);
        assert_eq!(actor.channels.get(full)?.physical, PhysicalSlot::Secondary);
        assert_eq!(actor.channels.get(full)?.remote, 11);

        // Phone receives ClientIntroductionAck followed by the deferred SDK PeerPortResponse.
        tokio::time::timeout(Duration::from_secs(2), async {
            let ack_raw = phone_go.recv().await?;
            let ack_env = LogicalEnvelope::decode(&ack_raw)?;
            assert!(ack_env.encrypted);
            assert_eq!(
                (ack_env.local, ack_env.remote, ack_env.full),
                (128, 11, full)
            );
            let ack_body = LogicalBody::decode_inner(&aes_decrypt(&key, &ack_env.body)?)?;
            assert!(upgrade::is_client_introduction_ack(
                ack_body
                    .upgrade_frame()
                    .context("missing ack upgrade frame")?
            )?);

            let port_raw = phone_go.recv().await?;
            let port_frame = DataFrame::decode(&port_raw)?;
            assert_eq!(port_frame.slot, 11);
            let port_ctrl = ChannelControl::decode(&aes_decrypt(&key, &port_frame.payload)?)?;
            assert!(matches!(
                port_ctrl.body,
                ChannelBody::PeerPortResponse { request_id: 50, .. }
            ));

            let sdk = session.accept_channel(service::PC_MISHARE_TRANSFER).await?;
            assert_eq!(sdk.link_kind(), LinkKind::Direct);
            assert_eq!(sdk.peer_ip(), Ipv4Addr::LOCALHOST);

            // Retiring the GO secondary link leaves Primary LAN and networking completely intact.
            actor.retire_secondary("transfer complete").await;
            assert!(actor.secondary.is_none());
            assert!(sdk.is_closed());
            assert!(actor.channels.get(full).is_err());
            assert!(actor.channels.get(999).is_ok());
            assert_eq!(actor.networking_full, Some(999));
            assert_eq!(actor.primary.kind(), LinkKind::Lan);
            assert_eq!(session.summary().link_kind, LinkKind::Lan);
            assert_eq!(session.summary().state, SessionState::Ready);
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}
