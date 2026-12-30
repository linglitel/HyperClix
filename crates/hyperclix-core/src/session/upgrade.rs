//! Wi-Fi Direct capability flags and cross-platform Client (GC) / Server (GO) upgrade staging.
use super::{
    ConnectOptions, CoreEvent, SessionShared, SessionState,
    device::{build_physical_sync, build_physical_sync_reply},
    logical::LogicalChannel,
};
use crate::{
    account::Account,
    net::LanAdapter,
    sys::p2p::{self, P2pLease},
    transport::link::{IpLink, Link, LinkKind},
};
use anyhow::{Context, Result, ensure};
use hyperclix_proto::{
    aes_encrypt,
    messages::{
        lyra::{LogicalBody, LogicalEnvelope},
        upgrade::{self, UpgradeMedium, UpgradeOffer},
    },
    wire::lyra,
};
use prost::Message as _;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Wi-Fi Direct capability flags announced in `PhysicalDevice.wifi_proto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiCapabilities(pub u32);

impl WifiCapabilities {
    /// Linux GC-only role (joins phone GO via `hyperclix-p2pd`).
    pub const GC_ONLY: Self = Self((1 << 6) | (1 << 11) | (1 << 12) | (1 << 22));
    /// Windows Autonomous GO role (hosts concurrent `Microsoft Wi-Fi Direct Virtual Adapter`).
    pub const GO_ONLY: Self = Self((1 << 0) | (1 << 2) | (1 << 4) | (1 << 10) | (1 << 12));

    #[cfg(target_os = "linux")]
    pub const LOCAL: Self = Self::GC_ONLY;

    #[cfg(target_os = "windows")]
    pub const LOCAL: Self = Self::GO_ONLY;

    pub fn encode(self) -> Vec<u8> {
        lyra::WifiCapabilities {
            flags: Some(self.0),
        }
        .encode_to_vec()
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn prepare_query(
    adapter_id: Option<&str>,
) -> Result<(p2p::P2pAdapterInfo, Vec<u8>)> {
    let id = adapter_id.context("no Wi-Fi Direct adapter selected")?;
    let info = p2p::prepare_adapter(id).await?;
    let query = upgrade::query(&info.device_address, UpgradeMedium::P2p);
    Ok((info, query))
}

/// Join the peer's upgrade endpoint: LAN on any platform, or P2P GC on Linux.
async fn join_upgrade_link(
    station: &str,
    lan_adapter_id: Option<&str>,
    offer: &UpgradeOffer,
    timeout: Duration,
) -> Result<(Option<P2pLease>, Link)> {
    let wifi = &offer.wifi;
    if !offer.medium.is_p2p() {
        let id = lan_adapter_id.context("no LAN adapter selected")?;
        let adapter = LanAdapter::resolve(id).await?;
        let link = Link::open_ip(IpLink::lan(adapter, wifi.kcp_ip), wifi.kcp_port).await?;
        return Ok((None, link));
    }
    #[cfg(target_os = "linux")]
    {
        let lease = p2p::join_group(p2p::P2pJoinRequest {
            station: station.to_owned(),
            ssid: wifi.ssid.clone(),
            password: wifi.password.clone(),
            client_ip: wifi.client_ip,
            peer_ip: wifi.kcp_ip,
            timeout,
        })
        .await?;
        let path = IpLink {
            kind: LinkKind::Direct,
            hotspot_client: false,
            local_ip: lease.local_ip(),
            peer_ip: lease.peer_ip().unwrap_or(wifi.kcp_ip),
            bind_target: lease.bind_target(),
        };
        match Link::open_ip(path, wifi.kcp_port).await {
            Ok(link) => Ok((Some(lease), link)),
            Err(err) => {
                let _ = lease.leave().await;
                Err(err)
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (station, timeout);
        anyhow::bail!(
            "peer offered P2P GO mode (ssid={}), which is unsupported on Windows (PC must act as GO)",
            wifi.ssid
        )
    }
}

pub(super) enum UpgradeOutcome {
    Joined {
        full: u32,
        result: Result<StagingLink>,
    },
    #[cfg_attr(
        all(not(target_os = "windows"), not(test)),
        expect(
            dead_code,
            reason = "constructed by Windows GO hosting and cross-platform tests"
        )
    )]
    Hosted {
        full: u32,
        /// Present for inbound `ServiceRequest` replies (`ServiceResponse`); `None` for outbound upgrades.
        inbound_user_data: Option<Vec<u8>>,
        result: Result<(StagingLink, Vec<u8>)>,
    },
    #[cfg_attr(
        all(not(target_os = "windows"), not(test)),
        expect(dead_code, reason = "constructed by Windows outbound GO hosting")
    )]
    OutboundHosted {
        reply: oneshot::Sender<Result<()>>,
        result: Result<(StagingLink, Vec<u8>)>,
    },
}

/// Active auxiliary physical link (e.g. phone-initiated P2P link for MiShare) that coexists with primary.
pub(super) struct SecondaryLink {
    pub link: Link,
    pub lease: Option<P2pLease>,
    pub peer_port: u16,
}

impl SecondaryLink {
    pub(super) fn promote_to_primary(
        self,
        primary: &mut Link,
        active_lease: &mut Option<P2pLease>,
        shared: &SessionShared,
    ) -> Result<()> {
        let path = self
            .link
            .ip()
            .context("upgraded link has no IP endpoint")?
            .clone();
        ensure!(
            !path.peer_ip.is_unspecified(),
            "upgraded link has not learned peer IPv4"
        );
        let peer_port = self.link.peer_port().unwrap_or(self.peer_port);
        let old_link = std::mem::replace(primary, self.link);
        let old_lease = std::mem::replace(active_lease, self.lease);
        tokio::spawn(close_link(old_link, old_lease));
        shared.update(|s| {
            s.link_kind = path.kind;
            s.bind_target = Some(path.bind_target);
            s.local_ip = Some(path.local_ip);
            s.peer_ip = Some(path.peer_ip);
            s.peer_port = (peer_port != 0).then_some(peer_port);
            s.state = SessionState::Ready;
        });
        let _ = shared.events.send(CoreEvent::LinkChanged {
            session_id: shared.id.clone(),
            link_kind: path.kind,
            local_ip: Some(path.local_ip),
            peer_ip: Some(path.peer_ip),
        });
        Ok(())
    }

    pub(super) async fn close(self) {
        close_link(self.link, self.lease).await;
    }
}

pub(super) enum StagingRole {
    /// Local host joins the peer's endpoint (Linux P2P GC or LAN upgrade).
    Client {
        server_id: Vec<u8>,
        device_addr: String,
    },
    /// Local host acts as P2P Autonomous GO and awaits the peer's `PhysicalSync` + `ClientIntroduction`.
    #[cfg_attr(
        all(not(target_os = "windows"), not(test)),
        expect(
            dead_code,
            reason = "constructed by Windows GO hosting and cross-platform tests"
        )
    )]
    Server {
        server_id: Vec<u8>,
        #[cfg_attr(
            not(target_os = "windows"),
            expect(
                dead_code,
                reason = "read when replying to peer ServerQuery during Windows outbound upgrade"
            )
        )]
        offer_frame: Vec<u8>,
    },
}

/// Keep the candidate and its lease together until authenticated introduction completes the swap.
pub(super) struct StagingLink {
    pub full: u32,
    pub link: Link,
    pub lease: Option<P2pLease>,
    pub medium: UpgradeMedium,
    pub role: StagingRole,
    pub peer_port: u16,
    pub outbound: bool,
}

impl StagingLink {
    pub(super) fn join(
        ch: &LogicalChannel,
        opts: &ConnectOptions,
        offer: UpgradeOffer,
        tx: mpsc::Sender<UpgradeOutcome>,
    ) -> Result<()> {
        let info = ch
            .upgrade_ctx
            .clone()
            .context("received upgrade offer without upgrade context")?;
        let (full, outbound) = (ch.full, ch.outbound);
        let (lan, timeout) = (opts.lan_adapter_id.clone(), opts.timeout);
        tokio::spawn(async move {
            let result = join_upgrade_link(&info.station, lan.as_deref(), &offer, timeout)
                .await
                .map(|(lease, link)| Self {
                    full,
                    link,
                    lease,
                    medium: offer.medium,
                    role: StagingRole::Client {
                        server_id: offer.server_id,
                        device_addr: info.device_address,
                    },
                    peer_port: offer.wifi.kcp_port,
                    outbound,
                });
            if let Err(error) = tx.send(UpgradeOutcome::Joined { full, result }).await
                && let UpgradeOutcome::Joined {
                    result: Ok(stale), ..
                } = error.0
            {
                stale.close().await;
            }
        });
        Ok(())
    }

    #[cfg(target_os = "windows")]
    pub(super) fn host(
        ch: &LogicalChannel,
        opts: &ConnectOptions,
        peer_query: Option<upgrade::ServerQueryInfo>,
        inbound_user_data: Option<Vec<u8>>,
        tx: mpsc::Sender<UpgradeOutcome>,
    ) -> Result<()> {
        let station = opts
            .wifi_adapter()
            .context("no Wi-Fi Direct adapter selected")?
            .to_owned();
        let (full, outbound, timeout) = (ch.full, ch.outbound, opts.timeout);
        tokio::spawn(async move {
            let result =
                host_windows_go(full, outbound, &station, peer_query.as_ref(), timeout).await;
            if let Err(error) = tx
                .send(UpgradeOutcome::Hosted {
                    full,
                    inbound_user_data,
                    result,
                })
                .await
                && let UpgradeOutcome::Hosted {
                    result: Ok((stale, _)),
                    ..
                } = error.0
            {
                stale.close().await;
            }
        });
        Ok(())
    }

    #[cfg(target_os = "windows")]
    pub(super) fn host_outbound(
        opts: &ConnectOptions,
        reply: oneshot::Sender<Result<()>>,
        tx: mpsc::Sender<UpgradeOutcome>,
    ) {
        let Some(station) = opts.wifi_adapter().map(str::to_owned) else {
            let _ = reply.send(Err(anyhow::anyhow!("no Wi-Fi Direct adapter selected")));
            return;
        };
        let timeout = opts.timeout;
        tokio::spawn(async move {
            let result = host_windows_go(0, true, &station, None, timeout).await;
            if let Err(error) = tx
                .send(UpgradeOutcome::OutboundHosted { reply, result })
                .await
                && let UpgradeOutcome::OutboundHosted {
                    result: Ok((stale, _)),
                    ..
                } = error.0
            {
                stale.close().await;
            }
        });
    }

    pub(super) fn sync(&mut self, account: &Account, opts: &ConnectOptions) -> Result<()> {
        let frame = build_physical_sync(account, opts, self.link.medium());
        self.link.queue(&frame.encode())
    }

    pub(super) fn respond_sync(&mut self, account: &Account, opts: &ConnectOptions) -> Result<()> {
        ensure!(
            matches!(self.role, StagingRole::Server { .. }),
            "received PhysicalSync on client staging link"
        );
        let frame = build_physical_sync_reply(account, opts, self.link.medium());
        self.link.queue(&frame.encode())
    }

    pub(super) fn introduce(&mut self, account: &Account, channel: &LogicalChannel) -> Result<()> {
        let StagingRole::Client {
            server_id,
            device_addr,
        } = &self.role
        else {
            anyhow::bail!("received PhysicalSyncReply on server staging link");
        };
        let intro = upgrade::introduction(
            account.short_id().as_bytes(),
            server_id,
            device_addr,
            self.medium,
        );
        let body = if self.outbound {
            LogicalBody::Ack {
                status_code: Some(0),
                user_data: Vec::new(),
                tunnel_port: self
                    .medium
                    .is_p2p()
                    .then(|| self.link.local_port())
                    .flatten(),
                upgrade: Some(intro),
            }
        } else {
            LogicalBody::Upgrade(intro)
        };
        let env = LogicalEnvelope {
            local: channel.local,
            remote: 0,
            full: self.full,
            encrypted: true,
            body: aes_encrypt(channel.key()?, &body.encode_inner())?,
        };
        self.link.queue(&env.encode())
    }

    pub(super) fn ack_introduction(
        &mut self,
        channel: &LogicalChannel,
        peer_slot: u8,
    ) -> Result<()> {
        let remote = if peer_slot != 0 {
            peer_slot
        } else {
            channel.remote
        };
        let body = LogicalBody::Upgrade(upgrade::client_introduction_ack());
        let env = LogicalEnvelope {
            local: channel.local,
            remote,
            full: self.full,
            encrypted: true,
            body: aes_encrypt(channel.key()?, &body.encode_inner())?,
        };
        self.link.queue(&env.encode())
    }

    pub(super) fn into_secondary(self) -> SecondaryLink {
        let peer_port = self.link.peer_port().unwrap_or(self.peer_port);
        SecondaryLink {
            link: self.link,
            lease: self.lease,
            peer_port,
        }
    }

    pub(super) fn activate(
        self,
        primary: &mut Link,
        active_lease: &mut Option<P2pLease>,
        shared: &SessionShared,
    ) -> Result<()> {
        self.into_secondary()
            .promote_to_primary(primary, active_lease, shared)
    }

    pub(super) async fn close(self) {
        close_link(self.link, self.lease).await;
    }
}

#[cfg(target_os = "windows")]
async fn host_windows_go(
    full: u32,
    outbound: bool,
    station: &str,
    peer_query: Option<&upgrade::ServerQueryInfo>,
    timeout: Duration,
) -> Result<(StagingLink, Vec<u8>)> {
    let go = p2p::start_group(station, timeout).await?;
    let path = IpLink {
        kind: LinkKind::Direct,
        hotspot_client: false,
        local_ip: go.local_ip,
        peer_ip: std::net::Ipv4Addr::UNSPECIFIED,
        bind_target: go.bind_target,
    };
    let (link, kcp_port) = match Link::listen_ip(path).await {
        Ok(pair) => pair,
        Err(err) => {
            let _ = go.lease.leave().await;
            return Err(err);
        }
    };
    let server_id = uuid::Uuid::new_v4().simple().to_string().as_bytes()[..16].to_vec();
    let role_pair_types = peer_query.and_then(|q| q.role_pair_types).or(Some(32));
    let role_pair = peer_query.and_then(upgrade::select_go_role_pair);
    tracing::debug!(
        full,
        outbound,
        ssid = %go.ssid,
        local_ip = %go.local_ip,
        kcp_port,
        ?role_pair_types,
        "built Windows GO ServerAvailable offer"
    );
    let offer_frame = upgrade::server_available(&upgrade::ServerOffer {
        server_id: server_id.clone(),
        ssid: go.ssid,
        password: go.password,
        channel: 0,
        kcp_ip: go.local_ip,
        kcp_port,
        server_mac: String::new(),
        role_pair_types,
        role_pair,
    });
    let staging = StagingLink {
        full,
        link,
        lease: Some(go.lease),
        medium: UpgradeMedium::P2p,
        role: StagingRole::Server {
            server_id,
            offer_frame: offer_frame.clone(),
        },
        peer_port: 0,
        outbound,
    };
    Ok((staging, offer_frame))
}

pub(super) async fn close_link(link: Link, lease: Option<P2pLease>) {
    let _ = link.close().await;
    if let Some(lease) = lease {
        let _ = lease.leave().await;
    }
}
