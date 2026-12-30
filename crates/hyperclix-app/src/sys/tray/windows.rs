//! Dynamic Windows system tray menu via Win32 `Shell_NotifyIconW` on a dedicated message thread.
use crate::{Lifecycle, TraySession, TraySnapshot, i18n::Language};
use anyhow::{Context, Result, anyhow};
use hyperclix_core::LinkKind;
use std::{
    ffi::c_void,
    mem::size_of,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};
use tokio::sync::{mpsc::UnboundedSender, oneshot};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject, GetDC, HGDIOBJ, ReleaseDC,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        },
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CREATESTRUCTW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
                DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
                GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
                HICON, HMENU, ICONINFO, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
                MF_UNCHECKED, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
                RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, SetWindowLongPtrW,
                TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
                TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
                WM_CONTEXTMENU, WM_CREATE, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
                WM_SETTINGCHANGE, WNDCLASSEXW,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

const TRAY_UID: u32 = 1;
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_TRAY_UPDATE: u32 = WM_APP + 2;
const WM_TRAY_QUIT: u32 = WM_APP + 3;

struct SharedTray {
    language: Language,
    snapshot: TraySnapshot,
    tx: UnboundedSender<Lifecycle>,
}

struct WindowData {
    shared: Arc<Mutex<SharedTray>>,
    taskbar_created_msg: u32,
    light_taskbar: bool,
    icon_idle: HICON,
    icon_connected: HICON,
    added: bool,
}

impl WindowData {
    fn new(shared: Arc<Mutex<SharedTray>>, taskbar_created_msg: u32) -> Result<Self> {
        let light_taskbar = query_system_uses_light_theme();
        let (icon_idle, icon_connected) = create_tray_icons(light_taskbar)?;
        Ok(Self {
            shared,
            taskbar_created_msg,
            light_taskbar,
            icon_idle,
            icon_connected,
            added: false,
        })
    }

    fn reload_icons_if_theme_changed(&mut self) {
        let next = query_system_uses_light_theme();
        if next == self.light_taskbar {
            return;
        }
        if let Ok((idle, connected)) = create_tray_icons(next) {
            unsafe {
                let _ = DestroyIcon(self.icon_idle);
                let _ = DestroyIcon(self.icon_connected);
            }
            self.icon_idle = idle;
            self.icon_connected = connected;
            self.light_taskbar = next;
        }
    }

    fn build_nid(&self, hwnd: HWND) -> NOTIFYICONDATAW {
        let (connected, tip) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let connected = !guard.snapshot.sessions.is_empty();
            let tip = status_summary(&guard.snapshot, guard.language);
            (connected, format!("HyperClix — {tip}"))
        };
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: if connected {
                self.icon_connected
            } else {
                self.icon_idle
            },
            ..Default::default()
        };
        write_wide_fixed(&tip, &mut nid.szTip);
        nid
    }

    fn add_icon(&mut self, hwnd: HWND) -> bool {
        let nid = self.build_nid(hwnd);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
        self.added = ok;
        ok
    }

    fn update_icon(&mut self, hwnd: HWND) {
        let nid = self.build_nid(hwnd);
        if self.added {
            if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.as_bool() {
                self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
            }
        } else {
            self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
        }
    }

    fn remove_icon(&mut self, hwnd: HWND) {
        if self.added {
            let nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: TRAY_UID,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
    }

    fn show_context_menu(&self, hwnd: HWND) {
        let (lang, snapshot, tx) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (guard.language, guard.snapshot.clone(), guard.tx.clone())
        };
        let Ok((menu, actions)) = build_popup_menu(lang, &snapshot) else {
            return;
        };
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            if cmd.0 > 0
                && let Some(action) = actions.get((cmd.0 as usize) - 1)
            {
                let _ = tx.send(action.clone());
            }
        }
    }
}

impl Drop for WindowData {
    fn drop(&mut self) {
        unsafe {
            if !self.icon_idle.is_invalid() {
                let _ = DestroyIcon(self.icon_idle);
            }
            if !self.icon_connected.is_invalid() {
                let _ = DestroyIcon(self.icon_connected);
            }
        }
    }
}

