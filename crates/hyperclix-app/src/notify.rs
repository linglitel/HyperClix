//! Desktop notification actions are scoped to the received file or ringing session.
use crate::{
    i18n::Language,
    sys::{instance::Instance, notify::Backend},
};
use anyhow::{Context, Result, ensure};
use hyperclix_core::{CallController, CallPhase, CallSnapshot, TransferSummary};
use std::{collections::HashMap, path::PathBuf};
use url::Url;

enum Target {
    File(PathBuf),
    Call(String),
}

pub struct Notifications {
    backend: Backend,
    targets: HashMap<u32, Target>,
}

impl Notifications {
    pub async fn new(instance: &Instance) -> Result<Self> {
        Ok(Self {
            backend: Backend::new(instance).await?,
            targets: HashMap::new(),
        })
    }

    pub async fn received(&mut self, lang: Language, summary: &TransferSummary) -> Result<()> {
        let first = summary.files.first().context("received no files")?;
        let count = summary.files.len().to_string();
        let size = format!("{} B", summary.bytes);
        let params = [
            ("count", count.as_str()),
            ("name", &first.info.name),
            ("size", &size),
        ];
        let (title, body) = if summary.files.len() == 1 {
            ("notify.fileReceivedTitle", "notify.fileReceivedSingle")
        } else {
            ("notify.filesReceivedTitle", "notify.filesReceivedMulti")
        };
        let mut actions = vec!["reveal", lang.text("notify.openDir")];
        if summary.files.len() == 1 {
            actions.extend(["open", lang.text("notify.openFile")]);
        }
        let id = self
            .backend
            .show(
                &lang.format(title, &params),
                &lang.format(body, &params),
                &actions,
                -1,
            )
            .await?;
        self.targets.insert(id, Target::File(first.path.clone()));
        Ok(())
    }

    pub async fn call(
        &mut self,
        lang: Language,
        session_id: &str,
        call: Option<&CallSnapshot>,
    ) -> Result<()> {
        let current = self
            .targets
            .iter()
            .find_map(|(id, t)| matches!(t,Target::Call(s) if s==session_id).then_some(*id));
        let incoming = call.filter(|c| c.phase == CallPhase::Ringing);
        if let Some(id) = current {
            if incoming.is_none() {
                self.targets.remove(&id);
                self.backend.close(id).await?;
            }
        } else if let Some(c) = incoming {
            let caller = c
                .contact_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&c.number);
            let body = lang.format(
                "notify.incomingCallBody",
                &[("caller", caller), ("device", &c.host_device_name)],
            );
            let actions = [
                "answer",
                lang.text("notify.answerCall"),
                "reject",
                lang.text("notify.rejectCall"),
            ];
            let id = self
                .backend
                .show(lang.text("notify.incomingCallTitle"), &body, &actions, 0)
                .await?;
            self.targets
                .insert(id, Target::Call(session_id.to_string()));
        }
        Ok(())
    }

    pub(crate) async fn next(&mut self) -> Result<(u32, Option<String>)> {
        self.backend.next().await
    }

    pub(crate) async fn handle(
        &mut self,
        id: u32,
        action: Option<String>,
        controller: impl FnOnce(&str) -> Option<CallController>,
    ) -> Result<()> {
        let Some(target) = self.targets.remove(&id) else {
            return Ok(());
        };
        match (target, action.as_deref()) {
            (Target::File(path), Some("open")) => open_path(path).await?,
            (Target::File(path), Some("reveal" | "default")) => {
                let uri = Url::from_file_path(&path)
                    .map_err(|_| anyhow::anyhow!("invalid received file path"))?;
                self.backend.reveal(&uri).await?;
            }
            (Target::Call(session), Some(key @ ("answer" | "reject"))) => {
                let ctrl = controller(&session).context("calling stopped")?;
                ensure!(
                    ctrl.current()
                        .is_some_and(|c| c.phase == CallPhase::Ringing),
                    "call no longer ringing"
                );
                if key == "answer" {
                    ctrl.answer().await?;
                } else {
                    ctrl.reject().await?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}

pub async fn open_path(path: PathBuf) -> Result<()> {
    ensure!(path.is_absolute(), "expected an absolute path");
    tokio::task::spawn_blocking(move || open::that_detached(path)).await??;
    Ok(())
}

pub async fn open_url(value: &str) -> Result<()> {
    let url = Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "https" | "http"),
        "unsupported relay URL scheme"
    );
    tokio::task::spawn_blocking(move || open::that_detached(url.as_str())).await??;
    Ok(())
}
