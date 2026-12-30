//! Isolated `hcp2p0..7` interface lease creation and guaranteed teardown.
use crate::{
    dhcp::dhcpv4_acquire,
    net::{
        find_tool, netlink_addr_replace, netlink_flush_addrs, netlink_set_link_state, pick_vif_mac,
        pick_vif_name, read_ifindex, run_cmd, runtime_base_dir,
    },
    wpa::{unmanage_in_network_manager, wait_wpa_completed, wpa_ctrl_command, write_wpa_conf},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    net::Ipv4Addr,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

use tokio::process::{Child, Command};

pub(crate) struct LeaseRequest<'a> {
    pub lease_id: &'a str,
    pub owner: String,
    pub station: &'a str,
    pub ssid: &'a str,
    pub password: &'a str,
    pub client_ip: Option<Ipv4Addr>,
    pub timeout_ms: u64,
}

pub(crate) struct Lease {
    pub owner: String,
    pub vif: String,
    pub ifindex: u32,
    pub local_ip: Ipv4Addr,
    pub run_dir: PathBuf,
    pub wpa_child: Option<Child>,
}

impl Lease {
    pub(crate) async fn teardown(&mut self, nl: Option<&rtnetlink::Handle>) {
        teardown_resources(
            nl,
            Some(self.vif.as_str()),
            Some(self.ifindex),
            Some(&self.run_dir),
            &mut self.wpa_child,
        )
        .await;
    }
}

pub(crate) struct CleanupGuard {
    pub vif: Option<String>,
    pub ifindex: Option<u32>,
    pub run_dir: Option<PathBuf>,
    pub wpa_child: Option<Child>,
}

impl CleanupGuard {
    fn new() -> Self {
        Self {
            vif: None,
            ifindex: None,
            run_dir: None,
            wpa_child: None,
        }
    }

    async fn cleanup(&mut self, nl: Option<&rtnetlink::Handle>) {
        teardown_resources(
            nl,
            self.vif.as_deref(),
            self.ifindex,
            self.run_dir.as_deref(),
            &mut self.wpa_child,
        )
        .await;
        self.vif = None;
        self.run_dir = None;
    }

    fn into_lease(mut self, owner: String, local_ip: Ipv4Addr) -> Result<Lease> {
        Ok(Lease {
            owner,
            vif: self.vif.take().context("missing vif")?,
            ifindex: self.ifindex.take().context("missing ifindex")?,
            local_ip,
            run_dir: self.run_dir.take().context("missing run_dir")?,
            wpa_child: self.wpa_child.take(),
        })
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        // A cancelled association still owns the child and the temporary interface.
        let mut child = self.wpa_child.take();
        let vif = self.vif.take();
        let dir = self.run_dir.take();
        if child.is_some() || vif.is_some() || dir.is_some() {
            tokio::spawn(async move {
                teardown_resources(None, vif.as_deref(), None, dir.as_deref(), &mut child).await;
            });
        }
    }
}

