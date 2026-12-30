//! UniversalClipboard content fetch, request serving, and SDK FILE attachment transfer.
use super::{
    CLIPBOARD_TIMEOUT, ClipboardContent, ClipboardFile, MIME_BOTH, MIME_HTML, MIME_TEXT,
    SharedClip, mime,
};
use crate::{
    features::safe_filename,
    session::{Channel, ChannelEvent, CoreEvent},
    sys::create_private_file,
};
use anyhow::{Context, Result, bail, ensure};
use hyperclix_proto::{
    messages::{
        clipboard::{
            ClipboardEnvelope, ClipboardFileContentRequest, ClipboardFileFailure,
            ClipboardFileInfoMeta, ClipboardFileInfoRequest, ClipboardFileInfoResponse,
            ClipboardFileInfoRow, ClipboardHistoryItem, ClipboardHistoryRequest,
            ClipboardHistoryResponse, ClipboardTextRequest, ClipboardTextResponse,
            ClipboardThumbnail, KIND_FILE_CONTENT_REQUEST, KIND_FILE_FAILURE,
            KIND_FILE_INFO_REQUEST, KIND_FILE_INFO_RESPONSE, KIND_HISTORY_REQUEST,
            KIND_HISTORY_RESPONSE, KIND_TEXT_REQUEST, KIND_TEXT_RESPONSE, TopicAdvertisement,
        },
        files::{self, ACCEPTED, CANCEL, FAILED, FilePacket, SUCCEEDED},
        media,
    },
    service,
};
use prost::Message as _;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::{broadcast, watch},
};

const SDK_FILE_CHUNK: usize = 0xfc50;
/// Largest file accepted from a peer clipboard (same cap as relay office downloads).
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Inline text carried inside a clipboard advertisement, shared by publish and fetch.
pub(super) const MAX_INLINE_BYTES: usize = 2048;
static NEXT_FILE_TASK: AtomicI32 = AtomicI32::new(1);

pub(super) fn inline_content(adv: &TopicAdvertisement) -> Option<ClipboardContent> {
    if adv.advanced
        || adv.mimes.len() != 1
        || adv.extended.is_empty()
        || adv.extended.len() > MAX_INLINE_BYTES
    {
        return None;
    }
    let text = String::from_utf8(adv.extended.clone()).ok()?;
    match mime::name(adv.mimes[0]) {
        MIME_TEXT => Some(ClipboardContent {
            text: Some(text),
            ..Default::default()
        }),
        MIME_HTML => Some(ClipboardContent {
            html: Some(text),
            ..Default::default()
        }),
        _ => None,
    }
}

pub(super) async fn receive(
    shared: Arc<SharedClip>,
    mut stop: watch::Receiver<bool>,
    mut updates: watch::Receiver<Option<TopicAdvertisement>>,
) -> Result<()> {
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return Ok(()),
            changed = updates.changed() => changed?,
        }
        let Some(adv) = updates.borrow_and_update().clone() else {
            continue;
        };
        if let Some(content) = inline_content(&adv) {
            deliver(&shared, &updates, content);
            continue;
        }
        // Only the clone consumes cancellation. The outer receiver must still
        // observe the publication that superseded this transfer.
        let mut cancel = updates.clone();
        let ch = tokio::select! {
            _ = stop.wait_for(|v| *v) => return Ok(()),
            _ = cancel.changed() => continue,
            result = shared.session.open_channel(service::CLIPBOARD_PHONE, service::TRUST_PAIR, "") => match result {
                Ok(ch) => ch,
                Err(_) => {
                    tracing::debug!("clipboard fetch channel failed");
                    continue;
                }
            },
        };
        if fetch(&shared, &adv, ch, &updates).await.is_err() {
            tracing::debug!("clipboard fetch failed");
        }
    }
}

fn deliver(
    shared: &SharedClip,
    updates: &watch::Receiver<Option<TopicAdvertisement>>,
    content: ClipboardContent,
) -> bool {
    let current = updates.borrow();
    let stop = shared.stop.borrow();
    if *stop || current.has_changed() {
        return false;
    }
    shared.session.emit(CoreEvent::ClipboardReceived {
        session_id: shared.session.id().to_owned(),
        content,
    });
    true
}

