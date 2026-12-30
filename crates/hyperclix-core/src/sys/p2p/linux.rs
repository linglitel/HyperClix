//! Linux Wi-Fi Direct GC client backed by the `hyperclix-p2pd` System D-Bus service.
use super::{P2pAdapterInfo, P2pJoinRequest};
use crate::net::NetBindTarget;
use anyhow::{Context, Result, bail, ensure};
use std::net::Ipv4Addr;
use zbus::Proxy;

const BUS: &str = "xyz.zeroform.HyperClix.P2P";
const PATH: &str = "/xyz/zeroform/HyperClix/P2P";

pub(super) struct P2pLeaseInner {
    conn: zbus::Connection,
    lease_id: String,
    interface: String,
    local_ip: Ipv4Addr,
    peer_ip: Ipv4Addr,
}

impl P2pLeaseInner {
    pub(super) fn local_ip(&self) -> Ipv4Addr {
        self.local_ip
    }
    pub(super) fn peer_ip(&self) -> Option<Ipv4Addr> {
        Some(self.peer_ip)
    }
    pub(super) fn bind_target(&self) -> NetBindTarget {
        NetBindTarget::from_name(&self.interface)
    }

    pub(super) async fn leave(self) -> Result<()> {
        if let Ok(proxy) = Proxy::new(&self.conn, BUS, PATH, BUS).await {
            let _: zbus::Result<()> = proxy.call("Leave", &(self.lease_id.as_str(),)).await;
        }
        Ok(())
    }
}

pub(super) async fn prepare_adapter(adapter_id: &str) -> Result<P2pAdapterInfo> {
    let station = adapter_id.trim().to_owned();
    crate::sys::wifi::validate_station(&station)?;
    ensure!(
        tokio::fs::try_exists(format!("/sys/class/net/{station}/phy80211")).await?,
        "wireless interface {station} is not a valid 802.11 device"
    );
    for path in [
        format!("/sys/class/net/{station}/phy80211/macaddress"),
        format!("/sys/class/net/{station}/address"),
    ] {
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            let mac = raw.trim().to_ascii_lowercase();
            if mac.split(':').count() == 6
                && mac
                    .split(':')
                    .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Ok(P2pAdapterInfo {
                    station,
                    device_address: mac,
                });
            }
        }
    }
    bail!("failed to read MAC address for {station}")
}

pub(super) async fn join_group(req: P2pJoinRequest) -> Result<P2pLeaseInner> {
    let timeout_ms = req.timeout.as_millis().clamp(5_000, 60_000) as u64;
    let conn = zbus::Connection::system()
        .await
        .context("connect to the system bus")?;
    let proxy = Proxy::new(&conn, BUS, PATH, BUS).await?;
    let ip_arg = req.client_ip.map(|ip| ip.to_string()).unwrap_or_default();
    let (lease_id, interface, ip_str) = proxy
        .call::<_, _, (String, String, String)>(
            "Join",
            &(
                req.station.as_str(),
                req.ssid.as_str(),
                req.password.as_str(),
                ip_arg.as_str(),
                timeout_ms,
            ),
        )
        .await
        .with_context(|| format!("hyperclix-p2pd join failed (is the {BUS} service installed?)"))?;
    let local_ip = ip_str.parse().context("invalid IPv4 from hyperclix-p2pd")?;
    Ok(P2pLeaseInner {
        conn,
        lease_id,
        interface,
        local_ip,
        peer_ip: req.peer_ip,
    })
}
