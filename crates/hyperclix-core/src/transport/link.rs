//! Static `enum Link { Kcp(KcpLink), Ble(BleLink) }` transport + BLE `0x55AA` framing.
use super::{discovery::BleDevice, kcp_socket::KcpSocket};
use crate::{
    net::{LanAdapter, NetBindTarget},
    sys::ble::BleGattTransport,
};
use anyhow::{Context, Result, ensure};
use hyperclix_proto::messages::lyra::{MEDIUM_BLE, MEDIUM_LAN, MEDIUM_LAN1, MEDIUM_P2P};
use std::{
    collections::VecDeque,
    fmt,
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LinkKind {
    Ble,
    Lan,
    Direct,
}

impl fmt::Display for LinkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ble => "ble",
            Self::Lan => "lan",
            Self::Direct => "direct",
        })
    }
}

/// Static dispatch across physical link types (zero `dyn Trait`, zero `ClosedLink`).
pub(crate) enum Link {
    Kcp(KcpLink),
    Ble(BleLink),
}

impl Link {
    pub async fn open_ip(path: IpLink, port: u16) -> Result<Self> {
        let peer = SocketAddr::from((path.peer_ip, port));
        let socket = KcpSocket::connect(path.local_ip, &path.bind_target, peer).await?;
        Ok(Self::Kcp(KcpLink {
            path,
            socket,
            last_received: Instant::now(),
        }))
    }

    #[cfg_attr(
        all(not(target_os = "windows"), not(test)),
        expect(
            dead_code,
            reason = "used by Windows GO KCP listening and cross-platform tests"
        )
    )]
    pub async fn listen_ip(path: IpLink) -> Result<(Self, u16)> {
        let socket = KcpSocket::listen_any(path.local_ip, &path.bind_target).await?;
        let port = socket.local_port()?;
        Ok((
            Self::Kcp(KcpLink {
                path,
                socket,
                last_received: Instant::now(),
            }),
            port,
        ))
    }

    pub fn ip(&self) -> Option<&IpLink> {
        match self {
            Self::Kcp(k) => Some(&k.path),
            Self::Ble(_) => None,
        }
    }

    pub async fn open_ble(device: &BleDevice, timeout: Duration) -> Result<Self> {
        let gatt = BleGattTransport::open(device, timeout).await?;
        Ok(Self::Ble(BleLink::new(gatt)))
    }

    pub fn kind(&self) -> LinkKind {
        match self {
            Self::Kcp(k) => k.path.kind,
            Self::Ble(_) => LinkKind::Ble,
        }
    }

    pub fn medium(&self) -> u64 {
        match self {
            Self::Ble(_) => MEDIUM_BLE,
            Self::Kcp(k) if k.path.kind == LinkKind::Direct => MEDIUM_P2P,
            Self::Kcp(k) if k.path.hotspot_client => MEDIUM_LAN1,
            Self::Kcp(_) => MEDIUM_LAN,
        }
    }

    pub fn last_received(&self) -> Instant {
        match self {
            Self::Kcp(k) => k.last_received,
            Self::Ble(b) => b.last_received,
        }
    }

    pub fn local_port(&self) -> Option<u16> {
        match self {
            Self::Kcp(k) => k.socket.local_port().ok(),
            Self::Ble(_) => None,
        }
    }

    pub fn peer_port(&self) -> Option<u16> {
        match self {
            Self::Kcp(k) => k.socket.peer_addr().map(|addr| addr.port()),
            Self::Ble(_) => None,
        }
    }

    pub fn queue(&mut self, msg: &[u8]) -> Result<()> {
        ensure!(
            msg.len() <= hyperclix_proto::wire::MAX_MESH_PAYLOAD,
            "frame exceeds the mesh length limit"
        );
        match self {
            Self::Kcp(k) => k.socket.queue(msg),
            Self::Ble(b) => {
                b.pending.push_back(msg.to_vec());
                Ok(())
            }
        }
    }

    pub async fn flush(&mut self) -> Result<()> {
        match self {
            Self::Kcp(k) => Ok(k.socket.flush().await?),
            Self::Ble(b) => b.flush().await,
        }
    }

    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        match self {
            Self::Kcp(k) => {
                let msg = k.socket.recv().await?;
                k.last_received = Instant::now();
                if let Some(SocketAddr::V4(peer)) = k.socket.peer_addr() {
                    k.path.peer_ip = *peer.ip();
                }
                Ok(msg)
            }
            Self::Ble(b) => b.recv().await,
        }
    }

    pub async fn close(self) -> Result<()> {
        match self {
            Self::Kcp(_) => Ok(()),
            Self::Ble(b) => b.gatt.close().await,
        }
    }
}

