use crate::{i18n::Language, media::PlaybackOptions};
use anyhow::{Context, Result};
use auto_launch::AutoLaunchBuilder;
use hyperclix_core::{ConnectOptions, paths, sys::save_private};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tracing::level_filters::LevelFilter;

#[derive(Default, Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

/// Persisted peer identity for quick reconnect (never stores temporary IP addresses or leases).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedDevice {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub ble_address: Option<String>,
    #[serde(default = "default_phone_device_type")]
    pub device_type: u32,
    #[serde(default)]
    pub auto_connect: bool,
}

fn default_phone_device_type() -> u32 {
    1
}

/// Remembered pixel dimensions for an independent mirrored app window (even, 320..=4096).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowSize {
    pub width: u32,
    pub height: u32,
}

impl WindowSize {
    pub fn normalized(width: u32, height: u32) -> Self {
        let clamp_even = |v: u32| (v.clamp(320, 4096) / 2) * 2;
        Self {
            width: clamp_even(width),
            height: clamp_even(height),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub theme: ThemePreference,
    pub language: Language,
    pub device_name: String,
    pub lan_adapter_id: Option<String>,
    pub wifi_adapter_id: Option<String>,
    pub received_dir: String,
    pub received_flat: bool,
    pub notify_on_receive: bool,
    pub eula_accepted: bool,
    pub wizard_completed: bool,
    pub auto_connect: bool,
    pub auto_clipboard: bool,
    pub auto_relay: bool,
    pub auto_calling: bool,
    pub auto_mirror: bool,
    pub right_click_back: bool,
    pub floating_viewer_window: bool,
    pub hw_decode: bool,
    pub audio_playback: bool,
    pub log_level: String,
    pub saved_devices: Vec<SavedDevice>,
    pub app_window_sizes: BTreeMap<String, WindowSize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: ThemePreference::System,
            language: Language::System,
            device_name: String::new(),
            lan_adapter_id: None,
            wifi_adapter_id: None,
            received_dir: String::new(),
            received_flat: false,
            notify_on_receive: true,
            eula_accepted: false,
            wizard_completed: false,
            auto_connect: false,
            auto_clipboard: true,
            auto_relay: true,
            auto_calling: true,
            auto_mirror: true,
            right_click_back: true,
            floating_viewer_window: false,
            hw_decode: true,
            audio_playback: true,
            log_level: "info".into(),
            saved_devices: Vec::new(),
            app_window_sizes: BTreeMap::new(),
        }
    }
}

