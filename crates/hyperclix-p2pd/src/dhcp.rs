//! Built-in `AF_PACKET` DHCPv4 client backed by `dhcproto` + `etherparse`.
//! Requests ONLY subnet mask — never gateway or DNS, so host routing is untouched.
use crate::net::read_ifindex;
use anyhow::{Context, Result, bail, ensure};
use dhcproto::{
    Decodable, Encodable,
    v4::{DhcpOption, Flags, Message as DhcpMessage, MessageType, Opcode, OptionCode},
};
use etherparse::{NetHeaders, PacketBuilder, PacketHeaders, TransportHeader};
use std::{
    io,
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};

pub(crate) fn dhcpv4_acquire(vif: &str, mac: [u8; 6], timeout: Duration) -> Result<(Ipv4Addr, u8)> {
    let ifindex = read_ifindex(vif)? as i32;

    let raw_fd = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            (libc::ETH_P_IP as u16).to_be() as libc::c_int,
        )
    };
    ensure!(
        raw_fd >= 0,
        "failed to create DHCPv4 AF_PACKET socket: {}",
        io::Error::last_os_error()
    );
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut bind_addr: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    bind_addr.sll_family = libc::AF_PACKET as u16;
    bind_addr.sll_protocol = (libc::ETH_P_IP as u16).to_be();
    bind_addr.sll_ifindex = ifindex;
    let bound = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&bind_addr as *const libc::sockaddr_ll).cast(),
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    };
    ensure!(
        bound == 0,
        "failed to bind DHCPv4 socket to {vif}: {}",
        io::Error::last_os_error()
    );

    let rcv_timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: 300_000,
    };
    unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&rcv_timeout as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }

    let mut dst_addr: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    dst_addr.sll_family = libc::AF_PACKET as u16;
    dst_addr.sll_protocol = (libc::ETH_P_IP as u16).to_be();
    dst_addr.sll_ifindex = ifindex;
    dst_addr.sll_halen = 6;
    dst_addr.sll_addr[..6].copy_from_slice(&[0xff; 6]);

    let xid = rand::random::<u32>();
    let deadline = Instant::now() + timeout;

    let discover = build_dhcp_ipv4_packet(xid, mac, MessageType::Discover, None, None)?;
    let offer = dhcp_exchange(
        &fd,
        &dst_addr,
        &discover,
        xid,
        mac,
        MessageType::Offer,
        deadline,
    )
    .context("waiting for phone P2P DHCP OFFER")?;

    let request = build_dhcp_ipv4_packet(
        xid,
        mac,
        MessageType::Request,
        Some(offer.yiaddr),
        Some(offer.server_id),
    )?;
    let ack = dhcp_exchange(
        &fd,
        &dst_addr,
        &request,
        xid,
        mac,
        MessageType::Ack,
        deadline,
    )
    .context("waiting for phone P2P DHCP ACK")?;

    let mask = ack
        .subnet_mask
        .or(offer.subnet_mask)
        .unwrap_or(Ipv4Addr::new(255, 255, 255, 0));
    let prefix = (u32::from(mask).leading_ones() as u8).clamp(8, 30);
    Ok((ack.yiaddr, prefix))
}

#[derive(Debug, PartialEq, Eq)]
struct DhcpReply {
    yiaddr: Ipv4Addr,
    server_id: Ipv4Addr,
    subnet_mask: Option<Ipv4Addr>,
}

fn dhcp_exchange(
    fd: &OwnedFd,
    dst: &libc::sockaddr_ll,
    packet: &[u8],
    xid: u32,
    mac: [u8; 6],
    expected_msg_type: MessageType,
    deadline: Instant,
) -> Result<DhcpReply> {
    let mut buf = [0u8; 2048];
    let mut next_send = Instant::now();
    while Instant::now() < deadline {
        if Instant::now() >= next_send {
            let sent = unsafe {
                libc::sendto(
                    fd.as_raw_fd(),
                    packet.as_ptr().cast(),
                    packet.len(),
                    0,
                    (dst as *const libc::sockaddr_ll).cast(),
                    std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
                )
            };
            ensure!(
                sent >= 0,
                "failed to send DHCPv4 request: {}",
                io::Error::last_os_error()
            );
            next_send = Instant::now() + Duration::from_millis(1200);
        }
        let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                continue;
            }
            bail!("DHCPv4 socket recv failed: {err}");
        }
        if n == 0 {
            continue;
        }
        if let Some(reply) = parse_dhcp_ipv4_reply(&buf[..n as usize], xid, mac, expected_msg_type)
        {
            return Ok(reply);
        }
    }
    bail!("DHCPv4 handshake timed out (msg_type={expected_msg_type:?})")
}

