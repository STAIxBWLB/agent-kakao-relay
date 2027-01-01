//! agent-kakao-relay: single-binary daemon with an embedded local web UI.
//!
//! Subcommands: (none) = run daemon, `install`, `pause`, `resume`, `status`,
//! `doctor`, `rooms`, `import-export`, `repair-messages`, `repair-senders`, `repair-engines`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agent_kakao_relay::cli_output as output;
use agent_kakao_relay::cli_views as views;
use agent_kakao_relay::command_output::{self, CommandTermination, OutputLimits};
use agent_kakao_relay::config::{config_path, Config, ConfigError};
use agent_kakao_relay::files::{self, AxHelperUi, FileUiBackend};
use agent_kakao_relay::kakao;
use agent_kakao_relay::repair as bus;
use agent_kakao_relay::room_rename;
use agent_kakao_relay::service::{Plist, Service};
use agent_kakao_relay::state::{self, RuntimeInfo};
use agent_kakao_relay::ui::AppState;

/// Long enough for a human sitting at the Mac to notice and answer a macOS
/// TCC Automation prompt for System Events. `kakao_window::OsaScript`'s own
/// 15s bound is deliberately short for the unattended poll path and SIGKILLs
/// an unanswered prompt there; `doctor` is always run interactively,
/// so it gets its own generous timeout instead.
const DOCTOR_AUTOMATION_TIMEOUT: Duration = Duration::from_secs(60);

macro_rules! out {
    ($($arg:tt)*) => { output::line(&format!($($arg)*)) };
}

mod onboarding;
mod rooms_cli;
fn main() -> ExitCode {
    // Set once, before threads, workers or child processes create any data.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    // A non-UTF-8 argument must not end up in a panic diagnostic.
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        return output::usage(None, "Expected UTF-8 arguments");
    };
    let args = match output::arguments(args.into_iter()) {
        Ok(args) => args,
        Err(err) => return output::usage(None, &err),
    };
    let Some(command) = args.first().map(String::as_str) else {
        return run_daemon();
    };
    let rest = &args[1..];
    if matches!(command, "help" | "--help" | "-h") {
        return help(rest);
    }
    if views::topic(command).is_none() {
        return output::usage(None, &format!("unknown command: {command}"));
    }
    if output::wants_help(&args) {
        return help(&args[..1]);
    }
    if let ("install" | "pause" | "resume", Some(extra)) = (command, rest.first()) {
        return output::usage(Some(command), &format!("unexpected argument: {extra}"));
    }
    match command {
        "permissions" | "setup" | "uninstall" => onboarding::run(command, rest),
        "install" => install(
            views::service_id(),
            &state::home_agents_dir(),
            &state::default_state_dir(),
        ),
        "pause" => set_pause(true),
        "resume" => set_pause(false),
        "status" => match rest {
            [] => print_status(false),
            [flag] if flag == "--json" => print_status(true),
            [flag] if flag == "--health" => print_health(None),
            [flag, lang] if flag == "--lang" && matches!(lang.as_str(), "en" | "ko") => {
                print_health(Some(lang))
            }
            _ if rest.iter().any(|arg| arg.starts_with("--health")) => output::usage(
                Some(command),
                "use --health once, without a value or --json",
            ),
            _ => {
                let extra = rest.iter().find(|arg| *arg != "--json");
                let extra = extra.map_or("--json", String::as_str);
                output::usage(Some(command), &format!("unexpected argument: {extra}"))
            }
        },
        "doctor" => match rest {
            [] => doctor(),
            [flag] if flag == "--config-only" => check_config(),
            // Do not echo a path or a secret supplied as an option value.
            _ if rest.iter().any(|arg| arg.starts_with("--config-only")) => {
                output::usage(Some(command), "use --config-only once, without a value")
            }
            [extra, ..] => output::usage(Some(command), &format!("unexpected argument: {extra}")),
        },
        "rooms" => rooms_cli::run(rest),
        "import-export" => import_export(rest),
        _ => repair(command, rest),
    }
}

/// `help`, `help <command>`, and `<command> --help`.
fn help(args: &[String]) -> ExitCode {
    let names: Vec<&String> = args
        .iter()
        .filter(|arg| !matches!(arg.as_str(), "-h" | "--help"))
        .collect();
    match names[..] {
        [] => output::view(views::help),
        [name] => match views::topic(name) {
            Some(topic) => output::view(|report| views::help_topic(report, topic)),
            None => return output::usage(None, &format!("unknown command: {name}")),
        },
        _ => return output::usage(None, "help takes one command"),
    }
    ExitCode::SUCCESS
}

fn service(plist: &Path) -> Service {
    Service::probe(plist, &agent_kakao_relay::config::home_dir())
}

/// Report a config that does not load, with the step for its kind.
fn config_error(err: &ConfigError) -> ExitCode {
    let what = match err {
        ConfigError::NotWritten(_) => "create config",
        _ => "load config",
    };
    output::diagnostic(what, &err.to_string(), Some(&views::config_step(err)));
    ExitCode::FAILURE
}

