//! UniversalClipboard wire protocol coordinator emitting remote updates to `CoreEvent`.
mod mime;
mod transfer;

use crate::{
    session::{CoreEvent, Session},
    sys::create_private_dir,
};
use anyhow::{Context, Result, ensure};
use hyperclix_proto::{epoch_ms, messages::clipboard::TopicAdvertisement, service};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, watch},
    task::{JoinHandle, JoinSet},
};

pub(super) const MIME_TEXT: &str = "text/universal";
pub(super) const MIME_HTML: &str = "text/universal-html";
pub(super) const MIME_BOTH: &str = "text/universal-both-text-html";
pub(super) const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardFile {
    pub path: PathBuf,
    pub mime_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardContent {
    pub text: Option<String>,
    pub html: Option<String>,
    pub files: Vec<ClipboardFile>,
}

pub(super) struct LocalEntry {
    pub content: ClipboardContent,
    pub timestamp: u64,
}

impl LocalEntry {
    pub(super) fn mimes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.content.text.is_some() || self.content.html.is_some() {
            out.push(mime::code(match (&self.content.text, &self.content.html) {
                (Some(_), Some(_)) => MIME_BOTH,
                (_, Some(_)) => MIME_HTML,
                _ => MIME_TEXT,
            }));
        }
        out.extend(self.content.files.iter().map(|f| mime::code(&f.mime_type)));
        out
    }

    pub(super) fn file(&self, item: usize) -> Option<&ClipboardFile> {
        let off = usize::from(self.content.text.is_some() || self.content.html.is_some());
        item.checked_sub(off)
            .and_then(|i| self.content.files.get(i))
    }

    pub(super) fn text(&self, item: usize, code: u8) -> Option<&str> {
        if item != 0 {
            return None;
        }
        match mime::name(code) {
            MIME_TEXT => self.content.text.as_deref(),
            MIME_HTML => self.content.html.as_deref(),
            _ => None,
        }
    }

    fn advertisement(&self, sequence: u8) -> TopicAdvertisement {
        let mimes = self.mimes();
        let advanced = !self.content.files.is_empty()
            || self
                .content
                .html
                .as_ref()
                .is_some_and(|h| h.len() >= 20_480)
            || self
                .content
                .text
                .as_ref()
                .is_some_and(|t| t.len() >= 20_480);
        let mut extended = Vec::new();
        if mimes.len() == 1 && mimes[0] == mime::code(MIME_TEXT) {
            extended.extend(self.content.text.as_deref().unwrap_or_default().as_bytes());
        } else if mimes.len() == 1 && mimes[0] == mime::code(MIME_HTML) {
            extended.extend(self.content.html.as_deref().unwrap_or_default().as_bytes());
        } else if let Some(t) = self.content.html.as_ref().or(self.content.text.as_ref()) {
            extended.extend(0u32.to_le_bytes());
            extended.extend((t.len() as u32).to_le_bytes());
            extended.extend(t.as_bytes());
        }
        if extended.len() > transfer::MAX_INLINE_BYTES {
            extended.clear();
        }
        TopicAdvertisement {
            sequence,
            advanced,
            mimes,
            extended,
        }
    }
}

pub(super) struct SharedClip {
    pub session: Session,
    pub cache: PathBuf,
    local: Mutex<BTreeMap<u8, Arc<LocalEntry>>>,
    updates: watch::Sender<Option<TopicAdvertisement>>,
    stop: watch::Sender<bool>,
}

impl SharedClip {
    fn local_entry(&self, seq: u8) -> Option<Arc<LocalEntry>> {
        self.local
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&seq)
            .cloned()
    }
}

/// Active session-scoped UniversalClipboard protocol engine.
pub struct Clipboard {
    shared: Arc<SharedClip>,
    sequence: AtomicU8,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Clipboard {
    pub async fn start(session: &Session, cache_dir: impl AsRef<Path>) -> Result<Self> {
        let cap = session
            .peer_service_data(service::CLIPBOARD_PHONE)
            .context("peer did not advertise universalClipboard service")?;
        ensure!(
            capability_enabled(&cap),
            "peer universalClipboard capability bit is disabled"
        );
        ensure!(
            !session.summary().clipboard_enabled,
            "clipboard already enabled"
        );
        let cache = cache_dir.as_ref().to_path_buf();
        create_private_dir(&cache).await?;
        // The service byte describes capability. Local acceptance follows the
        // engine lifetime and the subscription must exist before it is enabled.
        let events = session.subscribe();
        let (stop, stop_rx) = watch::channel(false);
        let (updates, _) = watch::channel(None);
        let shared = Arc::new(SharedClip {
            session: session.clone(),
            cache,
            local: Mutex::new(BTreeMap::new()),
            stop,
            updates,
        });
        session.update_summary(|s| s.clipboard_enabled = true);
        let task = tokio::spawn(run_loop(shared.clone(), stop_rx, events));
        Ok(Self {
            shared,
            sequence: AtomicU8::new((epoch_ms() % 127) as u8),
            task: Mutex::new(Some(task)),
        })
    }

    pub async fn publish(&self, content: &ClipboardContent) -> Result<()> {
        ensure!(!*self.shared.stop.borrow(), "clipboard stopped");
        let seq = self
            .sequence
            .update(Ordering::AcqRel, Ordering::Acquire, |n| (n + 1) % 127);
        let entry = LocalEntry {
            content: content.clone(),
            timestamp: epoch_ms(),
        };
        let adv = entry.advertisement(seq);
        ensure!(!adv.mimes.is_empty(), "clipboard content is empty");
        ensure!(adv.mimes.len() <= 7, "clipboard supports at most 7 items");
        for f in &content.files {
            ensure!(
                tokio::fs::metadata(&f.path).await?.is_file(),
                "clipboard attachment must be a regular file"
            );
        }
        let wire = adv.encode()?;
        self.shared
            .local
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seq, Arc::new(entry));
        self.shared.updates.send_replace(None);
        self.shared.session.send_networking(1, wire).await
    }

