//! MiExpress control framing and multi-lane encrypted TCP outbound file sender.
use super::{
    MiShare, OutgoingBatch, TransferCtx, TransferEvent, TransferSummary, TransferredFile,
    prepare_outgoing,
};
use crate::{
    net,
    session::{Channel, ChannelEvent},
};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::{
    messages::{
        express,
        mishare::{
            self, FileSendEnvelope, FileSendRequestResponseBody, TAG_CANCEL, TAG_CANCEL_RESPONSE,
            TAG_COMPLETE_RESPONSE, TAG_REQUEST_RESPONSE,
        },
    },
    service,
};
use prost::Message as _;
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    sync::broadcast,
    time::Instant,
};

pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK_SIZE: usize = 64 * 1024;
const MAX_CTRL_BYTES: usize = 16 * 1024 * 1024;

impl MiShare {
    pub(super) async fn send_express(
        &self,
        paths: Vec<PathBuf>,
        ctx: &TransferCtx,
    ) -> Result<TransferSummary> {
        let batch = prepare_outgoing(paths, &self.device_name, ctx).await?;
        ctx.emit(TransferEvent::WaitingForPhone);
        let init = express::initial_link();
        let channel = tokio::select! {
            biased;
            _ = ctx.cancelled() => bail!("file transfer cancelled"),
            r = self.session.open_channel(service::MISHARE_TRANSFER, service::TRUST_MISHARE, &init) => r?,
        };
        if let Err(err) = ctx.check_cancel() {
            channel.close();
            return Err(err);
        }
        let mut ctrl = ExpressControl::new(channel.clone());
        let res = async {
            let mut lanes = ctrl.connect_lanes(ctx).await?;
            send_batch(&mut ctrl, &mut lanes, batch, ctx).await
        }
        .await;
        channel.close();
        res
    }
}

async fn send_batch(
    ctrl: &mut ExpressControl,
    lanes: &mut TcpLanes,
    batch: OutgoingBatch,
    ctx: &TransferCtx,
) -> Result<TransferSummary> {
    let req_id = batch.request_id;
    let res = async {
        ctx.emit(TransferEvent::Offer {
            files: batch.files.iter().map(|(i, _)| i.clone()).collect(),
        });
        ctrl.send_bytes(&batch.offer_bytes).await?;
        let reply = ctrl.wait_tag(TAG_REQUEST_RESPONSE, ctx).await?;
        let resp = FileSendRequestResponseBody::decode(reply.body())?;
        ensure!(
            resp.request_id() == 0 || resp.request_id() == req_id,
            "peer replied to mismatched transfer request"
        );
        ensure!(
            resp.reject_reason() == 0,
            "peer rejected file transfer ({})",
            resp.reject_reason()
        );
        let total: u64 = batch.files.iter().map(|(i, _)| i.size).sum();
        let count = batch.files.len();
        let mut done = Vec::with_capacity(count);
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut transferred = 0u64;
        for (idx, (info, path)) in batch.files.into_iter().enumerate() {
            ctx.check_cancel()?;
            let id = i32::try_from(idx + 1)?;
            let length = i64::try_from(info.size).context("file exceeds Express size limit")?;
            let mut f = tokio::fs::File::open(&path)
                .await
                .with_context(|| format!("open {}", path.display()))?;
            ctrl.send_stream(id, length, &info.name, &info.id).await?;
            let parallel = ctrl.wait_stream_begin(id, ctx).await?;
            let mut offset = 0i64;
            let mut last_tick = Instant::now();
            while offset < length {
                ctx.check_cancel()?;
                let want = (length - offset).min(buf.len() as i64) as usize;
                let n = f.read(&mut buf[..want]).await?;
                ensure!(n != 0, "file truncated during transfer: {}", info.name);
                lanes.send(parallel, id, offset, &buf[..n], ctx).await?;
                offset += n as i64;
                transferred += n as u64;
                if last_tick.elapsed() >= Duration::from_millis(80) || offset == length {
                    ctx.emit(TransferEvent::Progress {
                        filename: info.name.clone(),
                        transferred,
                        total,
                        file_index: idx + 1,
                        file_count: count,
                    });
                    last_tick = Instant::now();
                }
            }
            lanes.send(parallel, id, offset, &[], ctx).await?;
            ctrl.wait_stream_end(id, ctx).await?;
            let tf = TransferredFile { info, path };
            ctx.emit(TransferEvent::FileComplete(tf.clone()));
            done.push(tf);
        }
        ctrl.send_bytes(&mishare::complete_request(req_id, None))
            .await?;
        ctrl.wait_tag(TAG_COMPLETE_RESPONSE, ctx).await?;
        Ok(TransferSummary {
            files: done,
            bytes: transferred,
        })
    }
    .await;
    if res.is_err() {
        ctrl.cancel(req_id).await;
    }
    res
}