/// The same for a repair, which can do without the config.
fn repair_config_error(err: &ConfigError) -> ExitCode {
    let next = format!("{}, or specify --root", views::config_step(err));
    output::diagnostic("load config", &err.to_string(), Some(&next));
    ExitCode::FAILURE
}

#[tokio::main]
async fn run_daemon() -> ExitCode {
    let config_path = config_path();
    let _installation = match onboarding::installation_lock() {
        Ok(lock) => lock,
        Err(err) if err.kind() == ErrorKind::WouldBlock => {
            output::diagnostic(
                "open installation",
                "installation is busy",
                Some("Stop the other relay or wait for setup or removal to finish, then retry"),
            );
            return ExitCode::FAILURE;
        }
        Err(err) => {
            // A blocked profile directory can hide both the receipt and config.
            if let Err(err @ ConfigError::NotAccessible(_)) = Config::load(&config_path) {
                return config_error(&err);
            }
            output::diagnostic(
                "open installation receipt",
                &err.to_string(),
                Some("Check that ~/.agent-kakao-relay/bin/installed.sha256 is a readable file"),
            );
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = room_rename::recover_rename(&state::default_state_dir(), &config_path) {
        // A missing directory component or denied parent may prevent both
        // reads. Preserve the actionable config diagnostic in that case.
        if let Err(err @ ConfigError::NotAccessible(_)) = Config::load(&config_path) {
            return config_error(&err);
        }
        let edit_step = room_rename::EDIT_STEP;
        let (cause, next) = match error.strip_suffix(edit_step) {
            Some(cause) => (cause.trim_end(), edit_step),
            None if error == state::COLLECTION_BUSY => {
                ("collection lock is busy", state::COLLECTION_BUSY)
            }
            None => (
                error.as_str(),
                "Restore state and bus access before restarting the relay",
            ),
        };
        output::diagnostic("finish room rename", cause, Some(next));
        return ExitCode::FAILURE;
    }
    let config = match Config::load_or_create(&config_path) {
        Ok(cfg) => cfg,
        Err(err) => return config_error(&err),
    };
    // A failed bind must not start a second poller or touch the outbox.
    let Some(bind) = config.ui.loopback_addr() else {
        output::diagnostic(
            "bind UI",
            "ui.bind must be a loopback address",
            Some("Set ui.bind to 127.0.0.1:8787 in config.yaml"),
        );
        return ExitCode::FAILURE;
    };
    let listener = match tokio::net::TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(err) => {
            output::diagnostic(
                &format!("bind UI on {bind}"),
                &err.to_string(),
                Some(if err.kind() == ErrorKind::AddrInUse {
                    "Another relay may hold it: stop that one or change ui.bind"
                } else {
                    "Check ui.bind in ~/.agent-kakao-relay/config.yaml"
                }),
            );
            return ExitCode::FAILURE;
        }
    };
    let state_dir = state::default_state_dir();
    let runtime = Arc::new(RwLock::new(RuntimeInfo::default()));
    let app_state = Arc::new(AppState {
        room_operation: RwLock::new(None),
        config_path: config_path.clone(),
        config: RwLock::new(config.clone()),
        runtime: runtime.clone(),
        state_dir: state_dir.clone(),
    });

    let bind = match listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            output::diagnostic(
                "inspect UI listener",
                &err.to_string(),
                Some("Check ui.bind and restart"),
            );
            return ExitCode::FAILURE;
        }
    };
    let app = match agent_kakao_relay::ui::router(app_state, bind) {
        Ok(app) => app,
        Err(err) => {
            output::diagnostic(
                "prepare UI credential",
                &err.to_string(),
                Some("Check ui.token and the owner and permissions of the relay profile"),
            );
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = std::fs::create_dir_all(&state_dir) {
        output::diagnostic(
            &format!("create {}", state_dir.display()),
            &err.to_string(),
            Some(&views::writable("~/.agent-kakao-relay/state")),
        );
        return ExitCode::FAILURE;
    }
    if let Err(err) = state::ensure_bus_dirs(&config.sync_root()) {
        output::warning(&format!(
            "create sync directories: {err}; check that this account can write to sync_root and that the disk has free space"
        ));
    }
    state::log_line(&state_dir, "agent-kakao-relay starting");

    // Blocking poller + send queue on its own thread; the async runtime
    // only serves the UI.
    let poller_handle = {
        let config_path = config_path.clone();
        let state_dir = state_dir.clone();
        let runtime = runtime.clone();
        std::thread::spawn(move || {
            agent_kakao_relay::poller::run_loop(config_path, state_dir, runtime);
        })
    };

    out!(
        "agent-kakao-relay: UI on http://{bind}  (config: {})",
        config_path.display()
    );
    state::log_line(&state_dir, &format!("UI listening on {bind}"));

    tokio::select! {
        result = axum::serve(listener, app) => {
            if let Err(err) = result {
                output::diagnostic("serve UI", &err.to_string(), Some("Start the relay again"));
                return ExitCode::FAILURE;
            }
        }
        _ = tokio::signal::ctrl_c() => {
            out!("shutting down (poller thread exits with the process)");
        }
    }
    drop(poller_handle);
    ExitCode::SUCCESS
}

/// Read only the saved file. Parser messages can contain room titles and tokens.
fn check_config() -> ExitCode {
    let config = match Config::load(&config_path()) {
        Ok(config) => config,
        Err(err) => {
            let (cause, next) = match err {
                ConfigError::NotFound(_) => (
                    "config.yaml is missing",
                    "Start the relay to create a config with no rooms",
                ),
                ConfigError::NotAccessible(_) | ConfigError::NotWritten(_) => (
                    "cannot read config.yaml",
                    "Check that the file is readable by this account",
                ),
                ConfigError::Invalid(reason) if reason.starts_with("schedule") => (
                    "invalid schedule.time",
                    "Use HH:MM from 00:00 to 23:59 or omit schedule",
                ),
                ConfigError::Invalid(reason) if reason.starts_with("renamed_slugs") => (
                    "invalid renamed_slugs",
                    "Check that each storage slug is valid and unique",
                ),
                ConfigError::Invalid(_) => (
                    "invalid configuration",
                    "Check UTF-8, YAML syntax and field types in config.yaml",
                ),
            };
            output::diagnostic("check config", cause, Some(next));
            return ExitCode::FAILURE;
        }
    };
    if config.ui.loopback_addr().is_none() {
        output::diagnostic(
            "check config",
            "ui.bind must be a loopback address",
            Some("Use 127.0.0.1:8787"),
        );
        return ExitCode::FAILURE;
    }
    out!("Configuration valid (file only)");
    out!(
        "Read-enabled rooms: {} of {}",
        config.managed_chats().len(),
        config.chats.len()
    );
    out!("Schedule: {}", config.schedule_mode());
    out!("Read limit: {}", config.read_limit);
    ExitCode::SUCCESS
}

fn install(label: &str, agents_dir: &Path, state_dir: &Path) -> ExitCode {
    if label.is_empty() {
        output::diagnostic(
            "install",
            "this build has no service ID",
            Some(views::RESTORE_SERVICE_ID),
        );
        return ExitCode::FAILURE;
    }
    let exe = match agent_kakao_relay::cli_path::relay_executable() {
        Ok(exe) => exe,
        Err(err) => {
            output::diagnostic(
                "locate relay executable",
                &err.to_string(),
                Some("Run the installed relay by its full path"),
            );
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = std::fs::create_dir_all(agents_dir) {
        output::diagnostic(
            &format!("create {}", agents_dir.display()),
            &err.to_string(),
            Some(&views::writable("~/Library/LaunchAgents")),
        );
        return ExitCode::FAILURE;
    }
    let _ = std::fs::create_dir_all(state_dir);
    let plist = launch_agent(label, &exe, state_dir);
    let plist_path = agents_dir.join(format!("{label}.plist"));
    let service = service(&plist_path);
    if let Err(err) = std::fs::write(&plist_path, plist) {
        output::diagnostic(
            &format!("write {}", plist_path.display()),
            &err.to_string(),
            Some(&views::writable("~/Library/LaunchAgents")),
        );
        return ExitCode::FAILURE;
    }
    let replaced = service.plist == Plist::Present;
    output::view(|report| views::installed(report, replaced, &service));
    ExitCode::SUCCESS
}

fn launch_agent(label: &str, exe: &Path, state_dir: &Path) -> String {
    let exe = xml_text(&exe.display().to_string());
    let out = xml_text(&state_dir.join("launchd.out.log").display().to_string());
    let err_log = xml_text(&state_dir.join("launchd.err.log").display().to_string());
    // launchd opens the log files before main sets its umask. 63 is 0o077.
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{PLIST_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
    </dict>
    <key>Umask</key>
    <integer>63</integer>
    <key>StandardOutPath</key>
    <string>{out}</string>
    <key>StandardErrorPath</key>
    <string>{err_log}</string>
</dict>
</plist>
"#,
        PLIST_LABEL = label,
        exe = exe,
        out = out,
        err_log = err_log,
    )
}

fn xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn set_pause(paused: bool) -> ExitCode {
    let state_dir = state::default_state_dir();
    if state::is_paused(&state_dir) == paused {
        output::view(|report| views::paused(report, paused, false));
        return ExitCode::SUCCESS;
    }
    match state::set_paused(&state_dir, paused) {
        Ok(()) => {
            output::view(|report| views::paused(report, paused, true));
            ExitCode::SUCCESS
        }
        Err(err) => {
            output::diagnostic(
                "change pause state",
                &err,
                Some(&views::writable("~/.agent-kakao-relay/state")),
            );
            ExitCode::FAILURE
        }
    }
}

const RENAME_EDITED: &str =
    "config.yaml changed during a pending room rename. Collection and sending are stopped";

// RuntimeInfo::push_error prefixes the message with its timestamp.
fn is_rename_block(line: &str) -> bool {
    line == room_rename::BLOCK
        || line.split_once(' ').is_some_and(|(at, message)| {
            message == room_rename::BLOCK && state::parse_rfc3339(at).is_some()
        })
}

const HEARTBEAT_PATH: &str = "status/relay.json";

fn health_heartbeat() -> Result<serde_json::Value, views::HealthReason> {
    use views::HealthReason::*;
    let path = config_path();
    // Avoid waiting on a pipe in place of the saved configuration.
    if std::fs::metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(ConfigUnreadable);
    }
    let config = Config::load(&path).map_err(|err| match err {
        ConfigError::NotFound(_) => ConfigMissing,
        ConfigError::Invalid(_) => ConfigInvalid,
        ConfigError::NotAccessible(_) | ConfigError::NotWritten(_) => ConfigUnreadable,
    })?;
    let file =
        agent_kakao_relay::atomic_file::open_regular(&config.sync_root().join(HEARTBEAT_PATH))
            .map_err(|err| match err.kind() {
                ErrorKind::NotFound => HeartbeatMissing,
                _ => HeartbeatUnreadable,
            })?;
    serde_json::from_reader(std::io::BufReader::new(file)).map_err(|err| {
        if err.is_io() {
            HeartbeatUnreadable
        } else {
            HeartbeatInvalid
        }
    })
}

/// No service or desktop probes, recovery, or write test. A flag that cannot
/// be checked must not be mistaken for an absent flag.
fn print_health(lang: Option<&str>) -> ExitCode {
    let state_dir = state::default_state_dir();
    let flag = |path: PathBuf| match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Some(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Some(false),
        _ => None,
    };
    let heartbeat = health_heartbeat();
    let report = views::health(
        heartbeat.as_ref().map_err(|reason| *reason),
        flag(state::paused_flag_path(&state_dir)),
        flag(state_dir.join(room_rename::JOURNAL)),
        jiff::Timestamp::now(),
    );
    // Only the localized summary reads collection details. Keep --health
    // restricted to the fixed vocabulary in views::health.
    if let Some(lang) = lang {
        return onboarding::status(&report, &heartbeat.unwrap_or_default(), lang);
    }
    output::json(&report.to_string());
    if report["state"] == "running" {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_status(json: bool) -> ExitCode {
    let config_path = config_path();
    let state_dir = state::default_state_dir();
    let rename_pending = !json && room_rename::pending(&state_dir);
    let edited = rename_pending && room_rename::pending_config_edited(&state_dir, &config_path);
    let config = match Config::load(&config_path) {
        Ok(cfg) => cfg,
        Err(err) if edited => {
            output::diagnostic(
                "load config",
                &format!("{err}. {RENAME_EDITED}"),
                Some(room_rename::EDIT_STEP),
            );
            return ExitCode::FAILURE;
        }
        Err(err) => return config_error(&err),
    };
    // Surface a committed rename even before the next heartbeat, or when
    // the bus is unreachable. JSON still returns the heartbeat verbatim.
    if edited {
        output::warning(&format!("{RENAME_EDITED}. {}", room_rename::EDIT_STEP));
    } else if rename_pending {
        output::warning(room_rename::BLOCK);
    }
    if !json {
        if let Some(reason) = files::photo_review(&state_dir) {
            output::warning(reason);
        }
        match agent_kakao_relay::native::export_reviews(&state_dir) {
            Ok(rooms) => {
                for room in rooms {
                    output::warning(&format!("Export review needed for {room}. Check the window and private folder before moving the marker aside."));
                }
            }
            Err(reason) => output::warning(&reason),
        }
    }
    let heartbeat = config.sync_root().join(HEARTBEAT_PATH);
    let show = |data: Option<&serde_json::Value>| {
        let pending = files::pending_confirmations(&state_dir).unwrap_or_else(|error| {
            output::warning(&error);
            Vec::new()
        });
        let unknown = |file: &&state::AwaitingFile| file.awaiting == files::AWAITING_PRESS_UNKNOWN;
        let unknown_presses = pending.iter().filter(unknown).count();
        let view = views::StatusView {
            paused: state::is_paused(&state_dir),
            heartbeat: data,
            sync_root: &config.sync_root().display().to_string(),
            awaiting: pending.len() - unknown_presses,
            unknown_presses,
            service: &service(
                &state::home_agents_dir().join(format!("{}.plist", views::service_id())),
            ),
            now: jiff::Timestamp::now(),
        };
        output::view(|report| views::status(report, &view));
    };
    let raw = match std::fs::read_to_string(&heartbeat) {
        Ok(raw) => raw,
        Err(err) if !json && err.kind() == ErrorKind::NotFound => {
            show(None);
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            output::diagnostic(
                "read heartbeat",
                &format!("{HEARTBEAT_PATH} in the sync root: {err}"),
                // The text view of a missing heartbeat shows how to start.
                Some(if err.kind() == ErrorKind::NotFound {
                    "agent-kakao-relay status"
                } else {
                    "Check that status/relay.json in the sync root is a file this account can read"
                }),
            );
            return ExitCode::FAILURE;
        }
    };
    let cause = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(mut data) if data.is_object() => {
            if json {
                output::json(&raw);
            } else {
                // The heartbeat can predate the edit. Don't repeat its generic
                // storage advice alongside the more specific local warning.
                if edited && data["last_error"].as_str().is_some_and(is_rename_block) {
                    data["last_error"] = serde_json::Value::Null;
                }
                show(Some(&data));
            }
            return ExitCode::SUCCESS;
        }
        Ok(_) => "expected a JSON object".to_owned(),
        Err(err) => err.to_string(),
    };
    output::diagnostic("read heartbeat", &cause, Some(&views::heartbeat_step()));
    ExitCode::FAILURE
}

fn import_export(args: &[String]) -> ExitCode {
    use agent_kakao_relay::{export_parser, import_export};
    const COMMAND: &str = "import-export";
    let usage = |reason| output::usage(Some(COMMAND), reason);
    let (mut room, mut file, mut since, mut plan) = (None, None, None, None);
    let mut apply = false;
    let mut english = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--room" => &mut room,
            "--file" => &mut file,
            "--since" => &mut since,
            "--plan" => &mut plan,
            "--english" if !english => {
                english = true;
                continue;
            }
            "--apply" if !apply => {
                apply = true;
                continue;
            }
            _ => return usage("Unexpected or repeated import option"),
        };
        let Some(value) = args.next().filter(|value| !value.is_empty()) else {
            return usage("Missing import option value");
        };
        if slot.replace(value.as_str()).is_some() {
            return usage("Use each import option only once");
        }
    }
    let (Some(slug), Some(file)) = (room, file) else {
        return usage("Supply both --room and --file");
    };
    if apply != plan.is_some() {
        return usage("Use --apply and --plan together after reviewing the dry run");
    }
    let since = match since {
        None => None,
        Some(raw) => {
            let Ok(date) = jiff::civil::Date::strptime("%Y-%m-%d", raw) else {
                return usage("Expected --since YYYY-MM-DD");
            };
            if date.year() < 1 || date.to_string() != raw {
                return usage("Expected --since YYYY-MM-DD");
            }
            Some(date)
        }
    };
    // Neither a config diagnostic nor an argument error may quote names.
    let Ok(config) = Config::load(&config_path()) else {
        output::diagnostic(
            COMMAND,
            "Cannot load the private configuration",
            Some("Check config.yaml and its permissions"),
        );
        return ExitCode::FAILURE;
    };
    let state = state::default_state_dir();
    let result =
        export_parser::read(Path::new(file), &config.time_zone(), english).and_then(|export| {
            let counts = match plan {
                Some(id) => import_export::apply(&config, &state, slug, &export.records, since, id),
                None => import_export::plan(&config, &state, slug, &export.records, since),
            }?;
            Ok((counts, export.english))
        });
    match result {
        Ok((counts, evidence)) => {
            output::view(|report| views::import_export(report, &counts, evidence, apply));
            ExitCode::SUCCESS
        }
        Err(reason) => {
            output::diagnostic(
                COMMAND,
                &reason,
                Some("Check the export and run a new preview"),
            );
            ExitCode::FAILURE
        }
    }
}

/// `repair-messages`, `repair-senders` and `repair-engines`. Dry-run by
/// default; `--apply` moves the records into a quarantine folder and never
/// deletes one. `--root` is the messages folder for `repair-messages`
/// and the sync root for the other two.
fn repair(command: &str, args: &[String]) -> ExitCode {
    let RepairArgs {
        apply,
        root,
        quarantine,
        plan: reviewed,
    } = match parse_repair_args(command, args) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let messages = command == "repair-messages";
    // Absolute, so the printed command works from any folder.
    // Without a trailing slash, which would follow a link.
    let absolute = |path: Option<PathBuf>| {
        let whole = path.map(std::path::absolute).transpose();
        whole.map(|path| path.map(|path| path.components().collect::<PathBuf>()))
    };
    let resolved = absolute(root).and_then(|root| Ok((root, absolute(quarantine)?)));
    let (root, quarantine) = match resolved {
        Ok(paths) => paths,
        Err(err) => {
            let next = "Give --root and --quarantine as full paths";
            output::diagnostic("resolve paths", &err.to_string(), Some(next));
            return ExitCode::FAILURE;
        }
    };
    let unprintable = |path: &Path| {
        output::usage(
            Some(command),
            &format!("{path:?} has characters that a printed command cannot carry"),
        )
    };
    // Before anything looks at the folders or the config.
    for path in [&root, &quarantine].into_iter().flatten() {
        if !views::printable(path) {
            return unprintable(path);
        }
    }
    let root = match root {
        Some(root) => root,
        None => {
            let base = match Config::load(&config_path()) {
                Ok(cfg) => cfg.sync_root(),
                Err(err) => return repair_config_error(&err),
            };
            let Ok(base) = std::path::absolute(&base) else {
                let why = format!("{base:?} in the config is not a folder path");
                output::diagnostic("open sync root", &why, Some("Set sync_root in the config"));
                return ExitCode::FAILURE;
            };
            if messages {
                base.join("messages")
            } else {
                base
            }
        }
    };
    if !views::printable(&root) {
        return unprintable(&root);
    }
    let kind = command.trim_start_matches("repair-");
    // The step after a failure: it shows what is left, in a new folder.
    let dry_run = views::repair_dry_run(command, &root);
    let refused = |why: &str, step: Option<String>| {
        let next = step.as_deref().unwrap_or(&dry_run);
        output::diagnostic(command, &format!("{why}; nothing was moved"), Some(next));
        ExitCode::FAILURE
    };
    let cannot_open = |dir: &Path, err: std::io::Error| {
        let next = match err.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory if messages => {
                "Set --root to the messages folder"
            }
            ErrorKind::NotFound | ErrorKind::NotADirectory => "Set --root to the sync root",
            _ => "Check that this account can read this folder",
        };
        output::diagnostic(
            &format!("open {}", dir.display()),
            &err.to_string(),
            Some(next),
        );
        ExitCode::FAILURE
    };
    // Before it is opened: a link that leads nowhere is not a missing folder.
    let folder = if messages {
        root.clone()
    } else {
        root.join("messages")
    };
    if let Err(refusal) = bus::no_link(&folder) {
        return refused(&refusal.why, refusal.step);
    }
    // Give a root-specific next step here. The scan checks every subtree.
    if let Err(err) = std::fs::read_dir(&root) {
        return cannot_open(&root, err);
    }
    if !messages {
        if !has_bus_layout(&root) {
            return output::usage(
                Some(command),
                &format!(
                    "{} is not a sync root: expected messages/ or media/captured.jsonl",
                    root.display()
                ),
            );
        }
        match std::fs::read_dir(&folder) {
            Err(err) if err.kind() != ErrorKind::NotFound => return cannot_open(&folder, err),
            _ => {}
        }
    }
    // Resolve the messages folder after the link check. For a spelling
    // like messages/room-a/.., the lexical parent is inside the store.
    let base = if messages {
        let mut resolved = match root.canonicalize() {
            Ok(dir) => dir,
            Err(err) => return cannot_open(&root, err),
        };
        resolved.pop();
        if quarantine.is_none() && !views::printable(&resolved) {
            return unprintable(&resolved);
        }
        resolved
    } else {
        root.clone()
    };
    let store_lock = match bus::lock_store(&base) {
        Ok(lock) => lock,
        Err(refusal) => return refused(&refusal.why, refusal.step),
    };

    let plan = match RepairPlan::scan(kind, &root) {
        Ok(plan) => plan,
        Err(refusal) => return refused(&refusal.why, refusal.step),
    };
    if !apply {
        drop(store_lock);
    }
    let moves = plan.moves();
    let id = bus::plan_id(&moves);
    if reviewed.is_some_and(|reviewed| reviewed != id) {
        return refused("the repair plan has changed since the dry run", None);
    }
    if messages && moves.is_empty() {
        output::view(|report| plan.show(report, apply));
        output::view(views::nothing_to_move);
        return ExitCode::SUCCESS;
    }
    let named = quarantine.is_some();
    let dir = quarantine.unwrap_or_else(|| {
        let stamp = state::now_local_string().replace(':', "");
        new_folder(&base.join("quarantine"), &format!("{kind}-{stamp}"))
    });
    if let Err(refusal) = plan.places().check(&dir, named, bus::device) {
        return refused(&refusal.why, refusal.step);
    }
    output::view(|report| plan.show(report, apply));
    if apply {
        if let Err(err) = plan.apply(&dir) {
            let why = views::repair_failure(&err, &dir);
            output::diagnostic(command, &why, Some(&dry_run));
            return ExitCode::FAILURE;
        }
        output::view(|report| views::repair_moved(report, moves.len(), &dir));
    } else {
        let next = views::repair_apply(command, &root, &dir, &id);
        output::view(|report| views::repair_next(report, moves.len(), &next));
    }
    ExitCode::SUCCESS
}

