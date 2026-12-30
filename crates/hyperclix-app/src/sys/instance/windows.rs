//! Windows single-instance lock and activation handoff via Win32 named Mutex + Event.
use crate::Lifecycle;
use anyhow::{Context, Result};
use std::{
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::mpsc::UnboundedSender;
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0},
        System::Threading::{
            CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
            WaitForMultipleObjects,
        },
        UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
    },
    core::PCWSTR,
};

const DEFAULT_MUTEX_NAME: &str = r"Local\io.hyperclix.App.SingleInstance";
const DEFAULT_ACTIVATE_EVENT: &str = r"Local\io.hyperclix.App.Activate";

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Send-safe RAII wrapper around a Win32 kernel synchronization `HANDLE`.
struct OwnedHandle(isize);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self(handle.0 as isize)
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(self.raw());
            }
            self.0 = 0;
        }
    }
}

pub struct Instance {
    stop_event: Arc<OwnedHandle>,
    watcher: Option<JoinHandle<()>>,
}

impl Instance {
    /// Acquire the per-session single-instance mutex; if another instance holds it,
    /// signal its activation event and return `Ok(None)`.
    pub async fn acquire(tx: UnboundedSender<Lifecycle>) -> Result<Option<Self>> {
        tokio::task::spawn_blocking(move || {
            Self::acquire_named(DEFAULT_MUTEX_NAME, DEFAULT_ACTIVATE_EVENT, tx)
        })
        .await?
    }

    fn acquire_named(
        mutex_name: &str,
        event_name: &str,
        tx: UnboundedSender<Lifecycle>,
    ) -> Result<Option<Self>> {
        let mutex_wide = wide_null(mutex_name);
        let event_wide = wide_null(event_name);

        let mutex_raw = unsafe { CreateMutexW(None, false, PCWSTR(mutex_wide.as_ptr())) }
            .context("create single-instance mutex")?;
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let mutex = OwnedHandle::new(mutex_raw);

        if already_exists {
            drop(mutex);
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            // Retry briefly in case the primary instance is still creating its named event.
            for _ in 0..10 {
                if let Ok(ev) =
                    unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_wide.as_ptr())) }
                {
                    let ev = OwnedHandle::new(ev);
                    unsafe {
                        let _ = SetEvent(ev.raw());
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            return Ok(None);
        }

        let activate_raw = unsafe { CreateEventW(None, false, false, PCWSTR(event_wide.as_ptr())) }
            .context("create single-instance activation event")?;
        let activate_event = OwnedHandle::new(activate_raw);

        let stop_raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .context("create single-instance stop event")?;
        let stop_event = Arc::new(OwnedHandle::new(stop_raw));
        let stop_for_thread = Arc::clone(&stop_event);

        // Keep mutex and stop_event alive inside the watcher thread so kernel handles
        // are never closed while WaitForMultipleObjects is still referencing them.
        let watcher = thread::Builder::new()
            .name("hyperclix-instance".into())
            .spawn(move || {
                let _mutex_guard = mutex;
                let handles = [stop_for_thread.raw(), activate_event.raw()];
                loop {
                    let signaled = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if signaled == WAIT_OBJECT_0 {
                        break;
                    }
                    if signaled.0 == WAIT_OBJECT_0.0 + 1 {
                        if tx.send(Lifecycle::Open).is_err() {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            })
            .context("spawn single-instance activation thread")?;

        Ok(Some(Self {
            stop_event,
            watcher: Some(watcher),
        }))
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event.raw());
        }
        if let Some(handle) = self.watcher.take() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn second_instance_activates_first_via_named_event() -> Result<()> {
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let mutex = format!(r"Local\io.hyperclix.Test.{suffix}.Mutex");
        let event = format!(r"Local\io.hyperclix.Test.{suffix}.Activate");

        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();

        let first = Instance::acquire_named(&mutex, &event, tx1)?
            .expect("first instance must acquire mutex");
        assert!(
            Instance::acquire_named(&mutex, &event, tx2)?.is_none(),
            "second instance must hand off to primary"
        );
        assert_eq!(
            timeout(Duration::from_secs(2), rx1.recv()).await?,
            Some(Lifecycle::Open)
        );
        drop(first);
        Ok(())
    }
}
