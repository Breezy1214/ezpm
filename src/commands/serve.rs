use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::{
    config::{self, EzpmConfig},
    output,
    services::{
        atomic_file, config_gen,
        file_watcher::{FileChange, FileWatcher, WatchEvent, WatchTargets},
        path_filter, port, prepare,
        process_manager::{ProcessEvent, ProcessManager},
        require_fixer::{self, is_lua_file},
        rojo_project::RojoProjectSettings,
        rojo_serve, selene,
        serve_state::{self, Reporter, ServeState},
        sourcemap, toolchain,
    },
};
use anyhow::Context;
use serde_json::json;

use crate::error::EzpmError;
use owo_colors::OwoColorize;
use owo_colors::Stream;

enum PortChoice {
    Stop { owners: String, port: u16 },
    Fallback(u16),
    Cancel,
}

impl std::fmt::Display for PortChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PortChoice::Stop { owners, port } => {
                write!(f, "Stop {} and serve on port {}", owners, port)
            }
            PortChoice::Fallback(port) => write!(f, "Serve on port {} instead", port),
            PortChoice::Cancel => write!(f, "Cancel"),
        }
    }
}

fn resolve_port(port: u16) -> anyhow::Result<Option<u16>> {
    if port::is_available(port) {
        return Ok(Some(port));
    }

    let owners = port::owners(port);
    let owner_desc = owners
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let in_use = if owners.is_empty() {
        format!("Port {} is already in use", port)
    } else {
        format!("Port {} is already in use by {}", port, owner_desc)
    };
    let fallback = port::next_available(port);

    if !output::can_prompt() {
        let try_port = fallback.unwrap_or(port.saturating_add(1));
        anyhow::bail!("{}. Try: ezpm serve --port {}", in_use, try_port);
    }

    output::warn(&in_use);

    let mut options = Vec::new();
    if !owners.is_empty() {
        options.push(PortChoice::Stop {
            owners: owner_desc,
            port,
        });
    }
    if let Some(p) = fallback {
        options.push(PortChoice::Fallback(p));
    }
    options.push(PortChoice::Cancel);

    let choice = match inquire::Select::new("What would you like to do?", options).prompt() {
        Ok(choice) => choice,
        Err(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted,
        ) => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    match choice {
        PortChoice::Stop { owners: desc, port } => {
            port::kill_owners(&owners, port)?;
            output::success(&format!("Stopped {}", desc));
            Ok(Some(port))
        }
        PortChoice::Fallback(p) => Ok(Some(p)),
        PortChoice::Cancel => Ok(None),
    }
}

fn sync_toolchain_versions(project_dir: &Path) -> anyhow::Result<()> {
    let rokit_path = project_dir.join("rokit.toml");
    if !rokit_path.exists() {
        return Ok(());
    }

    let contents = match std::fs::read_to_string(&rokit_path) {
        Ok(c) => c,
        Err(e) => {
            output::warn(&format!(
                "Skipping toolchain sync — could not read rokit.toml: {}",
                e
            ));
            return Ok(());
        }
    };

    let updates = match toolchain::outdated_tools(&contents) {
        Ok(u) => u,
        Err(e) => {
            output::warn(&format!("Skipping toolchain sync — {}", e));
            return Ok(());
        }
    };

    if updates.is_empty() {
        return Ok(());
    }

    atomic_file::write(
        &rokit_path,
        toolchain::apply_tool_updates(&contents, &updates),
    )
    .context("Failed to write updated rokit.toml")?;

    for u in &updates {
        let from = toolchain::spec_version(&u.old_spec).unwrap_or(u.old_spec.as_str());
        let to = toolchain::spec_version(&u.new_spec).unwrap_or(u.new_spec.as_str());
        output::info(&format!("Updated {} {} \u{2192} {}", u.name, from, to));
    }

    let pb = output::start_spinner("Installing updated tools (rokit install)...");
    let result = std::process::Command::new("rokit").arg("install").output();
    pb.finish_and_clear();

    match result {
        Ok(out) if out.status.success() => {
            output::success(&format!(
                "Toolchain updated ({} {} refreshed)",
                updates.len(),
                if updates.len() == 1 { "tool" } else { "tools" }
            ));
            Ok(())
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            output::error(&format!("rokit install failed: {}", stderr.trim()));
            Err(anyhow::anyhow!(
                "rokit install failed after updating tool versions"
            ))
        }
        Err(e) => {
            output::error(&format!("Failed to run rokit install: {}", e));
            Err(anyhow::anyhow!(
                "{}",
                toolchain::missing_tool_context("rokit")
            ))
        }
    }
}

async fn run_fix_requires(context: &require_fixer::FixContext) -> bool {
    let context = context.clone();
    let result =
        tokio::task::spawn_blocking(move || require_fixer::fix_requires_with_context(&context))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("task panicked: {}", e)));

    match result {
        Ok(_) => true,
        Err(error) => {
            output::error(&format!("Require fix failed: {error}"));
            output::event("fixFailed", json!({ "message": error.to_string() }));
            false
        }
    }
}