/// A folder in `parent` that does not exist yet: two runs can share a second.
fn new_folder(parent: &Path, name: &str) -> PathBuf {
    let mut dir = parent.join(name);
    let mut copy = 1;
    while dir.symlink_metadata().is_ok() {
        copy += 1;
        dir = parent.join(format!("{name}-{copy}"));
    }
    dir
}

/// The three repairs behind one sequence: scan, show, apply.
enum RepairPlan {
    Messages(bus::RepairPlan),
    Senders(bus::SenderRepairPlan),
    Engines(bus::EngineRepairPlan),
}

impl RepairPlan {
    fn scan(kind: &str, root: &Path) -> Result<Self, bus::Refusal> {
        Ok(match kind {
            "messages" => Self::Messages(bus::plan(root)?),
            "senders" => Self::Senders(bus::plan_senders(root)?),
            _ => Self::Engines(bus::plan_engines(root)?),
        })
    }

    fn moves(&self) -> Vec<Vec<u8>> {
        match self {
            Self::Messages(plan) => bus::message_moves(plan),
            Self::Senders(plan) => bus::sender_moves(plan),
            Self::Engines(plan) => bus::engine_moves(plan),
        }
    }

    fn places(&self) -> bus::Places<'_> {
        match self {
            Self::Messages(plan) => plan.places(),
            Self::Senders(plan) => plan.places(),
            Self::Engines(plan) => plan.places(),
        }
    }

    fn show(&self, report: &mut staix_cli_output::Report, apply: bool) {
        match self {
            Self::Messages(plan) => views::repair_messages(report, plan, apply),
            Self::Senders(plan) => views::repair_senders(report, plan, apply),
            Self::Engines(plan) => views::repair_engines(report, plan, apply),
        }
    }

    fn apply(&self, dir: &Path) -> Result<(), bus::Failure> {
        match self {
            Self::Messages(plan) => bus::apply(plan, dir),
            Self::Senders(plan) => bus::apply_senders(plan, dir),
            Self::Engines(plan) => bus::apply_engines(plan, dir),
        }
    }
}