pub struct TrayHandle {
    shared: Arc<Mutex<SharedTray>>,
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    pub async fn start(tx: UnboundedSender<Lifecycle>, language: Language) -> Result<Self> {
        let shared = Arc::new(Mutex::new(SharedTray {
            language,
            snapshot: TraySnapshot::default(),
            tx,
        }));
        let shared_thread = Arc::clone(&shared);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<isize>>();

        let thread = thread::Builder::new()
            .name("hyperclix-tray".into())
            .spawn(move || run_tray_loop(shared_thread, ready_tx))
            .context("spawn Windows tray thread")?;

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
                return Err(anyhow!("Windows tray thread exited unexpectedly"));
            }
        };

        Ok(Self {
            shared,
            hwnd,
            thread: Some(thread),
        })
    }

    pub async fn set_language(&self, language: Language) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .language = language;
        self.post(WM_TRAY_UPDATE);
    }

    pub async fn set_snapshot(&self, snapshot: TraySnapshot) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot = snapshot;
        self.post(WM_TRAY_UPDATE);
    }

    pub async fn shutdown(mut self) {
        self.post(WM_TRAY_QUIT);
        self.hwnd = 0;
        if let Some(handle) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }

    fn post(&self, msg: u32) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.post(WM_TRAY_QUIT);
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

