use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::error::EzpmError;
use crate::output;
use crate::services::{
    process::{self, wait_for},
    serve_state::{self, ServeState},
};

/// Long enough for a first `rokit install`.
const START_TIMEOUT: Duration = Duration::from_secs(180);
const ROJO_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Running {
    pub state: ServeState,
    pub started: bool,
    /// False is not an error: `serveAddress` in the Rojo project can put Rojo on another address.
    pub rojo_answers: bool,
}

impl Running {
    pub fn document(&self) -> Value {
        let mut document = document(&self.state);
        document["started"] = self.started.into();
        document["rojo_answers"] = self.rojo_answers.into();
        document
    }
}

pub fn start(port: Option<u16>) -> Result<()> {
    let running = ensure_running(&current_dir()?, port)?;
    if output::is_json() {
        output::document(&running.document());
        return Ok(());
    }
    let verb = if running.started {
        "Started"
    } else {
        "Already running:"
    };
    output::success(&format!("{verb} {}", describe(&running.state)));
    print_log(&running.state);
    Ok(())
}

pub fn status() -> Result<()> {
    let project_dir = current_dir()?;
    let Some(state) = serve_state::running(&project_dir) else {
        report_not_running(json!({ "running": false }));
        return Ok(());
    };
    if output::is_json() {
        output::document(&document(&state));
        return Ok(());
    }
    output::success(&describe(&state));
    output::info(describe_connection(state.studio_connected));
    print_log(&state);
    Ok(())
}

pub fn stop() -> Result<()> {
    let project_dir = current_dir()?;
    let Some(state) = serve_state::running(&project_dir) else {
        report_not_running(json!({ "running": false, "stopped": false }));
        return Ok(());
    };

    process::terminate(state.pid, false)
        .with_context(|| format!("could not stop ezpm serve (PID {})", state.pid))?;
    let stopped = wait_for(STOP_TIMEOUT, || {
        serve_state::running(&project_dir)
            .is_none_or(|now| now.pid != state.pid)
            .then_some(())
    });
    if stopped.is_none() {
        return Err(EzpmError::project(format!(
            "ezpm serve (PID {}) did not stop within {} seconds",
            state.pid,
            STOP_TIMEOUT.as_secs()
        ))
        .into());
    }

    if output::is_json() {
        output::document(&json!({ "running": false, "stopped": true, "pid": state.pid }));
    }
    output::success(&format!("Stopped ezpm serve (PID {})", state.pid));
    Ok(())
}

pub fn ensure_running(project_dir: &Path, port: Option<u16>) -> Result<Running> {
    let (state, started) = match serve_state::running(project_dir) {
        Some(state) => (join(project_dir, state, port)?, false),
        None => (launch(project_dir, port)?, true),
    };

    let address = ([127, 0, 0, 1], state.port).into();
    let rojo_answers = wait_for(ROJO_TIMEOUT, || {
        TcpStream::connect_timeout(&address, Duration::from_secs(1)).ok()
    })
    .is_some();
    if !rojo_answers {
        output::warn(&format!("Rojo doesn't answer on 127.0.0.1:{}", state.port));
    }
    Ok(Running {
        state,
        started,
        rojo_answers,
    })
}

fn join(project_dir: &Path, found: ServeState, port: Option<u16>) -> Result<ServeState> {
    if let Some(port) = port.filter(|port| *port != found.port) {
        return Err(EzpmError::project(format!(
            "ezpm serve is already running for this project on port {}, not {port}",
            found.port
        ))
        .with_hint("run `ezpm serve stop` first")
        .into());
    }
    let outcome = wait_for(START_TIMEOUT, || match serve_state::running(project_dir) {
        Some(state) if state.pid == found.pid => state.ready.then_some(Some(state)),
        _ => Some(None),
    });
    match outcome {
        Some(Some(state)) => Ok(state),
        Some(None) => Err(EzpmError::project(format!(
            "the running ezpm serve (PID {}) stopped before it was ready",
            found.pid
        ))
        .into()),
        None => Err(not_ready().into()),
    }
}

fn launch(project_dir: &Path, port: Option<u16>) -> Result<ServeState> {
    let mut child = spawn_serve(project_dir, port)?;
    let pid = child.id();
    let outcome = wait_for(START_TIMEOUT, || {
        let ready =
            serve_state::running(project_dir).filter(|state| state.pid == pid && state.ready);
        let exited = !matches!(child.try_wait(), Ok(None));
        (ready.is_some() || exited).then_some(ready)
    });
    match outcome {
        Some(Some(state)) => Ok(state),
        Some(None) => Err(start_error(project_dir).into()),
        None => {
            let _ = process::terminate(pid, false);
            Err(not_ready().with_hint(log_hint(project_dir)).into())
        }
    }
}

fn not_ready() -> EzpmError {
    EzpmError::project(format!(
        "ezpm serve was not ready after {} seconds",
        START_TIMEOUT.as_secs()
    ))
}

fn spawn_serve(project_dir: &Path, port: Option<u16>) -> Result<Child> {
    serve_state::create_dir(project_dir).context("could not create .ezpm/")?;
    let log_path = serve_state::log_path(project_dir);
    let log = std::fs::File::create(&log_path)
        .with_context(|| format!("could not create {}", log_path.display()))?;

    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--json", "serve"])
        .current_dir(project_dir)
        .env(serve_state::LOG_ENV, &log_path)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if let Some(port) = port {
        command.args(["--port", &port.to_string()]);
    }
    process::spawn_detached(&mut command).context("could not start ezpm serve")
}

fn start_error(project_dir: &Path) -> EzpmError {
    let log = std::fs::read_to_string(serve_state::log_path(project_dir)).unwrap_or_default();
    let error = log
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|document| document.get("error").cloned())
        .unwrap_or_default();
    let message = error["message"].as_str().unwrap_or("it exited early");
    let hint = error["hint"]
        .as_str()
        .map_or_else(|| log_hint(project_dir), str::to_string);
    EzpmError::project(format!("ezpm serve did not start: {message}")).with_hint(hint)
}

fn log_hint(project_dir: &Path) -> String {
    format!("see {}", serve_state::log_path(project_dir).display())
}

fn current_dir() -> Result<PathBuf> {
    std::env::current_dir().context("could not determine current directory")
}

fn describe(state: &ServeState) -> String {
    format!(
        "ezpm serve on port {} (PID {}){}",
        state.port,
        state.pid,
        if state.ready { "" } else { ", still starting" }
    )
}

pub fn describe_connection(connected: Option<bool>) -> &'static str {
    match connected {
        Some(true) => "Studio is connected",
        Some(false) => "Studio is not connected",
        None => "Can't tell whether Studio is connected, because serve runs in a terminal",
    }
}

fn report_not_running(document: Value) {
    if output::is_json() {
        output::document(&document);
    }
    output::info("ezpm serve is not running for this project");
}

fn print_log(state: &ServeState) {
    if let Some(log) = &state.log {
        output::info(&format!("Log: {}", log.display()));
    }
}

fn document(state: &ServeState) -> Value {
    let mut document = json!(state);
    document["running"] = true.into();
    document
}