struct ChangeContext<'a> {
    project_dir: &'a Path,
    file_changes_enabled: bool,
    fix_ctx: &'a require_fixer::FixContext,
    previous_fix_ctx: Option<&'a require_fixer::FixContext>,
    module_index: &'a require_fixer::ModuleIndex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ModuleFingerprint {
    bytes: u64,
    hash: u64,
}

#[derive(Debug, Default)]
struct ModuleSnapshot {
    by_fingerprint: HashMap<ModuleFingerprint, HashSet<PathBuf>>,
    by_path: HashMap<PathBuf, ModuleFingerprint>,
}

fn snapshot_modules(files: &[PathBuf]) -> ModuleSnapshot {
    let mut snapshot = ModuleSnapshot::default();
    for path in files {
        snapshot.refresh(path);
    }
    snapshot
}

impl ModuleSnapshot {
    fn refresh(&mut self, path: &Path) {
        self.remove(path);
        let Ok(contents) = std::fs::read(path) else {
            return;
        };
        let mut hasher = DefaultHasher::new();
        contents.hash(&mut hasher);
        let fingerprint = ModuleFingerprint {
            bytes: contents.len() as u64,
            hash: hasher.finish(),
        };
        let path = path.to_path_buf();
        self.by_fingerprint
            .entry(fingerprint)
            .or_default()
            .insert(path.clone());
        self.by_path.insert(path, fingerprint);
    }

    fn remove(&mut self, path: &Path) {
        let Some(fingerprint) = self.by_path.remove(path) else {
            return;
        };
        let Some(paths) = self.by_fingerprint.get_mut(&fingerprint) else {
            return;
        };
        paths.remove(path);
        if paths.is_empty() {
            self.by_fingerprint.remove(&fingerprint);
        }
    }
}

fn infer_module_moves(before: &ModuleSnapshot, after: &ModuleSnapshot) -> Vec<FileChange> {
    let mut moves = Vec::new();

    for (fingerprint, old_paths) in &before.by_fingerprint {
        let Some(new_paths) = after.by_fingerprint.get(fingerprint) else {
            continue;
        };
        if old_paths.len() != 1 || new_paths.len() != 1 {
            continue;
        }
        let old_path = old_paths.iter().next().expect("one old path");
        let new_path = new_paths.iter().next().expect("one new path");
        if old_path != new_path {
            moves.push(FileChange::FileRenamed {
                from: old_path.clone(),
                to: new_path.clone(),
            });
        }
    }

    moves
}

fn refresh_changed_modules(snapshot: &mut ModuleSnapshot, changes: &[FileChange]) {
    for change in changes {
        match change {
            FileChange::LuaChange(path) | FileChange::FileCreated(path) if is_lua_file(path) => {
                snapshot.refresh(path);
            }
            _ => {}
        }
    }
}

fn needs_full_require_fix(changes: &[FileChange]) -> bool {
    changes.iter().any(|change| {
        matches!(
            change,
            FileChange::MetaChange(_)
                | FileChange::FileDeleted(_)
                | FileChange::FileRenamed { .. }
                | FileChange::DirectoryRemoved(_)
        )
    })
}

