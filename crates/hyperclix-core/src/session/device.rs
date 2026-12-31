//! Local device descriptors and service advertisements.
use super::{ConnectOptions, upgrade::WifiCapabilities};
use crate::account::{Account, LOCAL_DEVICE_TYPE};
use anyhow::Result;
use der::Encode;
use hyperclix_proto::{
    epoch_ms,
    messages::{
        camera::COMMAND_VERSION,
        device::{
            DeviceCredential, DeviceService, NetworkDevice, PhysicalDevice, device_group,
            device_service,
        },
        lyra::{MEDIUM_LAN, MEDIUM_LAN1, MEDIUM_P2P, PhysicalFrame},
    },
    service,
};
use p256::ecdsa::DerSignature;
use rand::RngCore;
use signature::Signer as _;
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic 32-bit-safe `NetworkDevice.service_version` that also advances across restarts.
pub(super) fn next_service_version() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    const EPOCH_BASE_MS: u64 = 1_700_000_000_000;
    let clock_seed = (epoch_ms().saturating_sub(EPOCH_BASE_MS) / 100).min(u32::MAX as u64);
    let mut cur = NEXT.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_add(1).max(clock_seed).max(1);
        match NEXT.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => cur = actual,
        }
    }
}

fn supported_media(opts: &ConnectOptions) -> u64 {
    let mut media = 0;
    if opts.lan_adapter().is_some() {
        media |= MEDIUM_LAN;
    }
    if opts.wifi_adapter().is_some() {
        media |= MEDIUM_P2P;
    }
    media
}

fn build_physical_device(account: &Account, opts: &ConnectOptions, medium: u64) -> PhysicalDevice {
    let supported = supported_media(opts) | medium;
    PhysicalDevice {
        short_id: Some(account.short_id().into_bytes()),
        version: Some(1),
        account_id: Some(account.account_id().as_bytes()[..4].to_vec()),
        device_type: Some(u64::from(LOCAL_DEVICE_TYPE)),
        name: Some(opts.name.clone()),
        supported_medium: Some(supported),
        wifi_proto: opts
            .wifi_adapter()
            .map(|_| WifiCapabilities::LOCAL.encode()),
    }
}

pub(super) fn build_physical_sync(
    account: &Account,
    opts: &ConnectOptions,
    medium: u64,
) -> PhysicalFrame {
    PhysicalFrame::sync_request(
        epoch_ms(),
        build_physical_device(account, opts, medium),
        medium,
    )
}

pub(super) fn build_physical_sync_reply(
    account: &Account,
    opts: &ConnectOptions,
    medium: u64,
) -> PhysicalFrame {
    PhysicalFrame::sync_reply(
        epoch_ms(),
        build_physical_device(account, opts, medium),
        medium,
    )
}

pub(super) fn build_network_device(
    account: &Account,
    opts: &ConnectOptions,
    service_version: u64,
    region: Option<&str>,
    services: &[DeviceService],
) -> Result<NetworkDevice> {
    let mut nonce = vec![0u8; 32];
    rand::thread_rng().fill_bytes(&mut nonce);
    let sig: DerSignature = account.pkey.sign(&nonce);
    let group = device_group(DeviceCredential {
        nonce: Some(nonce),
        certificate: Some(account.cert3.to_der()?),
        signature: Some(sig.as_bytes().to_vec()),
    });
    let mut supported = supported_media(opts);
    if opts.lan_adapter().is_some() {
        supported |= MEDIUM_LAN1;
    }
    Ok(NetworkDevice {
        name: Some(opts.name.clone()),
        device_type: Some(u64::from(LOCAL_DEVICE_TYPE)),
        full_id: Some(account.full_id().into_bytes()),
        account_id: Some(account.account_id().into_bytes()),
        service_version: Some(service_version),
        services: services.to_vec(),
        group: Some(group),
        region: region.filter(|r| !r.is_empty()).map(str::to_owned),
        market_name: Some(opts.name.clone()),
        supported_medium: Some(supported),
        short_id: Some(account.short_id()),
        lan_port: None,
        lan_ip: None,
        wifi_ssid: None,
    })
}

pub(super) fn init_services(opts: &ConnectOptions) -> Vec<DeviceService> {
    let svc = |full: &str, data: Vec<u8>| {
        let (app, name) = service::parts(full);
        device_service(app, name, data)
    };
    let mut out = vec![
        svc(service::CAST, opts.capabilities.encode().to_vec()),
        svc(service::MISHARE_LYRA_SHARE, Vec::new()),
        svc(service::PC_MISHARE_LYRA_SHARE, Vec::new()),
        svc(service::PC_MISHARE_TRANSFER, Vec::new()),
        svc(service::PC_MISHARE_BASIC, Vec::new()),
        svc(service::NOTIFICATION_TRANS, Vec::new()),
        // Capability discovery is mutual. The local toggle controls acceptance.
        svc(service::CLIPBOARD_LOCAL, vec![1]),
        svc(service::PUBLIC_METADATA_VERSION, vec![0, 0]),
        svc(service::CAMERA_P2P, Vec::new()),
        svc(service::MI_HANDOFF, Vec::new()),
    ];
    for (app, name, data) in &opts.services {
        upsert_service(&mut out, app, name, Some(data.clone()));
    }
    out
}

/// Services that require an authenticated IP endpoint for incoming channels.
pub(super) fn add_ip_services(services: &mut Vec<DeviceService>) {
    for (id, data) in [
        (service::PHONE_CONTROL, Vec::new()),
        (service::CAMERA_METADATA, Vec::new()),
        (service::CAMERA_COMMAND, COMMAND_VERSION.to_vec()),
    ] {
        let (app, name) = service::parts(id);
        upsert_service(services, app, name, Some(data));
    }
}

pub(super) fn upsert_service(
    list: &mut Vec<DeviceService>,
    app: &str,
    name: &str,
    data: Option<Vec<u8>>,
) {
    match data {
        Some(bytes) => {
            let entry = device_service(app, name, bytes);
            if let Some(existing) = list.iter_mut().find(|s| s.app() == app && s.name() == name) {
                *existing = entry;
            } else {
                list.push(entry);
            }
        }
        None => {
            list.retain(|s| !(s.app() == app && s.name() == name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_advertises_explicitly_selected_ip_transports() {
        let mut options = ConnectOptions {
            lan_adapter_id: Some("  ".into()),
            ..Default::default()
        };
        assert_eq!(supported_media(&options), 0);
        options.wifi_adapter_id = Some("radio".into());
        assert_eq!(supported_media(&options), MEDIUM_P2P);
        options.lan_adapter_id = options.wifi_adapter_id.clone();
        assert_eq!(supported_media(&options), MEDIUM_LAN | MEDIUM_P2P);
        options.wifi_adapter_id = None;
        assert_eq!(supported_media(&options), MEDIUM_LAN);
    }
}
