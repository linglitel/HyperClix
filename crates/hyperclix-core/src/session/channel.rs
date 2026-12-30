//! Cloneable encrypted UDP/KCP SDK data channel shared by client and server endpoints.
use crate::{
    net::NetBindTarget,
    transport::{
        kcp_socket::KcpSocket,
        link::{IpLink, LinkKind},
    },
};
use anyhow::{Context, Result, anyhow, ensure};
use hyperclix_proto::{
    aes_decrypt,
    messages::{
        media::{self, MediaPacket},
        sdk::ChannelControl,
    },
};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::{Instant, Interval},
};
use zeroize::Zeroizing;

pub(super) struct ClientOptions {
    pub(super) service: String,
    pub(super) heartbeat: Option<Heartbeat>,
}

pub(super) struct Heartbeat {
    pub(super) interval: Duration,
    pub(super) payload: Vec<u8>,
}

#[derive(Clone, Debug)]
pub enum ChannelEvent {
    Data(Vec<u8>),
    Closed(String),
}

/// Peer endpoint parameters of a channel.
struct Endpoint {
    id: u32,
    service: String,
    path: IpLink,
    peer_port: Option<u16>,
}

struct ChannelInner {
    ep: Endpoint,
    tx: mpsc::Sender<Vec<u8>>,
    events: broadcast::Sender<ChannelEvent>,
    stop: watch::Sender<bool>,
    closed: Arc<AtomicBool>,
}

impl ChannelInner {
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.stop.send_replace(true);
    }
}

/// Dropping the last handle stops the KCP loop, so an abandoned channel never leaks its task.
impl Drop for ChannelInner {
    fn drop(&mut self) {
        self.close();
    }
}

/// Logical slots can close a delivered channel without keeping its socket alive.
pub(super) struct ChannelCloser(Weak<ChannelInner>);

impl ChannelCloser {
    pub(super) fn is_closed(&self) -> bool {
        self.0
            .upgrade()
            .is_none_or(|ch| ch.closed.load(Ordering::Acquire))
    }

    pub(super) fn close(&self) {
        if let Some(channel) = self.0.upgrade() {
            channel.close();
        }
    }
}

/// Bidirectional encrypted SDK channel over a pinned UDP/KCP socket.
#[derive(Clone)]
pub struct Channel {
    inner: Arc<ChannelInner>,
}

/// One listening endpoint per inbound logical channel.
pub(super) struct InboundSdk {
    pub(super) channel: Channel,
    port: u16,
}

impl InboundSdk {
    pub(super) fn port_response(&self, request_id: u64) -> Vec<u8> {
        ChannelControl::peer_port_response(request_id, self.channel.id(), self.port).encode()
    }
}