fn changes_project_topology(changes: &[FileChange]) -> bool {
    changes.iter().any(|change| {
        matches!(
            change,
            FileChange::FileCreated(_)
                | FileChange::MetaChange(_)
                | FileChange::FileDeleted(_)
                | FileChange::FileRenamed { .. }
                | FileChange::DirectoryCreated(_)
                | FileChange::DirectoryRemoved(_)
        )
    })
}

fn lone<'a>(
    changes: &'a [FileChange],
    select: impl Fn(&'a FileChange) -> Option<&'a Path>,
) -> Option<&'a Path> {
    let mut matches = changes.iter().filter_map(select);
    let path = matches.next()?;
    matches.next().is_none().then_some(path)
}

fn paired_rename(
    changes: &[FileChange],
    removed: impl Fn(&FileChange) -> Option<&Path>,
    created: impl Fn(&FileChange) -> Option<&Path>,
) -> Option<(PathBuf, PathBuf)> {
    let from = lone(changes, removed)?;
    let to = lone(changes, created)?;
    Some((from.to_path_buf(), to.to_path_buf()))
}

fn same_name((from, to): &(PathBuf, PathBuf)) -> bool {
    from.file_name() == to.file_name()
}

fn detected_renames(changes: &[FileChange]) -> Vec<(PathBuf, PathBuf)> {
    let explicit = changes
        .iter()
        .filter_map(|change| match change {
            FileChange::FileRenamed { from, to } => Some((from.clone(), to.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !explicit.is_empty() {
        return explicit;
    }

    let file_move = paired_rename(
        changes,
        |change| match change {
            FileChange::FileDeleted(path) if is_lua_file(path) => Some(path.as_path()),
            _ => None,
        },
        |change| match change {
            FileChange::FileCreated(path) if is_lua_file(path) => Some(path.as_path()),
            _ => None,
        },
    )
    // Unrelated delete+create pairs must not trigger project-wide require rewrites.
    .filter(same_name);
    let dir_move = || {
        paired_rename(
            changes,
            |change| match change {
                FileChange::DirectoryRemoved(path) => Some(path.as_path()),
                _ => None,
            },
            |change| match change {
                FileChange::DirectoryCreated(path) => Some(path.as_path()),
                _ => None,
            },
        )
        .filter(|pair| same_name(pair) || pair.0.parent() == pair.1.parent())
    };

    file_move.or_else(dir_move).into_iter().collect()
}

async fn refresh_sourcemap(
    project_dir: &Path,
    project_file: &Path,
) -> Option<sourcemap::SourcemapIndex> {
    let project_dir = project_dir.to_path_buf();
    let project_file = project_file.to_path_buf();
    let result =
        tokio::task::spawn_blocking(move || sourcemap::generate_index(&project_dir, &project_file))
            .await;

    match result {
        Ok(Ok(index)) => Some(index),
        Ok(Err(error)) => {
            output::error(&format!("Sourcemap update failed: {error}"));
            output::event("sourcemapFailed", json!({ "message": error.to_string() }));
            None
        }
        Err(error) => {
            output::error(&format!("Sourcemap task panicked: {error}"));
            None
        }
    }
}

async fn handle_changes(
    changes: &[FileChange],
    context: &ChangeContext<'_>,
    failed_files: &mut HashSet<PathBuf>,
) {
    let t0 = Instant::now();
    let is_batch = changes.len() > 1;

    let mut replacements = detected_renames(changes)
        .into_iter()
        .flat_map(|(from, to)| {
            context
                .previous_fix_ctx
                .unwrap_or(context.fix_ctx)
                .relocation_rewrites(context.fix_ctx, &from, &to)
        })
        .collect::<Vec<_>>();
    replacements.sort();
    replacements.dedup();

    if !replacements.is_empty() {
        if let Err(error) =
            require_fixer::rewrite_require_prefixes(context.fix_ctx.script_files(), &replacements)
        {
            output::error(&format!("Could not update renamed requires: {error}"));
        }
    }

    let full_fix_performed = needs_full_require_fix(changes);
    if full_fix_performed && !run_fix_requires(context.fix_ctx).await {
        return;
    }

    for change in changes {
        match change {
            FileChange::LuaChange(path) => {
                handle_lua_file(path, context, failed_files, is_batch, full_fix_performed).await;
            }
            FileChange::FileCreated(path) => {
                if is_lua_file(path) {
                    handle_lua_file(path, context, failed_files, is_batch, full_fix_performed)
                        .await;
                }
            }
            FileChange::FileRenamed { to, .. } => {
                if is_lua_file(to) {
                    handle_lua_file(to, context, failed_files, is_batch, true).await;
                }
            }
            FileChange::MetaChange(_)
            | FileChange::FileDeleted(_)
            | FileChange::DirectoryCreated(_)
            | FileChange::DirectoryRemoved(_)
            | FileChange::RojoProjectChange(_)
            | FileChange::ConfigChange(_) => {}
        }
    }

    if is_batch {
        output::event(
            "rebuilt",
            json!({ "files": changes.len(), "ms": t0.elapsed().as_millis() as u64 }),
        );
        if context.file_changes_enabled {
            output::success(&format!(
                "Rebuilt {} files ({})",
                changes.len(),
                output::format_duration(t0.elapsed())
            ));
        }
    }
}

fn display_name(path: &Path) -> String {
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();

    if file_name.starts_with("init.") {
        if let Some(parent) = path.parent().and_then(|p| p.file_name()) {
            return format!("{}/{}", parent.to_string_lossy(), file_name);
        }
    }

    file_name.into_owned()
}

async fn handle_lua_file(
    path: &Path,
    context: &ChangeContext<'_>,
    failed_files: &mut HashSet<PathBuf>,
    is_batch: bool,
    full_fix_performed: bool,
) {
    let t0 = Instant::now();

    if !full_fix_performed {
        if let Err(e) =
            require_fixer::fix_single_file_with_index(path, context.fix_ctx, context.module_index)
        {
            output::error(&format!(
                "{}: require fix failed: {}",
                display_name(path),
                e
            ));
            output::event(
                "fixFailed",
                json!({ "file": path_filter::display(context.project_dir, path), "message": e.to_string() }),
            );
            failed_files.insert(path.to_path_buf());
            return;
        }
    }

    let filename = display_name(path);
    let was_failed = failed_files.remove(path);
    if !is_batch {
        output::event(
            "synced",
            json!({
                "file": path_filter::display(context.project_dir, path),
                "recovered": was_failed,
                "ms": t0.elapsed().as_millis() as u64,
            }),
        );
    }
    if !is_batch && context.file_changes_enabled {
        if was_failed {
            output::success(&format!(
                "{} fixed ({})",
                filename,
                output::format_duration(t0.elapsed())
            ));
        } else {
            output::success(&format!(
                "Synced {} ({})",
                filename,
                output::format_duration(t0.elapsed())
            ));
        }
    }
}

async fn handle_process_exit(
    name: &str,
    code: Option<i32>,
    pm: &mut ProcessManager,
    restart_count: &mut u32,
    port: u16,
    project: &Path,
) {
    if name != "rojo" {
        output::verbose_line(&format!("Process '{}' exited with code {:?}", name, code));
        return;
    }
    if *restart_count >= 1 {
        output::error("Rojo crashed again — not restarting. File watching continues.");
        output::event("rojoCrashed", json!({ "code": code }));
        return;
    }

    output::warn(&format!(
        "Rojo exited unexpectedly (exit code {}) — restarting...",
        code.map_or_else(|| "none".to_string(), |code| code.to_string())
    ));
    output::event("rojoRestarted", json!({ "code": code }));
    if let Err(e) = rojo_serve::spawn(pm, port, project).await {
        output::error(&format!("Failed to restart Rojo: {}", e));
    }
    *restart_count += 1;
}

fn watch_targets(
    project_dir: &Path,
    settings: &RojoProjectSettings,
    fix_context: &require_fixer::FixContext,
) -> WatchTargets {
    let mut source_roots = vec![project_dir.to_path_buf()];
    source_roots.extend(
        fix_context
            .script_files()
            .iter()
            .filter(|path| !path.starts_with(project_dir))
            .filter_map(|path| path.parent().map(Path::to_path_buf)),
    );
    source_roots.sort();
    source_roots.dedup();
    WatchTargets {
        source_roots,
        project_files: vec![project_dir.join(&settings.project)],
        config_file: Some(project_dir.join("ezpm.toml")),
    }
}

async fn restart_rojo(
    process_manager: &mut ProcessManager,
    process_rx: &mut tokio::sync::mpsc::Receiver<ProcessEvent>,
    reporter: &mut Reporter,
    port: u16,
    project: &Path,
) -> anyhow::Result<()> {
    process_manager.kill("rojo").await;
    while process_rx.try_recv().is_ok() {}
    reporter.sync_sessions_ended();

    rojo_serve::spawn(process_manager, port, project)
        .await
        .context("failed to restart Rojo")
}

enum StopSignal {
    Interrupt,
    Terminate,
    TerminalClosed,
}

impl StopSignal {
    /// 128 + the signal number.
    fn exit_code(&self) -> i32 {
        match self {
            StopSignal::Interrupt => 130,
            StopSignal::Terminate => 143,
            StopSignal::TerminalClosed => 129,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            StopSignal::Interrupt => "interrupt",
            StopSignal::Terminate => "terminate",
            StopSignal::TerminalClosed => "terminalClosed",
        }
    }
}

#[cfg(unix)]
fn stop_signal() -> anyhow::Result<impl std::future::Future<Output = StopSignal>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt =
        signal(SignalKind::interrupt()).context("failed to register SIGINT handler")?;
    let mut hangup = signal(SignalKind::hangup()).context("failed to register SIGHUP handler")?;
    let mut terminate =
        signal(SignalKind::terminate()).context("failed to register SIGTERM handler")?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => StopSignal::Interrupt,
            _ = hangup.recv() => StopSignal::TerminalClosed,
            _ = terminate.recv() => StopSignal::Terminate,
        }
    })
}

