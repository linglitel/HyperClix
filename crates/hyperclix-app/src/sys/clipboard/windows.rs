//! Windows clipboard monitor and writer via Win32 `AddClipboardFormatListener` + `CF_HDROP`.
use crate::clipboard::hash_payload_bytes;
use anyhow::{Context, Result, anyhow, ensure};
use hyperclix_core::{ClipboardContent, ClipboardFile, features::guess_mime, paths};
use image::ImageFormat;
use std::{
    ffi::c_void,
    fs::OpenOptions,
    io::{Cursor, Write},
    mem::size_of,
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::{
            DataExchange::{
                AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
                GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
                RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
            },
            LibraryLoader::GetModuleHandleW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT},
        },
        UI::{
            Shell::{DROPFILES, DragQueryFileW, HDROP},
            WindowsAndMessaging::{
                CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, PostMessageW,
                PostQuitMessage, RegisterClassExW, SetWindowLongPtrW, TranslateMessage,
                WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_CREATE, WM_DESTROY,
                WNDCLASSEXW,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const LOCAL_IMAGE_CACHE_LIMIT: usize = 16;
const OPEN_CLIPBOARD_RETRIES: usize = 8;
const OPEN_CLIPBOARD_DELAY: Duration = Duration::from_millis(15);
const DRAGDROP_GET_FILES_COUNT: u32 = 0xFFFF_FFFF;

static TOKEN: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
static LAST_WRITTEN_SEQ: AtomicU32 = AtomicU32::new(0);

static FMT_ORIGIN: LazyLock<u32> =
    LazyLock::new(|| register_format(w!("application/x-hyperclix-origin")));
static FMT_HTML: LazyLock<u32> = LazyLock::new(|| register_format(w!("HTML Format")));
static FMT_PNG: LazyLock<u32> = LazyLock::new(|| register_format(w!("PNG")));
static FMT_JFIF: LazyLock<u32> = LazyLock::new(|| register_format(w!("JFIF")));
static FMT_GIF: LazyLock<u32> = LazyLock::new(|| register_format(w!("GIF")));

fn register_format(name: PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

pub async fn available() -> bool {
    true
}

pub struct Monitor {
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
    pub rx: mpsc::Receiver<ClipboardContent>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(handle) = self.thread.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || {
                    let _ = handle.join();
                });
            } else {
                let _ = handle.join();
            }
        }
    }
}

struct ListenerState {
    tx: mpsc::Sender<ClipboardContent>,
    last_seen_seq: u32,
}

impl Monitor {
    pub async fn start() -> Result<Self> {
        let (tx, rx) = mpsc::channel(4);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<isize>>();
        let thread = thread::Builder::new()
            .name("win32-clipboard".into())
            .spawn(move || run_listener_loop(tx, ready_tx))
            .context("spawn Win32 clipboard thread")?;

        let hwnd = match ready_rx.await {
            Ok(Ok(hwnd)) => hwnd,
            Ok(Err(err)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                return Err(err);
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                return Err(anyhow!("Win32 clipboard thread exited unexpectedly"));
            }
        };

        Ok(Self {
            hwnd,
            thread: Some(thread),
            rx,
        })
    }
}