async fn fetch(
    shared: &SharedClip,
    adv: &TopicAdvertisement,
    ch: Channel,
    updates: &watch::Receiver<Option<TopicAdvertisement>>,
) -> Result<()> {
    let mut rx = ch.subscribe();
    let mut stop = shared.stop.subscribe();
    let mut cancel = updates.clone();
    let job_dir = shared.cache.join(uuid::Uuid::new_v4().simple().to_string());
    let res = async {
        tokio::fs::create_dir(&job_dir).await?;
        tokio::select! {
            _ = stop.wait_for(|v| *v) => Ok(false),
            _ = cancel.changed() => Ok(false),
            result = fetch_items(&job_dir, &ch, &mut rx, adv) => {
                let content = result?;
                let has_files = !content.files.is_empty();
                Ok(deliver(shared, updates, content) && has_files)
            }
        }
    }
    .await;
    ch.close();
    if !matches!(res, Ok(true)) {
        let _ = tokio::fs::remove_dir_all(&job_dir).await;
    }
    res.map(drop)
}

async fn fetch_items(
    cache_dir: &Path,
    ch: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    adv: &TopicAdvertisement,
) -> Result<ClipboardContent> {
    let mut out = ClipboardContent::default();
    let mut files = Vec::new();
    for (idx, code) in adv.mimes.iter().copied().enumerate() {
        match mime::name(code) {
            MIME_TEXT => {
                out.text = req_text(ch, rx, adv.sequence, idx, mime::code(MIME_TEXT)).await?
            }
            MIME_HTML => {
                out.html = req_text(ch, rx, adv.sequence, idx, mime::code(MIME_HTML)).await?
            }
            MIME_BOTH => {
                out.text = req_text(ch, rx, adv.sequence, idx, mime::code(MIME_TEXT)).await?;
                out.html = req_text(ch, rx, adv.sequence, idx, mime::code(MIME_HTML)).await?;
            }
            name => files.push((idx, name.to_owned())),
        }
    }
    if files.is_empty() {
        return Ok(out);
    }
    let info_req = ClipboardEnvelope {
        kind: Some(KIND_FILE_INFO_REQUEST),
        file_info_request: Some(ClipboardFileInfoRequest {
            sequence: Some(u32::from(adv.sequence)),
        }),
        ..Default::default()
    };
    ch.send(&info_req.encode_to_vec()).await?;
    let resp = recv_envelope(rx, KIND_FILE_INFO_RESPONSE)
        .await?
        .file_info_response
        .unwrap_or_default();
    ensure!(
        resp.sequence() as u8 == adv.sequence && resp.status() == 0,
        "clipboard file info failed"
    );
    let meta: BTreeMap<usize, (String, Option<u64>)> = resp
        .items
        .into_iter()
        .map(|row| {
            let idx = row.index() as usize;
            let m = row.info.unwrap_or_default();
            (idx, (m.name.unwrap_or_default(), m.size))
        })
        .collect();
    for (item, mime_type) in files {
        let (name, size) = meta.get(&item).context("missing clipboard file metadata")?;
        let dir = cache_dir.join(uuid::Uuid::new_v4().simple().to_string());
        tokio::fs::create_dir(&dir).await?;
        let dest = dir.join(safe_filename(name, "file"));
        let req = ClipboardEnvelope {
            kind: Some(KIND_FILE_CONTENT_REQUEST),
            file_content_request: Some(ClipboardFileContentRequest {
                sequence: Some(u32::from(adv.sequence)),
                item: Some(item as u64),
            }),
            ..Default::default()
        };
        ch.send(&req.encode_to_vec()).await?;
        let (path, _bytes) = recv_sdk_file(ch, rx, &dest, *size, CLIPBOARD_TIMEOUT).await?;
        out.files.push(ClipboardFile { path, mime_type });
    }
    Ok(out)
}