/// The physical link and its SDK channels must use the same addresses and adapter.
#[derive(Clone, Debug)]
pub(crate) struct IpLink {
    pub kind: LinkKind,
    pub hotspot_client: bool,
    pub local_ip: Ipv4Addr,
    pub peer_ip: Ipv4Addr,
    pub bind_target: NetBindTarget,
}

impl IpLink {
    pub fn lan(adapter: LanAdapter, peer_ip: Ipv4Addr) -> Self {
        Self {
            kind: LinkKind::Lan,
            // A phone providing the selected Wi-Fi network is the AP. We are its station.
            hotspot_client: adapter.wireless && adapter.gateway == Some(peer_ip),
            local_ip: adapter.address,
            peer_ip,
            bind_target: adapter.target,
        }
    }
}

pub(crate) struct KcpLink {
    path: IpLink,
    socket: KcpSocket,
    last_received: Instant,
}

pub(crate) struct BleLink {
    gatt: BleGattTransport,
    pending: VecDeque<Vec<u8>>,
    assembler: BleAssembler,
    tx_index: u16,
    last_received: Instant,
}

impl BleLink {
    fn new(gatt: BleGattTransport) -> Self {
        Self {
            gatt,
            pending: VecDeque::new(),
            assembler: BleAssembler::default(),
            tx_index: u16::MAX,
            last_received: Instant::now(),
        }
    }