fn run_tray_loop(shared: Arc<Mutex<SharedTray>>, ready_tx: oneshot::Sender<Result<isize>>) {
    let init = (|| -> Result<HWND> {
        let hmodule = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
        let hinstance = HINSTANCE(hmodule.0);
        let class_name = w!("HyperClixTrayWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        unsafe {
            // Re-registration in the same process (e.g. across tests) returns 0 with
            // ERROR_CLASS_ALREADY_EXISTS; CreateWindowExW verifies the class exists.
            let _ = RegisterClassExW(&wc);
        }

        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        let data = Box::new(WindowData::new(shared, taskbar_created)?);
        let data_ptr = Box::into_raw(data);

        // Hidden top-level window (not HWND_MESSAGE) so it receives TaskbarCreated broadcasts.
        let hwnd = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("HyperClixTray"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                Some(data_ptr as *const c_void),
            )
        } {
            Ok(hwnd) => hwnd,
            Err(err) => {
                unsafe {
                    drop(Box::from_raw(data_ptr));
                }
                return Err(err).context("CreateWindowExW for tray");
            }
        };

        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowData;
        if ptr.is_null() || !unsafe { (*ptr).add_icon(hwnd) } {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(anyhow!("Shell_NotifyIconW(NIM_ADD) failed"));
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

unsafe extern "system" fn tray_wnd_proc(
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

    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowData;
    if !ptr.is_null() {
        let data = unsafe { &mut *ptr };
        if msg == WM_TRAY_CALLBACK {
            match lparam.0 as u32 {
                WM_LBUTTONUP => {
                    let tx = data
                        .shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .tx
                        .clone();
                    let _ = tx.send(Lifecycle::Open);
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => data.show_context_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        if msg == WM_TRAY_UPDATE {
            data.update_icon(hwnd);
            return LRESULT(0);
        }
        if msg == WM_TRAY_QUIT {
            data.remove_icon(hwnd);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        if msg == WM_SETTINGCHANGE {
            data.reload_icons_if_theme_changed();
            data.update_icon(hwnd);
            return LRESULT(0);
        }
        if data.taskbar_created_msg != 0 && msg == data.taskbar_created_msg {
            let _ = data.add_icon(hwnd);
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            data.remove_icon(hwnd);
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn write_wide_fixed(src: &str, dst: &mut [u16]) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_units = dst.len() - 1;
    for (slot, unit) in dst.iter_mut().take(max_units).zip(src.encode_utf16()) {
        *slot = unit;
    }
}

fn link_label(lang: Language, kind: LinkKind) -> String {
    match kind {
        LinkKind::Lan => lang.text("tray.lan").to_owned(),
        LinkKind::Direct => "Wi-Fi Direct".to_owned(),
        LinkKind::Ble => lang.text("tray.bluetooth").to_owned(),
    }
}

fn status_summary(snapshot: &TraySnapshot, lang: Language) -> String {
    let count = snapshot.sessions.len();
    if count == 0 {
        lang.text("tray.notConnected").to_owned()
    } else if count == 1 {
        let s = &snapshot.sessions[0];
        format!("{} ({})", s.device_name, link_label(lang, s.link_kind))
    } else {
        lang.format("tray.connectedCount", &[("count", &count.to_string())])
    }
}

fn append_action(
    menu: HMENU,
    actions: &mut Vec<Lifecycle>,
    label: &str,
    action: Lifecycle,
    enabled: bool,
    checked: Option<bool>,
) -> Result<()> {
    actions.push(action);
    let id = actions.len();
    let mut flags = MF_STRING;
    if !enabled {
        flags |= MF_GRAYED;
    }
    if let Some(is_checked) = checked {
        flags |= if is_checked { MF_CHECKED } else { MF_UNCHECKED };
    }
    let wide = wide_null(label);
    unsafe { AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr())) }.context("AppendMenuW")
}

fn append_session_items(
    menu: HMENU,
    actions: &mut Vec<Lifecycle>,
    lang: Language,
    s: &TraySession,
) -> Result<()> {
    let ip_link = s.link_kind != LinkKind::Ble;
    append_action(
        menu,
        actions,
        lang.text("tray.mirrorScreen"),
        Lifecycle::MirrorDesktop(s.session_id.clone()),
        ip_link,
        None,
    )?;
    append_action(
        menu,
        actions,
        lang.text("tray.clipboardSync"),
        Lifecycle::ToggleClipboard(s.session_id.clone(), !s.clipboard_enabled),
        true,
        Some(s.clipboard_enabled),
    )?;
    append_action(
        menu,
        actions,
        lang.text("tray.appRelay"),
        Lifecycle::ToggleRelay(s.session_id.clone(), !s.relay_enabled),
        ip_link,
        Some(s.relay_enabled),
    )?;
    append_action(
        menu,
        actions,
        lang.text("tray.calling"),
        Lifecycle::ToggleCalling(s.session_id.clone(), !s.calling_enabled),
        ip_link,
        Some(s.calling_enabled),
    )?;
    append_action(
        menu,
        actions,
        lang.text("tray.disconnect"),
        Lifecycle::Disconnect(s.session_id.clone()),
        true,
        None,
    )?;
    Ok(())
}

fn build_popup_menu(lang: Language, snapshot: &TraySnapshot) -> Result<(HMENU, Vec<Lifecycle>)> {
    let menu = unsafe { CreatePopupMenu() }.context("CreatePopupMenu")?;
    let mut actions = Vec::new();
    let res = (|| -> Result<()> {
        let status = wide_null(&status_summary(snapshot, lang));
        unsafe {
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(status.as_ptr()))
                .context("AppendMenuW status")?;
        }

        let count = snapshot.sessions.len();
        if count == 1 {
            unsafe {
                AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            }
            append_session_items(menu, &mut actions, lang, &snapshot.sessions[0])?;
        } else if count > 1 {
            unsafe {
                AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            }
            for s in &snapshot.sessions {
                let sub = unsafe { CreatePopupMenu() }.context("CreatePopupMenu submenu")?;
                if let Err(err) = append_session_items(sub, &mut actions, lang, s) {
                    unsafe {
                        let _ = DestroyMenu(sub);
                    }
                    return Err(err);
                }
                let label = wide_null(&format!(
                    "{} ({})",
                    s.device_name,
                    link_label(lang, s.link_kind)
                ));
                if let Err(err) =
                    unsafe { AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(label.as_ptr())) }
                {
                    unsafe {
                        let _ = DestroyMenu(sub);
                    }
                    return Err(err).context("AppendMenuW submenu");
                }
            }
            append_action(
                menu,
                &mut actions,
                lang.text("tray.disconnectAll"),
                Lifecycle::DisconnectAll,
                true,
                None,
            )?;
        }

        unsafe {
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        }
        append_action(
            menu,
            &mut actions,
            lang.text("tray.openReceived"),
            Lifecycle::OpenReceivedDir,
            true,
            None,
        )?;
        append_action(
            menu,
            &mut actions,
            lang.text("tray.openApp"),
            Lifecycle::Open,
            true,
            None,
        )?;
        append_action(
            menu,
            &mut actions,
            lang.text("tray.quit"),
            Lifecycle::Quit,
            true,
            None,
        )?;
        Ok(())
    })();

    if let Err(err) = res {
        unsafe {
            let _ = DestroyMenu(menu);
        }
        return Err(err);
    }
    Ok((menu, actions))
}

fn query_system_uses_light_theme() -> bool {
    let mut val = 0u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut val as *mut u32).cast()),
            Some(&mut size),
        )
    };
    status.is_ok() && val != 0
}

fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Render an anti-aliased premultiplied BGRA smartphone outline + status dot tray icon.
fn render_tray_icon_bgra(size: i32, connected: bool, light_taskbar: bool) -> Vec<u8> {
    const STROKE_W: f32 = 1.85;
    const DOT_CX: f32 = 18.8;
    const DOT_CY: f32 = 19.2;
    const DOT_R: f32 = 3.0;
    const CUTOUT_R: f32 = DOT_R + 1.15;

    let stroke_rgb = if light_taskbar {
        (24.0_f32, 24.0_f32, 27.0_f32)
    } else {
        (244.0_f32, 244.0_f32, 245.0_f32)
    };
    let dot_rgb = if connected {
        (46.0_f32, 204.0_f32, 113.0_f32)
    } else {
        stroke_rgb
    };

    let px_unit = 24.0 / size as f32;
    let mut data = vec![0u8; (size * size * 4) as usize];

    for y in 0..size {
        let py = (y as f32 + 0.5) * px_unit;
        for x in 0..size {
            let px = (x as f32 + 0.5) * px_unit;
            let d_box = sd_rounded_box(px, py, 12.0, 12.0, 7.0, 10.0, 2.2).abs() - STROKE_W * 0.5;
            let d_home = (px - 12.0).hypot(py - 18.0) - STROKE_W * 0.56;
            let d_phone = d_box.min(d_home);

            let dist_to_dot = (px - DOT_CX).hypot(py - DOT_CY);
            let a_dot = (0.5 - (dist_to_dot - DOT_R) / px_unit).clamp(0.0, 1.0);
            let cut_mask = (0.5 + (dist_to_dot - CUTOUT_R) / px_unit).clamp(0.0, 1.0);
            let a_phone = (0.5 - d_phone / px_unit).clamp(0.0, 1.0) * cut_mask;

            let out_a = a_dot + a_phone * (1.0 - a_dot);
            if out_a <= 0.0 {
                continue;
            }
            let rem = a_phone * (1.0 - a_dot);
            // Windows 32-bit alpha HICON expects premultiplied BGRA bytes.
            let r = (dot_rgb.0 * a_dot + stroke_rgb.0 * rem).clamp(0.0, 255.0);
            let g = (dot_rgb.1 * a_dot + stroke_rgb.1 * rem).clamp(0.0, 255.0);
            let b = (dot_rgb.2 * a_dot + stroke_rgb.2 * rem).clamp(0.0, 255.0);

            let idx = ((y * size + x) * 4) as usize;
            data[idx] = b.round() as u8;
            data[idx + 1] = g.round() as u8;
            data[idx + 2] = r.round() as u8;
            data[idx + 3] = (out_a * 255.0).round() as u8;
        }
    }
    data
}

fn create_hicon_from_bgra(size: i32, bgra: &[u8]) -> Result<HICON> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let hdc = GetDC(None);
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color_res = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        if !hdc.is_invalid() {
            let _ = ReleaseDC(None, hdc);
        }
        let hbm_color = color_res.context("CreateDIBSection for tray icon")?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            return Err(anyhow!("CreateDIBSection returned null pixel buffer"));
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        // 1-bpp monochrome AND mask, zero-filled with WORD-aligned scanlines.
        let mask_stride = (size as usize).div_ceil(16) * 2;
        let mask_bits = vec![0u8; mask_stride * (size as usize)];
        let hbm_mask = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast()));
        if hbm_mask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            return Err(anyhow!("CreateBitmap for tray icon mask failed"));
        }

        let icon_info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&icon_info);
        let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
        icon.context("CreateIconIndirect")
    }
}

