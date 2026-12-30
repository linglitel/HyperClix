//! Windows toast notifications (WinRT `ToastNotificationManager`) and Explorer file reveal.
use super::{instance::Instance, window::MAIN_APP_ID};
use anyhow::{Context, Result, anyhow, ensure};
use hyperclix_core::paths;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Once,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    thread::{self, JoinHandle},
};
use tokio::sync::{mpsc, oneshot};
use url::Url;
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::TypedEventHandler,
    UI::Notifications::{
        ToastActivatedEventArgs, ToastDismissedEventArgs, ToastFailedEventArgs, ToastNotification,
        ToastNotificationManager, ToastNotifier,
    },
    Win32::{
        System::{
            Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
                RegCreateKeyExW, RegSetValueExW,
            },
        },
        UI::Shell::{
            ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems,
            SetCurrentProcessExplicitAppUserModelID,
        },
    },
    core::{HSTRING, IInspectable, Interface as _, PCWSTR, h},
};

const APP_DISPLAY_NAME: &str = "HyperClix";
const TOAST_GROUP: &str = "hyperclix";
const TOAST_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/128x128.png");

static AUMID_INIT: Once = Once::new();

struct ComGuard(bool);

impl ComGuard {
    fn enter_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }

    fn enter_sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

enum Cmd {
    Show {
        title: String,
        body: String,
        actions: Vec<(String, String)>,
        timeout: i32,
        reply: oneshot::Sender<Result<u32>>,
    },
    Close {
        id: u32,
        reply: oneshot::Sender<Result<()>>,
    },
    Done(u32),
    Quit,
}

pub struct Backend {
    cmd_tx: std_mpsc::Sender<Cmd>,
    events: mpsc::UnboundedReceiver<(u32, Option<String>)>,
    thread: Option<JoinHandle<()>>,
}

impl Backend {
    pub async fn new(_instance: &Instance) -> Result<Self> {
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<Cmd>();
        let (event_tx, events) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();

        let cmd_for_worker = cmd_tx.clone();
        let thread = thread::Builder::new()
            .name("hyperclix-notify".into())
            .spawn(move || run_toast_worker(cmd_for_worker, cmd_rx, event_tx, ready_tx))
            .context("spawn Windows notification thread")?;

        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                cmd_tx,
                events,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(err)
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(anyhow!("Windows notification thread exited unexpectedly"))
            }
        }
    }

    pub async fn show(
        &self,
        title: &str,
        body: &str,
        actions: &[&str],
        timeout: i32,
    ) -> Result<u32> {
        let pairs = actions
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[key, label]| (key.to_owned(), label.to_owned()))
            .collect();
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Cmd::Show {
                title: title.to_owned(),
                body: body.to_owned(),
                actions: pairs,
                timeout,
                reply,
            })
            .map_err(|_| anyhow!("Windows notification worker stopped"))?;
        rx.await.context("Windows notification worker dropped")?
    }

    pub async fn close(&self, id: u32) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(Cmd::Close { id, reply })
            .map_err(|_| anyhow!("Windows notification worker stopped"))?;
        rx.await.context("Windows notification worker dropped")?
    }

    pub async fn next(&mut self) -> Result<(u32, Option<String>)> {
        self.events
            .recv()
            .await
            .context("notification stream closed")
    }

    pub async fn reveal(&self, uri: &Url) -> Result<()> {
        let path = uri
            .to_file_path()
            .map_err(|()| anyhow!("invalid file URI for Explorer reveal"))?;
        tokio::task::spawn_blocking(move || reveal_in_explorer(&path)).await?
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Quit);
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