impl Channel {
    pub fn id(&self) -> u32 {
        self.inner.ep.id
    }
    pub fn service(&self) -> &str {
        &self.inner.ep.service
    }
    pub fn link_kind(&self) -> LinkKind {
        self.inner.ep.path.kind
    }
    pub fn local_ip(&self) -> Ipv4Addr {
        self.inner.ep.path.local_ip
    }
    pub fn peer_ip(&self) -> Ipv4Addr {
        self.inner.ep.path.peer_ip
    }
    pub fn peer_port(&self) -> Option<u16> {
        self.inner.ep.peer_port
    }
    pub fn bind_target(&self) -> &NetBindTarget {
        &self.inner.ep.path.bind_target
    }
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }
    pub fn subscribe(&self) -> broadcast::Receiver<ChannelEvent> {
        self.inner.events.subscribe()
    }

    /// Wrap application bytes in a standard SDK application-data packet and enqueue for send.
    pub async fn send(&self, data: &[u8]) -> Result<()> {
        self.enqueue(media::application_data(data)).await
    }

    /// Send a pre-framed SDK `MediaPacket` (e.g. SDK FILE offer/data/event) directly.
    pub async fn send_raw(&self, frame: &[u8]) -> Result<()> {
        self.enqueue(frame.to_vec()).await
    }

    async fn enqueue(&self, frame: Vec<u8>) -> Result<()> {
        ensure!(!self.is_closed(), "SDK channel closed");
        self.inner
            .tx
            .send(frame)
            .await
            .map_err(|_| anyhow!("SDK channel closed"))
    }

    /// Stop the underlying KCP loop and notify subscribers.
    pub fn close(&self) {
        self.inner.close();
    }

    pub(super) fn closer(&self) -> ChannelCloser {
        ChannelCloser(Arc::downgrade(&self.inner))
    }

    pub(super) async fn spawn_client(
        path: IpLink,
        peer_port: u16,
        id: u32,
        key: Zeroizing<[u8; 32]>,
        options: ClientOptions,
    ) -> Result<Self> {
        let peer = SocketAddr::from((path.peer_ip, peer_port));
        let mut socket = KcpSocket::connect(path.local_ip, &path.bind_target, peer).await?;
        socket.queue(&media::association(id)?)?;
        let mut tick = KcpSocket::ticker();
        // The phone can publish its port before the SDK reader is ready.
        // Let the first regular KCP tick send the queued association.
        tick.reset();
        Ok(spawn_inner(
            socket,
            key,
            Endpoint {
                id,
                service: options.service,
                path,
                peer_port: Some(peer_port),
            },
            tick,
            options.heartbeat,
        ))
    }

    pub(super) async fn spawn_server(
        path: IpLink,
        key: Zeroizing<[u8; 32]>,
        service: String,
    ) -> Result<InboundSdk> {
        let socket = KcpSocket::listen(path.local_ip, &path.bind_target, path.peer_ip).await?;
        let port = socket.local_port()?;
        let id = rand::random::<u32>().max(1);
        let channel = spawn_inner(
            socket,
            key,
            Endpoint {
                id,
                service,
                path,
                peer_port: None,
            },
            KcpSocket::ticker(),
            None,
        );
        Ok(InboundSdk { channel, port })
    }
}

fn spawn_inner(
    socket: KcpSocket,
    key: Zeroizing<[u8; 32]>,
    ep: Endpoint,
    tick: Interval,
    heartbeat: Option<Heartbeat>,
) -> Channel {
    let (tx, in_rx) = mpsc::channel(256);
    let (events, _) = broadcast::channel(256);
    let (stop, stop_rx) = watch::channel(false);
    let closed = Arc::new(AtomicBool::new(false));
    // The loop must not own `ChannelInner`; otherwise the last `Channel` handle could never drop it.
    tokio::spawn(run_loop(
        socket,
        key,
        in_rx,
        stop_rx,
        LoopState {
            sdk_id: ep.id,
            server: ep.peer_port.is_none(),
            tick,
            heartbeat,
            events: events.clone(),
            closed: closed.clone(),
        },
    ));
    Channel {
        inner: Arc::new(ChannelInner {
            ep,
            tx,
            events,
            stop,
            closed,
        }),
    }
}

struct LoopState {
    sdk_id: u32,
    server: bool,
    tick: Interval,
    heartbeat: Option<Heartbeat>,
    events: broadcast::Sender<ChannelEvent>,
    closed: Arc<AtomicBool>,
}

#[derive(Default)]
struct FragBuffer {
    expected: u16,
    next: u16,
    buf: Vec<u8>,
}

impl FragBuffer {
    fn push(&mut self, idx: u16, count: u16, chunk: &[u8]) -> Option<Vec<u8>> {
        if count <= 1 {
            self.expected = 0;
            return Some(chunk.to_vec());
        }
        if idx == 0 {
            self.expected = count;
            self.next = 1;
            self.buf.clear();
            self.buf.extend_from_slice(chunk);
            return None;
        }
        if idx != self.next || count != self.expected {
            self.expected = 0;
            return None;
        }
        self.buf.extend_from_slice(chunk);
        self.next += 1;
        if self.next == self.expected {
            self.expected = 0;
            Some(std::mem::take(&mut self.buf))
        } else {
            None
        }
    }
}

