use super::instance::Instance;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use std::collections::HashMap;
use url::Url;
use zbus::{Proxy, proxy::SignalStream, zvariant::Value};

pub struct Backend {
    proxy: Proxy<'static>,
    signals: SignalStream<'static>,
}

impl Backend {
    pub async fn new(instance: &Instance) -> Result<Self> {
        const BUS: &str = "org.freedesktop.Notifications";
        let proxy = Proxy::new(&instance.bus, BUS, "/org/freedesktop/Notifications", BUS).await?;
        let _: Vec<String> = proxy.call("GetCapabilities", &()).await?;
        let signals = proxy.receive_all_signals().await?;
        Ok(Self { proxy, signals })
    }

    pub async fn show(
        &self,
        title: &str,
        body: &str,
        actions: &[&str],
        timeout: i32,
    ) -> Result<u32> {
        let markup = body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let hints = HashMap::<&str, Value<'_>>::new();
        Ok(self
            .proxy
            .call(
                "Notify",
                &(
                    "HyperClix",
                    0u32,
                    "io.hyperclix.App",
                    title,
                    markup,
                    actions,
                    hints,
                    timeout,
                ),
            )
            .await?)
    }

    pub async fn close(&self, id: u32) -> Result<()> {
        Ok(self.proxy.call("CloseNotification", &(id,)).await?)
    }

    pub async fn next(&mut self) -> Result<(u32, Option<String>)> {
        loop {
            let signal = self
                .signals
                .next()
                .await
                .context("notification stream closed")?;
            match signal.header().member().map(|m| m.as_str()) {
                Some("ActionInvoked") => {
                    let (id, action) = signal.body().deserialize::<(u32, String)>()?;
                    return Ok((id, Some(action)));
                }
                Some("NotificationClosed") => {
                    let (id, _) = signal.body().deserialize::<(u32, u32)>()?;
                    return Ok((id, None));
                }
                _ => {}
            }
        }
    }

    pub async fn reveal(&self, uri: &Url) -> Result<()> {
        const BUS: &str = "org.freedesktop.FileManager1";
        let proxy = Proxy::new(
            self.proxy.connection(),
            BUS,
            "/org/freedesktop/FileManager1",
            BUS,
        )
        .await?;
        Ok(proxy
            .call("ShowItems", &([uri.as_str()].as_slice(), ""))
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Lifecycle, i18n::Language, notify::Notifications};
    use hyperclix_core::{CallDirection, CallPhase, CallSnapshot};
    use tokio::{
        sync::mpsc,
        time::{Duration, timeout},
    };
    use zbus::{connection::Builder, zvariant::OwnedValue};

    struct Desktop(mpsc::UnboundedSender<u32>);

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Desktop {
        fn get_capabilities(&self) -> Vec<&str> {
            vec!["actions"]
        }

        #[expect(
            clippy::too_many_arguments,
            reason = "standard freedesktop Notify signature"
        )]
        fn notify(
            &self,
            app: &str,
            _replace: u32,
            _icon: &str,
            title: &str,
            body: &str,
            actions: Vec<String>,
            _hints: HashMap<String, OwnedValue>,
            timeout: i32,
        ) -> u32 {
            assert_eq!(app, "HyperClix");
            if timeout == 0 {
                assert_eq!(title, "Incoming Call");
                assert_eq!(body, "Test &amp; Co via Phone");
                assert_eq!(actions, ["answer", "Answer", "reject", "Decline"]);
                return 43;
            }
            assert_eq!(body, "file &amp; &lt;test&gt;");
            assert_eq!(actions, ["reveal", "Folder"]);
            42
        }

        fn close_notification(&self, id: u32) {
            self.0.send(id).unwrap();
        }
    }

    struct Files;
    #[zbus::interface(name = "org.freedesktop.FileManager1")]
    impl Files {
        fn show_items(&self, uris: Vec<String>, _startup: &str) {
            assert_eq!(uris, ["file:///tmp/a%20b.txt"]);
        }
    }

    #[tokio::test]
    #[ignore = "requires a private session bus via dbus-run-session"]
    async fn desktop_bus_round_trip() -> Result<()> {
        const NOTIFY: &str = "/org/freedesktop/Notifications";
        let (closed, mut closed_ids) = mpsc::unbounded_channel();
        let desktop = Builder::session()?
            .serve_at(NOTIFY, Desktop(closed))?
            .serve_at("/org/freedesktop/FileManager1", Files)?
            .name("org.freedesktop.Notifications")?
            .name("org.freedesktop.FileManager1")?
            .build()
            .await?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let instance = Instance::acquire(tx.clone()).await?.unwrap();
        assert!(Instance::acquire(tx).await?.is_none());
        assert_eq!(
            timeout(Duration::from_secs(2), rx.recv()).await?,
            Some(Lifecycle::Open)
        );

        let mut backend = Backend::new(&instance).await?;
        let id = backend
            .show("File", "file & <test>", &["reveal", "Folder"], -1)
            .await?;
        assert_eq!(id, 42);
        desktop
            .emit_signal(
                None::<&str>,
                NOTIFY,
                "org.freedesktop.Notifications",
                "ActionInvoked",
                &(id, "reveal"),
            )
            .await?;
        assert_eq!(
            timeout(Duration::from_secs(2), backend.next()).await??,
            (42, Some("reveal".into()))
        );
        backend
            .reveal(&Url::from_file_path("/tmp/a b.txt").unwrap())
            .await?;
        backend.close(id).await?;
        assert_eq!(closed_ids.try_recv()?, 42);

        let mut notifications = Notifications::new(&instance).await?;
        let ringing = CallSnapshot {
            number: String::new(),
            contact_name: Some("Test & Co".into()),
            host_device_name: "Phone".into(),
            phase: CallPhase::Ringing,
            direction: CallDirection::Incoming,
            connected_at_ms: None,
            mic_muted: false,
        };
        notifications
            .call(Language::English, "test", Some(&ringing))
            .await?;
        notifications.call(Language::English, "test", None).await?;
        assert_eq!(closed_ids.try_recv()?, 43);
        Ok(())
    }
}