pub(super) enum CtrlEvent {
    Handshake { port: u16, lanes: u8, key: [u8; 16] },
    Message(FileSendEnvelope),
    StreamSend { id: i32, length: i64, tag: String },
    StreamBegin { id: i32, mode: i32 },
    StreamEnd { id: i32, result: i32 },
}

pub(super) struct ExpressControl {
    channel: Channel,
    incoming: broadcast::Receiver<ChannelEvent>,
    serial: i32,
    partial: Option<(i32, Vec<u8>)>,
}

impl ExpressControl {
    pub(super) fn new(channel: Channel) -> Self {
        Self {
            incoming: channel.subscribe(),
            channel,
            serial: 0,
            partial: None,
        }
    }

    fn next_serial(&mut self) -> i32 {
        let s = self.serial;
        self.serial = self.serial.wrapping_add(1);
        s
    }

    pub(super) async fn send_bytes(&mut self, data: &[u8]) -> Result<()> {
        let s = self.next_serial();
        self.channel.send(&express::bytes(s, data)).await
    }

    async fn send_stream(&mut self, id: i32, len: i64, name: &str, tag: &str) -> Result<()> {
        let s = self.next_serial();
        self.channel
            .send(&express::stream_send(s, id, len, name, tag))
            .await
    }

    pub(super) async fn begin_receive(&mut self, id: i32) -> Result<()> {
        let s = self.next_serial();
        self.channel.send(&express::stream_begin(s, id, 2)).await
    }

    pub(super) async fn end_receive(&mut self, id: i32) -> Result<()> {
        let s = self.next_serial();
        self.channel.send(&express::stream_end(s, id)).await
    }

    pub(super) async fn cancel(&mut self, req_id: i32) {
        // send_bytes only enqueues. Keep the SDK loop alive for delivery, just
        // as for the final completion reply, within the cancellation deadline.
        let deadline = Instant::now() + Duration::from_secs(1);
        let cancel = mishare::cancel_request(req_id);
        if let Ok(Ok(())) = tokio::time::timeout_at(deadline, self.send_bytes(&cancel)).await {
            self.wait_peer_close(deadline.saturating_duration_since(Instant::now()))
                .await;
        }
    }