async fn req_text(
    ch: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    seq: u8,
    item: usize,
    code: u8,
) -> Result<Option<String>> {
    let req = ClipboardEnvelope {
        kind: Some(KIND_TEXT_REQUEST),
        text_request: Some(ClipboardTextRequest {
            sequence: Some(u32::from(seq)),
            item: Some(item as u64),
            code: Some(u32::from(code)),
        }),
        ..Default::default()
    };
    ch.send(&req.encode_to_vec()).await?;
    tracing::debug!("clipboard text request queued");
    let rep = recv_envelope(rx, KIND_TEXT_RESPONSE)
        .await?
        .text_response
        .unwrap_or_default();
    tracing::debug!("clipboard text response received");
    ensure!(
        rep.sequence() as u8 == seq && rep.item() as usize == item,
        "text reply mismatch"
    );
    match rep.status() {
        0 => Ok(Some(rep.text.unwrap_or_default())),
        1 => Ok(None),
        s => bail!("clipboard text rejected: {s}"),
    }
}

async fn recv_envelope(
    rx: &mut broadcast::Receiver<ChannelEvent>,
    kind: u64,
) -> Result<ClipboardEnvelope> {
    tokio::time::timeout(CLIPBOARD_TIMEOUT, async {
        loop {
            match rx.recv().await {
                Ok(ChannelEvent::Closed(r)) => bail!("clipboard channel closed: {r}"),
                Ok(ChannelEvent::Data(data)) => {
                    if FilePacket::decode(&data)?.is_some() {
                        continue;
                    }
                    let env = ClipboardEnvelope::decode(data.as_slice())?;
                    if env.kind() == kind {
                        return Ok(env);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => bail!("clipboard channel ended"),
            }
        }
    })
    .await
    .context("clipboard reply timed out")?
}

pub(super) async fn serve(
    shared: Arc<SharedClip>,
    ch: Channel,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut rx = ch.subscribe();
    let requests = async {
        loop {
            let ev = rx.recv().await?;
            let ChannelEvent::Data(data) = ev else {
                return Ok(());
            };
            if FilePacket::decode(&data)?.is_some() {
                continue;
            }
            let Ok(env) = ClipboardEnvelope::decode(data.as_slice()) else {
                continue;
            };
            match env.kind() {
                KIND_TEXT_REQUEST => {
                    serve_text(&shared, &ch, env.text_request.unwrap_or_default()).await?;
                }
                KIND_FILE_INFO_REQUEST => {
                    serve_file_info(&shared, &ch, env.file_info_request.unwrap_or_default())
                        .await?;
                }
                KIND_FILE_CONTENT_REQUEST => {
                    serve_file_content(&shared, &ch, env.file_content_request.unwrap_or_default())
                        .await?;
                }
                KIND_HISTORY_REQUEST => {
                    serve_history(&shared, &ch, env.history_request.unwrap_or_default()).await?;
                }
                _ => {}
            }
        }
    };
    let res = tokio::select! {
        _ = stop.wait_for(|v| *v) => Ok(()),
        result = requests => result,
    };
    ch.close();
    res
}

async fn serve_text(shared: &SharedClip, ch: &Channel, req: ClipboardTextRequest) -> Result<()> {
    let (seq, item, code) = (req.sequence() as u8, req.item() as usize, req.code() as u8);
    let local = shared.local_entry(seq);
    let text = local.as_ref().and_then(|e| e.text(item, code));
    let mut rep = text_response(seq, item, code, text);
    if rep.encoded_len() > media::MAX_APPLICATION_DATA_BYTES {
        let response = rep
            .text_response
            .as_mut()
            .context("missing text response")?;
        response.status = Some(1);
        response.text = None;
    }
    ch.send(&rep.encode_to_vec()).await
}

fn text_response(seq: u8, item: usize, code: u8, text: Option<&str>) -> ClipboardEnvelope {
    ClipboardEnvelope {
        kind: Some(KIND_TEXT_RESPONSE),
        text_response: Some(ClipboardTextResponse {
            sequence: Some(u32::from(seq)),
            item: Some(item as u64),
            code: Some(u32::from(code)),
            status: text.is_none().then_some(1),
            text: text.map(str::to_owned),
        }),
        ..Default::default()
    }
}

async fn serve_file_info(
    shared: &SharedClip,
    ch: &Channel,
    req: ClipboardFileInfoRequest,
) -> Result<()> {
    let seq = req.sequence() as u8;
    let local = shared.local_entry(seq);
    let mut items = Vec::new();
    if let Some(entry) = local.as_ref() {
        for idx in 0..entry.mimes().len() {
            if let Some(f) = entry.file(idx)
                && let Ok(meta) = tokio::fs::metadata(&f.path).await
            {
                let name = f
                    .path
                    .file_name()
                    .context("empty clipboard filename")?
                    .to_string_lossy()
                    .into_owned();
                items.push(ClipboardFileInfoRow {
                    index: Some(idx as u64),
                    info: Some(ClipboardFileInfoMeta {
                        name: Some(name),
                        size: Some(meta.len()),
                    }),
                });
            }
        }
    }
    let rep = ClipboardEnvelope {
        kind: Some(KIND_FILE_INFO_RESPONSE),
        file_info_response: Some(ClipboardFileInfoResponse {
            sequence: Some(u32::from(seq)),
            status: items.is_empty().then_some(1),
            items,
        }),
        ..Default::default()
    };
    ch.send(&rep.encode_to_vec()).await
}

async fn serve_file_content(
    shared: &SharedClip,
    ch: &Channel,
    req: ClipboardFileContentRequest,
) -> Result<()> {
    let (seq, item) = (req.sequence() as u8, req.item() as usize);
    let local = shared.local_entry(seq);
    if let Some(f) = local.as_ref().and_then(|e| e.file(item)) {
        let name = f
            .path
            .file_name()
            .context("empty clipboard filename")?
            .to_string_lossy()
            .into_owned();
        send_sdk_file(ch, &f.path, &name, &f.mime_type, CLIPBOARD_TIMEOUT).await?;
    } else {
        let rep = ClipboardEnvelope {
            kind: Some(KIND_FILE_FAILURE),
            file_failure: Some(ClipboardFileFailure {
                sequence: Some(u32::from(seq)),
                item: Some(item as u64),
                status: Some(1),
            }),
            ..Default::default()
        };
        ch.send(&rep.encode_to_vec()).await?;
    }
    Ok(())
}

async fn serve_history(
    shared: &SharedClip,
    ch: &Channel,
    req: ClipboardHistoryRequest,
) -> Result<()> {
    let (last_sequence, entries) = {
        let all = shared.local.lock().unwrap_or_else(|e| e.into_inner());
        let last = all
            .iter()
            .max_by_key(|(_, v)| v.timestamp)
            .map(|(s, _)| u32::from(*s));
        let entries = all
            .iter()
            .filter(|(_, entry)| entry.timestamp >= req.timestamp())
            .map(|(&seq, entry)| (seq, entry.clone()))
            .collect::<Vec<_>>();
        (last, entries)
    };
    let mut items = Vec::new();
    for (seq, entry) in entries {
        let mut thumbs = Vec::new();
        for (idx, code) in entry.mimes().into_iter().enumerate() {
            let mut tb = ClipboardThumbnail {
                code: Some(u32::from(code)),
                ..Default::default()
            };
            if let Some(f) = entry.file(idx) {
                tb.name = f.path.file_name().map(|n| n.to_string_lossy().into_owned());
                tb.size = tokio::fs::metadata(&f.path).await.ok().map(|m| m.len());
            } else if let Some(t) = entry.content.html.as_ref().or(entry.content.text.as_ref()) {
                tb.size = Some(t.len() as u64);
                let end = t.floor_char_boundary(t.len().min(MAX_INLINE_BYTES));
                tb.text = Some(t[..end].to_owned());
                tb.complete = (end == t.len() && code != mime::code(MIME_BOTH)).then_some(true);
            }
            thumbs.push(tb);
        }
        items.push(ClipboardHistoryItem {
            sequence: Some(u32::from(seq)),
            timestamp: Some(entry.timestamp),
            thumbnails: thumbs,
        });
    }
    let mut rep = ClipboardEnvelope {
        kind: Some(KIND_HISTORY_RESPONSE),
        history_response: Some(ClipboardHistoryResponse {
            last_sequence,
            status: items.is_empty().then_some(1),
            items,
        }),
        ..Default::default()
    };
    if rep.encoded_len() > media::MAX_APPLICATION_DATA_BYTES {
        let history = rep
            .history_response
            .as_mut()
            .context("missing history response")?;
        history.items.clear();
        history.status = Some(1);
    }
    ch.send(&rep.encode_to_vec()).await
}

async fn next_file_pkt(
    rx: &mut broadcast::Receiver<ChannelEvent>,
    task_id: Option<i32>,
    timeout: Duration,
    check_failure: bool,
) -> Result<FilePacket> {
    tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await.context("SDK FILE stream ended")? {
                ChannelEvent::Closed(r) => bail!("SDK FILE channel closed: {r}"),
                ChannelEvent::Data(bytes) => {
                    if let Some(pkt) = FilePacket::decode(&bytes)? {
                        if task_id.is_none_or(|id| pkt.task_id() == id) {
                            return Ok(pkt);
                        }
                    } else if check_failure {
                        let env = ClipboardEnvelope::decode(bytes.as_slice())?;
                        if env.kind() == KIND_FILE_FAILURE {
                            bail!(
                                "peer rejected clipboard file: status={}",
                                env.file_failure.unwrap_or_default().status()
                            );
                        }
                    }
                }
            }
        }
    })
    .await
    .context("SDK FILE transfer timed out")?
}