fn create_tray_icons(light_taskbar: bool) -> Result<(HICON, HICON)> {
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }
        .clamp(16, 64)
        .max(32);
    let idle = create_hicon_from_bgra(size, &render_tray_icon_bgra(size, false, light_taskbar))?;
    let connected =
        match create_hicon_from_bgra(size, &render_tray_icon_bgra(size, true, light_taskbar)) {
            Ok(icon) => icon,
            Err(err) => {
                unsafe {
                    let _ = DestroyIcon(idle);
                }
                return Err(err);
            }
        };
    Ok((idle, connected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_distinct_tray_icons_and_builds_menu_actions() -> Result<()> {
        let idle = render_tray_icon_bgra(32, false, false);
        let connected = render_tray_icon_bgra(32, true, false);
        assert_eq!(idle.len(), 32 * 32 * 4);
        assert_ne!(idle, connected);

        let icon = create_hicon_from_bgra(32, &connected)?;
        unsafe {
            DestroyIcon(icon)?;
        }

        let snapshot = TraySnapshot {
            sessions: vec![TraySession {
                session_id: "sess-1".into(),
                device_name: "Phone 15".into(),
                link_kind: LinkKind::Lan,
                clipboard_enabled: true,
                relay_enabled: false,
                calling_enabled: false,
            }],
        };
        let (menu, actions) = build_popup_menu(Language::English, &snapshot)?;
        unsafe {
            DestroyMenu(menu)?;
        }
        assert_eq!(
            actions,
            vec![
                Lifecycle::MirrorDesktop("sess-1".into()),
                Lifecycle::ToggleClipboard("sess-1".into(), false),
                Lifecycle::ToggleRelay("sess-1".into(), true),
                Lifecycle::ToggleCalling("sess-1".into(), true),
                Lifecycle::Disconnect("sess-1".into()),
                Lifecycle::OpenReceivedDir,
                Lifecycle::Open,
                Lifecycle::Quit,
            ]
        );
        Ok(())
    }
}
