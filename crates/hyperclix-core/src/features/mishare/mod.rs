//! Flat MiShare Express file send & receive emitting directly to `CoreEvent`.
mod express;
mod receive;

use crate::{
    features::guess_mime,
    session::{CoreEvent, Session},
    transport::link::LinkKind,
};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::messages::mishare::{WireFileInfo, request_envelope};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncReadExt as _, sync::watch};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferDirection {
    Send,
    Receive,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    pub id: String,
    pub hash: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferredFile {
    pub info: FileInfo,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferSummary {
    pub files: Vec<TransferredFile>,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub enum TransferEvent {
    Preparing,
    WaitingForIncoming,
    WaitingForPhone,
    Offer {
        files: Vec<FileInfo>,
    },
    Progress {
        filename: String,
        transferred: u64,
        total: u64,
        file_index: usize,
        file_count: usize,
    },
    FileComplete(TransferredFile),
    Complete(TransferSummary),
    Cancelled,
    Failed {
        message: String,
    },
}

/// Handle to a running MiShare send or receive task.
#[derive(Clone)]
pub struct TransferTask {
    id: String,
    state: watch::Receiver<TransferEvent>,
    cancel: watch::Sender<bool>,
}

impl TransferTask {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn state(&self) -> TransferEvent {
        self.state.borrow().clone()
    }
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    pub async fn wait(&self) -> Result<TransferSummary> {
        let mut rx = self.state.clone();
        loop {
            match rx.borrow().clone() {
                TransferEvent::Complete(sum) => return Ok(sum),
                TransferEvent::Cancelled => bail!("file transfer cancelled"),
                TransferEvent::Failed { message } => bail!("{message}"),
                _ => {}
            }
            rx.changed().await.context("file transfer task exited")?;
        }
    }
}

#[derive(Clone)]
pub struct MiShare {
    session: Session,
    device_name: String,
}

impl MiShare {
    pub fn new(session: Session, device_name: impl Into<String>) -> Self {
        Self {
            session,
            device_name: device_name.into(),
        }
    }

    pub fn send_files(&self, paths: Vec<PathBuf>) -> TransferTask {
        let this = self.clone();
        self.spawn(TransferDirection::Send, move |ctx| async move {
            ensure!(
                matches!(this.session.link_kind(), LinkKind::Lan | LinkKind::Direct),
                "MiShare requires a LAN or Wi-Fi Direct link"
            );
            this.send_express(paths, &ctx).await
        })
    }

    pub fn receive_files(&self, dest: PathBuf, flat: bool) -> TransferTask {
        let this = self.clone();
        self.spawn(TransferDirection::Receive, move |ctx| async move {
            this.receive_express(dest, flat, &ctx).await
        })
    }

    fn spawn<F, Fut>(&self, direction: TransferDirection, op: F) -> TransferTask
    where
        F: FnOnce(TransferCtx) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<TransferSummary>> + Send + 'static,
    {
        let id = Uuid::new_v4().simple().to_string();
        let (state_tx, state) = watch::channel(TransferEvent::Preparing);
        let (cancel, cancel_rx) = watch::channel(false);
        let ctx = TransferCtx {
            session: self.session.clone(),
            task_id: id.clone(),
            direction,
            state: state_tx,
            cancel: cancel_rx,
        };
        tokio::spawn(async move {
            let ev = match op(ctx.clone()).await {
                Ok(sum) => TransferEvent::Complete(sum),
                Err(_) if *ctx.cancel.borrow() => TransferEvent::Cancelled,
                Err(err) => TransferEvent::Failed {
                    message: format!("{err:#}"),
                },
            };
            ctx.emit(ev);
        });
        TransferTask { id, state, cancel }
    }
}

#[derive(Clone)]
pub(super) struct TransferCtx {
    session: Session,
    task_id: String,
    direction: TransferDirection,
    state: watch::Sender<TransferEvent>,
    cancel: watch::Receiver<bool>,
}

impl TransferCtx {
    pub(super) fn emit(&self, event: TransferEvent) {
        self.state.send_replace(event.clone());
        self.session.emit(CoreEvent::TransferUpdated {
            session_id: self.session.id().to_owned(),
            task_id: self.task_id.clone(),
            direction: self.direction,
            event,
        });
    }

    pub(super) fn check_cancel(&self) -> Result<()> {
        ensure!(!*self.cancel.borrow(), "file transfer cancelled");
        Ok(())
    }

    pub(super) async fn cancelled(&self) {
        let mut rx = self.cancel.clone();
        if !*rx.borrow() {
            let _ = rx.changed().await;
        }
    }
}

pub(super) struct OutgoingBatch {
    pub request_id: i32,
    pub files: Vec<(FileInfo, PathBuf)>,
    pub offer_bytes: Vec<u8>,
}

pub(super) async fn prepare_outgoing(
    paths: Vec<PathBuf>,
    device_name: &str,
    ctx: &TransferCtx,
) -> Result<OutgoingBatch> {
    ensure!(!paths.is_empty(), "no files selected to send");
    let request_id = (rand::random::<u32>() & 0x7fff_ffff).max(1) as i32;
    let job_id = Uuid::new_v4().to_string();
    let mut files = Vec::with_capacity(paths.len());
    let mut wire = Vec::with_capacity(paths.len());
    for path in paths {
        ctx.check_cancel()?;
        let info = hash_file(&path, ctx).await?;
        wire.push(WireFileInfo {
            name: Some(info.name.clone()),
            size: Some(info.size),
            id: Some(info.id.clone()),
            hash: Some(info.hash.clone()),
            mime_type: Some(info.mime_type.clone()),
        });
        files.push((info, path));
    }
    let offer_bytes = request_envelope(request_id, device_name.to_owned(), job_id, wire);
    Ok(OutgoingBatch {
        request_id,
        files,
        offer_bytes,
    })
}

async fn hash_file(path: &Path, ctx: &TransferCtx) -> Result<FileInfo> {
    let meta = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("stat {}", path.display()))?;
    ensure!(meta.is_file(), "not a regular file: {}", path.display());
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 512 * 1024];
    loop {
        ctx.check_cancel()?;
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let name = path
        .file_name()
        .context("empty filename")?
        .to_string_lossy()
        .into_owned();
    Ok(FileInfo {
        name,
        size: meta.len(),
        id: Uuid::new_v4().to_string(),
        hash: hex::encode(hasher.finalize()),
        mime_type: guess_mime(path).to_owned(),
    })
}

pub(super) fn file_info_from_wire(w: WireFileInfo) -> FileInfo {
    FileInfo {
        size: w.size(),
        name: w.name.unwrap_or_default(),
        id: w.id.unwrap_or_default(),
        hash: w.hash.unwrap_or_default(),
        mime_type: w.mime_type.unwrap_or_default(),
    }
}

pub(super) fn batch_subdir(dest: &Path) -> Result<PathBuf> {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    Ok(dest.join(format!(
        "HyperClix-{ms}-{}",
        &Uuid::new_v4().simple().to_string()[..8]
    )))
}
