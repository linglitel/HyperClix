//! One local OS clipboard bridge shared by all opted-in sessions.
use crate::sys::clipboard::{self, Monitor};
use anyhow::Result;
use hyperclix_core::ClipboardContent;
use sha2::{Digest, Sha256};
use std::path::Path;

const MAX_ECHO_HASH_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct ClipboardBridge {
    monitor: Option<Monitor>,
    last_remote_hashes: Vec<[u8; 32]>,
}

impl ClipboardBridge {
    /// Start the OS clipboard monitor if available.
    ///
    /// Returns `true` when automatic OS clipboard sync is active, or `false` when
    /// the current desktop session does not support automatic monitoring, allowing
    /// manual sends and session history to keep working.
    pub async fn start(&mut self) -> bool {
        if self.monitor.is_some() {
            return true;
        }
        match Monitor::start().await {
            Ok(monitor) => {
                self.monitor = Some(monitor);
                true
            }
            Err(err) => {
                tracing::warn!(
                    "system clipboard monitor unavailable; continuing in manual-only mode: {err:#}"
                );
                false
            }
        }
    }

    pub fn stop(&mut self) {
        self.monitor = None;
    }

    pub async fn write(&mut self, content: ClipboardContent) -> Result<()> {
        if self.monitor.is_none() {
            return Ok(());
        }
        let mut hashes = content_hashes(&content);
        let extra = clipboard::write(content).await?;
        for h in extra {
            if !hashes.contains(&h) {
                hashes.push(h);
            }
        }
        self.last_remote_hashes = hashes;
        Ok(())
    }

    pub async fn next(&mut self) -> Result<ClipboardContent> {
        loop {
            let Some(monitor) = self.monitor.as_mut() else {
                return std::future::pending().await;
            };
            let Some(content) = monitor.rx.recv().await else {
                self.stop();
                anyhow::bail!("clipboard monitor stopped");
            };
            if !self.echo(&content) {
                return Ok(content);
            }
        }
    }

    // Clipboard managers may take ownership repeatedly and drop auxiliary MIME types.
    fn echo(&mut self, content: &ClipboardContent) -> bool {
        if !self.last_remote_hashes.is_empty()
            && content_hashes(content)
                .iter()
                .any(|h| self.last_remote_hashes.contains(h))
        {
            return true;
        }
        self.last_remote_hashes.clear();
        false
    }
}

pub(crate) fn hash_payload_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"bytes");
    hash.update(bytes);
    hash.finalize().into()
}

fn hash_file_bytes(path: &Path) -> Option<[u8; 32]> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_ECHO_HASH_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(hash_payload_bytes(&bytes))
}

fn content_hashes(content: &ClipboardContent) -> Vec<[u8; 32]> {
    let mut out = vec![fingerprint(content)];
    if content.files.len() == 1
        && let Some(h) = hash_file_bytes(&content.files[0].path)
    {
        out.push(h);
    }
    out
}

fn fingerprint(content: &ClipboardContent) -> [u8; 32] {
    let mut hash = Sha256::new();
    if !content.files.is_empty() {
        hash.update(b"files");
        for f in &content.files {
            hash.update(f.path.as_os_str().as_encoded_bytes());
            hash.update([0]);
        }
    } else {
        let value = if let Some(text) = &content.text {
            hash.update(b"text");
            text.as_str()
        } else {
            hash.update(b"html");
            content.html.as_deref().unwrap_or_default()
        };
        hash.update(value.trim_end_matches('\0').replace("\r\n", "\n"));
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperclix_core::ClipboardFile;

    #[test]
    fn stripped_origin_and_rich_text_do_not_echo() {
        let remote = ClipboardContent {
            text: Some("one\r\ntwo".into()),
            html: Some("<b>one</b><br>two".into()),
            files: vec![],
        };
        let mut bridge = ClipboardBridge {
            last_remote_hashes: content_hashes(&remote),
            ..Default::default()
        };
        let plain = ClipboardContent {
            text: Some("one\ntwo".into()),
            ..Default::default()
        };
        assert!(bridge.echo(&plain));
        assert!(bridge.echo(&plain));
        assert!(!bridge.echo(&ClipboardContent {
            text: Some("new".into()),
            ..Default::default()
        }));
        assert!(!bridge.echo(&plain));
    }

    #[test]
    fn reoffered_image_with_new_cache_path_does_not_echo() {
        let dir = std::env::temp_dir().join(format!("hc-clip-echo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let remote_path = dir.join("remote.png");
        let local_copy = dir.join("local-reoffer.png");
        let new_img = dir.join("new.png");
        std::fs::write(&remote_path, b"fake-png-bytes").unwrap();
        std::fs::write(&local_copy, b"fake-png-bytes").unwrap();
        std::fs::write(&new_img, b"different-png-bytes").unwrap();

        let remote = ClipboardContent {
            files: vec![ClipboardFile {
                path: remote_path,
                mime_type: "image/png".into(),
            }],
            ..Default::default()
        };
        let mut bridge = ClipboardBridge {
            last_remote_hashes: content_hashes(&remote),
            ..Default::default()
        };
        let reoffered = ClipboardContent {
            files: vec![ClipboardFile {
                path: local_copy,
                mime_type: "image/png".into(),
            }],
            ..Default::default()
        };
        assert!(bridge.echo(&reoffered));
        assert!(!bridge.echo(&ClipboardContent {
            files: vec![ClipboardFile {
                path: new_img,
                mime_type: "image/png".into(),
            }],
            ..Default::default()
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn write_without_monitor_skips_os_clipboard() {
        let mut bridge = ClipboardBridge::default();
        bridge
            .write(ClipboardContent {
                text: Some("hello".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(bridge.last_remote_hashes.is_empty());
    }
}