fn run_listener_loop(tx: mpsc::Sender<ClipboardContent>, ready_tx: oneshot::Sender<Result<isize>>) {
    let init = (|| -> Result<HWND> {
        let hmodule = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
        let hinstance = HINSTANCE(hmodule.0);
        let class_name = w!("HyperClixClipboardListener");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(clipboard_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        // Capture current sequence number so content predating opt-in is never exported.
        let state = Box::new(ListenerState {
            tx,
            last_seen_seq: unsafe { GetClipboardSequenceNumber() },
        });
        let state_ptr = Box::into_raw(state);

        let hwnd = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("HyperClixClipboard"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance),
                Some(state_ptr as *const c_void),
            )
        } {
            Ok(hwnd) => hwnd,
            Err(err) => {
                unsafe {
                    drop(Box::from_raw(state_ptr));
                }
                return Err(err).context("CreateWindowExW for clipboard listener");
            }
        };

        if let Err(err) = unsafe { AddClipboardFormatListener(hwnd) } {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(err).context("AddClipboardFormatListener");
        }
        Ok(hwnd)
    })();

    let hwnd = match init {
        Ok(hwnd) => {
            let _ = ready_tx.send(Ok(hwnd.0 as isize));
            hwnd
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let _ = hwnd;
}

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
            }
        }
        return LRESULT(0);
    }

    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
    if !ptr.is_null() {
        let state = unsafe { &mut *ptr };
        if msg == WM_CLIPBOARDUPDATE {
            let seq = unsafe { GetClipboardSequenceNumber() };
            if seq != 0
                && seq != state.last_seen_seq
                && seq != LAST_WRITTEN_SEQ.load(Ordering::Acquire)
            {
                state.last_seen_seq = seq;
                match read_clipboard(Some(hwnd)) {
                    Ok(Some(content)) => {
                        if let Err(mpsc::error::TrySendError::Closed(_)) =
                            state.tx.try_send(content)
                        {
                            unsafe {
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => tracing::warn!("unable to read Windows clipboard: {err:#}"),
                }
            }
            return LRESULT(0);
        }
        if msg == WM_CLOSE {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open(owner: Option<HWND>) -> Result<Self> {
        for attempt in 0..OPEN_CLIPBOARD_RETRIES {
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Ok(Self);
            }
            if attempt + 1 < OPEN_CLIPBOARD_RETRIES {
                thread::sleep(OPEN_CLIPBOARD_DELAY);
            }
        }
        Err(anyhow!("OpenClipboard failed after retries"))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct LockedGlobal {
    global: HGLOBAL,
    ptr: *const u8,
    len: usize,
}

impl LockedGlobal {
    fn lock(global: HGLOBAL) -> Option<Self> {
        let len = unsafe { GlobalSize(global) };
        let ptr = unsafe { GlobalLock(global) };
        if ptr.is_null() {
            return None;
        }
        Some(Self {
            global,
            ptr: ptr as *const u8,
            len,
        })
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for LockedGlobal {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalUnlock(self.global);
        }
    }
}

fn format_available(format: u32) -> bool {
    format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

fn get_clipboard_bytes(format: u32) -> Option<LockedGlobal> {
    if !format_available(format) {
        return None;
    }
    let handle = unsafe { GetClipboardData(format) }.ok()?;
    LockedGlobal::lock(HGLOBAL(handle.0))
}

fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<()> {
    ensure!(
        format != 0 && !bytes.is_empty(),
        "invalid clipboard format or empty payload"
    );
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).context("GlobalAlloc")?;
        let ptr = GlobalLock(global);
        if ptr.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(global));
            return Err(anyhow!("GlobalLock returned null"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(global);
        if let Err(err) = SetClipboardData(format, Some(HANDLE(global.0))) {
            let _ = windows::Win32::Foundation::GlobalFree(Some(global));
            return Err(err).context("SetClipboardData");
        }
    }
    Ok(())
}

fn read_clipboard(owner: Option<HWND>) -> Result<Option<ClipboardContent>> {
    let _clip = ClipboardGuard::open(owner)?;

    if let Some(origin) = get_clipboard_bytes(*FMT_ORIGIN) {
        let raw = trim_nul_bytes(origin.as_bytes());
        if raw == TOKEN.as_bytes() {
            return Ok(None);
        }
    }

    if let Some(files) = read_hdrop_files()
        && !files.is_empty()
    {
        return Ok(Some(ClipboardContent {
            files,
            ..Default::default()
        }));
    }

    if let Some(text) = read_unicode_text()?
        && !text.is_empty()
    {
        let html = read_html_fragment();
        return Ok(Some(ClipboardContent {
            text: Some(text),
            html,
            files: Vec::new(),
        }));
    }

    if let Some((mime_type, ext, bytes)) = read_image_bytes()? {
        let cache_dir = paths::cache_dir().join("clipboard").join("local");
        let path = save_local_image(&cache_dir, ext, &bytes)?;
        return Ok(Some(ClipboardContent {
            files: vec![ClipboardFile { path, mime_type }],
            ..Default::default()
        }));
    }

    Ok(read_html_fragment().map(|html| ClipboardContent {
        html: Some(html),
        ..Default::default()
    }))
}

fn trim_nul_bytes(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

fn read_hdrop_files() -> Option<Vec<ClipboardFile>> {
    if !format_available(CF_HDROP.0 as u32) {
        return None;
    }
    let handle = unsafe { GetClipboardData(CF_HDROP.0 as u32) }.ok()?;
    let hdrop = HDROP(handle.0);
    let count = unsafe { DragQueryFileW(hdrop, DRAGDROP_GET_FILES_COUNT, None) };
    let mut files = Vec::new();
    for idx in 0..count {
        let len = unsafe { DragQueryFileW(hdrop, idx, None) } as usize;
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; len + 1];
        let copied = unsafe { DragQueryFileW(hdrop, idx, Some(&mut buf)) } as usize;
        if copied == 0 {
            continue;
        }
        let path = PathBuf::from(String::from_utf16_lossy(&buf[..copied]));
        if path.is_file() {
            files.push(ClipboardFile {
                mime_type: guess_mime(&path).into(),
                path,
            });
        }
    }
    Some(files)
}

fn read_unicode_text() -> Result<Option<String>> {
    let Some(locked) = get_clipboard_bytes(CF_UNICODETEXT.0 as u32) else {
        return Ok(None);
    };
    let bytes = locked.as_bytes();
    ensure!(
        bytes.len() <= MAX_TEXT_BYTES.saturating_mul(2),
        "clipboard text payload too large"
    );
    let words: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
        .take_while(|&u| u != 0)
        .collect();
    let text = String::from_utf16_lossy(&words).replace("\r\n", "\n");
    ensure!(text.len() <= MAX_TEXT_BYTES, "clipboard text too large");
    Ok(Some(text))
}

fn read_html_fragment() -> Option<String> {
    let locked = get_clipboard_bytes(*FMT_HTML)?;
    let raw = trim_nul_bytes(locked.as_bytes());
    if raw.len() > MAX_TEXT_BYTES {
        return None;
    }
    parse_cf_html(raw)
}

fn read_image_bytes() -> Result<Option<(String, &'static str, Vec<u8>)>> {
    for (fmt, mime, ext) in [
        (*FMT_PNG, "image/png", "png"),
        (*FMT_JFIF, "image/jpeg", "jpg"),
        (*FMT_GIF, "image/gif", "gif"),
    ] {
        if let Some(locked) = get_clipboard_bytes(fmt) {
            let raw = locked.as_bytes();
            if !raw.is_empty() && (raw.len() as u64) <= MAX_IMAGE_BYTES {
                return Ok(Some((mime.to_owned(), ext, raw.to_vec())));
            }
        }
    }
    for dib_fmt in [CF_DIBV5.0 as u32, CF_DIB.0 as u32] {
        if let Some(locked) = get_clipboard_bytes(dib_fmt) {
            let raw = locked.as_bytes();
            if !raw.is_empty()
                && (raw.len() as u64) <= MAX_IMAGE_BYTES
                && let Some(bmp) = dib_to_bmp(raw)
            {
                if let Some(png) = encode_png(&bmp) {
                    return Ok(Some(("image/png".to_owned(), "png", png)));
                }
                return Ok(Some(("image/bmp".to_owned(), "bmp", bmp)));
            }
        }
    }
    Ok(None)
}

pub async fn write(content: ClipboardContent) -> Result<Vec<[u8; 32]>> {
    spawn_blocking(move || {
        let mut image_hashes = Vec::new();
        let mut payloads: Vec<(u32, Vec<u8>)> = Vec::new();

        if let Some(text) = content.text {
            let normalized = text.replace('\0', " ").replace("\r\n", "\n");
            let crlf = normalized.replace('\n', "\r\n");
            let mut bytes = Vec::with_capacity((crlf.len() + 1) * 2);
            for u in crlf.encode_utf16().chain(std::iter::once(0u16)) {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            payloads.push((CF_UNICODETEXT.0 as u32, bytes));
        }

        if let Some(html) = content.html
            && *FMT_HTML != 0
        {
            payloads.push((*FMT_HTML, format_cf_html(&html)));
        }

        if !content.files.is_empty() {
            payloads.push((CF_HDROP.0 as u32, build_dropfiles(&content.files)));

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
                    image_hashes.push(hash_payload_bytes(&bytes));
                    if let Ok(img) = image::load_from_memory(&bytes) {
                        let png = if image::guess_format(&bytes).ok() == Some(ImageFormat::Png) {
                            bytes
                        } else {
                            let mut out = Vec::new();
                            if img
                                .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
                                .is_ok()
                            {
                                image_hashes.push(hash_payload_bytes(&out));
                                out
                            } else {
                                Vec::new()
                            }
                        };
                        if !png.is_empty() && *FMT_PNG != 0 {
                            payloads.push((*FMT_PNG, png));
                        }
                        if let Some(dib) = encode_dib(&img) {
                            payloads.push((CF_DIB.0 as u32, dib));
                        }
                    }
                }
            }
        }

        ensure!(!payloads.is_empty(), "empty clipboard selection");
        if *FMT_ORIGIN != 0 {
            payloads.push((*FMT_ORIGIN, TOKEN.as_bytes().to_vec()));
        }

        let _clip = ClipboardGuard::open(None)?;
        unsafe { EmptyClipboard() }.context("EmptyClipboard")?;
        for (format, bytes) in payloads {
            set_clipboard_bytes(format, &bytes)?;
        }
        LAST_WRITTEN_SEQ.store(unsafe { GetClipboardSequenceNumber() }, Ordering::Release);
        Ok(image_hashes)
    })
    .await?
}

fn encode_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn encode_dib(img: &image::DynamicImage) -> Option<Vec<u8>> {
    let mut bmp = Vec::new();
    img.write_to(&mut Cursor::new(&mut bmp), ImageFormat::Bmp)
        .ok()?;
    (bmp.len() > 14).then(|| bmp.split_off(14))
}

/// Prepend a 14-byte BITMAPFILEHEADER to a Win32 DIB (`CF_DIB` / `CF_DIBV5`).
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    if header_size < 40 || (header_size as usize) > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);

    let color_table_bytes = if bit_count <= 8 {
        let entries = if colors_used == 0 {
            1u32 << bit_count
        } else {
            colors_used
        };
        entries.checked_mul(4)?
    } else if header_size == 40 && compression == 3 {
        // BI_BITFIELDS appends three 32-bit masks after a v1 BITMAPINFOHEADER.
        12
    } else {
        0
    };

    let pixel_offset = 14u32
        .checked_add(header_size)?
        .checked_add(color_table_bytes)?;
    let file_size = 14u32.checked_add(u32::try_from(dib.len()).ok()?)?;

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&[0u8; 4]);
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

fn build_dropfiles(files: &[ClipboardFile]) -> Vec<u8> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };
    let mut out = Vec::with_capacity(size_of::<DROPFILES>() + files.len() * 64);
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            (&header as *const DROPFILES).cast::<u8>(),
            size_of::<DROPFILES>(),
        )
    };
    out.extend_from_slice(header_bytes);
    for file in files {
        let raw = file.path.to_string_lossy();
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        for u in clean.encode_utf16().chain(std::iter::once(0u16)) {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn format_cf_html(fragment: &str) -> Vec<u8> {
    const PREFIX: &str = "<html><body><!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment--></body></html>";
    // Fixed 10-digit byte offsets make header length deterministic (105 bytes).
    const HEADER_TEMPLATE_LEN: usize = 105;

    let start_html = HEADER_TEMPLATE_LEN;
    let start_fragment = start_html + PREFIX.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + SUFFIX.len();

    let header = format!(
        "Version:0.9\r\n\
         StartHTML:{start_html:010}\r\n\
         EndHTML:{end_html:010}\r\n\
         StartFragment:{start_fragment:010}\r\n\
         EndFragment:{end_fragment:010}\r\n"
    );
    debug_assert_eq!(header.len(), HEADER_TEMPLATE_LEN);

    let mut out = Vec::with_capacity(end_html + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(PREFIX.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(SUFFIX.as_bytes());
    out.push(0);
    out
}

fn parse_cf_html(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut start_frag = None;
    let mut end_frag = None;
    for line in text.lines().take(12) {
        if let Some(v) = line.strip_prefix("StartFragment:") {
            start_frag = v.trim().parse::<usize>().ok();
        } else if let Some(v) = line.strip_prefix("EndFragment:") {
            end_frag = v.trim().parse::<usize>().ok();
        }
    }
    if let (Some(s), Some(e)) = (start_frag, end_frag)
        && s < e
        && e <= raw.len()
        && let Ok(frag) = std::str::from_utf8(&raw[s..e])
    {
        return Some(frag.to_owned());
    }
    if let Some((_, rest)) = text.split_once("<!--StartFragment-->")
        && let Some((frag, _)) = rest.split_once("<!--EndFragment-->")
    {
        return Some(frag.to_owned());
    }
    (!text.is_empty()).then(|| text.to_owned())
}

fn save_local_image(cache_dir: &Path, ext: &str, bytes: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(cache_dir)?;
    let path = cache_dir.join(format!("clip-{}.{ext}", uuid::Uuid::new_v4().simple()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf_html_roundtrip_handles_multibyte_utf8() {
        let fragment = "<b>你好</b> &amp; HyperClix";
        let wire = format_cf_html(fragment);
        assert_eq!(wire.last(), Some(&0));
        let parsed = parse_cf_html(trim_nul_bytes(&wire)).unwrap();
        assert_eq!(parsed, fragment);
    }

    #[test]
    fn dib_roundtrips_through_bmp_and_png() {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            4,
            3,
            image::Rgba([20, 120, 220, 255]),
        ));
        let dib = encode_dib(&img).unwrap();
        let bmp = dib_to_bmp(&dib).unwrap();
        assert!(bmp.starts_with(b"BM"));
        let png = encode_png(&bmp).unwrap();
        assert_eq!(image::guess_format(&png).unwrap(), ImageFormat::Png);
    }

    #[test]
    fn dropfiles_encodes_utf16_double_nul_paths() {
        let files = vec![
            ClipboardFile {
                path: PathBuf::from(r"\\?\C:\Temp\a.txt"),
                mime_type: "text/plain".into(),
            },
            ClipboardFile {
                path: PathBuf::from(r"C:\Temp\测试.png"),
                mime_type: "image/png".into(),
            },
        ];
        let raw = build_dropfiles(&files);
        assert!(raw.len() > size_of::<DROPFILES>());
        let payload = &raw[size_of::<DROPFILES>()..];
        let words: Vec<u16> = payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
            .collect();
        assert_eq!(&words[words.len() - 2..], &[0, 0]);
        let decoded: Vec<String> = words[..words.len() - 1]
            .split(|&u| u == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(decoded, vec![r"C:\Temp\a.txt", r"C:\Temp\测试.png"]);
    }
}