async fn send_sdk_file(
    ch: &Channel,
    path: &Path,
    name: &str,
    mime_type: &str,
    timeout: Duration,
) -> Result<()> {
    let mut file = File::open(path).await?;
    let mut rx = ch.subscribe();
    let task = NEXT_FILE_TASK.fetch_add(1, Ordering::Relaxed);
    ch.send_raw(&files::offer(task, name, mime_type, ""))
        .await?;
    let res: Result<()> = async {
        match next_file_pkt(&mut rx, Some(task), timeout, false).await? {
            FilePacket::Event {
                event: ACCEPTED, ..
            } => {}
            FilePacket::Event { event, .. } => bail!("SDK FILE rejected: {event}"),
            _ => bail!("expected SDK FILE ACCEPTED"),
        }
        let mut offset = 0u64;
        let mut buf = vec![0u8; SDK_FILE_CHUNK];
        loop {
            while let Ok(ev) = rx.try_recv() {
                if let ChannelEvent::Data(b) = ev
                    && let Some(FilePacket::Event { task_id, event }) = FilePacket::decode(&b)?
                    && task_id == task
                    && matches!(event, FAILED | CANCEL)
                {
                    bail!("SDK FILE cancelled by peer: {event}");
                }
            }
            let n = file.read(&mut buf).await?;
            ch.send_raw(&files::data(task, offset as i64, &buf[..n]))
                .await?;
            if n == 0 {
                break;
            }
            offset += n as u64;
        }
        match next_file_pkt(&mut rx, Some(task), timeout, false).await? {
            FilePacket::Event {
                event: SUCCEEDED, ..
            } => Ok(()),
            FilePacket::Event { event, .. } => bail!("SDK FILE did not succeed: {event}"),
            _ => bail!("expected SDK FILE SUCCEEDED"),
        }
    }
    .await;
    if res.is_err() {
        let _ = ch.send_raw(&files::event(task, CANCEL)).await;
    }
    res
}