async fn run_loop(
    mut socket: KcpSocket,
    key: Zeroizing<[u8; 32]>,
    mut in_rx: mpsc::Receiver<Vec<u8>>,
    mut stop_rx: watch::Receiver<bool>,
    mut state: LoopState,
) {
    let mut frags = FragBuffer::default();
    // Both endpoints can queue data immediately. The server's first KCP message
    // must be its association reply, even when the application speaks first.
    let expected = if state.server {
        media::ASSOCIATION
    } else {
        media::SERVER_INFO
    };
    let mut associated = false;
    let mut next_heartbeat = None;
    let reason = 'run: loop {
        let outbound = tokio::select! {
            _ = stop_rx.changed() => break "channel closed".to_owned(),
            now = state.tick.tick() => {
                if let Some(heartbeat) = &state.heartbeat
                    && next_heartbeat.is_some_and(|deadline| now >= deadline)
                {
                    next_heartbeat = Some(now + heartbeat.interval);
                    Some(media::application_data(&heartbeat.payload))
                } else {
                    None
                }
            }
            out = in_rx.recv(), if associated => {
                let Some(frame) = out else { break "channel dropped".to_owned() };
                Some(frame)
            }
            res = socket.recv_datagram() => {
                match res {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::InvalidData => continue,
                    Err(err) => break format!("SDK UDP recv failed: {err}"),
                }
                loop {
                    let pkt = match socket.try_recv() {
                        Ok(Some(pkt)) => pkt,
                        Ok(None) => break,
                        Err(err) => break 'run format!("SDK KCP receive failed: {err}"),
                    };
                    if !associated {
                        let Ok(packet) = MediaPacket::decode(&pkt) else {
                            continue;
                        };
                        if packet.kind != expected || packet.id() != state.sdk_id {
                            continue;
                        }
                        if state.server {
                            if let Err(e) = socket.queue(&media::server_info(state.sdk_id)) {
                                break 'run format!("SDK association reply failed: {e}");
                            }
                            tracing::debug!("inbound SDK association received");
                        } else {
                            tracing::debug!("association reply received");
                        }
                        associated = true;
                        if let Some(heartbeat) = &state.heartbeat {
                            next_heartbeat = Some(Instant::now() + heartbeat.interval);
                        }
                    } else if let Err(err) = handle_packet(&pkt, &key, &mut frags, &state.events) {
                        tracing::debug!("ignored invalid SDK packet: {err:#}");
                    }
                }
                None
            }
        };
        if let Some(frame) = outbound {
            let Ok(enc) = media::encrypt(&*key, &frame) else {
                break "SDK packet encryption failed".to_owned();
            };
            if let Err(err) = socket.queue(&enc) {
                break format!("SDK KCP send failed: {err}");
            }
        }
        if let Err(err) = socket.flush().await {
            break format!("SDK UDP flush failed: {err}");
        }
    };
    state.closed.store(true, Ordering::Release);
    let _ = state.events.send(ChannelEvent::Closed(reason));
}

