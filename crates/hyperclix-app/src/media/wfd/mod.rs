//! In-process WFD RTSP/RTP receiver and bounded in-memory byte queue feeding FFmpeg directly.
pub(crate) mod rtsp;
pub(crate) mod stream;

use self::{
    rtsp::{WfdRtspSink, parse_rtsp},
    stream::{RtpStreamProcessor, rtp_payload},
};
use anyhow::Result;
use hyperclix_core::{
    CameraFeed,
    net::{self, NetBindTarget},
};
use std::{
    collections::VecDeque,
    io::{self, Read},
    net::{IpAddr, Ipv4Addr},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpStream, UdpSocket},
    sync::Notify,
    task::JoinHandle,
};

pub(crate) const DEFAULT_QUEUE_BYTES: usize = 1024 * 1024;
const RTP_RECV_BUF_BYTES: usize = 4 * 1024 * 1024;
const RTP_IDR_COOLDOWN: Duration = Duration::from_millis(1500);
const RTSP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Shared lock-free wakeup handle between WFD receiver and decoder recovery.
pub(crate) struct WfdControl {
    stopped: AtomicBool,
    stop_notify: Notify,
    keyframe_requested: AtomicBool,
    keyframe_wake: Notify,
    discontinuity_epoch: AtomicU64,
    last_idr_request: Mutex<Option<Instant>>,
}

impl WfdControl {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            stopped: AtomicBool::new(false),
            stop_notify: Notify::new(),
            keyframe_requested: AtomicBool::new(false),
            keyframe_wake: Notify::new(),
            discontinuity_epoch: AtomicU64::new(0),
            last_idr_request: Mutex::new(None),
        })
    }

    pub(crate) fn request_keyframe(&self) {
        *self
            .last_idr_request
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        self.keyframe_requested.store(true, Ordering::Release);
        self.keyframe_wake.notify_one();
    }

    pub(crate) fn request_recovery_keyframe(&self, reason: &str) -> bool {
        let mut last = self
            .last_idr_request
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|prev| prev.elapsed() < RTP_IDR_COOLDOWN) {
            return false;
        }
        *last = Some(Instant::now());
        drop(last);
        tracing::info!("requesting WFD video keyframe: {reason}");
        self.keyframe_requested.store(true, Ordering::Release);
        self.keyframe_wake.notify_one();
        true
    }

    pub(crate) fn note_discontinuity(&self, reason: &str) -> u64 {
        let epoch = self.discontinuity_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.request_recovery_keyframe(reason);
        epoch
    }

    pub(crate) fn discontinuity_epoch(&self) -> u64 {
        self.discontinuity_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.stop_notify.notify_waiters();
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    async fn wait_stopped(&self) {
        let notified = self.stop_notify.notified();
        if self.is_stopped() {
            return;
        }
        notified.await;
    }
}

struct QueueState {
    chunks: VecDeque<Vec<u8>>,
    front_offset: usize,
    buffered_bytes: usize,
    closed: bool,
}

struct ByteQueueInner {
    max_bytes: usize,
    state: Mutex<QueueState>,
    data_ready: Condvar,
}

impl ByteQueueInner {
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        drop(state);
        self.data_ready.notify_all();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueuePush {
    /// Chunk appended within capacity.
    Pushed,
    /// Queue exceeded capacity; stale queued bytes were cleared and only the newest chunk remains.
    DroppedStale(usize),
    /// Queue was closed by the consumer.
    Closed,
}

/// Non-blocking real-time producer half of the in-process WFD -> FFmpeg byte queue.
pub(crate) struct ByteQueueWriter {
    inner: Arc<ByteQueueInner>,
}

impl ByteQueueWriter {
    /// Append a chunk without ever blocking the caller. If appending would exceed `max_bytes`,
    /// clears stale backlog chunks and keeps only the newest chunk so real-time UDP reception
    /// never stalls on decoder backpressure.
    pub(crate) fn push(&self, chunk: Vec<u8>) -> QueuePush {
        if chunk.is_empty() {
            return QueuePush::Pushed;
        }
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return QueuePush::Closed;
        }
        let dropped = if state.buffered_bytes > 0
            && state.buffered_bytes.saturating_add(chunk.len()) > self.inner.max_bytes
        {
            let stale = state.buffered_bytes;
            state.chunks.clear();
            state.front_offset = 0;
            state.buffered_bytes = 0;
            Some(stale)
        } else {
            None
        };
        state.buffered_bytes = state.buffered_bytes.saturating_add(chunk.len());
        state.chunks.push_back(chunk);
        drop(state);
        self.inner.data_ready.notify_one();
        match dropped {
            Some(stale) => QueuePush::DroppedStale(stale),
            None => QueuePush::Pushed,
        }
    }