fn run_toast_worker(
    cmd_tx: std_mpsc::Sender<Cmd>,
    cmd_rx: std_mpsc::Receiver<Cmd>,
    event_tx: mpsc::UnboundedSender<(u32, Option<String>)>,
    ready_tx: oneshot::Sender<Result<()>>,
) {
    let _com = ComGuard::enter_mta();
    let notifier = match init_notifier() {
        Ok(notifier) => {
            let _ = ready_tx.send(Ok(()));
            notifier
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let mut next_id = 1u32;
    let mut active: HashMap<u32, ToastNotification> = HashMap::new();

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            Cmd::Show {
                title,
                body,
                actions,
                timeout,
                reply,
            } => {
                let id = next_id;
                next_id = next_id.wrapping_add(1).max(1);
                let res = show_toast(
                    &notifier, id, &title, &body, &actions, timeout, &event_tx, &cmd_tx,
                );
                match res {
                    Ok(toast) => {
                        active.insert(id, toast);
                        let _ = reply.send(Ok(id));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            Cmd::Close { id, reply } => {
                if let Some(toast) = active.remove(&id)
                    && let Err(err) = notifier.Hide(&toast)
                {
                    tracing::debug!(id, "failed to hide toast notification: {err}");
                }
                let _ = reply.send(Ok(()));
            }
            Cmd::Done(id) => {
                active.remove(&id);
            }
            Cmd::Quit => break,
        }
    }
}

fn init_notifier() -> Result<ToastNotifier> {
    AUMID_INIT.call_once(|| {
        let aumid_wide = wide_null(MAIN_APP_ID);
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(aumid_wide.as_ptr()));
        }
        if let Err(err) = register_aumid() {
            tracing::warn!("failed to register Windows AppUserModelID: {err:#}");
        }
    });
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(MAIN_APP_ID))
        .context("CreateToastNotifierWithId")
}

fn register_aumid() -> Result<()> {
    let subkey = wide_null(&format!(r"Software\Classes\AppUserModelId\{MAIN_APP_ID}"));
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    status.ok().context("RegCreateKeyExW AppUserModelId")?;

    let write_res = (|| -> Result<()> {
        reg_set_sz(key, "DisplayName", APP_DISPLAY_NAME)?;
        if let Some(icon_path) = ensure_toast_icon_file() {
            let _ = reg_set_sz(key, "IconUri", &icon_path);
        }
        Ok(())
    })();
    unsafe {
        let _ = RegCloseKey(key);
    }
    write_res
}

fn reg_set_sz(key: HKEY, name: &str, value: &str) -> Result<()> {
    let name_w = wide_null(name);
    let val_w = wide_null(value);
    let bytes = unsafe {
        std::slice::from_raw_parts(val_w.as_ptr().cast::<u8>(), std::mem::size_of_val(&*val_w))
    };
    let status = unsafe { RegSetValueExW(key, PCWSTR(name_w.as_ptr()), None, REG_SZ, Some(bytes)) };
    status
        .ok()
        .with_context(|| format!("RegSetValueExW({name})"))
}

fn ensure_toast_icon_file() -> Option<String> {
    let dir = paths::cache_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("toast-icon-128.png");
    if !path.is_file() {
        std::fs::write(&path, TOAST_ICON_PNG).ok()?;
    }
    Some(path.to_string_lossy().into_owned())
}