    pub(super) async fn wait_peer_close(&mut self, wait: Duration) {
        let _ = tokio::time::timeout(wait, async {
            loop {
                match self.incoming.recv().await {
                    Ok(ChannelEvent::Closed(_)) | Err(broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        })
        .await;
    }

    async fn connect_lanes(&mut self, ctx: &TransferCtx) -> Result<TcpLanes> {
        let CtrlEvent::Handshake { port, lanes, key } =
            self.next(ctx, Instant::now() + SETUP_TIMEOUT).await?
        else {
            bail!("expected MiExpress TCP handshake");
        };
        let sockets = tokio::select! {
            _ = ctx.cancelled() => bail!("file transfer cancelled"),
            r = tokio::time::timeout(SETUP_TIMEOUT, async {
                let mut out = Vec::with_capacity(lanes.into());
                for _ in 0..lanes {
                    let s = net::connect_tcp(self.channel.local_ip(), self.channel.peer_ip(), port, Some(self.channel.bind_target())).await?;
                    s.set_nodelay(true)?;
                    out.push(s);
                }
                Ok::<_, std::io::Error>(out)
            }) => r.context("MiExpress TCP connect timed out")??,
        };
        Ok(TcpLanes {
            key,
            sockets,
            next: 0,
        })
    }

    pub(super) async fn wait_tag(
        &mut self,
        tag: u64,
        ctx: &TransferCtx,
    ) -> Result<FileSendEnvelope> {
        let dl = Instant::now() + REPLY_TIMEOUT;
        loop {
            if let CtrlEvent::Message(msg) = self.next(ctx, dl).await? {
                ensure!(
                    msg.tag() as u64 == tag,
                    "unexpected MiShare tag {}, expected {tag}",
                    msg.tag()
                );
                return Ok(msg);
            }
        }
    }

    async fn wait_stream_begin(&mut self, stream: i32, ctx: &TransferCtx) -> Result<bool> {
        let dl = Instant::now() + REPLY_TIMEOUT;
        loop {
            match self.next(ctx, dl).await? {
                CtrlEvent::StreamBegin { id, mode } if id == stream => match mode {
                    1 => return Ok(false),
                    2 => return Ok(true),
                    _ => bail!("unsupported Express stream mode {mode}"),
                },
                CtrlEvent::StreamEnd { id, result } if id == stream => {
                    bail!("peer ended stream {id} early ({result})");
                }
                _ => {}
            }
        }
    }

    async fn wait_stream_end(&mut self, stream: i32, ctx: &TransferCtx) -> Result<()> {
        let dl = Instant::now() + REPLY_TIMEOUT;
        loop {
            if let CtrlEvent::StreamEnd { id, result } = self.next(ctx, dl).await?
                && id == stream
            {
                ensure!(result == 1, "peer stream {id} failed ({result})");
                return Ok(());
            }
        }
    }

    pub(super) async fn next(&mut self, ctx: &TransferCtx, dl: Instant) -> Result<CtrlEvent> {
        loop {
            let bytes = tokio::select! {
                ev = self.incoming.recv() => match ev? {
                    ChannelEvent::Data(b) => b,
                    ChannelEvent::Closed(r) => bail!("Express control channel closed: {r}"),
                },
                _ = ctx.cancelled() => bail!("file transfer cancelled"),
                _ = tokio::time::sleep_until(dl) => bail!("Express control reply timed out"),
            };
            match express::Event::decode(&bytes)? {
                express::Event::Handshake { port, lanes, key } => {
                    return Ok(CtrlEvent::Handshake { port, lanes, key });
                }
                express::Event::StreamBegin { id, mode } => {
                    return Ok(CtrlEvent::StreamBegin { id, mode });
                }
                express::Event::StreamSend { id, length, tag } => {
                    return Ok(CtrlEvent::StreamSend {
                        id,
                        length,
                        tag: tag.to_owned(),
                    });
                }
                express::Event::StreamEnd { id, result } => {
                    return Ok(CtrlEvent::StreamEnd { id, result });
                }
                express::Event::Streamlet { .. } => {
                    bail!("unexpected streamlet on control channel")
                }
                express::Event::Other(_) => {}
                express::Event::Bytes {
                    serial,
                    data,
                    finished,
                } => {
                    let mut buf = match self.partial.take() {
                        Some((prev, b)) if prev == serial => b,
                        _ => Vec::new(),
                    };
                    ensure!(
                        buf.len() + data.len() <= MAX_CTRL_BYTES,
                        "Express control message too large"
                    );
                    buf.extend_from_slice(data);
                    if finished {
                        let msg = FileSendEnvelope::decode(buf.as_slice())?;
                        ensure!(
                            !matches!(msg.tag() as u64, TAG_CANCEL | TAG_CANCEL_RESPONSE),
                            "peer cancelled transfer"
                        );
                        return Ok(CtrlEvent::Message(msg));
                    }
                    self.partial = Some((serial, buf));
                }
            }
        }
    }
}

struct TcpLanes {
    key: [u8; 16],
    sockets: Vec<TcpStream>,
    next: usize,
}

impl TcpLanes {
    async fn send(
        &mut self,
        parallel: bool,
        id: i32,
        offset: i64,
        data: &[u8],
        ctx: &TransferCtx,
    ) -> Result<()> {
        let pkt = express::tcp_packet(&self.key, id, offset, data)?;
        let idx = if parallel {
            let i = self.next;
            self.next = (i + 1) % self.sockets.len();
            i
        } else {
            0
        };
        tokio::select! {
            _ = ctx.cancelled() => bail!("file transfer cancelled"),
            r = tokio::time::timeout(SETUP_TIMEOUT, self.sockets[idx].write_all(&pkt)) => {
                r.context("Express TCP write timed out")??;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        features::mishare::{TransferDirection, receive::run_receive},
        session::{channel::loopback_pair, tests::ready_lan_pair},
    };
    use tokio::fs;

    #[tokio::test]
    async fn encrypted_batch_round_trip_over_multiple_lanes() -> Result<()> {
        let (session, _peer) = ready_lan_pair().await;
        let share = MiShare::new(session.clone(), "test");
        let dir = std::env::temp_dir().join(format!("hc-transfer-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).await?;
        let result = tokio::time::timeout(Duration::from_secs(8), async {
            let data = (0..CHUNK_SIZE * 10 + 17)
                .map(|i| (i / CHUNK_SIZE) as u8)
                .collect::<Vec<_>>();
            let source = dir.join("batch.bin");
            let empty = dir.join("empty.txt");
            fs::write(&source, &data).await?;
            fs::write(&empty, []).await?;
            let (client, server) = loopback_pair().await?;
            let mut ctrl = ExpressControl::new(client);
            let dest = dir.join("received");
            let receive = share.spawn(TransferDirection::Receive, move |ctx| async move {
                run_receive(&server, dest, false, &ctx).await
            });
            let send = share.spawn(TransferDirection::Send, move |ctx| async move {
                let batch = prepare_outgoing(vec![source, empty], "test", &ctx).await?;
                let mut lanes = ctrl.connect_lanes(&ctx).await?;
                send_batch(&mut ctrl, &mut lanes, batch, &ctx).await
            });
            let (sent, got) = tokio::try_join!(send.wait(), receive.wait())?;
            assert_eq!(sent.bytes, data.len() as u64);
            assert_eq!(got.bytes, sent.bytes);
            assert_eq!(got.files.len(), 2);
            assert!(fs::read(&got.files[0].path).await? == data);
            assert!(fs::read(&got.files[1].path).await?.is_empty());
            Ok::<_, anyhow::Error>(())
        })
        .await;
        session.close().await?;
        fs::remove_dir_all(dir).await?;
        result?
    }

    #[tokio::test]
    async fn equal_length_source_replacement_fails_on_both_peers_before_publish() -> Result<()> {
        let (session, _peer) = ready_lan_pair().await;
        let share = MiShare::new(session.clone(), "test");
        let dir = std::env::temp_dir().join(format!("hc-transfer-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).await?;
        let source = dir.join("changed.bin");
        fs::write(&source, b"before").await?;
        let dest = dir.join("received");
        let (client, server) = loopback_pair().await?;
        let mut ctrl = ExpressControl::new(client);
        let output = dest.clone();
        let receive = share.spawn(TransferDirection::Receive, move |ctx| async move {
            run_receive(&server, output, false, &ctx).await
        });
        let send = share.spawn(TransferDirection::Send, move |ctx| async move {
            let batch = prepare_outgoing(vec![source.clone()], "test", &ctx).await?;
            fs::write(source, b"change").await?;
            let mut lanes = ctrl.connect_lanes(&ctx).await?;
            send_batch(&mut ctrl, &mut lanes, batch, &ctx).await
        });
        let results = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(send.wait(), receive.wait())
        })
        .await;
        session.close().await?;
        let published = fs::read_dir(&dest).await?.next_entry().await?.is_some();
        fs::remove_dir_all(dir).await?;
        let (sent, received) = results?;
        assert!(received.is_err_and(|e| e.to_string().contains("digest mismatch")));
        assert!(sent.is_err_and(|e| e.to_string().contains("peer cancelled transfer")));
        assert!(!published);
        Ok(())
    }
}