    pub(crate) fn close(&self) {
        self.inner.close();
    }
}

impl Drop for ByteQueueWriter {
    fn drop(&mut self) {
        self.close();
    }
}

/// Cloneable shutdown handle allowing the player to wake `ByteQueueReader` immediately on stop.
#[derive(Clone)]
pub(crate) struct ByteQueueCloser {
    inner: Arc<ByteQueueInner>,
}

impl ByteQueueCloser {
    pub(crate) fn close(&self) {
        self.inner.close();
    }
}

/// Blocking `io::Read` consumer half passed directly to FFmpeg `StreamIo::from_read`.
pub(crate) struct ByteQueueReader {
    inner: Arc<ByteQueueInner>,
}

impl ByteQueueReader {
    pub(crate) fn closer(&self) -> ByteQueueCloser {
        ByteQueueCloser {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(crate) fn close(&self) {
        self.inner.close();
    }
}

impl Drop for ByteQueueReader {
    fn drop(&mut self) {
        self.close();
    }
}

impl Read for ByteQueueReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(front) = state.chunks.front() {
                let avail = &front[state.front_offset..];
                let take = avail.len().min(out.len());
                out[..take].copy_from_slice(&avail[..take]);
                let finished = state.front_offset + take >= front.len();
                state.front_offset += take;
                state.buffered_bytes = state.buffered_bytes.saturating_sub(take);
                if finished {
                    state.chunks.pop_front();
                    state.front_offset = 0;
                }
                drop(state);
                return Ok(take);
            }
            if state.closed {
                return Ok(0);
            }
            state = self
                .inner
                .data_ready
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(crate) fn byte_queue(max_bytes: usize) -> (ByteQueueWriter, ByteQueueReader) {
    let inner = Arc::new(ByteQueueInner {
        max_bytes: max_bytes.max(1),
        state: Mutex::new(QueueState {
            chunks: VecDeque::new(),
            front_offset: 0,
            buffered_bytes: 0,
            closed: false,
        }),
        data_ready: Condvar::new(),
    });
    (
        ByteQueueWriter {
            inner: Arc::clone(&inner),
        },
        ByteQueueReader { inner },
    )
}

pub(crate) struct WfdEndpoint {
    pub(crate) local_ip: Ipv4Addr,
    pub(crate) bind_target: NetBindTarget,
    pub(crate) peer_ip: Ipv4Addr,
    pub(crate) port: u16,
    pub(crate) camera: Option<CameraFeed>,
}

pub(crate) struct WfdReceiver {
    control: Arc<WfdControl>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl WfdReceiver {
    pub(crate) async fn start(
        endpoint: WfdEndpoint,
        control: Arc<WfdControl>,
        writer: ByteQueueWriter,
        on_error: impl FnOnce(String) + Send + 'static,
    ) -> Result<Self> {
        let socket = net::connect_tcp_timeout(
            endpoint.local_ip,
            endpoint.peer_ip,
            endpoint.port,
            Some(&endpoint.bind_target),
            RTSP_CONNECT_TIMEOUT,
        )
        .await?;
        let (rtp, rtcp, _) = net::bind_udp_pair(
            endpoint.local_ip,
            Some(&endpoint.bind_target),
            false,
            Some(RTP_RECV_BUF_BYTES),
        )
        .await?;
        let task_control = Arc::clone(&control);
        let task = tokio::spawn(async move {
            let res = run_wfd_loop(
                socket,
                rtp,
                rtcp,
                endpoint.peer_ip,
                endpoint.camera,
                writer,
                Arc::clone(&task_control),
            )
            .await;
            if let Err(err) = res
                && !task_control.is_stopped()
            {
                on_error(format!("WFD receiver failed: {err:#}"));
            }
        });
        Ok(Self {
            control,
            task: Mutex::new(Some(task)),
        })
    }

    pub(crate) fn stop(&self) {
        self.control.stop();
    }

    pub(crate) async fn close(&self) {
        self.stop();
        let handle = self.task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

impl Drop for WfdReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_wfd_loop(
    mut socket: TcpStream,
    rtp: UdpSocket,
    rtcp: UdpSocket,
    peer: Ipv4Addr,
    camera: Option<CameraFeed>,
    writer: ByteQueueWriter,
    control: Arc<WfdControl>,
) -> Result<()> {
    let local_rtp = rtp.local_addr()?;
    let local_rtcp = rtcp.local_addr()?;
    let rtp_port = local_rtp.port();
    let rtcp_port = local_rtcp.port();
    let rtsp_port = socket.peer_addr()?.port();
    tracing::info!(%local_rtp, %local_rtcp, %peer, rtsp_port, "WFD RTSP connected");
    let url = format!("rtsp://{peer}:{rtsp_port}/wfd1.0/streamid=0");
    let mut rtsp = WfdRtspSink::media(rtp_port, rtcp_port, url, camera.as_ref());
    let mut rtp_proc = RtpStreamProcessor::new(camera.as_ref(), Arc::clone(&control), writer);
    let mut buffer = Vec::new();
    let mut tcp_buf = vec![0u8; 65536];
    let mut udp_buf = vec![0u8; 65536];
    let mut rtcp_buf = vec![0u8; 2048];
    let mut play_started_at: Option<tokio::time::Instant> = None;
    let mut no_rtp_warned = false;
    let mut wrong_rtp_peer_logged = false;
    let mut wrong_rtcp_peer_logged = false;

    let result = async {
        loop {
            if control.is_stopped() {
                break;
            }
            if rtsp.has_session() && control.keyframe_requested.swap(false, Ordering::AcqRel) {
                rtsp.send_idr_request(&mut socket).await?;
            }
            tokio::select! {
                biased;
                _ = control.wait_stopped() => break,
                packet = rtp.recv_from(&mut udp_buf) => {
                    let (n, sender) = match packet {
                        Ok(v) => v,
                        Err(err) => {
                            tracing::warn!("WFD RTP recv_from error (ignoring): {err}");
                            continue;
                        }
                    };
                    if sender.ip() != IpAddr::V4(peer) {
                        if !wrong_rtp_peer_logged {
                            wrong_rtp_peer_logged = true;
                            tracing::warn!(%sender, %peer, len = n, "ignoring WFD RTP packet from unexpected peer");
                        }
                        continue;
                    }
                    let payload = match rtp_payload(&udp_buf[..n]) {
                        Ok(p) => p,
                        Err(err) => {
                            tracing::warn!(len = n, "ignoring damaged WFD RTP packet: {err:#}");
                            continue;
                        }
                    };
                    if !rtp_proc.handle_packet(&udp_buf[..n], payload)? {
                        break;
                    }
                }
                _ = control.keyframe_wake.notified() => continue,
                n = socket.read(&mut tcp_buf) => {
                    let n = match n {
                        Ok(n) => n,
                        Err(err)
                            if rtsp.has_session()
                                && matches!(
                                    err.kind(),
                                    io::ErrorKind::ConnectionReset
                                        | io::ErrorKind::ConnectionAborted
                                        | io::ErrorKind::BrokenPipe
                                ) =>
                        {
                            tracing::info!(error = %err, "peer reset WFD RTSP session");
                            break;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    if n == 0 {
                        tracing::info!("peer closed WFD RTSP session");
                        break;
                    }
                    buffer.extend_from_slice(&tcp_buf[..n]);
                }
                packet = rtcp.recv_from(&mut rtcp_buf) => {
                    let (_, sender) = match packet {
                        Ok(v) => v,
                        Err(err) => {
                            tracing::warn!("WFD RTCP recv_from error (ignoring): {err}");
                            continue;
                        }
                    };
                    if sender.ip() != IpAddr::V4(peer) {
                        if !wrong_rtcp_peer_logged {
                            wrong_rtcp_peer_logged = true;
                            tracing::warn!(%sender, %peer, "ignoring WFD RTCP packet from unexpected peer");
                        }
                        continue;
                    }
                    let _ = rtcp.send_to(&[0x80, 201, 0, 1, 0x58, 0x43, 0x4c, 0x42], sender).await;
                }
                _ = async {
                    if let Some(started) = play_started_at {
                        tokio::time::sleep_until(started + Duration::from_secs(3)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if !no_rtp_warned && !rtp_proc.received_any() => {
                    no_rtp_warned = true;
                    tracing::warn!(%local_rtp, %peer, "no WFD RTP packets received 3s after PLAY");
                }
            }
            let mut teardown = false;
            while let Some(msg) = parse_rtsp(&mut buffer)? {
                let ctrl = Arc::clone(&control);
                let mut started_now = false;
                if rtsp
                    .handle(&mut socket, &msg, || {
                        ctrl.request_keyframe();
                        started_now = true;
                    })
                    .await?
                {
                    teardown = true;
                    break;
                }
                if started_now {
                    play_started_at = Some(tokio::time::Instant::now());
                }
            }
            if teardown {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        rtsp.teardown(&mut socket).await;
        let _ = socket.read(&mut tcp_buf).await;
    })
    .await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn byte_queue_drops_stale_backlog_without_blocking_and_wakes_on_close() {
        // 1. Within capacity, chunks transfer in order.
        let (writer, mut reader) = byte_queue(16);
        assert_eq!(writer.push(vec![1, 2, 3, 4, 5, 6]), QueuePush::Pushed);
        assert_eq!(writer.push(vec![7, 8, 9, 10]), QueuePush::Pushed);
        writer.close();
        let collected = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let mut buf = [0u8; 3];
            loop {
                let n = reader.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        })
        .await
        .unwrap();
        assert_eq!(collected, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);

        // 2. Overflow drops stale backlog immediately without blocking and retains only newest.
        let (writer, mut reader) = byte_queue(8);
        assert_eq!(writer.push(vec![1, 2, 3, 4, 5, 6]), QueuePush::Pushed);
        assert_eq!(writer.push(vec![7, 8, 9, 10]), QueuePush::DroppedStale(6));
        writer.close();
        let collected = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).unwrap();
            out
        })
        .await
        .unwrap();
        assert_eq!(collected, vec![7, 8, 9, 10]);
    }

    #[tokio::test]
    async fn byte_queue_wakes_blocked_reader_and_reports_closed_writer() {
        // 1. Reader blocked on empty queue wakes immediately on ByteQueueCloser::close().
        let (_writer, mut reader) = byte_queue(16);
        let closer = reader.closer();
        let read_task = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 8];
            reader.read(&mut buf).unwrap()
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        closer.close();
        let n = tokio::time::timeout(Duration::from_secs(1), read_task)
            .await
            .expect("blocked reader must wake on close")
            .unwrap();
        assert_eq!(n, 0);

        // 2. Writer immediately reports Closed once reader closes.
        let (writer, reader) = byte_queue(4);
        assert_eq!(writer.push(vec![1, 2, 3, 4]), QueuePush::Pushed);
        reader.close();
        assert_eq!(writer.push(vec![5, 6, 7, 8]), QueuePush::Closed);
    }

    #[tokio::test]
    async fn wfd_loopback_rtsp_handshake_delivers_ts_to_byte_queue() {
        use tokio::io::AsyncWriteExt;

        let listener = net::bind_tcp_listener(Ipv4Addr::LOCALHOST, 0, None)
            .expect("bind loopback WFD mock server");
        let port = listener.local_addr().unwrap().port();
        let (writer, mut reader) = byte_queue(DEFAULT_QUEUE_BYTES);
        let closer = reader.closer();
        let control = WfdControl::new();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            rtsp::send(
                &mut sock,
                "OPTIONS * RTSP/1.0",
                &[("CSeq", "1".into()), ("Require", "org.wfa.wfd1.0".into())],
                "",
            )
            .await
            .unwrap();
            let mut client_rtp_port = 0u16;
            let mut m3_sent = false;
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                while let Some(msg) = parse_rtsp(&mut buf).unwrap() {
                    let cseq = msg.headers.get("cseq").cloned().unwrap_or_default();
                    if msg.start.starts_with("OPTIONS") {
                        rtsp::send_ok(
                            &mut sock,
                            cseq,
                            &[("Public", "org.wfa.wfd1.0, SETUP, PLAY, TEARDOWN".into())],
                            "",
                        )
                        .await
                        .unwrap();
                        if !m3_sent {
                            m3_sent = true;
                            rtsp::send(
                                &mut sock,
                                "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0",
                                &[("CSeq", "2".into())],
                                "wfd_client_rtp_ports\r\n",
                            )
                            .await
                            .unwrap();
                        }
                    } else if msg.start.starts_with("RTSP/1.0 200")
                        && msg.body.contains("wfd_client_rtp_ports:")
                    {
                        for line in msg.body.lines() {
                            if let Some(rest) = line.strip_prefix("wfd_client_rtp_ports:") {
                                client_rtp_port =
                                    rest.split_whitespace().nth(1).unwrap().parse().unwrap();
                            }
                        }
                        rtsp::send(
                            &mut sock,
                            "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0",
                            &[("CSeq", "3".into())],
                            "wfd_trigger_method: SETUP\r\n",
                        )
                        .await
                        .unwrap();
                    } else if msg.start.starts_with("SETUP") {
                        rtsp::send_ok(&mut sock, cseq, &[("Session", "42".into())], "")
                            .await
                            .unwrap();
                    } else if msg.start.starts_with("PLAY") {
                        rtsp::send_ok(&mut sock, cseq, &[("Session", "42".into())], "")
                            .await
                            .unwrap();
                        let udp = net::bind_udp(Ipv4Addr::LOCALHOST, 0, None).await.unwrap();
                        let mut rtp = vec![0u8; 12 + 188];
                        rtp[0] = 0x80;
                        rtp[1] = 33;
                        rtp[3] = 1;
                        rtp[12] = 0x47;
                        rtp[13] = 0x1f;
                        rtp[14] = 0xff;
                        udp.send_to(&rtp, (Ipv4Addr::LOCALHOST, client_rtp_port))
                            .await
                            .unwrap();
                    } else if msg.start.starts_with("TEARDOWN") {
                        let _ = rtsp::send_ok(&mut sock, cseq, &[], "").await;
                        let _ = sock.shutdown().await;
                        return;
                    }
                }
            }
        });

        let receiver = WfdReceiver::start(
            WfdEndpoint {
                local_ip: Ipv4Addr::LOCALHOST,
                bind_target: NetBindTarget::default(),
                peer_ip: Ipv4Addr::LOCALHOST,
                port,
                camera: None,
            },
            control,
            writer,
            |err| panic!("unexpected WFD error: {err}"),
        )
        .await
        .unwrap();

        let ts_bytes = tokio::task::spawn_blocking(move || {
            let mut out = vec![0u8; 188];
            let mut got = 0;
            while got < out.len() {
                let n = reader.read(&mut out[got..]).unwrap();
                assert!(n > 0);
                got += n;
            }
            out
        })
        .await
        .unwrap();
        assert_eq!(ts_bytes[0], 0x47);
        assert_eq!(ts_bytes[1], 0x1f);
        assert_eq!(ts_bytes[2], 0xff);

        closer.close();
        receiver.close().await;
        server.await.unwrap();
    }
}
