use anyhow::Result;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::commands::serve_control;
use crate::config::EzpmConfig;
use crate::error::EzpmError;
use crate::output;
use crate::services::{
    process,
    rojo_project::{serve_place_ids, RojoProjectSettings},
    serve_state,
    studio::{self, Target},
};

const CONNECT_HINT: &str = "if it doesn't connect by itself, click Connect in the Rojo plugin, and Accept if it lists changes. With the plugin's Auto Reconnect setting on, a published place then reconnects whenever it is opened after `ezpm serve` has started";

/// Serve goes first: the Rojo plugin only reconnects by itself at the moment a place opens.
pub fn run(
    config: &EzpmConfig,
    place: Option<u64>,
    file: Option<PathBuf>,
    wait: Option<u32>,
) -> Result<()> {
    let project_dir = serve_control::current_dir()?;
    let binary = studio::find().ok_or_else(|| {
        EzpmError::tool_missing("Roblox Studio is not installed").with_hint(format!(
            "install it from https://create.roblox.com, or set {} to its executable",
            studio::PATH_ENV
        ))
    })?;
    let target = choose_target(config, &project_dir, place, file)?;
    let already_syncing = serve_state::running(&project_dir)
        .is_some_and(|state| state.studio_connected == Some(true));
    // Before serve starts, so a place that can't be opened leaves nothing running.
    let launch_args = if already_syncing {
        None
    } else {
        Some(target.launch_args()?)
    };

    let serve = serve_control::ensure_running(&project_dir, None)?;
    output::success(&format!("Serving on port {}", serve.state.port));

    let studio_pid = launch_args
        .map(|args| studio::open(&binary, &args))
        .transpose()?;
    let connected = if studio_pid.is_none() {
        output::info("Opened nothing: a Studio window is already syncing this project");
        Some(true)
    } else {
        output::success("Opened Roblox Studio");
        output::hint(CONNECT_HINT);
        let wait = wait.unwrap_or(match target {
            Target::Place(_) => 60,
            Target::File(_) => 0,
        });
        serve
            .state
            .studio_connected
            .map(|_| wait_for_connection(&project_dir, wait))
    };

    if output::is_json() {
        let mut document = json!({
            "opened": studio_pid.is_some(),
            "connected": connected,
            "studio_pid": studio_pid,
            "serve": serve.document(),
        });
        if studio_pid.is_some() {
            match &target {
                Target::Place(place_id) => document["place_id"] = (*place_id).into(),
                Target::File(file) => document["file"] = json!(file),
            }
        }
        if connected != Some(true) {
            document["hint"] = CONNECT_HINT.into();
        }
        output::document(&document);
        return Ok(());
    }

    let connection = serve_control::describe_connection(connected);
    if connected == Some(true) {
        output::success(connection);
    } else {
        output::warn(connection);
    }
    Ok(())
}

fn choose_target(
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
    choose_place(project_dir, &project, place).map(Target::Place)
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
    let allowed = serve_place_ids(&project_dir.join(project))?;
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
