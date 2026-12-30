//! Hardware Wi-Fi concurrency probing (`nl80211` on Linux, WLAN API on Windows).
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;

#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod imp;

/// Hardware Wi-Fi STA + P2P concurrency capability report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WifiConcurrencyInfo {
    pub max_managed_concurrent: u32,
    pub max_channels: u32,
    pub supports_concurrent_p2p: bool,
    pub detail: String,
}

pub(crate) use imp::is_station;
pub use imp::validate_station;
#[cfg(target_os = "windows")]
pub(crate) use imp::{
    enum_wlan_interfaces, find_wlan_interface, format_guid, is_wifi_direct_virtual_adapter,
};

/// Probe only the selected Wi-Fi Direct adapter, off the async worker threads.
pub async fn probe_wifi_concurrency(adapter_id: &str) -> std::io::Result<WifiConcurrencyInfo> {
    let id = adapter_id.trim().to_owned();
    tokio::task::spawn_blocking(move || imp::probe_wifi_concurrency(&id)).await?
}
