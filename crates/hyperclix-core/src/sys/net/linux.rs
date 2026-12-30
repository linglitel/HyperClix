//! Linux socket pinning via `SO_BINDTODEVICE`.
use crate::net::NetBindTarget;
use std::{io, os::fd::AsFd};

/// `SO_BINDTODEVICE` constrains both outbound and inbound traffic on wildcard sockets.
pub(crate) const PIN_COVERS_INBOUND: bool = true;

fn interface_name(target: &NetBindTarget) -> io::Result<&str> {
    target
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.contains('\0') && name.len() < libc::IFNAMSIZ)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid network adapter ID"))
}

pub(crate) fn is_selectable(iface: &netdev::Interface, _wireless: bool) -> bool {
    !iface.is_loopback() && !iface.is_tun()
}

pub(crate) fn pin(socket: &impl AsFd, target: &NetBindTarget) -> io::Result<()> {
    socket2::SockRef::from(socket).bind_device(Some(interface_name(target)?.as_bytes()))
}

pub(crate) fn validate(target: &NetBindTarget) -> io::Result<()> {
    let name = interface_name(target)?;
    netdev::get_interfaces()
        .into_iter()
        .any(|iface| iface.name == name)
        .then_some(())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("network adapter `{name}` not found"),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::super::loopback_adapter;
    use crate::net::{NetBindTarget, bind_tcp_listener, bind_udp, connect_tcp};
    use std::{io, net::Ipv4Addr};

    #[tokio::test]
    async fn explicit_binding_reaches_the_kernel() -> io::Result<()> {
        let loopback = loopback_adapter();
        let target = NetBindTarget::from_name(&loopback);
        let udp = bind_udp(Ipv4Addr::UNSPECIFIED, 0, Some(&target)).await?;
        let tcp = bind_tcp_listener(Ipv4Addr::UNSPECIFIED, 0, Some(&target))?;
        let client = connect_tcp(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            tcp.local_addr()?.port(),
            Some(&target),
        )
        .await?;
        let expected = Some(loopback.as_bytes());
        let adapter = crate::net::LanAdapter::resolve(&loopback).await.unwrap();
        let multicast = crate::net::bind_multicast(&adapter, Ipv4Addr::new(224, 0, 0, 251), 0)?;
        let pinned = socket2::SockRef::from(&multicast);
        assert_eq!(pinned.device()?.as_deref(), expected);
        assert_eq!(pinned.multicast_if_v4()?, adapter.address);
        assert_eq!(socket2::SockRef::from(&udp).device()?.as_deref(), expected);
        assert_eq!(socket2::SockRef::from(&tcp).device()?.as_deref(), expected);
        assert_eq!(
            socket2::SockRef::from(&client).device()?.as_deref(),
            expected
        );
        Ok(())
    }
}