impl Config {
    pub(crate) async fn load(path: &Path) -> Result<Self> {
        match tokio::fs::read(path).await {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)
                .context("parse config.json")?
                .validated(),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Both active and peer-initiated upgrades use the IDs captured at connect time.
    pub(crate) async fn save(self, path: &Path, active: Option<&Self>) -> Result<Self> {
        let config = self.validated()?;
        if let Some(current) = active {
            anyhow::ensure!(
                current.lan_adapter_id == config.lan_adapter_id
                    && current.wifi_adapter_id == config.wifi_adapter_id,
                "{}",
                current
                    .language
                    .text("settings.disconnectBeforeAdapterChange")
            );
        }
        save_private(path, &serde_json::to_vec_pretty(&config)?).await?;
        Ok(config)
    }

    fn validated(mut self) -> Result<Self> {
        for id in [&mut self.lan_adapter_id, &mut self.wifi_adapter_id] {
            *id = id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(id) = id {
                hyperclix_core::net::validate_adapter_id(id)?;
            }
        }
        for sz in self.app_window_sizes.values_mut() {
            *sz = WindowSize::normalized(sz.width, sz.height);
        }
        self.saved_devices
            .retain(|d| !d.id.trim().is_empty() && !d.name.trim().is_empty());
        self.received_path()?;
        self.level()?;
        Ok(self)
    }

    pub fn level(&self) -> Result<LevelFilter> {
        self.log_level.parse().context("invalid log level")
    }

    pub fn received_path(&self) -> Result<PathBuf> {
        if self.received_dir.trim().is_empty() {
            Ok(paths::received_dir())
        } else {
            paths::expand_user_path(&self.received_dir)
        }
    }

    pub fn connect_options(&self) -> ConnectOptions {
        let mut opts = ConnectOptions {
            lan_adapter_id: self.lan_adapter_id.clone(),
            wifi_adapter_id: self.wifi_adapter_id.clone(),
            ..Default::default()
        };
        if !self.device_name.trim().is_empty() {
            opts.name = self.device_name.trim().to_owned();
        }
        opts
    }

    pub fn playback_options(&self) -> PlaybackOptions {
        PlaybackOptions {
            hw_decode: self.hw_decode,
            audio: self.audio_playback,
            ..PlaybackOptions::default()
        }
    }

    pub fn upsert_saved_device(&mut self, device: SavedDevice) {
        if let Some(existing) = self.saved_devices.iter_mut().find(|d| {
            d.id == device.id || (d.ble_address.is_some() && d.ble_address == device.ble_address)
        }) {
            existing.name = device.name;
            if device.ble_address.is_some() {
                existing.ble_address = device.ble_address;
            }
            existing.device_type = device.device_type;
        } else {
            self.saved_devices.push(device);
        }
    }
}

/// The OS login entry is authoritative, including changes made outside HyperClix.
pub async fn autostart(enabled: Option<bool>) -> Result<bool> {
    tokio::task::spawn_blocking(move || {
        let exe = std::env::current_exe()?;
        let entry = AutoLaunchBuilder::new()
            .set_app_name("HyperClix")
            .set_app_path(exe.to_str().context("non-UTF-8 application path")?)
            .set_args(&["--background"])
            .build()?;
        match enabled {
            Some(true) => entry.enable()?,
            Some(false) => entry.disable()?,
            None => {}
        }
        Ok(entry.is_enabled()?)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn settings_keep_ids_independent_and_reject_bad_updates() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("hyperclix-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.json");
        let mut config = Config::load(&path).await?;
        assert!(
            config.auto_clipboard && config.auto_relay && config.auto_calling && config.auto_mirror
        );
        for (lan, wifi) in [
            (None, None),
            (Some("first"), None),
            (None, Some("second")),
            (Some("one"), Some("one")),
            (Some("first"), Some("second")),
        ] {
            config.lan_adapter_id = lan.map(str::to_owned);
            config.wifi_adapter_id = wifi.map(str::to_owned);
            config.clone().save(&path, None).await?;
            let loaded = Config::load(&path).await?;
            assert_eq!(loaded, config);
            let opts = loaded.connect_options();
            assert_eq!(opts.lan_adapter_id.as_deref(), lan);
            assert_eq!(opts.wifi_adapter_id.as_deref(), wifi);
        }
        for (lan, wifi) in [(None, Some("second")), (Some("first"), Some("third"))] {
            let mut changed = config.clone();
            changed.lan_adapter_id = lan.map(str::to_owned);
            changed.wifi_adapter_id = wifi.map(str::to_owned);
            assert!(changed.save(&path, Some(&config)).await.is_err());
            assert_eq!(Config::load(&path).await?, config);
        }
        config.auto_relay = false;
        config.app_window_sizes.insert(
            "com.example.app".into(),
            WindowSize {
                width: 513,
                height: 901,
            },
        );
        config = config.clone().save(&path, Some(&config)).await?;
        assert_eq!(
            config.app_window_sizes["com.example.app"],
            WindowSize {
                width: 512,
                height: 900
            }
        );
        let mut address = config.clone();
        address.wifi_adapter_id = Some("192.0.2.1".into());
        assert!(address.save(&path, None).await.is_err());
        let mut bad = config.clone();
        bad.received_dir = "relative/path".into();
        assert!(bad.save(&path, None).await.is_err());
        assert_eq!(Config::load(&path).await?, config);
        tokio::fs::write(&path, b"{").await?;
        assert!(Config::load(&path).await.is_err());
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }
}