fn build_dhcp_ipv4_packet(
    xid: u32,
    mac: [u8; 6],
    msg_type: MessageType,
    requested_ip: Option<Ipv4Addr>,
    server_id: Option<Ipv4Addr>,
) -> Result<Vec<u8>> {
    let mut msg = DhcpMessage::new_with_id(
        xid,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::UNSPECIFIED,
        &mac,
    );
    msg.set_flags(Flags::default().set_broadcast());
    let opts = msg.opts_mut();
    opts.insert(DhcpOption::MessageType(msg_type));
    if let Some(ip) = requested_ip {
        opts.insert(DhcpOption::RequestedIpAddress(ip));
    }
    if let Some(srv) = server_id {
        opts.insert(DhcpOption::ServerIdentifier(srv));
    }
    opts.insert(DhcpOption::ParameterRequestList(vec![
        OptionCode::SubnetMask,
    ]));

    let mut bootp = msg.to_vec().context("failed to encode DHCPv4 message")?;
    if bootp.len() < 300 {
        bootp.resize(300, 0);
    }

    let builder = PacketBuilder::ipv4([0, 0, 0, 0], [255, 255, 255, 255], 64).udp(68, 67);
    let mut packet = Vec::with_capacity(builder.size(bootp.len()));
    builder
        .write(&mut packet, &bootp)
        .context("failed to encapsulate DHCPv4 IPv4/UDP packet")?;
    Ok(packet)
}

fn parse_dhcp_ipv4_reply(
    packet: &[u8],
    xid: u32,
    mac: [u8; 6],
    expected_msg_type: MessageType,
) -> Option<DhcpReply> {
    let headers = PacketHeaders::from_ip_slice(packet).ok()?;
    let NetHeaders::Ipv4(ipv4, _) = headers.net? else {
        return None;
    };
    let TransportHeader::Udp(udp) = headers.transport? else {
        return None;
    };
    if udp.destination_port != 68 {
        return None;
    }
    let dhcp = DhcpMessage::from_bytes(headers.payload.slice()).ok()?;
    if dhcp.opcode() != Opcode::BootReply
        || dhcp.xid() != xid
        || dhcp.chaddr().get(..6) != Some(&mac)
    {
        return None;
    }
    let yiaddr = dhcp.yiaddr();
    if yiaddr.is_unspecified() {
        return None;
    }
    if dhcp.opts().msg_type() != Some(expected_msg_type) {
        return None;
    }
    let server_id = match dhcp.opts().get(OptionCode::ServerIdentifier) {
        Some(DhcpOption::ServerIdentifier(ip)) => *ip,
        _ => Ipv4Addr::from(ipv4.source),
    };
    let subnet_mask = match dhcp.opts().get(OptionCode::SubnetMask) {
        Some(DhcpOption::SubnetMask(mask)) => Some(*mask),
        _ => None,
    };
    Some(DhcpReply {
        yiaddr,
        server_id,
        subnet_mask,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dhcp_discover_and_offer_roundtrip_via_dhcproto_and_etherparse() {
        let xid = 0x1234_5678;
        let mac = [0xda, 0x80, 0x83, 0xa7, 0x60, 0xd9];
        let discover = build_dhcp_ipv4_packet(xid, mac, MessageType::Discover, None, None).unwrap();
        let headers = PacketHeaders::from_ip_slice(&discover).unwrap();
        let TransportHeader::Udp(udp) = headers.transport.unwrap() else {
            panic!("expected UDP");
        };
        assert_eq!(udp.source_port, 68);
        assert_eq!(udp.destination_port, 67);
        let parsed = DhcpMessage::from_bytes(headers.payload.slice()).unwrap();
        assert_eq!(parsed.xid(), xid);
        assert_eq!(parsed.opts().msg_type(), Some(MessageType::Discover));
        assert!(parsed.flags().broadcast());

        let mut offer = DhcpMessage::new_with_id(
            xid,
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(192, 168, 49, 42),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::UNSPECIFIED,
            &mac,
        );
        offer.set_opcode(Opcode::BootReply);
        offer
            .opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Offer));
        offer
            .opts_mut()
            .insert(DhcpOption::ServerIdentifier(Ipv4Addr::new(192, 168, 49, 1)));
        offer
            .opts_mut()
            .insert(DhcpOption::SubnetMask(Ipv4Addr::new(255, 255, 255, 0)));
        let bootp = offer.to_vec().unwrap();
        let builder = PacketBuilder::ipv4([192, 168, 49, 1], [192, 168, 49, 42], 64).udp(67, 68);
        let mut wire = Vec::with_capacity(builder.size(bootp.len()));
        builder.write(&mut wire, &bootp).unwrap();

        let reply = parse_dhcp_ipv4_reply(&wire, xid, mac, MessageType::Offer).unwrap();
        assert_eq!(
            reply,
            DhcpReply {
                yiaddr: Ipv4Addr::new(192, 168, 49, 42),
                server_id: Ipv4Addr::new(192, 168, 49, 1),
                subnet_mask: Some(Ipv4Addr::new(255, 255, 255, 0)),
            }
        );
    }
}
