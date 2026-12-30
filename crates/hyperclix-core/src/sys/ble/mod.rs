//! OS-level BLE LE scanning and raw GATT/ATT packet transport.
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;

#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod imp;

use crate::transport::discovery::BleDevice;
use anyhow::Result;
use std::{collections::BTreeMap, fmt, time::Duration};

/// Marker error for an unreachable BLE peer (e.g. rotated RPA or out-of-range timeout).
#[derive(Debug, Clone)]
pub struct BleUnreachableError(pub String);

impl fmt::Display for BleUnreachableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BleUnreachableError {}

pub fn is_ble_unreachable(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<BleUnreachableError>())
}

/// Probe whether the OS Bluetooth stack is available.
pub async fn probe_available() -> (bool, String) {
    imp::probe_available().await
}

/// Scan nearby LE advertisements for `duration`, parsing Lyra service data.
pub(crate) async fn scan(duration: Duration, account_filter: [u8; 2]) -> Result<Vec<BleDevice>> {
    imp::scan(duration, account_filter).await
}

/// Raw OS BLE GATT characteristic packet transport (above ATT/WinRT, below 0x55AA framing).
pub(crate) struct BleGattTransport(imp::BleGattInner);

impl BleGattTransport {
    pub async fn open(device: &BleDevice, timeout: Duration) -> Result<Self> {
        imp::BleGattInner::open(device, timeout).await.map(Self)
    }

    pub fn max_packet_size(&self) -> usize {
        self.0.max_packet_size()
    }

    pub async fn send_packet(&self, packet: &[u8]) -> Result<()> {
        self.0.send_packet(packet).await
    }

    pub async fn recv_packet(&mut self) -> Result<Vec<u8>> {
        self.0.recv_packet().await
    }

    pub async fn close(&self) -> Result<()> {
        self.0.close().await
    }
}

pub(super) fn dedup_ble_devices(devices: Vec<BleDevice>) -> Vec<BleDevice> {
    let mut by_adv: BTreeMap<String, BleDevice> = BTreeMap::new();
    let mut rest = Vec::new();
    for dev in devices {
        if let Some(adv_id) = &dev.advertising_id {
            match by_adv.get_mut(adv_id) {
                Some(existing) => {
                    let better_rssi = match (dev.rssi, existing.rssi) {
                        (Some(new), Some(old)) => new > old,
                        (Some(_), None) => true,
                        _ => false,
                    };
                    let richer_name =
                        dev.rssi == existing.rssi && dev.name.len() > existing.name.len();
                    if better_rssi || richer_name {
                        *existing = dev;
                    }
                }
                None => {
                    by_adv.insert(adv_id.clone(), dev);
                }
            }
        } else {
            rest.push(dev);
        }
    }
    let mut out: Vec<BleDevice> = by_adv.into_values().collect();
    out.extend(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_ble(addr: &str, name: &str, rssi: Option<i16>, adv_id: Option<&str>) -> BleDevice {
        BleDevice {
            adapter_address: String::new(),
            adapter_address_type: String::new(),
            address: addr.into(),
            address_type: "random".into(),
            name: name.into(),
            rssi,
            paired: false,
            same_account: Some(true),
            device_type: 1,
            advertising_id: adv_id.map(str::to_owned),
        }
    }

    #[test]
    fn dedup_ble_keeps_strongest_entry_per_advertising_id() {
        let deduped = dedup_ble_devices(vec![
            fake_ble("AA:BB:CC:DD:EE:01", "Mi14", Some(-72), Some("11223344")),
            fake_ble(
                "AA:BB:CC:DD:EE:02",
                "Xiaomi 14",
                Some(-58),
                Some("11223344"),
            ),
            fake_ble("AA:BB:CC:DD:EE:03", "Pad", Some(-65), None),
        ]);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].address, "AA:BB:CC:DD:EE:02");
        assert_eq!(deduped[1].address, "AA:BB:CC:DD:EE:03");
    }
}
