//! MiExpress multi-lane encrypted TCP inbound file receiver with safe deduplication.
use super::{
    FileInfo, MiShare, TransferCtx, TransferEvent, TransferSummary, TransferredFile, batch_subdir,
    express::{CtrlEvent, ExpressControl, REPLY_TIMEOUT, SETUP_TIMEOUT},
    file_info_from_wire,
};
use crate::{
    features::safe_filename,
    net,
    session::{Channel, ChannelEvent},
};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::{
    messages::{
        express::{self, FileChunk},
        mishare::{self, FileSendRequestBody, TAG_COMPLETE, TAG_REQUEST},
    },
    service,
};
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _, SeekFrom},
    net::TcpStream,
    sync::{broadcast, mpsc},
    task::JoinSet,
    time::{Instant, timeout},
};
use uuid::Uuid;

const LANES: u8 = 8;
const MAX_TCP_BODY: usize = 16 * 1024 * 1024;

impl MiShare {
    pub(super) async fn receive_express(
        &self,
        dest: PathBuf,
        flat: bool,
        ctx: &TransferCtx,
    ) -> Result<TransferSummary> {
        ctx.emit(TransferEvent::WaitingForIncoming);
        let channel = tokio::select! {
            r = self.session.accept_any_channel(&[service::PC_MISHARE_TRANSFER, service::MISHARE_TRANSFER]) => r?,
            _ = ctx.cancelled() => bail!("file receive cancelled"),
        };
        tracing::debug!("MiShare control accepted");
        let res = run_receive(&channel, dest, flat, ctx).await;
        channel.close();
        res
    }
}

pub(super) async fn run_receive(
    channel: &Channel,
    dest: PathBuf,
    flat: bool,
    ctx: &TransferCtx,
) -> Result<TransferSummary> {
    let mut ctrl = ExpressControl::new(channel.clone());
    let mut lanes = InboundLanes::start(channel, ctx).await?;
    tracing::debug!("MiShare lanes ready");
    let offer = ctrl.wait_tag(TAG_REQUEST, ctx).await?;
    let req = FileSendRequestBody::decode(offer.body())?;
    let req_id = req.request_id();
    let files: Vec<FileInfo> = req.files.into_iter().map(file_info_from_wire).collect();
    let res = receive_batch(&mut ctrl, &mut lanes, &dest, flat, req_id, &files, ctx).await;
    if res.is_err() {
        ctrl.cancel(req_id).await;
    }
    res
}

async fn receive_batch(
    ctrl: &mut ExpressControl,
    lanes: &mut InboundLanes,
    dest: &Path,
    flat: bool,
    req_id: i32,
    manifest: &[FileInfo],
    ctx: &TransferCtx,
) -> Result<TransferSummary> {
    let count = manifest.len();
    ensure!(count > 0, "empty file transfer manifest");
    let total = manifest
        .iter()
        .try_fold(0u64, |acc, f| acc.checked_add(f.size))
        .context("manifest total size overflow")?;
    let mut pending: BTreeMap<&str, &FileInfo> =
        manifest.iter().map(|f| (f.id.as_str(), f)).collect();
    ensure!(pending.len() == count, "duplicate file IDs in manifest");

    fs::create_dir_all(dest).await?;
    let dir = if flat {
        dest.to_path_buf()
    } else {
        let sub = batch_subdir(dest)?;
        fs::create_dir(&sub).await?;
        sub
    };
    let mut transferred = 0u64;
    let mut received = Vec::with_capacity(count);
    let outcome: Result<()> = async {
        ctx.emit(TransferEvent::Offer {
            files: manifest.to_vec(),
        });
        ctrl.send_bytes(&mishare::request_response(req_id)).await?;
        while !pending.is_empty() {
            let CtrlEvent::StreamSend { id, length, tag } =
                ctrl.next(ctx, Instant::now() + REPLY_TIMEOUT).await?
            else {
                bail!("expected Express StreamSend");
            };
            let info = pending
                .remove(tag.as_str())
                .context("stream ID not in manifest")?;
            ensure!(
                length == -1 || u64::try_from(length).ok() == Some(info.size),
                "stream length mismatches manifest"
            );
            let name = safe_filename(&info.name, "file");
            let tmp = dir.join(format!(".{}.partial", Uuid::new_v4().simple()));
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .await?;
            let mut writer = ChunkWriter {
                file,
                id,
                size: info.size,
                written: 0,
                eof: false,
                ranges: BTreeMap::new(),
            };
            let file_res = async {
                ctrl.begin_receive(id).await?;
                let mut last_tick = Instant::now();
                while !writer.done() {
                    let chunk = tokio::select! {
                        c = lanes.rx.recv() => c.context("Express TCP receiver ended")??,
                        ev = ctrl.next(ctx, Instant::now() + REPLY_TIMEOUT) => {
                            let _ = ev?;
                            bail!("unexpected control frame during file stream");
                        }
                    };
                    transferred += writer.write(chunk).await?;
                    if last_tick.elapsed() >= Duration::from_millis(80) || writer.done() {
                        ctx.emit(TransferEvent::Progress {
                            filename: info.name.clone(),
                            transferred,
                            total,
                            file_index: received.len() + 1,
                            file_count: count,
                        });
                        last_tick = Instant::now();
                    }
                }
                writer.file.flush().await?;
                drop(writer);
                verify_sha256(&tmp, &info.hash).await?;
                let final_path = finalize_unique(&dir, &tmp, &name).await?;
                ctrl.end_receive(id).await?;
                Ok::<PathBuf, anyhow::Error>(final_path)
            }
            .await;
            let path = match file_res {
                Ok(p) => p,
                Err(err) => {
                    let _ = fs::remove_file(&tmp).await;
                    return Err(err);
                }
            };
            let tf = TransferredFile {
                info: info.clone(),
                path,
            };
            ctx.emit(TransferEvent::FileComplete(tf.clone()));
            received.push(tf);
        }
        ctrl.wait_tag(TAG_COMPLETE, ctx).await?;
        ctrl.send_bytes(&mishare::complete_response(req_id)).await?;
        ctrl.wait_peer_close(Duration::from_secs(2)).await;
        Ok(())
    }
    .await;
    if let Err(err) = outcome {
        if !flat && received.is_empty() {
            let _ = fs::remove_dir(&dir).await;
        }
        return Err(err);
    }
    Ok(TransferSummary {
        files: received,
        bytes: transferred,
    })
}

async fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    if expected.is_empty() {
        return Ok(());
    }
    let expected = expected.trim();
    ensure!(
        expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid SHA-256 digest in transfer manifest"
    );
    let mut file = File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    ensure!(
        actual.eq_ignore_ascii_case(expected),
        "MiShare file digest mismatch"
    );
    Ok(())
}

struct ChunkWriter {
    file: File,
    id: i32,
    size: u64,
    written: u64,
    eof: bool,
    ranges: BTreeMap<u64, u64>,
}

impl ChunkWriter {
    fn done(&self) -> bool {
        self.eof && self.written == self.size
    }

    async fn write(&mut self, chunk: FileChunk) -> Result<u64> {
        ensure!(chunk.id == self.id, "Express chunk stream ID mismatch");
        let n = chunk.data.len() as u64;
        if n == 0 {
            ensure!(chunk.offset == self.size, "Express EOF offset mismatch");
            self.eof = true;
            return Ok(0);
        }
        let end = chunk
            .offset
            .checked_add(n)
            .context("chunk offset overflow")?;
        ensure!(end <= self.size, "chunk exceeds declared size");
        self.insert_range(chunk.offset, end)?;
        self.file.seek(SeekFrom::Start(chunk.offset)).await?;
        self.file.write_all(&chunk.data).await?;
        self.written += n;
        Ok(n)
    }

    fn insert_range(&mut self, mut start: u64, mut end: u64) -> Result<()> {
        if let Some((&prev, &stop)) = self.ranges.range(..=start).next_back() {
            ensure!(stop <= start, "overlapping Express chunks");
            if stop == start {
                self.ranges.remove(&prev);
                start = prev;
            }
        }
        if let Some((&next, &stop)) = self.ranges.range(start..).next() {
            ensure!(end <= next, "overlapping Express chunks");
            if end == next {
                self.ranges.remove(&next);
                end = stop;
            }
        }
        self.ranges.insert(start, end);
        Ok(())
    }
}