struct RepairArgs {
    apply: bool,
    root: Option<PathBuf>,
    quarantine: Option<PathBuf>,
    /// The id the dry run printed; apply refuses any other plan.
    plan: Option<String>,
}

/// `[--apply [--plan <id>]] [--root <dir>] [--quarantine <dir>]`, shared by
/// the repair subcommands.
fn parse_repair_args(command: &str, args: &[String]) -> Result<RepairArgs, ExitCode> {
    let mut parsed = RepairArgs {
        apply: false,
        root: None,
        quarantine: None,
        plan: None,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            let missing = || output::usage(Some(command), &format!("{arg} requires a value"));
            // An empty shell variable is not a folder.
            let value = args.next().filter(|value| !value.is_empty());
            value.cloned().ok_or_else(missing)
        };
        match arg.as_str() {
            "--apply" => parsed.apply = true,
            "--root" => parsed.root = Some(value()?.into()),
            "--quarantine" => parsed.quarantine = Some(value()?.into()),
            "--plan" => parsed.plan = Some(value()?),
            other => {
                return Err(output::usage(
                    Some(command),
                    &format!("unexpected argument: {other}"),
                ));
            }
        }
    }
    if parsed.plan.is_some() && !parsed.apply {
        return Err(output::usage(Some(command), "--plan requires --apply"));
    }
    Ok(parsed)
}

