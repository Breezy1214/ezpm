use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::commands::serve_control;
use crate::config::EzpmConfig;
use crate::error::EzpmError;
use crate::output;
use crate::services::{process, rojo_project::RojoProjectSettings, serve_state, studio};

const CONNECT_HINT: &str = "click Connect in the Rojo plugin. With its Auto Reconnect setting on, a published place then reconnects by itself whenever it is opened after `ezpm serve` has started";

pub struct StudioOptions {
    pub place: Option<u64>,
    pub file: Option<PathBuf>,
    pub wait: u32,
}

enum Target {
    Place { place_id: u64, universe_id: u64 },
    File(PathBuf),
}

/// Serve goes first: the Rojo plugin only reconnects by itself at the moment a place opens.
pub fn run(config: &EzpmConfig, options: StudioOptions) -> Result<()> {
    let project_dir = std::env::current_dir().context("could not determine current directory")?;
    let binary = studio::find().ok_or_else(|| {
        EzpmError::tool_missing("Roblox Studio is not installed").with_hint(format!(
            "install it from https://create.roblox.com, or set {} to its executable",
            studio::PATH_ENV
        ))
    })?;
    // Before serve starts, so a place that can't be opened leaves nothing running.
    let target = resolve_target(config, &project_dir, options.place, options.file)?;

    let serve = serve_control::ensure_running(&project_dir, None)?;

    let already_connected = serve.state.studio_connected == Some(true);
    let studio_pid = if already_connected {
        None
    } else {
        Some(open(&binary, &target)?)
    };
    let connected = match serve.state.studio_connected {
        Some(false) => Some(wait_for_connection(&project_dir, options.wait)),
        known => known,
    };

    if output::is_json() {
        let mut document = json!({
            "opened": studio_pid.is_some(),
            "connected": connected,
            "studio_pid": studio_pid,
            "serve": serve.document(),
        });
        match &target {
            Target::Place { place_id, .. } => document["place_id"] = (*place_id).into(),
            Target::File(file) => document["file"] = json!(file),
        }
        if connected != Some(true) {
            document["hint"] = CONNECT_HINT.into();
        }
        output::document(&document);
        return Ok(());
    }

    output::success(&format!("Serving on port {}", serve.state.port));
    if studio_pid.is_some() {
        output::success("Opened Roblox Studio");
    }
    let connection = serve_control::describe_connection(connected);
    if connected == Some(true) {
        output::success(connection);
    } else {
        output::warn(connection);
        output::hint(CONNECT_HINT);
    }
    Ok(())
}

fn resolve_target(
    config: &EzpmConfig,
    project_dir: &Path,
    place: Option<u64>,
    file: Option<PathBuf>,
) -> Result<Target> {
    if let Some(file) = file {
        return dunce::canonicalize(&file)
            .ok()
            .filter(|path| path.is_file())
            .map(Target::File)
            .ok_or_else(|| EzpmError::usage(format!("'{}' not found", file.display())).into());
    }
    let project = RojoProjectSettings::from_config(config).project;
    let place_id = choose_place(project_dir, &project, place)?;
    Ok(Target::Place {
        place_id,
        universe_id: universe_of(place_id)?,
    })
}

fn wait_for_connection(project_dir: &Path, seconds: u32) -> bool {
    process::wait_for(
        Duration::from_secs(seconds.into()),
        || match serve_state::running(project_dir) {
            Some(state) => state.studio_connected.filter(|connected| *connected),
            None => Some(false),
        },
    )
    .unwrap_or(false)
}

/// Rojo refuses to sync into any other place, so connecting without a confirmation is safe.
fn choose_place(project_dir: &Path, project: &Path, requested: Option<u64>) -> Result<u64> {
    let contents = std::fs::read_to_string(project_dir.join(project))
        .with_context(|| format!("could not read {}", project.display()))?;
    let json: Value = serde_json::from_str(&contents)
        .with_context(|| format!("{} is not plain JSON", project.display()))?;
    let allowed: Vec<u64> = json["servePlaceIds"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();

    let project = project.display();
    match (requested, allowed.as_slice()) {
        (Some(place), allowed) if allowed.contains(&place) => Ok(place),
        (Some(place), _) => Err(EzpmError::project(format!(
            "place {place} is not in servePlaceIds in {project}"
        ))
        .with_hint("add it there, so Rojo syncs only into the places you name")
        .into()),
        (None, [place]) => Ok(*place),
        (None, []) => Err(EzpmError::project(format!(
            "{project} doesn't say which place to open"
        ))
        .with_hint(
            "add \"servePlaceIds\": [<place ID>] to it, or open a local file with --file <path>",
        )
        .into()),
        (None, places) => Err(EzpmError::usage(format!(
            "{project} lists several places; pick one with --place"
        ))
        .with_hint(format!(
            "servePlaceIds: {}",
            places
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .into()),
    }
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

fn open(binary: &Path, target: &Target) -> Result<u32> {
    let mut command = Command::new(binary);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if cfg!(target_os = "macos") {
        command.arg("--background");
    }
    match target {
        Target::Place {
            place_id,
            universe_id,
        } => command.args([
            "--task",
            "EditPlace",
            "--placeId",
            &place_id.to_string(),
            "--universeId",
            &universe_id.to_string(),
        ]),
        Target::File(file) => command
            .args(["--task", "EditFile", "--localPlaceFile"])
            .arg(file),
    };
    let child = process::spawn_detached(&mut command)
        .with_context(|| format!("could not start {}", binary.display()))?;
    Ok(child.id())
}
