//! KCP over one pinned UDP socket. The owning actor drives I/O and the timer.
use super::kcp::Kcp;
use crate::net::{self, NetBindTarget};
use anyhow::Result;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    time::{self, Interval, MissedTickBehavior},
};

enum Peer {
    Connected(SocketAddr),
    AwaitingIp(Ipv4Addr),
    #[cfg_attr(
        all(not(target_os = "windows"), not(test)),
        expect(
            dead_code,
            reason = "used by Windows GO KCP listening and cross-platform tests"
        )
    )]
    AwaitingSubnet([u8; 3]),
    Learned(SocketAddr),
}

pub(crate) struct KcpSocket {
    udp: UdpSocket,
    peer: Peer,
    kcp: Kcp,
    started: Instant,
    buf: Vec<u8>,
}

impl KcpSocket {
    pub async fn connect(
        local: Ipv4Addr,
        target: &NetBindTarget,
        peer: SocketAddr,
    ) -> Result<Self> {
        let udp = net::bind_udp(local, 0, Some(target)).await?;
        udp.connect(peer).await?;
        Self::new(udp, Peer::Connected(peer))
    }

    pub async fn listen(local: Ipv4Addr, target: &NetBindTarget, peer: Ipv4Addr) -> Result<Self> {
        let udp = net::bind_udp(local, 0, Some(target)).await?;
        Self::new(udp, Peer::AwaitingIp(peer))
    }

    /// Listen for the first valid KCP datagram from any peer on `local`'s `/24` subnet
    /// and lock onto that sender's `SocketAddr`.
    #[cfg_attr(
        all(not(target_os = "windows"), not(test)),
        expect(
            dead_code,
            reason = "used by Windows GO KCP listening and cross-platform tests"
        )
    )]
    pub async fn listen_any(local: Ipv4Addr, target: &NetBindTarget) -> Result<Self> {
        let udp = net::bind_udp(local, 0, Some(target)).await?;
        let [a, b, c, _] = local.octets();
        Self::new(udp, Peer::AwaitingSubnet([a, b, c]))
    }

    fn new(udp: UdpSocket, peer: Peer) -> Result<Self> {
        Ok(Self {
            udp,
            peer,
            kcp: Kcp::new()?,
            started: Instant::now(),
            buf: vec![0; u16::MAX as usize],
        })
    }

    pub fn ticker() -> Interval {
        let mut tick = time::interval(Duration::from_millis(super::kcp::INTERVAL_MS.into()));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tick
    }

    pub fn local_port(&self) -> io::Result<u16> {
        Ok(self.udp.local_addr()?.port())
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        match self.peer {
            Peer::Connected(addr) | Peer::Learned(addr) => Some(addr),
            Peer::AwaitingIp(_) | Peer::AwaitingSubnet(_) => None,
        }
    }

    pub fn queue(&mut self, data: &[u8]) -> Result<()> {
        self.kcp.send(data)
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        // Keep queued data in KCP until the remote address is known.
        let dst = match self.peer {
            Peer::AwaitingIp(_) | Peer::AwaitingSubnet(_) => return Ok(()),
            Peer::Connected(_) => None,
            Peer::Learned(addr) => Some(addr),
        };
        self.kcp.update(self.started.elapsed().as_millis() as u32);
        self.kcp.flush();
        for pkt in self.kcp.take_output() {
            if let Some(addr) = dst {
                self.udp.send_to(&pkt, addr).await?;
            } else {
                self.udp.send(&pkt).await?;
            }
        }
        Ok(())
    }

    /// Accept the peer's return address only after KCP validates a packet from an allowed source.
    pub async fn recv_datagram(&mut self) -> io::Result<()> {
        let (n, from) = self.udp.recv_from(&mut self.buf).await?;
        match self.peer {
            Peer::AwaitingIp(ip) if from.ip() != ip => return Ok(()),
            Peer::AwaitingSubnet(prefix) => {
                tracing::debug!(%from, len = n, "KCP listen_any received UDP datagram");
                match from.ip() {
                    IpAddr::V4(v4) if v4.octets()[..3] == prefix => {}
                    _ => return Ok(()),
                }
            }
            Peer::Learned(addr) if from != addr => return Ok(()),
            _ => {}
        }
        self.kcp.input(&self.buf[..n])?;
        if matches!(self.peer, Peer::AwaitingIp(_) | Peer::AwaitingSubnet(_)) {
            self.peer = Peer::Learned(from);
        }
        Ok(())
    }

    pub fn try_recv(&mut self) -> Result<Option<Vec<u8>>> {
        self.kcp.recv()
    }

    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        loop {
            if let Some(msg) = self.try_recv()? {
                return Ok(msg);
            }
            match self.recv_datagram().await {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::InvalidData => continue,
                Err(err) => return Err(err.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listener_keeps_queued_data_until_a_valid_return_address_arrives() -> Result<()> {
        time::timeout(Duration::from_secs(2), async {
            let local = Ipv4Addr::LOCALHOST;
            let target = NetBindTarget::default();
            let mut server = KcpSocket::listen(local, &target, local).await?;
            assert_eq!(server.peer_addr(), None);
            let addr = SocketAddr::from((local, server.local_port()?));
            server.queue(b"early")?;
            server.flush().await?;
            let other = net::bind_udp(local, 0, None).await?;
            other.send_to(b"invalid", addr).await?;
            assert_eq!(
                server.recv_datagram().await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(server.peer_addr(), None);

            let mut client = KcpSocket::connect(local, &target, addr).await?;
            client.queue(b"association")?;
            client.flush().await?;
            assert_eq!(server.recv().await?, b"association");
            assert_eq!(
                server.peer_addr(),
                Some(SocketAddr::from((local, client.local_port()?)))
            );
            server.flush().await?;
            assert_eq!(client.recv().await?, b"early");
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn listen_any_learns_first_valid_same_subnet_peer_and_ignores_invalid() -> Result<()> {
        time::timeout(Duration::from_secs(2), async {
            let local = Ipv4Addr::LOCALHOST;
            let target = NetBindTarget::default();
            let mut server = KcpSocket::listen_any(local, &target).await?;
            assert_eq!(server.peer_addr(), None);
            let addr = SocketAddr::from((local, server.local_port()?));

            // Stray non-KCP datagram must not lock the peer address.
            let stray = net::bind_udp(local, 0, None).await?;
            stray.send_to(b"not-kcp", addr).await?;
            assert_eq!(
                server.recv_datagram().await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(server.peer_addr(), None);

            let mut client = KcpSocket::connect(local, &target, addr).await?;
            client.queue(b"hello-go")?;
            client.flush().await?;
            assert_eq!(server.recv().await?, b"hello-go");
            let learned = server.peer_addr().expect("peer address learned");
            assert_eq!(learned, SocketAddr::from((local, client.local_port()?)));

            // Server can now reply to the dynamically learned peer.
            server.queue(b"hello-gc")?;
            server.flush().await?;
            assert_eq!(client.recv().await?, b"hello-gc");

            // A second client on the same subnet is ignored once locked.
            let mut intruder = KcpSocket::connect(local, &target, addr).await?;
            intruder.queue(b"intruder")?;
            intruder.flush().await?;
            server.recv_datagram().await?;
            assert_eq!(server.try_recv()?, None);
            assert_eq!(server.peer_addr(), Some(learned));
            Ok(())
        })
        .await?
    }
}
