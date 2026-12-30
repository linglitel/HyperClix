#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;

#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod imp;

pub(crate) use imp::{PIN_COVERS_INBOUND, is_selectable, pin, validate};

#[cfg(test)]
pub(crate) fn loopback_adapter() -> String {
    netdev::get_interfaces()
        .into_iter()
        .find(|iface| iface.is_loopback())
        .map(|iface| iface.name)
        .expect("loopback adapter")
}