    async fn flush(&mut self) -> Result<()> {
        let max_pkt = self.gatt.max_packet_size();
        while let Some(msg) = self.pending.front() {
            let next_idx = self.tx_index.wrapping_add(1);
            let frags = pack_ble(msg, next_idx, max_pkt)?;
            for frag in frags {
                self.gatt.send_packet(&frag).await?;
            }
            self.tx_index = next_idx;
            self.pending.pop_front();
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<Vec<u8>> {
        loop {
            let raw = self.gatt.recv_packet().await?;
            if let Some(msg) = self.assembler.feed(&raw)? {
                self.last_received = Instant::now();
                return Ok(msg);
            }
        }
    }
}

/// Pack a payload into `0x55AA` BLE link-layer fragments.
fn pack_ble(payload: &[u8], index: u16, max_packet: usize) -> Result<Vec<Vec<u8>>> {
    ensure!(
        max_packet > 8 && max_packet <= 4095,
        "unsupported BLE packet size"
    );
    let chunk = max_packet - 8;
    let count = payload.len().div_ceil(chunk).max(1);
    let mut out = Vec::with_capacity(count);
    for seq in 0..count {
        let start = seq * chunk;
        let end = (start + chunk).min(payload.len());
        let len = 8 + end - start;
        let flags = if seq == 0 { 0x80 } else { 0 } | if seq + 1 == count { 0x40 } else { 0 };
        let mut pkt = Vec::with_capacity(len);
        pkt.extend_from_slice(&[
            0x55,
            0xaa,
            (len >> 4) as u8,
            ((len << 4) as u8) | 8,
            (index >> 8) as u8,
            index as u8,
            seq as u8,
            flags,
        ]);
        pkt.extend_from_slice(&payload[start..end]);
        out.push(pkt);
    }
    Ok(out)
}

#[derive(Default)]
struct BleAssembler {
    pending: Option<(u16, u8, Vec<u8>)>,
}

impl BleAssembler {
    fn feed(&mut self, pkt: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(
            pkt.len() >= 8 && pkt[..2] == [0x55, 0xaa],
            "invalid BLE header"
        );
        let len = (usize::from(pkt[2]) << 4) | usize::from(pkt[3] >> 4);
        let hdr = usize::from(pkt[3] & 15);
        ensure!(
            len == pkt.len() && hdr >= 8 && hdr <= len,
            "invalid BLE length"
        );
        let flags = pkt[7];
        let end = if flags & 0x20 != 0 {
            ensure!(len >= 12, "BLE CRC packet truncated");
            let e = len - 4;
            let got = u32::from_be_bytes(pkt[e..].try_into().unwrap());
            ensure!(crc32fast::hash(&pkt[..e]) == got, "BLE CRC mismatch");
            e
        } else {
            len
        };
        ensure!(hdr <= end, "BLE header/CRC overlap");
        if flags & 3 == 1 {
            return Ok(None);
        }
        ensure!(flags & 3 == 0, "unsupported BLE packet kind");
        let (idx, seq) = (u16::from_be_bytes([pkt[4], pkt[5]]), pkt[6]);
        if flags & 0x80 != 0 {
            self.pending = Some((idx, seq, pkt[hdr..end].to_vec()));
        } else {
            let (p_idx, p_seq, buf) = self
                .pending
                .as_mut()
                .context("BLE continuation without start")?;
            ensure!(
                *p_idx == idx && p_seq.wrapping_add(1) == seq,
                "BLE sequence mismatch"
            );
            buf.extend_from_slice(&pkt[hdr..end]);
            *p_seq = seq;
        }
        Ok(if flags & 0x40 != 0 {
            self.pending.take().map(|(_, _, b)| b)
        } else {
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_peer_hosting_the_selected_wifi_uses_the_station_medium() -> Result<()> {
        let ip = Ipv4Addr::LOCALHOST;
        let target = NetBindTarget::default();
        let peer = KcpSocket::listen(ip, &target, ip).await?;
        for (wireless, gateway, expected) in [
            (true, Some(ip), MEDIUM_LAN1),
            (true, Some(Ipv4Addr::new(192, 0, 2, 1)), MEDIUM_LAN),
            (true, None, MEDIUM_LAN),
            (false, Some(ip), MEDIUM_LAN),
        ] {
            let adapter = LanAdapter {
                target: target.clone(),
                wireless,
                address: ip,
                gateway,
            };
            let link = Link::open_ip(IpLink::lan(adapter, ip), peer.local_port()?).await?;
            assert_eq!(link.kind(), LinkKind::Lan);
            assert_eq!(link.medium(), expected);
        }
        Ok(())
    }

    #[test]
    fn ble_0x55aa_fragment_roundtrip() {
        let payload: Vec<u8> = (0..100).collect();
        let frags = pack_ble(&payload, 7, 28).unwrap();
        assert_eq!(frags.len(), 5);
        let mut asm = BleAssembler::default();
        let mut got = None;
        for f in frags {
            got = asm.feed(&f).unwrap();
        }
        assert_eq!(got.as_deref(), Some(payload.as_slice()));
    }

    #[tokio::test]
    async fn listen_ip_updates_peer_ip_and_port_once_peer_connects() -> Result<()> {
        let local = Ipv4Addr::LOCALHOST;
        let target = NetBindTarget::default();
        let (mut server, port) = Link::listen_ip(IpLink {
            kind: LinkKind::Direct,
            hotspot_client: false,
            local_ip: local,
            peer_ip: Ipv4Addr::UNSPECIFIED,
            bind_target: target.clone(),
        })
        .await?;
        assert_eq!(server.ip().unwrap().peer_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(server.peer_port(), None);

        let mut client = Link::open_ip(
            IpLink {
                kind: LinkKind::Direct,
                hotspot_client: false,
                local_ip: local,
                peer_ip: local,
                bind_target: target,
            },
            port,
        )
        .await?;
        client.queue(b"sync")?;
        client.flush().await?;
        assert_eq!(server.recv().await?, b"sync");
        assert_eq!(server.ip().unwrap().peer_ip, local);
        assert_eq!(server.peer_port(), client.local_port());
        Ok(())
    }
}
