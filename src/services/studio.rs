use anyhow::{Context, Result};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::error::EzpmError;
use crate::services::process;

pub const PATH_ENV: &str = "EZPM_STUDIO_PATH";

pub enum Target {
    Place(u64),
    File(PathBuf),
}

impl Target {
    pub fn launch_args(&self) -> Result<Vec<OsString>> {
        Ok(match self {
            Target::Place(place_id) => vec![
                "--task".into(),
                "EditPlace".into(),
                "--placeId".into(),
                place_id.to_string().into(),
                "--universeId".into(),
                universe_of(*place_id)?.to_string().into(),
            ],
            Target::File(file) => vec![
                "--task".into(),
                "EditFile".into(),
                "--localPlaceFile".into(),
                file.into(),
            ],
        })
    }
}

pub fn open(binary: &Path, args: &[OsString]) -> Result<u32> {
    let mut command = Command::new(binary);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if cfg!(target_os = "macos") {
        command.arg("--background");
    }
    command.args(args);
    let child = process::spawn_detached(&mut command)
        .with_context(|| format!("could not start {}", binary.display()))?;
    Ok(child.id())
}

fn universe_of(place_id: u64) -> Result<u64> {
    let url = format!("https://apis.roblox.com/universes/v1/places/{place_id}/universe");
    let body = ureq::get(&url)
        .config()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .call()
        .and_then(|mut response| response.body_mut().read_to_string())
        .context("could not look up the place's universe on roblox.com")?;
    serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|json| json["universeId"].as_u64())
        .ok_or_else(|| {
            EzpmError::project(format!("Roblox has no place with ID {place_id}"))
                .with_hint("check servePlaceIds in the Rojo project")
                .into()
        })
}

pub fn find() -> Option<PathBuf> {
    match std::env::var_os(PATH_ENV) {
        Some(path) => Some(PathBuf::from(path)).filter(|path| path.is_file()),
        None => installed(),
    }
}

#[cfg(target_os = "macos")]
fn installed() -> Option<PathBuf> {
    let binary = "Applications/RobloxStudio.app/Contents/MacOS/RobloxStudio";
    [Some(PathBuf::from("/")), std::env::home_dir()]
        .into_iter()
        .flatten()
        .map(|root| root.join(binary))
        .find(|path| path.is_file())
}

#[cfg(windows)]
fn installed() -> Option<PathBuf> {
    let versions = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Roblox\\Versions");
    std::fs::read_dir(versions)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join("RobloxStudioBeta.exe"))
        .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
        .max()
        .map(|(_, path)| path)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn installed() -> Option<PathBuf> {
    None
}
