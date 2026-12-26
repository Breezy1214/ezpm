use clap::Parser;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ezpm::{
    cli::{AliasCommands, Cli, ColorArg, Commands, HookCommands, ServeCommands},
    commands::{
        alias, check, explain, fix_requires, hook, init, install, quality, rojo, serve,
        serve_control, studio, where_cmd,
    },
    config,
    diagnostics::{self, Diagnostic},
    error::{ErrorKind, EzpmError},
    output,
    services::version,
};

fn fetch_latest_version() -> Option<String> {
    let body = ureq::get("https://api.github.com/repos/Breezy1214/ezpm/releases/latest")
        .header("Accept", "application/vnd.github.v3+json")
        .header("User-Agent", &format!("ezpm/{}", env!("CARGO_PKG_VERSION")))
        .call()
        .ok()?
        .body_mut()
        .read_to_string()
        .ok()?;

    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    json.get("tag_name")?.as_str().map(|s| s.to_string())
}

fn get_update_notice(rx: &mpsc::Receiver<Option<String>>, current_ver: &str) -> Option<String> {
    if let Ok(Some(latest)) = rx.recv_timeout(Duration::from_secs(2)) {
        if version::is_newer(current_ver, &latest) {
            return Some(format!(
                "Update available: v{} -> {} \u{2014} run rokit update ezpm",
                current_ver, latest
            ));
        }
    }

    None
}

fn print_update_notice(notice: &str) {
    output::print_stderr("");
    output::notice(notice);
}