async fn teardown_resources(
    nl: Option<&rtnetlink::Handle>,
    vif: Option<&str>,
    ifindex: Option<u32>,
    run_dir: Option<&std::path::Path>,
    wpa_child: &mut Option<Child>,
) {
    if let (Some(vif), Some(run_dir)) = (vif, run_dir) {
        let ctrl_socket = run_dir.join("ctrl").join(vif);
        let _ = wpa_ctrl_command(&ctrl_socket, run_dir, b"TERMINATE").await;
    }
    if let Some(mut child) = wpa_child.take()
        && !matches!(
            tokio::time::timeout(Duration::from_millis(800), child.wait()).await,
            Ok(Ok(_))
        )
    {
        let _ = child.kill().await;
    }
    if let (Some(handle), Some(ifindex)) = (nl, ifindex) {
        let _ = netlink_flush_addrs(handle, ifindex).await;
        let _ = netlink_set_link_state(handle, ifindex, false).await;
    }
    if let Some(vif) = vif
        && let Ok(Ok(iw)) = tokio::task::spawn_blocking(|| find_tool("iw")).await
    {
        let _ = Command::new(iw)
            .args(["dev", vif, "del"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    if let Some(dir) = run_dir {
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}

pub(crate) async fn establish_lease(
    nl: &rtnetlink::Handle,
    req: LeaseRequest<'_>,
) -> Result<Lease> {
    let mut guard = CleanupGuard::new();
    match establish_lease_inner(nl, &mut guard, &req).await {
        Ok(local_ip) => guard.into_lease(req.owner, local_ip),
        Err(error) => {
            guard.cleanup(Some(nl)).await;
            Err(error)
        }
    }
}

async fn establish_lease_inner(
    nl: &rtnetlink::Handle,
    guard: &mut CleanupGuard,
    req: &LeaseRequest<'_>,
) -> Result<Ipv4Addr> {
    let timeout = Duration::from_millis(req.timeout_ms.clamp(5_000, 60_000));
    let deadline = Instant::now() + timeout;

    let station = req.station.to_owned();
    let (vif_mac, vif, iw, wpa_supplicant) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok((
            pick_vif_mac(&station)?,
            pick_vif_name()?,
            find_tool("iw")?,
            find_tool("wpa_supplicant")?,
        ))
    })
    .await??;

    run_cmd(
        &iw,
        &[
            "dev",
            req.station,
            "interface",
            "add",
            &vif,
            "type",
            "managed",
            "addr",
            &crate::net::format_mac(vif_mac),
        ],
    )
    .await
    .with_context(|| {
        format!(
            "failed to create concurrent virtual interface {vif} on {}",
            req.station
        )
    })?;
    guard.vif = Some(vif.clone());

    let iface = vif.clone();
    let ifindex = tokio::task::spawn_blocking(move || read_ifindex(&iface)).await??;
    guard.ifindex = Some(ifindex);

    unmanage_in_network_manager(&vif).await;

    netlink_set_link_state(nl, ifindex, true)
        .await
        .with_context(|| format!("failed to bring up virtual interface {vif} via rtnetlink"))?;

    let base_dir = tokio::task::spawn_blocking(runtime_base_dir).await??;
    let run_dir = base_dir.join(format!("lease-{}", req.lease_id));
    let _ = tokio::fs::remove_dir_all(&run_dir).await;
    tokio::fs::create_dir_all(&run_dir)
        .await
        .context("failed to create private wpa_supplicant runtime directory")?;
    guard.run_dir = Some(run_dir.clone());
    tokio::fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).await?;

    let ctrl_dir = run_dir.join("ctrl");
    tokio::fs::create_dir_all(&ctrl_dir)
        .await
        .context("failed to create wpa_supplicant control socket directory")?;
    let conf_path = run_dir.join("wpa.conf");
    write_wpa_conf(&conf_path, &ctrl_dir, req.ssid, req.password).await?;

    let stderr_path = run_dir.join("wpa.stderr");
    let stderr_file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&stderr_path)
        .await
        .context("failed to create wpa_supplicant stderr log file")?;
    tokio::fs::set_permissions(&stderr_path, fs::Permissions::from_mode(0o600)).await?;

    let wpa_child = Command::new(&wpa_supplicant)
        .args([
            "-D",
            "nl80211",
            "-i",
            &vif,
            "-c",
            &conf_path.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file.into_std().await))
        .kill_on_drop(true)
        .spawn()
        .context("failed to spawn private wpa_supplicant")?;
    guard.wpa_child = Some(wpa_child);

    wait_wpa_completed(
        &mut guard.wpa_child,
        &run_dir,
        &ctrl_dir,
        &stderr_path,
        &vif,
        deadline,
    )
    .await?;

    let (local_ip, prefix_len) = if let Some(ip) = req.client_ip {
        (ip, 24u8)
    } else {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "WPA association completed after overall timeout"
        );
        let vif_clone = vif.clone();
        tokio::task::spawn_blocking(move || dhcpv4_acquire(&vif_clone, vif_mac, remaining))
            .await
            .context("DHCPv4 task exited unexpectedly")??
    };

    netlink_addr_replace(nl, ifindex, local_ip, prefix_len)
        .await
        .with_context(|| {
            format!("failed to assign P2P IPv4 {local_ip}/{prefix_len} to {vif} via rtnetlink")
        })?;

    Ok(local_ip)
}

#[cfg(test)]
#[tokio::test]
async fn normal_and_cancelled_leases_remove_their_runtime_directories() -> Result<()> {
    for cancel in [false, true] {
        let dir = std::env::temp_dir().join(format!("hc-lease-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir(&dir).await?;
        let mut guard = CleanupGuard::new();
        guard.run_dir = Some(dir.clone());
        if !cancel {
            guard.cleanup(None).await;
            assert!(!tokio::fs::try_exists(&dir).await?);
        }
        drop(guard);
        tokio::time::timeout(Duration::from_secs(2), async {
            while tokio::fs::try_exists(&dir).await.unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
    }
    Ok(())
}