#[cfg(windows)]
fn stop_signal() -> anyhow::Result<impl std::future::Future<Output = StopSignal>> {
    use tokio::signal::windows::{ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
    let mut interrupt = ctrl_c().context("failed to register Ctrl-C handler")?;
    let mut close = ctrl_close().context("failed to register console close handler")?;
    let mut logoff = ctrl_logoff().context("failed to register logoff handler")?;
    let mut shutdown = ctrl_shutdown().context("failed to register shutdown handler")?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => StopSignal::Interrupt,
            _ = close.recv() => StopSignal::TerminalClosed,
            _ = logoff.recv() => StopSignal::TerminalClosed,
            _ = shutdown.recv() => StopSignal::Terminate,
        }
    })
}

pub async fn run(
    config: Option<EzpmConfig>,
    cli_port: Option<u16>,
    background: bool,
) -> anyhow::Result<()> {
    let config = config.unwrap_or_default();
    let mut rojo_settings = RojoProjectSettings::from_config(&config);

    let src = config.src_dir();
    let mut aliases: HashMap<String, String> = config.aliases.clone().unwrap_or_default();
    let file_changes_enabled = config
        .display
        .as_ref()
        .and_then(|d| d.file_changes)
        .unwrap_or(true);
    let requested_port: u16 = cli_port
        .or_else(|| config.serve.as_ref().and_then(|s| s.port))
        .unwrap_or(34872);
    let Some(port) = resolve_port(requested_port)? else {
        return Ok(());
    };

    let project_dir = std::env::current_dir().context("could not determine current directory")?;
    let src_path = project_dir.join(&src);

    // Before the watcher starts, which would see `.ezpm/` appear.
    let state = ServeState {
        pid: std::process::id(),
        port,
        project: rojo_settings.project.clone(),
        ready: false,
        studio_connected: output::is_json().then_some(false),
        log: background.then(|| serve_state::log_path(&project_dir)),
    };
    let mut reporter = Reporter::new(&project_dir, state)?;

    prepare::prepare_project(&project_dir, &config)?;

    sync_toolchain_versions(&project_dir)?;
    tokio::task::spawn_blocking(selene::generate_selene_roblox_std);
    let initial_sourcemap = {
        let pb = output::start_spinner("Generating sourcemap...");
        let t0 = Instant::now();
        let project_dir_clone = project_dir.clone();
        let source_project = rojo_settings.project.clone();
        let result = tokio::task::spawn_blocking(move || {
            sourcemap::generate_index(&project_dir_clone, &source_project)
        })
        .await
        .context("sourcemap task panicked")?;
        pb.finish_and_clear();
        match result {
            Ok(index) => {
                output::success(&format!(
                    "Sourcemap generated ({})",
                    output::format_duration(t0.elapsed())
                ));
                index
            }
            Err(e) => {
                output::error(&format!("Generate sourcemap failed: {}", e));
                return Err(e);
            }
        }
    };

    let mut fix_ctx =
        require_fixer::FixContext::new(&project_dir, &src, &aliases, initial_sourcemap);
    {
        let pb = output::start_spinner("Fixing require paths...");
        let t0 = Instant::now();
        let context = fix_ctx.clone();
        let result =
            tokio::task::spawn_blocking(move || require_fixer::fix_requires_with_context(&context))
                .await
                .context("require-fixer task panicked")?;
        pb.finish_and_clear();
        match result {
            Ok(fix_result) => output::success(&format!(
                "Requires fixed ({} files, {})",
                fix_result.files_changed,
                output::format_duration(t0.elapsed())
            )),
            Err(e) => {
                output::error(&format!("Fix require paths failed: {}", e));
                return Err(e);
            }
        }
    }

    let (watch_tx, mut watcher_rx) = FileWatcher::channel();
    let mut watcher = {
        let pb = output::start_spinner("Starting file watcher...");
        let t0 = Instant::now();
        let result = FileWatcher::with_sender(
            watch_targets(&project_dir, &rojo_settings, &fix_ctx),
            &[],
            watch_tx.clone(),
        );
        pb.finish_and_clear();
        match result {
            Ok(watcher) => {
                output::success(&format!(
                    "File watcher started ({})",
                    output::format_duration(t0.elapsed())
                ));
                watcher
            }
            Err(e) => {
                output::error(&format!("Start file watcher failed: {}", e));
                return Err(e);
            }
        }
    };

    let stop_signal = stop_signal()?;
    tokio::pin!(stop_signal);
    let (mut process_manager, mut process_rx) = {
        let pb = output::start_spinner("Starting Rojo...");
        let t0 = Instant::now();
        let (mut pm, rx) = ProcessManager::new();
        let result = rojo_serve::spawn(&mut pm, port, &rojo_settings.project).await;
        pb.finish_and_clear();
        match result {
            Ok(()) => {
                output::success(&format!(
                    "Rojo started ({})",
                    output::format_duration(t0.elapsed())
                ));
                (pm, rx)
            }
            Err(e) => {
                output::error(&format!("Start Rojo failed: {}", e));
                return Err(e);
            }
        }
    };

    output::print_line("");
    {
        use std::fmt::Write as _;
        let mut banner = String::new();
        let _ = write!(
            banner,
            "  {}  {}",
            "ezpm serve".if_supports_color(Stream::Stdout, |t| t.bold()),
            "ready".if_supports_color(Stream::Stdout, |t| t.green())
        );
        output::print_line(&banner);
    }
    output::print_line("");
    output::info(&format!("Rojo serving on port {}", port));
    output::info("Watching Rojo source files (.lua, .luau, init.meta.json, *.model.json)");
    output::info("Press Ctrl-C to stop");
    output::print_line("");
    reporter.ready();
    output::event(
        "ready",
        json!({ "port": port, "project": rojo_settings.project }),
    );

    let mut failed_files: HashSet<PathBuf> = HashSet::new();
    let mut rojo_restart_count: u32 = 0;
    let mut stopped_by = None;
    let source_files = require_fixer::lua_files(&src_path);
    let mut module_snapshot = snapshot_modules(&source_files);
    let mut module_index = fix_ctx.module_index();

    loop {
        tokio::select! {
            // First, because on Windows the same Ctrl-C kills Rojo, which would look like a crash.
            biased;
            signal = &mut stop_signal => {
                output::info(match signal {
                    StopSignal::Interrupt | StopSignal::Terminate => "Stopping...",
                    StopSignal::TerminalClosed => "Terminal closed — stopping...",
                });
                stopped_by = Some(signal);
                break;
            }
            event = watcher_rx.recv() => {
                match event {
                    Some(WatchEvent::Changes(mut changes)) => {
                        let topology_changed = changes_project_topology(&changes);
                        // The branches below can replace the context; renames need the pre-batch sourcemap.
                        let previous_fix_ctx = topology_changed.then(|| fix_ctx.clone());
                        let current_snapshot = topology_changed
                            .then(|| snapshot_modules(&require_fixer::lua_files(&src_path)));
                        if let Some(snapshot) = &current_snapshot {
                            for inferred in infer_module_moves(&module_snapshot, snapshot) {
                                if !changes.contains(&inferred) {
                                    changes.push(inferred);
                                }
                            }
                        }
                        let config_changed = changes
                            .iter()
                            .any(|change| matches!(change, FileChange::ConfigChange(_)));
                        let project_changed = changes
                            .iter()
                            .any(|change| matches!(change, FileChange::RojoProjectChange(_)));

                        if config_changed {
                            match config::load_config() {
                                Ok((new_config, warnings)) => {
                                    crate::diagnostics::report(&warnings);
                                    let new_aliases = new_config.aliases.clone().unwrap_or_default();
                                    match config_gen::write_config_files(&project_dir, &new_aliases) {
                                        Ok(()) => {
                                            output::info("Regenerated .luaurc from ezpm.toml");
                                            output::event("configReloaded", json!({}));
                                        }
                                        Err(error) => output::error(&format!(
                                            "Could not regenerate .luaurc: {error}"
                                        )),
                                    }
                                    if new_config.src_dir() != src {
                                        output::warn(
                                            "Source path changes require restarting `ezpm serve`; keeping the current watcher.",
                                        );
                                    } else {
                                        if new_aliases != aliases {
                                            aliases = new_aliases;
                                            fix_ctx = fix_ctx.with_aliases(&aliases);
                                            module_index = fix_ctx.module_index();
                                            run_fix_requires(&fix_ctx).await;
                                        }
                                        let new_settings = RojoProjectSettings::from_config(&new_config);
                                        if new_settings == rojo_settings {
                                            output::info(
                                                "ezpm.toml changed; restart serve to apply non-Rojo settings.",
                                            );
                                        } else if let Some(index) =
                                            refresh_sourcemap(&project_dir, &new_settings.project)
                                                .await
                                        {
                                            let new_fix_ctx = require_fixer::FixContext::new(
                                                &project_dir,
                                                &src,
                                                &aliases,
                                                index,
                                            );
                                            let new_targets = watch_targets(
                                                &project_dir,
                                                &new_settings,
                                                &new_fix_ctx,
                                            );
                                            match FileWatcher::with_sender(
                                                new_targets,
                                                &[],
                                                watch_tx.clone(),
                                            ) {
                                                Ok(new_watcher) => {
                                                    watcher = new_watcher;
                                                    if let Err(error) = restart_rojo(
                                                        &mut process_manager,
                                                        &mut process_rx,
                                                        &mut reporter,
                                                        port,
                                                        &new_settings.project,
                                                    )
                                                    .await
                                                    {
                                                        output::error(&format!("Rojo restart failed: {error}"));
                                                    } else {
                                                        rojo_restart_count = 0;
                                                    }
                                                    rojo_settings = new_settings;
                                                    fix_ctx = new_fix_ctx;
                                                    module_index = fix_ctx.module_index();
                                                    output::info("Reloaded Rojo project settings; alias changes take effect after restart.");
                                                }
                                                Err(error) => output::error(&format!(
                                                    "Could not update file watcher: {error}"
                                                )),
                                            }
                                        }
                                    }
                                }
                                Err(error) => output::error(&format!(
                                    "Could not reload ezpm.toml: {error}"
                                )),
                            }
                        }
                        if project_changed {
                            if let Some(index) =
                                refresh_sourcemap(&project_dir, &rojo_settings.project).await
                            {
                                fix_ctx = require_fixer::FixContext::new(
                                    &project_dir,
                                    &src,
                                    &aliases,
                                    index,
                                );
                                module_index = fix_ctx.module_index();
                                match FileWatcher::with_sender(
                                    watch_targets(&project_dir, &rojo_settings, &fix_ctx),
                                    &[],
                                    watch_tx.clone(),
                                ) {
                                    Ok(new_watcher) => watcher = new_watcher,
                                    Err(error) => output::error(&format!(
                                        "Could not update file watcher: {error}"
                                    )),
                                }
                                run_fix_requires(&fix_ctx).await;
                            }
                            if let Err(error) = restart_rojo(
                                &mut process_manager,
                                &mut process_rx,
                                &mut reporter,
                                port,
                                &rojo_settings.project,
                            )
                            .await
                            {
                                output::error(&format!("Rojo restart failed: {error}"));
                            } else {
                                rojo_restart_count = 0;
                            }
                        }

                        let source_changes = changes
                            .into_iter()
                            .filter(|change| {
                                !matches!(
                                    change,
                                    FileChange::RojoProjectChange(_) | FileChange::ConfigChange(_)
                                )
                            })
                            .collect::<Vec<_>>();
                        if !source_changes.is_empty() {
                            if topology_changed {
                                // On failure keep the current context so the batch is still fixed.
                                if let Some(index) =
                                    refresh_sourcemap(&project_dir, &rojo_settings.project).await
                                {
                                    fix_ctx = require_fixer::FixContext::new(
                                        &project_dir,
                                        &src,
                                        &aliases,
                                        index,
                                    );
                                    module_index = fix_ctx.module_index();
                                }
                            }
                            let context = ChangeContext {
                                project_dir: &project_dir,
                                file_changes_enabled,
                                fix_ctx: &fix_ctx,
                                previous_fix_ctx: previous_fix_ctx.as_ref(),
                                module_index: &module_index,
                            };
                            handle_changes(
                                &source_changes,
                                &context,
                                &mut failed_files,
                            )
                            .await;
                        }
                        if let Some(snapshot) = current_snapshot {
                            module_snapshot = snapshot;
                        }
                        refresh_changed_modules(&mut module_snapshot, &source_changes);
                    }
                    Some(WatchEvent::Error(msg)) => {
                        output::warn(&format!("File watcher error: {}", msg));
                        output::event("watcherError", json!({ "message": msg }));
                    }
                    None => break,
                }
            }
            proc_event = process_rx.recv() => {
                match proc_event {
                    Some(ProcessEvent::SyncSession { open }) => reporter.sync_session(open),
                    Some(ProcessEvent::Exited { name, code }) => {
                        reporter.sync_sessions_ended();
                        handle_process_exit(
                            &name,
                            code,
                            &mut process_manager,
                            &mut rojo_restart_count,
                            port,
                            &rojo_settings.project,
                        )
                        .await;
                    }
                    None => {}
                }
            }
        }
    }

    process_manager.kill_all().await;
    drop(watcher);
    drop(reporter);

    let reason = stopped_by
        .as_ref()
        .map_or("watcherClosed", StopSignal::name);
    output::event("stopped", json!({ "reason": reason }));
    match stopped_by {
        Some(signal) => Err(EzpmError::exit(signal.exit_code()).into()),
        None => Ok(()),
    }
}
