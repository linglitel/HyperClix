use crate::clipboard::hash_payload_bytes;
use anyhow::{Result, ensure};
use hyperclix_core::{ClipboardContent, ClipboardFile, features::guess_mime, paths};
use image::ImageFormat;
use std::{
    fs::OpenOptions,
    io::{Cursor, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
};
use url::Url;
use wl_clipboard_rs::{
    copy::{MimeSource, MimeType, Options, Source},
    paste::Seat,
    watch::{CancelHandle, ClipboardEvent, ClipboardType, Offer, Watcher},
};

const ORIGIN: &str = "application/x-hyperclix-origin";
const URIS: &str = "text/uri-list";
const HTML: &str = "text/html";
const TEXT: &str = "text/plain;charset=utf-8";
const PNG: &str = "image/png";
const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const LOCAL_IMAGE_CACHE_LIMIT: usize = 16;
static TOKEN: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

pub struct Monitor {
    cancel: CancelHandle,
    pub rx: mpsc::Receiver<ClipboardContent>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub async fn available() -> bool {
    spawn_blocking(|| Watcher::new(ClipboardType::Regular, Seat::Unspecified).is_ok())
        .await
        .unwrap_or(false)
}

impl Monitor {
    pub async fn start() -> Result<Self> {
        let (tx, rx) = mpsc::channel(4);
        let (ready, started) = oneshot::channel();
        std::thread::Builder::new()
            .name("wayland-clipboard".into())
            .spawn(move || {
                let mut watcher = match Watcher::new(ClipboardType::Regular, Seat::Unspecified) {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if ready.send(Ok(watcher.cancel_handle())).is_err() {
                    return;
                }
                // The first event is a snapshot. Never export what predates opt-in.
                if watcher.next_event().is_err() {
                    return;
                }
                while let Ok(Some(event)) = watcher.next_event() {
                    if let ClipboardEvent::Changed {
                        mime_types,
                        mut offer,
                        ..
                    } = event
                    {
                        match read(&mime_types, &mut offer) {
                            Ok(Some(content)) => {
                                if tx.blocking_send(content).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => (),
                            Err(err) => tracing::warn!("unable to read Wayland selection: {err:#}"),
                        }
                    }
                }
            })?;
        Ok(Self {
            cancel: started.await??,
            rx,
        })
    }
}

fn receive_bytes(offer: &mut Offer<'_>, mime: &str, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    offer
        .receive(mime)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit as usize, "clipboard payload too large");
    Ok(bytes)
}

fn select_image_mime(types: &[String]) -> Option<&str> {
    for preferred in [
        PNG,
        "image/jpeg",
        "image/jpg",
        "image/webp",
        "image/bmp",
        "image/gif",
    ] {
        if let Some(found) = types.iter().find(|t| t.eq_ignore_ascii_case(preferred)) {
            return Some(found.as_str());
        }
    }
    types
        .iter()
        .find(|t| {
            let lower = t.to_ascii_lowercase();
            lower.starts_with("image/") && lower != "image/svg+xml"
        })
        .map(String::as_str)
}

fn encode_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn normalize_outgoing_image(mime: &str, bytes: Vec<u8>) -> (String, &'static str, Vec<u8>) {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => (PNG.into(), "png", bytes),
        "image/jpeg" | "image/jpg" => ("image/jpeg".into(), "jpg", bytes),
        "image/bmp" | "image/x-ms-bmp" => ("image/bmp".into(), "bmp", bytes),
        "image/gif" => ("image/gif".into(), "gif", bytes),
        _ => {
            // Formats outside the fixed clipboard MIME table (such as WebP) are
            // transcoded to PNG so peers recognize them as native clipboard images.
            if let Some(png) = encode_png(&bytes) {
                (PNG.into(), "png", png)
            } else {
                (mime.to_ascii_lowercase(), "bin", bytes)
            }
        }
    }
}

fn save_local_image(cache_dir: &Path, ext: &str, bytes: &[u8]) -> Result<PathBuf> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(cache_dir)?;
    let path = cache_dir.join(format!("clip-{}.{ext}", uuid::Uuid::new_v4().simple()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(bytes)?;
    prune_local_cache(cache_dir, LOCAL_IMAGE_CACHE_LIMIT);
    Ok(path)
}

fn prune_local_cache(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            meta.is_file().then(|| (e.path(), meta.modified().ok()))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (old, _) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(old);
    }
}

fn read_text(types: &[String], offer: &mut Offer<'_>, mime: &str) -> Result<Option<String>> {
    let Some(actual) = types.iter().find(|t| t.eq_ignore_ascii_case(mime)) else {
        return Ok(None);
    };
    let bytes = receive_bytes(offer, actual, MAX_TEXT_BYTES)?;
    Ok(Some(String::from_utf8(bytes)?))
}

fn read(types: &[String], offer: &mut Offer<'_>) -> Result<Option<ClipboardContent>> {
    if read_text(types, offer, ORIGIN)?.as_deref() == Some(TOKEN.as_str()) {
        return Ok(None);
    }
    if let Some(uris) = read_text(types, offer, URIS)? {
        let files = local_files(&uris);
        if !files.is_empty() {
            return Ok(Some(ClipboardContent {
                files,
                ..Default::default()
            }));
        }
    }
    let mut text = None;
    for mime in [TEXT, "text/plain", "UTF8_STRING"] {
        text = read_text(types, offer, mime)?;
        if text.as_deref().is_some_and(|t| !t.is_empty()) {
            break;
        }
        text = None;
    }
    if text.is_some() {
        let html = read_text(types, offer, HTML)?;
        return Ok(Some(ClipboardContent {
            text,
            html,
            files: vec![],
        }));
    }
    if let Some(image_mime) = select_image_mime(types) {
        let raw = receive_bytes(offer, image_mime, MAX_IMAGE_BYTES)?;
        if !raw.is_empty() {
            let (mime_type, ext, bytes) = normalize_outgoing_image(image_mime, raw);
            let cache_dir = paths::cache_dir().join("clipboard").join("local");
            let path = save_local_image(&cache_dir, ext, &bytes)?;
            return Ok(Some(ClipboardContent {
                files: vec![ClipboardFile { path, mime_type }],
                ..Default::default()
            }));
        }
    }
    let html = read_text(types, offer, HTML)?;
    Ok(html.map(|h| ClipboardContent {
        html: Some(h),
        ..Default::default()
    }))
}

fn local_files(list: &str) -> Vec<ClipboardFile> {
    list.lines()
        .filter_map(|s| Url::parse(s).ok()?.to_file_path().ok())
        .filter(|path| path.is_file())
        .map(|path| ClipboardFile {
            mime_type: guess_mime(&path).into(),
            path,
        })
        .collect()
}

fn concrete_image_mime(declared: &str, path: &Path, bytes: &[u8]) -> Option<String> {
    let lower = declared.to_ascii_lowercase();
    if lower.starts_with("image/") && lower != "image/*" && lower != "image/universal-bmp" {
        return Some(if lower == "image/jpg" {
            "image/jpeg".into()
        } else {
            lower
        });
    }
    if let Ok(fmt) = image::guess_format(bytes) {
        return Some(fmt.to_mime_type().to_owned());
    }
    let guessed = guess_mime(path);
    guessed.starts_with("image/").then(|| guessed.to_owned())
}

pub async fn write(content: ClipboardContent) -> Result<Vec<[u8; 32]>> {
    spawn_blocking(move || {
        let mut sources = Vec::new();
        let mut image_hashes = Vec::new();
        let mut add_bytes = |mime: &str, bytes: Vec<u8>| {
            sources.push(MimeSource {
                source: Source::Bytes(bytes.into()),
                mime_type: MimeType::Specific(mime.to_owned()),
            })
        };
        if let Some(text) = content.text {
            add_bytes(TEXT, text.into_bytes());
        }
        if let Some(html) = content.html {
            add_bytes(HTML, html.into_bytes());
        }
        if !content.files.is_empty() {
            let mut list = String::new();
            for file in &content.files {
                let url = Url::from_file_path(&file.path)
                    .map_err(|_| anyhow::anyhow!("invalid clipboard file path"))?;
                list.push_str(url.as_str());
                list.push_str("\r\n");
            }
            add_bytes(URIS, list.into_bytes());

            // Offer concrete image/* + image/png bytes for single-image clipboard entries so
            // Wayland apps (browsers, editors, chat clients) can paste images directly.
            if content.files.len() == 1 {
                let file = &content.files[0];
                let looks_image = file.mime_type.to_ascii_lowercase().starts_with("image/")
                    || guess_mime(&file.path).starts_with("image/");
                if looks_image
                    && let Ok(meta) = std::fs::metadata(&file.path)
                    && meta.is_file()
                    && meta.len() > 0
                    && meta.len() <= MAX_IMAGE_BYTES
                    && let Ok(bytes) = std::fs::read(&file.path)
                {
                    let mime = concrete_image_mime(&file.mime_type, &file.path, &bytes);
                    image_hashes.push(hash_payload_bytes(&bytes));
                    if mime.as_deref() == Some(PNG) {
                        add_bytes(PNG, bytes);
                    } else {
                        let png_bytes = encode_png(&bytes);
                        if let Some(m) = mime {
                            add_bytes(&m, bytes);
                        }
                        if let Some(png) = png_bytes {
                            image_hashes.push(hash_payload_bytes(&png));
                            add_bytes(PNG, png);
                        }
                    }
                }
            }
        }
        add_bytes(ORIGIN, TOKEN.as_bytes().to_vec());
        ensure!(sources.len() > 1, "empty clipboard selection");
        let mut options = Options::new();
        options.omit_additional_text_mime_types(
            !sources
                .iter()
                .any(|s| matches!(&s.mime_type, MimeType::Specific(t) if t == TEXT)),
        );
        options.copy_multi(sources)?;
        Ok(image_hashes)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_accepts_only_local_files() {
        let path = std::env::temp_dir().join(format!("{} foo #.txt", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"test").unwrap();
        let uri = Url::from_file_path(&path).unwrap();
        let files = local_files(&format!(
            "# comment\r\nhttps://example.org/\r\nfile://other/home/\r\n{uri}\r\n"
        ));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            files,
            vec![ClipboardFile {
                path,
                mime_type: "text/plain".into()
            }]
        );
    }

    #[test]
    fn select_image_mime_prefers_png_then_jpeg_then_other_raster() {
        let offered = vec![
            "image/bmp".to_owned(),
            "image/jpeg".to_owned(),
            "image/png".to_owned(),
        ];
        assert_eq!(select_image_mime(&offered), Some("image/png"));

        let no_png = vec!["image/webp".to_owned(), "image/jpeg".to_owned()];
        assert_eq!(select_image_mime(&no_png), Some("image/jpeg"));

        let webp_only = vec!["text/html".to_owned(), "image/webp".to_owned()];
        assert_eq!(select_image_mime(&webp_only), Some("image/webp"));

        let svg_only = vec!["text/plain".to_owned(), "image/svg+xml".to_owned()];
        assert_eq!(select_image_mime(&svg_only), None);
    }

    #[test]
    fn transcodes_webp_to_png_for_outgoing_clipboard() {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut webp = Vec::new();
        img.write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
            .unwrap();
        let (mime, ext, bytes) = normalize_outgoing_image("image/webp", webp);
        assert_eq!(mime, "image/png");
        assert_eq!(ext, "png");
        assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::Png);
    }
}
