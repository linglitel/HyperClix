//! Windows WLAN API station lookup and Wi-Fi Direct concurrency probe (`Win32_NetworkManagement_WiFi`).
use super::WifiConcurrencyInfo;
use netdev::interface::types::InterfaceType;
use std::{io, ptr};
use windows::{
    Win32::{
        Foundation::HANDLE,
        NetworkManagement::WiFi::{
            WFD_API_VERSION, WFDCloseHandle, WFDOpenHandle, WLAN_INTERFACE_INFO_LIST,
            WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle,
        },
    },
    core::GUID,
};

const WIFI_DIRECT_VIRTUAL_ADAPTER_SUBSTR: &str = "Wi-Fi Direct Virtual Adapter";

/// RAII wrapper around a Win32 Native Wi-Fi client handle.
struct WlanHandle(HANDLE);

impl WlanHandle {
    fn open() -> io::Result<Self> {
        let mut version = 0u32;
        let mut client = HANDLE::default();
        let rc = unsafe { WlanOpenHandle(2, None, &mut version, &mut client) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        Ok(Self(client))
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for WlanHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = WlanCloseHandle(self.0, None);
        }
    }
}

/// Reject empty, malformed, or raw IP adapter IDs before persisting user selections.
pub fn validate_station(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id != id.trim()
        || id.contains(['/', '\\'])
        || id.chars().any(char::is_control)
        || id.parse::<std::net::IpAddr>().is_ok()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or temporary adapter ID",
        ));
    }
    Ok(())
}

pub(crate) fn format_guid(g: &GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn normalize_guid(id: &str) -> &str {
    id.trim().trim_matches(|c| c == '{' || c == '}')
}

fn utf16_cstr(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
}

/// Enumerate all primary physical WLAN interfaces exposed by `WlanEnumInterfaces`.
pub(crate) fn enum_wlan_interfaces() -> io::Result<Vec<(GUID, String)>> {
    let client = WlanHandle::open()?;
    let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = ptr::null_mut();
    let enum_rc = unsafe { WlanEnumInterfaces(client.raw(), None, &mut list_ptr) };
    if enum_rc != 0 || list_ptr.is_null() {
        return Err(io::Error::from_raw_os_error(enum_rc as i32));
    }
    let count = unsafe { (*list_ptr).dwNumberOfItems } as usize;
    let items = unsafe { std::slice::from_raw_parts((*list_ptr).InterfaceInfo.as_ptr(), count) };
    let out = items
        .iter()
        .map(|item| {
            (
                item.InterfaceGuid,
                utf16_cstr(&item.strInterfaceDescription),
            )
        })
        .collect();
    unsafe { WlanFreeMemory(list_ptr.cast()) };
    Ok(out)
}

/// Resolve the exact user-selected physical WLAN interface via the Windows WLAN API.
pub(crate) fn find_wlan_interface(adapter_id: &str) -> io::Result<(GUID, String)> {
    validate_station(adapter_id)?;
    let wanted = normalize_guid(adapter_id);
    enum_wlan_interfaces()?
        .into_iter()
        .find(|(guid, _)| normalize_guid(&format_guid(guid)).eq_ignore_ascii_case(wanted))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("selected Wi-Fi adapter `{adapter_id}` not found"),
            )
        })
}

/// Match a `Microsoft Wi-Fi Direct Virtual Adapter` that is distinct from primary STA adapters.
pub(crate) fn is_wifi_direct_virtual_adapter(
    iface: &netdev::Interface,
    primary_guids: &[String],
) -> bool {
    iface.if_type == InterfaceType::Wireless80211
        && iface
            .description
            .as_deref()
            .is_some_and(|desc| desc.contains(WIFI_DIRECT_VIRTUAL_ADAPTER_SUBSTR))
        && !primary_guids
            .iter()
            .any(|g| normalize_guid(g).eq_ignore_ascii_case(normalize_guid(&iface.name)))
}

fn check_wfd_service() -> Result<(), u32> {
    let mut negotiated = 0u32;
    let mut handle = HANDLE::default();
    let rc = unsafe { WFDOpenHandle(WFD_API_VERSION, &mut negotiated, &mut handle) };
    if rc != 0 {
        return Err(rc);
    }
    unsafe {
        let _ = WFDCloseHandle(handle);
    }
    Ok(())
}

pub(crate) fn is_station(id: &str) -> bool {
    find_wlan_interface(id).is_ok()
}

pub(super) fn probe_wifi_concurrency(adapter_id: &str) -> io::Result<WifiConcurrencyInfo> {
    validate_station(adapter_id)?;
    let wanted = normalize_guid(adapter_id);
    let primary_ifaces = enum_wlan_interfaces()?;
    let (_, desc) = primary_ifaces
        .iter()
        .find(|(guid, _)| normalize_guid(&format_guid(guid)).eq_ignore_ascii_case(wanted))
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("selected Wi-Fi adapter `{adapter_id}` not found"),
            )
        })?;
    let label = if desc.is_empty() {
        adapter_id.to_owned()
    } else {
        desc
    };

    if let Err(rc) = check_wfd_service() {
        return Ok(WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 1,
            supports_concurrent_p2p: false,
            detail: format!(
                "{label} · Windows Wi-Fi Direct service unavailable (WFDOpenHandle error {rc})"
            ),
        });
    }

    let primary_guids: Vec<String> = primary_ifaces
        .iter()
        .map(|(guid, _)| format_guid(guid))
        .collect();
    let has_virtual = netdev::get_interfaces()
        .iter()
        .any(|iface| is_wifi_direct_virtual_adapter(iface, &primary_guids));

    if !has_virtual {
        return Ok(WifiConcurrencyInfo {
            max_managed_concurrent: 1,
            max_channels: 1,
            supports_concurrent_p2p: false,
            detail: format!("{label} · Microsoft Wi-Fi Direct Virtual Adapter not found"),
        });
    }

    Ok(WifiConcurrencyInfo {
        max_managed_concurrent: 2,
        max_channels: 2,
        supports_concurrent_p2p: true,
        detail: format!("{label} · Windows Wi-Fi Direct concurrent GO supported"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_windows_adapter_ids() {
        for bad in ["", " ", "192.168.1.1", "bad/id", "bad\\id"] {
            assert!(validate_station(bad).is_err());
        }
        assert!(validate_station("{12345678-1234-1234-1234-1234567890AB}").is_ok());
    }

    #[test]
    fn probes_wifi_direct_concurrency_on_live_host_adapter() {
        let Ok(ifaces) = enum_wlan_interfaces() else {
            return;
        };
        let Some((guid, _)) = ifaces.first() else {
            return;
        };
        let id = format_guid(guid);
        let info = probe_wifi_concurrency(&id).expect("probe should succeed on existing WLAN");
        assert!(!info.detail.is_empty());
        if info.supports_concurrent_p2p {
            assert_eq!(info.max_managed_concurrent, 2);
            assert_eq!(info.max_channels, 2);
        }
    }
}