fn parse_cli() -> Cli {
    let error = match Cli::try_parse() {
        Ok(cli) => return cli,
        Err(error) => error,
    };
    let wants_json = std::env::args_os().any(|arg| arg == "--json");
    if !wants_json || !error.use_stderr() {
        error.exit();
    }
    let rendered = error.to_string();
    let message = rendered
        .split("\n\n")
        .next()
        .unwrap_or_default()
        .trim_start_matches("error: ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    output::document(&serde_json::json!({ "error": { "kind": "usage", "message": message } }));
    std::process::exit(2);
}

fn main() {
    let cli = parse_cli();
    if cli.json && cli.command.is_none() {
        output::document(&serde_json::json!({
            "error": { "kind": "usage", "message": "--json needs a command; the menu is interactive" }
        }));
        std::process::exit(2);
    }
    let is_long_running_serve = matches!(&cli.command, Some(Commands::Serve { command: None, .. }));
    let is_interactive_menu = cli.command.is_none();
    let is_init = matches!(&cli.command, Some(Commands::Init { .. }));
    // The hook loads the config itself, from the agent's project, and must never fail the agent.
    let is_hook = matches!(&cli.command, Some(Commands::Hook { .. }));
    // A typo in ezpm.toml must not keep a running serve from being stopped.
    let skips_config = is_hook
        || matches!(
            &cli.command,
            Some(
                Commands::Explain { .. }
                    | Commands::Serve {
                        command: Some(ServeCommands::Status | ServeCommands::Stop),
                        ..
                    }
            )
        );

    let loaded_config_result = if skips_config {
        Ok((config::EzpmConfig::default(), Vec::new()))
    } else {
        config::load_config()
    };

    let logs_enabled = loaded_config_result
        .as_ref()
        .ok()
        .and_then(|(cfg, _)| cfg.display.as_ref())
        .and_then(|d| d.logs_enabled)
        .unwrap_or(true);

    let effective_quiet = cli.quiet || (!logs_enabled && !cli.verbose);

    output::init(
        cli.verbose,
        effective_quiet,
        cli.json,
        match cli.color {
            ColorArg::Auto => output::ColorChoice::Auto,
            ColorArg::Always => output::ColorChoice::Always,
            ColorArg::Never => output::ColorChoice::Never,
        },
    );

    let loaded_config = match loaded_config_result {
        Ok((cfg, warnings)) => {
            if output::is_json() {
                output::attach_diagnostics(&warnings);
            } else {
                diagnostics::report(&warnings);
            }
            Some(cfg)
        }
        Err(e) if is_init || is_interactive_menu => {
            output::warn(&format!("Could not load ezpm.toml: {}", e));
            None
        }
        Err(e) => {
            let diagnostic = Diagnostic::new("config.invalid", e.to_string()).at("ezpm.toml", None);
            if output::is_json() {
                output::document(&serde_json::json!({ "diagnostics": [diagnostic] }));
            } else {
                diagnostics::report(std::slice::from_ref(&diagnostic));
            }
            std::process::exit(1);
        }
    };

    let current_ver = env!("CARGO_PKG_VERSION");

    let check_disabled = effective_quiet
        || cli.json
        || skips_config
        || std::env::var("EZPM_NO_UPDATE_CHECK").is_ok()
        || std::env::var_os("CI").is_some()
        || loaded_config
            .as_ref()
            .and_then(|c| c.display.as_ref())
            .and_then(|d| d.check_updates)
            .map(|v| !v)
            .unwrap_or(false);

    let (tx, rx) = mpsc::channel::<Option<String>>();

    if !check_disabled {
        thread::spawn(move || {
            let _ = tx.send(fetch_latest_version());
        });
    }

    let startup_update_notice = if (is_long_running_serve || is_interactive_menu) && !check_disabled
    {
        get_update_notice(&rx, current_ver)
    } else {
        None
    };

    let update_check_already_handled = is_long_running_serve || is_interactive_menu;

    if is_long_running_serve {
        if let Some(notice) = startup_update_notice.as_deref() {
            print_update_notice(notice);
        }
    }

    let result = run_command(cli.command, loaded_config, startup_update_notice.as_deref());
    let exit_code = report_result(result);

    if !check_disabled && !update_check_already_handled {
        if let Some(notice) = get_update_notice(&rx, current_ver) {
            print_update_notice(&notice);
        }
    }

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

fn run_command(
    command: Option<Commands>,
    loaded_config: Option<config::EzpmConfig>,
    startup_update_notice: Option<&str>,
) -> anyhow::Result<()> {
    let src = loaded_config
        .as_ref()
        .map_or_else(|| "src".to_string(), config::EzpmConfig::src_dir);

    match command {
        None => {
            ezpm::menu::run_interactive_menu(startup_update_notice);
            Ok(())
        }
        Some(Commands::Init {
            dry_run,
            no_agent_rules,
            agent_rules,
            agent_hook,
        }) => init::run_init(init::InitOptions {
            dry_run,
            agent_rules: !no_agent_rules,
            agent_rules_only: agent_rules,
            agent_hook,
        }),
        Some(Commands::Install) => {
            let aliases = loaded_config.as_ref().and_then(|c| c.aliases.as_ref());
            install::install_tools(&src, aliases)
        }
        Some(Commands::SetupWallyPackages) => {
            let aliases = loaded_config.as_ref().and_then(|c| c.aliases.as_ref());
            install::setup_wally_packages(&src, aliases)
        }
        Some(Commands::Lint) => quality::lint(&src),
        Some(Commands::Format { check }) => quality::format_code(&src, check),
        Some(Commands::FixRequires {
            dry_run,
            check,
            paths,
        }) => {
            let mode = if check {
                fix_requires::Mode::Check
            } else if dry_run {
                fix_requires::Mode::DryRun
            } else {
                fix_requires::Mode::Write
            };
            fix_requires::run(&loaded_config.unwrap_or_default(), mode, &paths)
        }
        Some(Commands::Check { paths }) => check::run_check(loaded_config.as_ref(), &paths),
        Some(Commands::Build { args }) => rojo::run(
            &loaded_config.unwrap_or_default(),
            rojo::RojoCommand::Build,
            &args,
        ),
        Some(Commands::Sourcemap { args }) => rojo::run(
            &loaded_config.unwrap_or_default(),
            rojo::RojoCommand::Sourcemap,
            &args,
        ),
        Some(Commands::Where { paths }) => {
            where_cmd::run(&loaded_config.unwrap_or_default(), &paths)
        }
        Some(Commands::Explain { code, list }) => explain::run(code.as_deref(), list),
        Some(Commands::Hook {
            hook: HookCommands::Stop { format },
        }) => hook::stop(format),
        Some(Commands::Alias { subcommand }) => match subcommand {
            Some(AliasCommands::Add {
                name,
                path,
                create_dir,
            }) => alias::alias_add(name, path, create_dir),
            Some(AliasCommands::Remove { names }) => alias::alias_remove(&names),
            Some(AliasCommands::List) => {
                let aliases = loaded_config.and_then(|c| c.aliases);
                alias::alias_list(&aliases)
            }
            Some(AliasCommands::Sync) => alias::alias_sync(),
            None => alias::alias_menu(),
        },
        Some(Commands::Studio { place, file, wait }) => {
            studio::run(&loaded_config.unwrap_or_default(), place, file, wait)
        }
        Some(Commands::Serve {
            command: Some(command),
            ..
        }) => match command {
            ServeCommands::Start { port } => serve_control::start(port),
            ServeCommands::Status => serve_control::status(),
            ServeCommands::Stop => serve_control::stop(),
        },
        Some(Commands::Serve {
            command: None,
            port,
            background,
        }) => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            let result = rt.block_on(serve::run(loaded_config, port, background));
            // Don't wait on a background selene download after serve has stopped.
            rt.shutdown_timeout(std::time::Duration::from_secs(1));
            result
        }
    }
}

fn report_result(result: anyhow::Result<()>) -> i32 {
    let Err(error) = result else {
        return 0;
    };

    if let Some(inquire::InquireError::OperationInterrupted) =
        error.downcast_ref::<inquire::InquireError>()
    {
        return 130;
    }

    let (kind, exit_code, hint, diagnostic_code, reported) = match error.downcast_ref::<EzpmError>()
    {
        Some(ezpm_error) => (
            ezpm_error.kind_name(),
            ezpm_error.exit_code(),
            ezpm_error.hint.clone(),
            ezpm_error.code,
            matches!(ezpm_error.kind, ErrorKind::Reported(_)),
        ),
        None => ("project", 1, None, None, false),
    };
    let message = error.to_string();

    if output::is_json() {
        if !reported {
            let mut body = serde_json::json!({ "kind": kind, "message": message });
            if let Some(code) = diagnostic_code {
                body["code"] = code.into();
            }
            if let Some(hint) = hint {
                body["hint"] = hint.into();
            }
            output::document(&serde_json::json!({ "error": body }));
        }
    } else if !message.is_empty() {
        match diagnostic_code {
            Some(code) => output::error(&format!("{message} ({code})")),
            None => output::error(&message),
        }
        if let Some(hint) = hint {
            output::hint(&hint);
        }
    }

    exit_code
}