async fn finalize_unique(dir: &Path, tmp: &Path, name: &str) -> Result<PathBuf> {
    let p = Path::new(name);
    let (stem, ext) = match (
        p.file_stem().and_then(|s| s.to_str()),
        p.extension().and_then(|s| s.to_str()),
    ) {
        (Some(s), Some(e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (name, None),
    };
    for i in 0..10_000u32 {
        let candidate = if i == 0 {
            dir.join(name)
        } else if let Some(ext) = ext {
            dir.join(format!("{stem} ({i}).{ext}"))
        } else {
            dir.join(format!("{stem} ({i})"))
        };
        match fs::hard_link(tmp, &candidate).await {
            Ok(()) => {
                let _ = fs::remove_file(tmp).await;
                return Ok(candidate);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                ) =>
            {
                if fs::try_exists(&candidate).await.unwrap_or(true) {
                    continue;
                }
                fs::rename(tmp, &candidate).await?;
                return Ok(candidate);
            }
            Err(e) => return Err(e.into()),
        }
    }
    bail!("too many duplicate files named `{name}`")
}

struct InboundLanes {
    rx: mpsc::Receiver<Result<FileChunk>>,
    _tasks: JoinSet<()>,
}

impl InboundLanes {
    async fn start(channel: &Channel, ctx: &TransferCtx) -> Result<Self> {
        ensure!(!channel.is_closed(), "Express control channel closed");
        let mut evs = channel.subscribe();
        let listener = net::bind_tcp_listener(channel.local_ip(), 0, Some(channel.bind_target()))?;
        let key = rand::random::<[u8; 16]>();
        let port = listener.local_addr()?.port();
        channel.send(&express::handshake(port, LANES, &key)).await?;
        tracing::debug!("MiShare handshake queued");
        let (tx, rx) = mpsc::channel(usize::from(LANES));
        let mut tasks = JoinSet::new();
        let accept_all = async {
            while tasks.len() < usize::from(LANES) {
                let (stream, remote) = listener.accept().await?;
                if remote.ip() != IpAddr::V4(channel.peer_ip()) {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let tx = tx.clone();
                tasks.spawn(async move {
                    if let Err(err) = read_lane(stream, &key, &tx).await {
                        let _ = tx.send(Err(err)).await;
                    }
                });
            }
            Ok::<_, io::Error>(())
        };
        tokio::select! {
            _ = ctx.cancelled() => bail!("file transfer cancelled"),
            r = wait_closed(&mut evs) => bail!("Express control closed during TCP setup: {r}"),
            r = timeout(SETUP_TIMEOUT, accept_all) => r.context("timed out waiting for Express TCP lanes")??,
        }
        Ok(Self { rx, _tasks: tasks })
    }
}

async fn wait_closed(rx: &mut broadcast::Receiver<ChannelEvent>) -> String {
    loop {
        match rx.recv().await {
            Ok(ChannelEvent::Closed(r)) => return r,
            Err(broadcast::error::RecvError::Closed) => return "channel dropped".into(),
            _ => {}
        }
    }
}

async fn read_lane(
    mut stream: TcpStream,
    key: &[u8; 16],
    tx: &mpsc::Sender<Result<FileChunk>>,
) -> Result<()> {
    let mut hdr = [0u8; 10];
    while stream.read(&mut hdr[..1]).await? != 0 {
        stream.read_exact(&mut hdr[1..]).await?;
        let len = u32::from_be_bytes(hdr[6..].try_into()?) as usize;
        ensure!(
            (30..=MAX_TCP_BODY).contains(&len),
            "invalid Express TCP packet length"
        );
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await?;
        let chunk = express::decode_tcp(key, &body)?;
        if tx.send(Ok(chunk)).await.is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn finalize_unique_avoids_overwriting() {
        let dir = std::env::temp_dir().join(format!("hc-mishare-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).await.unwrap();
        let mk = |n: &str, b: &[u8]| {
            let p = dir.join(n);
            std::fs::write(&p, b).unwrap();
            p
        };
        let a = finalize_unique(&dir, &mk(".a", b"1"), "img.png")
            .await
            .unwrap();
        let b = finalize_unique(&dir, &mk(".b", b"2"), "img.png")
            .await
            .unwrap();
        assert_eq!(a.file_name().unwrap(), "img.png");
        assert_eq!(b.file_name().unwrap(), "img (1).png");
        let _ = fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn digest_follows_file_order_even_when_eof_arrives_early() -> Result<()> {
        let path = std::env::temp_dir().join(format!("hc-mishare-{}", Uuid::new_v4().simple()));
        let mut writer = ChunkWriter {
            file: File::create_new(&path).await?,
            id: 1,
            size: 6,
            written: 0,
            eof: false,
            ranges: BTreeMap::new(),
        };
        for (offset, data) in [(3, b"def".as_slice()), (6, b""), (0, b"abc")] {
            writer
                .write(FileChunk {
                    id: 1,
                    offset,
                    data: data.to_vec(),
                })
                .await?;
        }
        assert!(writer.done());
        writer.file.flush().await?;
        drop(writer);
        verify_sha256(&path, &hex::encode(Sha256::digest(b"abcdef"))).await?;
        fs::remove_file(path).await?;
        Ok(())
    }

    #[tokio::test]
    async fn digest_accepts_empty_files_and_unknown_manifest_hash() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("hc-mishare-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).await?;
        let path = dir.join("empty");
        fs::write(&path, []).await?;
        assert!(
            verify_sha256(&path, &hex::encode(Sha256::digest([])))
                .await
                .is_ok()
        );
        verify_sha256(&path, "").await?;
        fs::remove_dir_all(dir).await?;
        Ok(())
    }
}