async fn recv_sdk_file(
    ch: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    dest: &Path,
    expected_length: Option<u64>,
    timeout: Duration,
) -> Result<(PathBuf, u64)> {
    let FilePacket::Offer(offer) = next_file_pkt(rx, None, timeout, true).await? else {
        bail!("expected SDK FILE offer");
    };
    let task = offer.task_id;
    let declared_length = (offer.content_length >= 0).then_some(offer.content_length as u64);
    if expected_length.is_some_and(|n| n > MAX_FILE_BYTES)
        || declared_length.is_some_and(|n| n > MAX_FILE_BYTES)
        || matches!((expected_length, declared_length), (Some(a), Some(b)) if a != b)
    {
        let _ = ch.send_raw(&files::event(task, FAILED)).await;
        bail!("invalid clipboard file length");
    }
    let size = expected_length.or(declared_length);
    let mut file = match create_private_file(dest).await {
        Ok(f) => f,
        Err(err) => {
            let _ = ch.send_raw(&files::event(task, FAILED)).await;
            return Err(err.into());
        }
    };
    let res: Result<u64> = async {
        ch.send_raw(&files::event(task, ACCEPTED)).await?;
        let mut total = 0u64;
        loop {
            match next_file_pkt(rx, Some(task), timeout, true).await? {
                FilePacket::Data { offset, data, .. } => {
                    ensure!(
                        offset >= 0 && offset as u64 == total,
                        "SDK FILE offset mismatch"
                    );
                    if data.is_empty() {
                        break;
                    }
                    let next = total
                        .checked_add(data.len() as u64)
                        .context("clipboard file size overflow")?;
                    ensure!(
                        next <= size.unwrap_or(MAX_FILE_BYTES),
                        "clipboard file exceeds size limit"
                    );
                    file.write_all(&data).await?;
                    total = next;
                }
                FilePacket::Event { event, .. } => bail!("SDK FILE sender event {event}"),
                FilePacket::Offer(_) => bail!("duplicate SDK FILE offer"),
            }
        }
        if let Some(size) = size {
            ensure!(total == size, "clipboard file size mismatch");
        }
        file.flush().await?;
        ch.send_raw(&files::event(task, SUCCEEDED)).await?;
        Ok(total)
    }
    .await;
    match res {
        Ok(bytes) => Ok((dest.to_owned(), bytes)),
        Err(err) => {
            let _ = ch.send_raw(&files::event(task, FAILED)).await;
            let _ = tokio::fs::remove_file(dest).await;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::channel::loopback_pair;

    #[tokio::test]
    async fn sdk_file_length_mismatch_fails_before_success_and_cleans_up() -> Result<()> {
        let (sender, receiver) = loopback_pair().await?;
        let mut rx = receiver.subscribe();
        let dir = std::env::temp_dir().join(format!("hc-clip-{}", uuid::Uuid::new_v4().simple()));
        tokio::fs::create_dir_all(&dir).await?;
        let dest = dir.join("short.bin");
        let mut replies = sender.subscribe();
        sender
            .send_raw(&files::offer(
                11,
                "short.bin",
                "application/octet-stream",
                "",
            ))
            .await?;
        sender.send_raw(&files::data(11, 0, b"ab")).await?;
        sender.send_raw(&files::data(11, 2, &[])).await?;
        let result =
            recv_sdk_file(&receiver, &mut rx, &dest, Some(8), Duration::from_secs(2)).await;
        assert!(result.is_err());
        for expected in [ACCEPTED, FAILED] {
            let packet =
                next_file_pkt(&mut replies, Some(11), Duration::from_secs(2), false).await?;
            assert!(matches!(packet, FilePacket::Event {event, ..} if event == expected));
        }
        assert!(!tokio::fs::try_exists(&dest).await?);
        receiver.close();
        sender.close();
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn sdk_file_zero_and_unknown_lengths_are_distinct() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("hc-clip-{}", uuid::Uuid::new_v4().simple()));
        tokio::fs::create_dir_all(&dir).await?;

        let (zero_sender, zero_receiver) = loopback_pair().await?;
        let mut zero_rx = zero_receiver.subscribe();
        let zero = dir.join("zero.bin");
        zero_sender
            .send_raw(&files::offer(
                12,
                "zero.bin",
                "application/octet-stream",
                "",
            ))
            .await?;
        zero_sender.send_raw(&files::data(12, 0, &[])).await?;
        let (zero_path, zero_size) = recv_sdk_file(
            &zero_receiver,
            &mut zero_rx,
            &zero,
            Some(0),
            Duration::from_secs(2),
        )
        .await?;
        assert_eq!(zero_size, 0);
        assert_eq!(tokio::fs::metadata(zero_path).await?.len(), 0);

        let (unknown_sender, unknown_receiver) = loopback_pair().await?;
        let mut unknown_rx = unknown_receiver.subscribe();
        let unknown = dir.join("unknown.bin");
        unknown_sender
            .send_raw(&files::offer(
                13,
                "unknown.bin",
                "application/octet-stream",
                "",
            ))
            .await?;
        unknown_sender.send_raw(&files::data(13, 0, b"abc")).await?;
        unknown_sender.send_raw(&files::data(13, 3, &[])).await?;
        let (_, unknown_size) = recv_sdk_file(
            &unknown_receiver,
            &mut unknown_rx,
            &unknown,
            None,
            Duration::from_secs(2),
        )
        .await?;
        assert_eq!(unknown_size, 3);

        zero_receiver.close();
        zero_sender.close();
        unknown_receiver.close();
        unknown_sender.close();
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn oversized_text_and_history_leave_the_channel_usable() -> Result<()> {
        use super::super::{Clipboard, LocalEntry};
        let (session, _peer) = crate::session::tests::ready_lan_pair().await;
        let dir = std::env::temp_dir().join(format!("hc-clip-{}", uuid::Uuid::new_v4()));
        let engine = Clipboard::start(&session, &dir).await?;
        let (ch, peer) = loopback_pair().await?;
        let mut rx = peer.subscribe();
        let entry = |text| {
            Arc::new(LocalEntry {
                timestamp: 1,
                content: ClipboardContent {
                    text: Some(text),
                    ..Default::default()
                },
            })
        };
        let long = entry("x".repeat(65_536));
        {
            let mut local = engine.shared.local.lock().unwrap();
            for seq in 1..=33 {
                local.insert(seq, long.clone());
            }
            local.insert(34, entry("short".into()));
        }
        let text = |seq| ClipboardTextRequest {
            sequence: Some(seq),
            code: Some(u32::from(mime::code(MIME_TEXT))),
            ..Default::default()
        };
        serve_text(&engine.shared, &ch, text(1)).await?;
        let oversized = recv_envelope(&mut rx, KIND_TEXT_RESPONSE)
            .await?
            .text_response
            .unwrap();
        assert_eq!(oversized.status(), 1);
        assert!(oversized.text.is_none());
        serve_history(&engine.shared, &ch, ClipboardHistoryRequest::default()).await?;
        let history = recv_envelope(&mut rx, KIND_HISTORY_RESPONSE)
            .await?
            .history_response
            .unwrap();
        assert_eq!(history.status(), 1);
        assert!(history.items.is_empty());
        serve_text(&engine.shared, &ch, text(34)).await?;
        let reply = recv_envelope(&mut rx, KIND_TEXT_RESPONSE)
            .await?
            .text_response
            .unwrap();
        assert_eq!(reply.text(), "short");
        engine.close().await?;
        tokio::fs::remove_dir_all(dir).await?;
        session.close().await
    }

    #[tokio::test]
    async fn cancelled_pull_closes_channel_and_removes_partial_directory() -> Result<()> {
        let (session, _peer) = crate::session::tests::ready_lan_pair().await;
        let dir = std::env::temp_dir().join(format!("hc-clip-{}", uuid::Uuid::new_v4()));
        let engine = super::super::Clipboard::start(&session, &dir).await?;
        let shared = &engine.shared;
        let adv = TopicAdvertisement {
            sequence: 1,
            advanced: true,
            mimes: vec![mime::code("image/png")],
            extended: vec![],
        };
        let (ch, peer) = loopback_pair().await?;
        let mut rx = peer.subscribe();
        let updates = shared.updates.subscribe();
        let cancel = async {
            recv_envelope(&mut rx, KIND_FILE_INFO_REQUEST).await?;
            let job = tokio::fs::read_dir(&dir)
                .await?
                .next_entry()
                .await?
                .unwrap();
            tokio::fs::write(job.path().join("partial"), b"part").await?;
            shared.updates.send_replace(None);
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(fetch(shared, &adv, ch.clone(), &updates), cancel)
        })
        .await??;
        assert!(ch.is_closed());
        assert!(
            tokio::fs::read_dir(&dir)
                .await?
                .next_entry()
                .await?
                .is_none()
        );
        engine.close().await?;
        tokio::fs::remove_dir_all(dir).await?;
        session.close().await
    }
}
