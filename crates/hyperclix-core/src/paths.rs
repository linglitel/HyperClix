//! Cross-platform OS directories and path expansion via `directories` + `shellexpand`.
use anyhow::{Result, anyhow, ensure};
use directories::{BaseDirs, ProjectDirs, UserDirs};
use std::{borrow::Cow, path::PathBuf};

fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("xyz", "zeroform", "hyperclix")
}

fn home_fallback(rel: &str) -> PathBuf {
    BaseDirs::new()
        .map(|b| b.home_dir().join(rel))
        .unwrap_or_else(|| PathBuf::from(rel))
}

pub fn config_dir() -> PathBuf {
    project_dirs()
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| home_fallback(".config/hyperclix"))
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn data_dir() -> PathBuf {
    project_dirs()
        .map(|d| d.data_dir().to_path_buf())
        .unwrap_or_else(|| home_fallback(".local/share/hyperclix"))
}

pub fn state_dir() -> PathBuf {
    project_dirs()
        .map(|d| {
            d.state_dir()
                .map(PathBuf::from)
                .unwrap_or_else(|| d.data_local_dir().to_path_buf())
        })
        .unwrap_or_else(|| home_fallback(".local/state/hyperclix"))
}

pub fn cache_dir() -> PathBuf {
    project_dirs()
        .map(|d| d.cache_dir().to_path_buf())
        .unwrap_or_else(|| home_fallback(".cache/hyperclix"))
}

pub fn account_dir() -> PathBuf {
    data_dir().join("account")
}

pub fn received_dir() -> PathBuf {
    data_dir().join("received")
}

pub fn logs_dir() -> PathBuf {
    state_dir().join("logs")
}

/// Expand leading `~` and `$VAR`/`${VAR}` into an absolute path.
pub fn expand_user_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "directory path cannot be empty");
    let expanded = shellexpand::full_with_context(
        trimmed,
        || BaseDirs::new().map(|b| b.home_dir().to_string_lossy().into_owned()),
        |name| -> Result<Option<Cow<'static, str>>> {
            if let Ok(v) = std::env::var(name)
                && !v.is_empty()
            {
                return Ok(Some(Cow::Owned(v)));
            }
            let dir = match name {
                "HOME" | "USERPROFILE" => BaseDirs::new().map(|b| b.home_dir().to_path_buf()),
                "XDG_DOWNLOAD_DIR" => {
                    UserDirs::new().and_then(|u| u.download_dir().map(PathBuf::from))
                }
                "XDG_DESKTOP_DIR" => {
                    UserDirs::new().and_then(|u| u.desktop_dir().map(PathBuf::from))
                }
                _ => None,
            };
            dir.map(|p| Some(Cow::Owned(p.to_string_lossy().into_owned())))
                .ok_or_else(|| anyhow!("environment variable `{name}` is not set"))
        },
    )
    .map_err(|e| anyhow!("{}", e.cause))?;
    let path = PathBuf::from(expanded.as_ref().trim());
    ensure!(
        path.is_absolute(),
        "path must be absolute: `{}`",
        path.display()
    );
    Ok(path)
}