fn build_toast_xml(
    title: &str,
    body: &str,
    actions: &[(String, String)],
    incoming_call: bool,
) -> Result<XmlDocument> {
    let doc = XmlDocument::new().context("XmlDocument::new")?;
    let toast = doc.CreateElement(h!("toast"))?;
    toast.SetAttribute(h!("launch"), h!("default"))?;
    if incoming_call {
        toast.SetAttribute(h!("scenario"), h!("incomingCall"))?;
    }
    doc.AppendChild(&toast)?;

    let visual = doc.CreateElement(h!("visual"))?;
    toast.AppendChild(&visual)?;
    let binding = doc.CreateElement(h!("binding"))?;
    binding.SetAttribute(h!("template"), h!("ToastGeneric"))?;
    visual.AppendChild(&binding)?;

    for text in [title, body] {
        let el = doc.CreateElement(h!("text"))?;
        el.SetInnerText(&HSTRING::from(text))?;
        binding.AppendChild(&el)?;
    }

    if !actions.is_empty() {
        let actions_el = doc.CreateElement(h!("actions"))?;
        toast.AppendChild(&actions_el)?;
        for (key, label) in actions {
            let act = doc.CreateElement(h!("action"))?;
            act.SetAttribute(h!("content"), &HSTRING::from(label.as_str()))?;
            act.SetAttribute(h!("arguments"), &HSTRING::from(key.as_str()))?;
            act.SetAttribute(h!("activationType"), h!("foreground"))?;
            actions_el.AppendChild(&act)?;
        }
    }
    Ok(doc)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal WinRT toast builder forwarding title/body/actions/timeout and worker channels"
)]
fn show_toast(
    notifier: &ToastNotifier,
    id: u32,
    title: &str,
    body: &str,
    actions: &[(String, String)],
    timeout: i32,
    event_tx: &mpsc::UnboundedSender<(u32, Option<String>)>,
    cmd_tx: &std_mpsc::Sender<Cmd>,
) -> Result<ToastNotification> {
    let doc = build_toast_xml(title, body, actions, timeout == 0)?;
    let toast =
        ToastNotification::CreateToastNotification(&doc).context("CreateToastNotification")?;
    let _ = toast.SetTag(&HSTRING::from(format!("hc-{id}")));
    let _ = toast.SetGroup(&HSTRING::from(TOAST_GROUP));

    let emitted = Arc::new(AtomicBool::new(false));

    let act_tx = event_tx.clone();
    let act_cmd = cmd_tx.clone();
    let act_done = Arc::clone(&emitted);
    toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
        move |_, args| {
            if act_done.swap(true, Ordering::AcqRel) {
                return Ok(());
            }
            let action = args
                .as_ref()
                .and_then(|a| a.cast::<ToastActivatedEventArgs>().ok())
                .and_then(|a| a.Arguments().ok())
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "default".to_owned());
            let _ = act_tx.send((id, Some(action)));
            let _ = act_cmd.send(Cmd::Done(id));
            Ok(())
        },
    ))?;

    let dis_tx = event_tx.clone();
    let dis_cmd = cmd_tx.clone();
    let dis_done = Arc::clone(&emitted);
    toast.Dismissed(&TypedEventHandler::<
        ToastNotification,
        ToastDismissedEventArgs,
    >::new(move |_, _| {
        if !dis_done.swap(true, Ordering::AcqRel) {
            let _ = dis_tx.send((id, None));
            let _ = dis_cmd.send(Cmd::Done(id));
        }
        Ok(())
    }))?;

    let fail_tx = event_tx.clone();
    let fail_cmd = cmd_tx.clone();
    let fail_done = Arc::clone(&emitted);
    toast.Failed(
        &TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(move |_, args| {
            if let Some(a) = args.as_ref()
                && let Ok(code) = a.ErrorCode()
            {
                tracing::warn!(id, ?code, "Windows toast notification failed");
            }
            if !fail_done.swap(true, Ordering::AcqRel) {
                let _ = fail_tx.send((id, None));
                let _ = fail_cmd.send(Cmd::Done(id));
            }
            Ok(())
        }),
    )?;

    notifier.Show(&toast).context("ToastNotifier::Show")?;
    Ok(toast)
}

fn reveal_in_explorer(path: &Path) -> Result<()> {
    let _com = ComGuard::enter_sta();
    let raw = path.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let wide = wide_null(clean);
    let pidl = unsafe { ILCreateFromPathW(PCWSTR(wide.as_ptr())) };
    ensure!(
        !pidl.is_null(),
        "ILCreateFromPathW failed for {}",
        path.display()
    );
    let res = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
    unsafe {
        ILFree(Some(pidl));
    }
    res.context("SHOpenFolderAndSelectItems")
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_escaped_toast_xml_for_files_and_calls() -> Result<()> {
        let _com = ComGuard::enter_mta();
        let file_doc = build_toast_xml(
            "File Received",
            "report & <final>.pdf (12 B)",
            &[
                ("reveal".into(), "Open Folder".into()),
                ("open".into(), "Open File".into()),
            ],
            false,
        )?;
        let file_xml = file_doc.GetXml()?.to_string();
        assert!(file_xml.contains("report &amp; &lt;final&gt;.pdf"));
        assert!(file_xml.contains(r#"arguments="reveal""#));
        assert!(file_xml.contains(r#"arguments="open""#));
        assert!(!file_xml.contains("incomingCall"));

        let call_doc = build_toast_xml(
            "Incoming Call",
            "Alice via Phone",
            &[
                ("answer".into(), "Answer".into()),
                ("reject".into(), "Decline".into()),
            ],
            true,
        )?;
        let call_xml = call_doc.GetXml()?.to_string();
        assert!(call_xml.contains(r#"scenario="incomingCall""#));
        assert!(call_xml.contains(r#"arguments="answer""#));
        assert!(call_xml.contains(r#"arguments="reject""#));
        Ok(())
    }
}