fn handle_packet(
    pkt: &[u8],
    key: &[u8; 32],
    frags: &mut FragBuffer,
    events: &broadcast::Sender<ChannelEvent>,
) -> Result<()> {
    let Some(f) = media::fragment(pkt)? else {
        return Ok(());
    };
    let dec = aes_decrypt(key, f.ciphertext).context("decrypt SDK fragment")?;
    if let Some(full) = frags.push(f.index, f.count, &dec) {
        let parsed = MediaPacket::decode(&full)?;
        if parsed.kind == 2 || parsed.kind == 3 {
            let _ = events.send(ChannelEvent::Data(full));
        } else if let Some(data) = parsed.into_application_data() {
            let _ = events.send(ChannelEvent::Data(data));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn loopback_path() -> IpLink {
    IpLink {
        kind: LinkKind::Lan,
        hotspot_client: false,
        local_ip: Ipv4Addr::LOCALHOST,
        peer_ip: Ipv4Addr::LOCALHOST,
        bind_target: NetBindTarget::default(),
    }
}

#[cfg(test)]
pub(crate) async fn loopback_pair() -> Result<(Channel, Channel)> {
    let path = loopback_path();
    let key = Zeroizing::new([42; 32]);
    let server = Channel::spawn_server(path.clone(), key.clone(), "test".into()).await?;
    let client = Channel::spawn_client(
        path,
        server.port,
        server.channel.id(),
        key,
        super::sdk_client_options("test".into()),
    )
    .await?;
    Ok((client, server.channel))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperclix_proto::{messages::mirror, service};

    #[tokio::test]
    async fn server_info_precedes_an_early_application_message() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), async {
            let path = loopback_path();
            let key = Zeroizing::new([42; 32]);
            let server = Channel::spawn_server(path.clone(), key.clone(), "test".into()).await?;
            let id = server.channel.id();
            // MiShare queues its TCP handshake before the phone connects to this port.
            server.channel.send(b"handshake").await?;
            tokio::task::yield_now().await;
            let mut peer = KcpSocket::connect(
                path.local_ip,
                &path.bind_target,
                (path.peer_ip, server.port).into(),
            )
            .await?;
            peer.queue(&media::association(id)?)?;
            peer.flush().await?;
            assert_eq!(peer.recv().await?, media::server_info(id));
            peer.flush().await?;
            let raw = peer.recv().await?;
            let fragment = media::fragment(&raw)?.context("expected encrypted data")?;
            assert_eq!(
                aes_decrypt(&*key, fragment.ciphertext)?,
                media::application_data(b"handshake")
            );
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn idle_cast_sends_an_empty_mirror_frame_before_peer_release() -> Result<()> {
        let path = loopback_path();
        let key = Zeroizing::new([42; 32]);
        let peer = Channel::spawn_server(path.clone(), key.clone(), "test".into()).await?;
        let mut incoming = peer.channel.subscribe();
        let client = Channel::spawn_client(
            path,
            peer.port,
            peer.channel.id(),
            key,
            crate::session::sdk_client_options(service::CAST.into()),
        )
        .await?;
        // The phone releases an unused CAST channel after five seconds of inactivity.
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(matches!(incoming.recv().await?, ChannelEvent::Data(b) if b == [0; 5]));
            let command = mirror::ScreenCommand::Desktop.encode();
            client.send(&command).await?;
            assert!(matches!(incoming.recv().await?, ChannelEvent::Data(b) if b == command));
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[tokio::test]
    async fn closer_does_not_keep_the_channel_alive() -> Result<()> {
        let (client, _peer) = loopback_pair().await?;
        let mut events = client.subscribe();
        let closer = client.closer();
        drop(client);
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv()).await??;
        assert!(matches!(event, ChannelEvent::Closed(_)));
        closer.close();
        Ok(())
    }

    #[tokio::test]
    async fn sdk_roundtrip_and_close() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (client, server) = loopback_pair().await?;
            let (mut incoming, mut replies) = (server.subscribe(), client.subscribe());
            let frame = vec![0x5a; 48 * 1024];
            client.send(&frame).await?;
            assert!(matches!(incoming.recv().await?, ChannelEvent::Data(data) if data == frame));
            let reply = hyperclix_proto::messages::files::data(42, 0, &frame);
            server.send_raw(&reply).await?;
            assert!(matches!(replies.recv().await?, ChannelEvent::Data(data) if data == reply));
            client.close();
            assert!(matches!(replies.recv().await?, ChannelEvent::Closed(_)));
            assert!(client.send(b"closed").await.is_err());
            Ok(())
        })
        .await?
    }
}
