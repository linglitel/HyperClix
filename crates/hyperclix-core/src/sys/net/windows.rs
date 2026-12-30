//! Windows socket pinning via `IP_UNICAST_IF`.
use crate::net::NetBindTarget;
use netdev::interface::types::InterfaceType;
use std::{io, os::windows::io::AsRawSocket};
use windows::Win32::Networking::WinSock::{
    IP_UNICAST_IF, IPPROTO_IP, SOCKET, WSAGetLastError, setsockopt,
};

/// `IP_UNICAST_IF` constrains only outbound routing; receive sockets must bind `local_ip`.
pub(crate) const PIN_COVERS_INBOUND: bool = false;

pub(crate) fn is_selectable(iface: &netdev::Interface, wireless: bool) -> bool {
    !iface.is_loopback()
        && !iface.is_tun()
        && iface.if_type != InterfaceType::ProprietaryVirtual
        && (iface.if_type != InterfaceType::Wireless80211 || wireless)
}

fn resolve_index(target: &NetBindTarget) -> io::Result<u32> {
    if let Some(index) = target.index.filter(|&idx| idx != 0) {
        return Ok(index);
    }
    let name = target
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.contains('\0'))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid network adapter ID"))?;
    netdev::get_interfaces()
        .into_iter()
        .find_map(|iface| {
            (iface.name.eq_ignore_ascii_case(name) && iface.index != 0).then_some(iface.index)
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("network adapter `{name}` not found"),
            )
        })
}

pub(crate) fn pin(socket: &impl AsRawSocket, target: &NetBindTarget) -> io::Result<()> {
    let index = resolve_index(target)?;
    // WinSock expects IPv4 IP_UNICAST_IF in network byte order (`htonl(index)`).
    let val = index.to_be_bytes();
    let rc = unsafe {
        setsockopt(
            SOCKET(socket.as_raw_socket() as usize),
            IPPROTO_IP.0,
            IP_UNICAST_IF,
            Some(&val),
        )
    };
    if rc != 0 {
        let err = unsafe { WSAGetLastError().0 };
        return Err(io::Error::from_raw_os_error(err));
    }
    Ok(())
}

pub(crate) fn validate(target: &NetBindTarget) -> io::Result<()> {
    resolve_index(target).map(drop)
}

#[cfg(test)]
mod tests {
    use super::super::loopback_adapter;
    use super::*;
    use crate::net::{
        LanAdapter, NetBindTarget, bind_multicast, bind_tcp_listener, bind_udp, connect_tcp,
    };
    use std::net::Ipv4Addr;
    use windows::Win32::Networking::WinSock::getsockopt;
    use windows::core::PSTR;

    fn read_unicast_if(socket: &impl AsRawSocket) -> io::Result<u32> {
        let mut buf = [0u8; 4];
        let mut len = buf.len() as i32;
        let rc = unsafe {
            getsockopt(
                SOCKET(socket.as_raw_socket() as usize),
                IPPROTO_IP.0,
                IP_UNICAST_IF,
                PSTR(buf.as_mut_ptr()),
                &mut len,
            )
        };
        if rc != 0 {
            let err = unsafe { WSAGetLastError().0 };
            return Err(io::Error::from_raw_os_error(err));
        }
        assert_eq!(len, 4);
        // WinSock sets IP_UNICAST_IF in network byte order but getsockopt returns host byte order.
        Ok(u32::from_ne_bytes(buf))
    }

    #[tokio::test]
    async fn explicit_binding_reaches_the_kernel() -> io::Result<()> {
        let loopback = loopback_adapter();
        let target = NetBindTarget::from_name(&loopback);
        let expected = resolve_index(&target)?;
        let udp = bind_udp(Ipv4Addr::UNSPECIFIED, 0, Some(&target)).await?;
        let tcp = bind_tcp_listener(Ipv4Addr::UNSPECIFIED, 0, Some(&target))?;
        let client = connect_tcp(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            tcp.local_addr()?.port(),
            Some(&target),
        )
        .await?;
        let adapter = LanAdapter::resolve(&loopback).await.unwrap();
        let multicast = bind_multicast(&adapter, Ipv4Addr::new(224, 0, 0, 251), 0)?;
        assert_eq!(read_unicast_if(&udp)?, expected);
        assert_eq!(read_unicast_if(&tcp)?, expected);
        assert_eq!(read_unicast_if(&client)?, expected);
        assert_eq!(read_unicast_if(&multicast)?, expected);
        assert_eq!(
            socket2::SockRef::from(&multicast).multicast_if_v4()?,
            adapter.address
        );
        Ok(())
    }
}