/// `agent-kakao-relay doctor`: run the same checks a fresh deploy needs a
/// human to confirm - the driver's Accessibility grant and System Events'
/// Automation grant - from the relay's own process, plus config/sync-root
/// health. A rebuilt binary is ad-hoc signed, so macOS treats it as
/// a new app and both grants must be redone; this is the tool that surfaces
/// that instead of a silently blocked cycle or a SIGKILLed osascript prompt.
fn doctor() -> ExitCode {
    // Recovery precedes every native operation. Do not launch KakaoTalk
    // or probe its permissions during a photo review or a pending rename.
    let state_dir = state::default_state_dir();
    if let Some(review) = files::photo_review(&state_dir) {
        output::diagnostic("run doctor", review, Some(files::PHOTO_REVIEW_STEP));
        return ExitCode::FAILURE;
    }
    let config_path = config_path();
    if room_rename::pending(&state_dir) {
        let (cause, next) = if room_rename::pending_config_edited(&state_dir, &config_path) {
            (RENAME_EDITED, room_rename::EDIT_STEP)
        } else {
            (
                "A committed rename is pending. Collection and sending are stopped",
                "Restore storage access and restart the relay to finish the rename",
            )
        };
        output::diagnostic("complete room rename", cause, Some(next));
        return ExitCode::FAILURE;
    }
    let loaded = Config::load(&config_path);
    let config = loaded.as_ref().ok().cloned().unwrap_or_default();
    let sync_root = config.sync_root();
    let sync = state::ensure_bus_dirs(&sync_root);
    let automation = probe_system_events().map(|processes| processes.len());
    let (files, driver) = match files::resolve_ax_helper(&config.files) {
        FileUiBackend::AxHelper(path) => (Ok(()), Some(path)),
        FileUiBackend::Disabled(reason) => (Err(reason), files::driver_path()),
    };
    let trusted = driver.as_ref().map(|path| {
        AxHelperUi {
            binary: path.clone(),
            snapshot_dir: None,
            accept_nonfriend_warning: false,
        }
        .check_trusted(DOCTOR_AUTOMATION_TIMEOUT)
    });
    // The readiness a cycle starts from; it launches KakaoTalk when it
    // is not running. A state that would block a cycle fails the doctor.
    let kakao = kakao::kakao_probe(files::driver_path().map(|driver| {
        kakao::driver_status(&driver, &state::default_state_dir().join("snapshots"))
    }));
    let facts = views::DoctorFacts {
        config_path: config_path.display().to_string(),
        config: loaded.map(|_| ()),
        sync_root: sync_root.display().to_string(),
        sync,
        managed_rooms: config.managed_chats().len(),
        automation,
        files_enabled: config.files.enabled
            && config.chats.iter().any(|c| c.enabled && c.files_allowed),
        files,
        driver: driver.map(|path| path.display().to_string()),
        trusted,
        kakao,
    };
    if output::view(|report| views::doctor(report, &facts)) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `osascript -e 'tell application "System Events" to get name of every
/// process'`: the same Automation probe the Chats-tab guard depends on
/// (`kakao_window::OsaScript`), but with a 60s timeout instead of that
/// module's 15s so a human running `doctor` interactively has time to
/// answer the TCC prompt macOS shows the first time a rebuilt binary asks
/// to control System Events. Shares `kakao::AUTOMATION` so it never races a
/// concurrent driver or osascript call.
fn probe_system_events() -> Result<Vec<String>, String> {
    let _guard = kakao::AUTOMATION.lock().unwrap_or_else(|e| e.into_inner());
    let mut command = std::process::Command::new("osascript");
    let script = r#"tell application "System Events" to get name of every process"#;
    command.args(["-e", script]);
    let output = command_output::run_bounded(
        &mut command,
        DOCTOR_AUTOMATION_TIMEOUT,
        OutputLimits::new(4096, 4096),
    )
    .map_err(|err| err.to_string())?;
    if output.termination == CommandTermination::TimedOut {
        return Err(format!(
            "osascript exceeded {}s (TCC prompt not answered in time?)",
            DOCTOR_AUTOMATION_TIMEOUT.as_secs()
        ));
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("osascript exited with {}", output.status)
        } else {
            stderr
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(parse_process_names(&stdout))
}

/// Split System Events' comma-joined `name of every process` reply into
/// individual process names.
fn parse_process_names(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(", ").map(|s| s.trim().to_string()).collect()
}

/// A sync root holds `messages/` or `media/captured.jsonl`; anything else
/// would report "0 bad" for a mistyped `--root`.
fn has_bus_layout(root: &Path) -> bool {
    root.join("messages").is_dir() || root.join("media/captured.jsonl").exists()
}

#[cfg(test)]
mod doctor_tests {
    #[test]
    fn install_refuses_an_empty_service_id_before_creating_directories() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join("Library/LaunchAgents");
        let state = home.path().join("state");
        assert_eq!(
            super::install("", &agents, &state),
            std::process::ExitCode::FAILURE
        );
        assert_eq!(home.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn plist_paths_escape_xml_text() {
        assert_eq!(
            super::xml_text("/a&b/<c>\"d'.app"),
            "/a&amp;b/&lt;c&gt;&quot;d&apos;.app"
        );
    }

    #[test]
    fn message_root_ending_in_parent_uses_the_store_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let room = tmp.path().join("messages/room-a");
        std::fs::create_dir_all(&room).unwrap();
        let args = ["--root".into(), room.join("..").display().to_string()];
        let lock = super::bus::lock_store(tmp.path()).unwrap();
        let scan = || super::repair("repair-messages", &args);
        assert_eq!(scan(), std::process::ExitCode::FAILURE);
        drop(lock);
        assert_eq!(scan(), std::process::ExitCode::SUCCESS);
    }

    #[test]
    fn bus_layout_needs_messages_or_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!super::has_bus_layout(tmp.path()));
        std::fs::create_dir(tmp.path().join("messages")).unwrap();
        assert!(super::has_bus_layout(tmp.path()));
        let tmp2 = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp2.path().join("media")).unwrap();
        std::fs::write(tmp2.path().join("media/captured.jsonl"), "").unwrap();
        assert!(super::has_bus_layout(tmp2.path()));
    }

    use super::parse_process_names;

    #[test]
    fn parse_process_names_splits_comma_joined_reply() {
        assert_eq!(
            parse_process_names("Finder, KakaoTalk, System Events"),
            vec!["Finder", "KakaoTalk", "System Events"]
        );
        assert_eq!(parse_process_names(""), Vec::<String>::new());
        assert_eq!(parse_process_names("Finder"), vec!["Finder"]);
    }
}