    pub async fn close(&self) -> Result<()> {
        self.shared.stop.send_replace(true);
        let task = self.task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(task) = task {
            task.await.context("clipboard worker stopped")?;
        }
        Ok(())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.shared.stop.send_replace(true);
    }
}

async fn run_loop(
    shared: Arc<SharedClip>,
    mut stop: watch::Receiver<bool>,
    mut events: broadcast::Receiver<CoreEvent>,
) {
    let mut jobs = JoinSet::new();
    // A single consumer coalesces publications while serving stays independent.
    jobs.spawn(transfer::receive(
        shared.clone(),
        stop.clone(),
        shared.updates.subscribe(),
    ));
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            ev = events.recv() => match ev {
                Ok(CoreEvent::Disconnected { session_id, .. }) if session_id == shared.session.id() => break,
                Ok(CoreEvent::NetworkingData { session_id, module: 1, payload })
                    if session_id == shared.session.id() =>
                {
                    match TopicAdvertisement::decode(&payload) {
                        Ok(mut items) => if let Some(adv) = items.pop() {
                            shared.updates.send_replace(Some(adv));
                        },
                        Err(_) => tracing::debug!("clipboard advertisement decode failed"),
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
                _ => {}
            },
            incoming = shared.session.accept_channel(service::CLIPBOARD_LOCAL) => {
                let Ok(channel) = incoming else { break };
                jobs.spawn(transfer::serve(shared.clone(), channel, stop.clone()));
            },
            Some(result) = jobs.join_next() => report_job(result),
        }
    }
    shared.stop.send_replace(true);
    while let Some(result) = jobs.join_next().await {
        report_job(result);
    }
    shared
        .session
        .update_summary(|s| s.clipboard_enabled = false);
}

fn report_job(result: Result<Result<()>, tokio::task::JoinError>) {
    match result {
        Err(err) => tracing::warn!("clipboard worker terminated: {err}"),
        Ok(Err(_)) => tracing::debug!("clipboard request handling failed"),
        Ok(Ok(())) => {}
    }
}

fn capability_enabled(raw: &[u8]) -> bool {
    raw.first().is_none_or(|b| b & 1 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn latest_remote_publication_wins_and_close_disables_once() -> Result<()> {
        let (session, _peer) = crate::session::tests::ready_lan_pair().await;
        let dir = std::env::temp_dir().join(format!("hc-clip-{}", uuid::Uuid::new_v4()));
        let mut events = session.subscribe();
        let engine = Clipboard::start(&session, &dir).await?;
        for (sequence, text) in [(1, ""), (2, "latest")] {
            session.emit(CoreEvent::NetworkingData {
                session_id: session.id().into(),
                module: 1,
                payload: TopicAdvertisement {
                    sequence,
                    advanced: text.is_empty(),
                    mimes: vec![mime::code(MIME_TEXT)],
                    extended: text.as_bytes().to_vec(),
                }
                .encode()?,
            });
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let CoreEvent::ClipboardReceived { content, .. } = events.recv().await.unwrap() {
                    assert_eq!(content.text.as_deref(), Some("latest"));
                    break;
                }
            }
        })
        .await?;
        engine.close().await?;
        engine.close().await?;
        assert!(matches!(events.try_recv()?, CoreEvent::SessionUpdated(s) if !s.clipboard_enabled));
        assert!(events.try_recv().is_err());
        let again = Clipboard::start(&session, &dir).await?;
        again.close().await?;
        tokio::fs::remove_dir_all(dir).await?;
        session.close().await
    }

    #[test]
    fn capability_and_mime_roundtrip() {
        assert!(capability_enabled(&[]));
        assert!(capability_enabled(&[1]));
        assert!(!capability_enabled(&[0]));
        assert_eq!(mime::name(mime::code(MIME_TEXT)), MIME_TEXT);
        assert_eq!(mime::name(mime::code("image/png")), "image/png");
    }
}
