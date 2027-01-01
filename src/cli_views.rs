//! What each command says, as pure functions that fill a shared
//! `Report` from data. Nothing here probes, reads files or prints; the
//! terminal boundary is `cli_output`.
use crate::config::ConfigError;
use crate::files::DRIVER_NAME;
use crate::kakao::{KakaoProbe, NO_CHAT_UI};
use crate::repair::{EngineRepairPlan, Failure, RepairPlan, SenderRepairPlan};
use crate::service::{Goal, Launchd, Service};
use jiff::Timestamp;
use serde_json::Value;
use staix_cli_output::{
    cell_width, terminal_text, Counts, KvOptions, MarkerName, Report, Role, TableOptions,
};
use std::collections::BTreeSet;
use std::path::Path;

pub const TOOL: &str = "agent-kakao-relay";
pub const RESTORE_SERVICE_ID: &str = "Restore deploy/service-id and rebuild the relay";
/// Shared with the installer. Never fall back to another relay's service.
pub fn service_id() -> &'static str {
    include_str!("../deploy/service-id").trim()
}

/// The daemon writes a heartbeat every 60 seconds. Both status views accept
/// up to three intervals of age or clock skew.
const STALE_AFTER_SECS: i64 = 180;

fn fresh(age: i64) -> bool {
    age.abs() <= STALE_AFTER_SECS
}
const OPEN_CHAT_LIST: &str = "Open the KakaoTalk chat list on this Mac";
const SYNC_ROOT_STEP: &str =
    "Check that this account can write to the sync root and that the disk \
                              has free space, or set sync_root in the config to another folder";
/// Works whether the daemon runs or not: without the file, status shows how
/// to start it.
const NEW_HEARTBEAT: &str = "status again in a minute, when a running daemon has written a new \
                             heartbeat. If nothing changes, move status/relay.json out of the \
                             sync root and run status again";

/// The step for a failed write whose error has no kind.
pub fn writable(place: &str) -> String {
    format!("Check that this account can write to {place} and that the disk has free space")
}

/// The step for each way a config can fail, for every command that loads it.
pub fn config_step(err: &ConfigError) -> String {
    const FILE: &str = "~/.agent-kakao-relay/config.yaml";
    match err {
        ConfigError::NotFound(_) => {
            "Start the relay once without a command: it writes a starter config".into()
        }
        ConfigError::NotAccessible(_) => {
            format!("Check that {FILE} is a file this account can read")
        }
        ConfigError::Invalid(_) => format!("Fix {FILE}"),
        ConfigError::NotWritten(_) => writable("~/.agent-kakao-relay"),
    }
}

/// The step for a heartbeat file that does not hold a heartbeat.
pub fn heartbeat_step() -> String {
    format!("Run {NEW_HEARTBEAT}")
}

// ---------------------------------------------------------------------------
// Shared wording

pub fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A path or argument as one shell word.
pub fn shell_quote(raw: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "/._-+=:@%,".contains(c);
    if !raw.is_empty() && raw.chars().all(plain) {
        raw.to_string()
    } else {
        format!("'{}'", raw.replace('\'', r"'\''"))
    }
}

/// `45s`, `12m`, `3h5m`, `5d15h`.
fn span(secs: i64) -> String {
    let two = |big: i64, unit: &str, small: i64, sub: &str| {
        if small == 0 {
            format!("{big}{unit}")
        } else {
            format!("{big}{unit}{small}{sub}")
        }
    };
    match secs {
        ..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => two(secs / 3_600, "h", secs % 3_600 / 60, "m"),
        _ => two(secs / 86_400, "d", secs % 86_400 / 3_600, "h"),
    }
}

fn relative(at: &Timestamp, now: &Timestamp) -> String {
    let secs = now.duration_since(*at).as_secs();
    match secs {
        0 => "now".to_string(),
        1.. => format!("{} ago", span(secs)),
        _ => format!("in {}", span(-secs)),
    }
}

fn time(value: &Value) -> Option<Timestamp> {
    crate::state::parse_rfc3339(value.as_str()?)
}

/// A next step: a command to copy, or an instruction in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Run(String),
    Do(String),
}

fn step(report: &mut Report, step: &Step) {
    match step {
        Step::Run(command) => {
            report.next(command);
        }
        // Words wrap as text: a shell continuation would be wrong here.
        Step::Do(text) => bullet(report, MarkerName::Next, text, true),
    }
}

/// A bullet row. A path stays whole and may overflow the line; any other long
/// token breaks, so it cannot.
fn bullet(report: &mut Report, marker: MarkerName, text: &str, nested: bool) {
    let long = |word: &str| !word.contains('/') && cell_width(word) > 40;
    let whole = !text.split_whitespace().any(long);
    let before = std::mem::replace(&mut report.options.keep_tokens_whole, whole);
    report.bullet(marker, text, nested);
    report.options.keep_tokens_whole = before;
}

// ---------------------------------------------------------------------------
// Help

pub struct Topic {
    pub name: &'static str,
    args: &'static str,
    summary: &'static str,
    description: &'static str,
    flags: &'static [(&'static str, &'static str)],
    example: &'static str,
}

const SERVICE: &[Topic] = &[
    Topic {
        name: "permissions",
        args: "",
        summary: "Check this invocation's permissions as JSON",
        description: "Checks the driver in this launch context without prompting, opening apps or writing files. A terminal result cannot confirm the login service's grants.",
        flags: &[],
        example: "permissions",
    },
    Topic {
        name: "setup",
        args: "[--lang en|ko]",
        summary: "Set up one room on a clean installation",
        description: "Choose a new folder and a room. Confirm before reading the room and saving one message. This can mark messages as read. Login startup is optional.",
        flags: &[("--lang en|ko", "Use English or Korean prompts")],
        example: "setup --lang en",
    },
    Topic {
        name: "uninstall",
        args: "[--lang en|ko]",
        summary: "Remove an installation and keep collected data",
        description: "Confirm removal of the owned service, configuration, local state and executables. Stop foreground runs first. Collected files are kept.",
        flags: &[("--lang en|ko", "Use English or Korean prompts")],
        example: "uninstall --lang en",
    },
    Topic {
        name: "install",
        args: "",
        summary: "Write the LaunchAgent plist",
        description: "Writes com.staix.agent-kakao-relay.plist under ~/Library/LaunchAgents. \
                      Run the printed next steps to load the agent.",
        flags: &[],
        example: "install",
    },
    Topic {
        name: "pause",
        args: "",
        summary: "Stop scheduled collection and sending",
        description: "Stops scheduled collection and sending. The daemon checks the flag within a \
                      second. Manual collection from the web page still runs and can mark messages \
                      as read.",
        flags: &[],
        example: "pause",
    },
    Topic {
        name: "resume",
        args: "",
        summary: "Resume scheduled collection and sending",
        description: "Clears the pause flag. The daemon reads the change within a second.",
        flags: &[],
        example: "resume",
    },
    Topic {
        name: "status",
        args: "[--json | --health | --lang en|ko]",
        summary: "Show whether collection is working",
        description: "Shows problems first, then the last cycle and the next run, from the \
                      daemon's heartbeat.",
        flags: &[
            ("--json", "Print the heartbeat file as JSON"),
            ("--lang en|ko", "Show a short English or Korean health summary"),
            ("--health", "Print only a JSON summary of the heartbeat and local flags. No live probes. Exit 0 for running, 1 for attention, 2 for usage errors."),
        ],
        example: "status --json",
    },
    Topic {
        name: "rooms",
        args: "add TITLE [--kind KIND] [--priority LEVEL] | disable TITLE | rename OLD NEW",
        summary: "Manage rooms through the local relay",
        description: "Quote titles with spaces. Use add -- TITLE for a title like --help. Add and rename validate the exact title in KakaoTalk, which can open the room and mark messages as read. Adding an existing room keeps its settings. Disable stops collection and retains history. Rename keeps the original slug.",
        flags: &[
            ("--kind direct|group", "Add only if the kind uniquely identifies the room"),
            ("--priority high|medium|low", "Set collection priority for a new room"),
        ],
        example: "rooms add \"Room A\" --kind group --priority high",
    },
    Topic {
        name: "doctor",
        args: "[--config-only]",
        summary: "Check permissions, config and KakaoTalk",
        description: "By default, checks the relay and may prompt for macOS permissions or start \
                      KakaoTalk. Use --config-only to validate the saved file without writing \
                      files or starting apps. Exits 1 when a check fails.",
        flags: &[("--config-only", "Check only the saved configuration")],
        example: "doctor",
    },
];

const APPLY: (&str, &str) = ("--apply", "Move the records (default: dry run)");
const SYNC_ROOT: (&str, &str) = ("--root <dir>", "Sync root (default: from the config)");
const QUARANTINE: (&str, &str) = ("--quarantine <dir>", "New folder for the moved records");
const PLAN: (&str, &str) = ("--plan <id>", "Move only if the plan is still this one");
const REPAIR_ARGS: &str = "[--apply [--plan <id>]] [--root <dir>] [--quarantine <dir>]";

const MAINTENANCE: &[Topic] = &[
    Topic {
        name: "import-export",
        args: "--room <slug> --file <path> [--english] [--since YYYY-MM-DD] [--apply --plan <id>]",
        summary: "Fill missing messages and times from an export",
        description: "Preview one room using a CSV from the English Mac app. Set kakao.own_name in the private config first. The export stays unchanged. Review the counts before applying the plan.",
        flags: &[
            ("--room <slug>", "Select a registered room by its slug"),
            ("--file <path>", "Read a regular UTF-8 CSV with a BOM"),
            ("--english", "Confirm the app used English if the CSV lacks a deletion record"),
            ("--since YYYY-MM-DD", "Include older messages from this local date"),
            ("--apply", "Write the reviewed plan"),
            ("--plan <id>", "Require the plan ID from the dry run"),
        ],
        example: "import-export --room room-a --file export.csv",
    },
    Topic {
        name: "repair-messages",
        args: REPAIR_ARGS,
        summary: "Quarantine duplicate messages",
        description: "Finds messages that were filed more than once and moves the extra copies \
                      to a quarantine folder. Nothing is deleted.",
        flags: &[
            APPLY,
            PLAN,
            ("--root <dir>", "Messages folder (default: from the config)"),
            QUARANTINE,
        ],
        example: "repair-messages --root ~/bus/messages",
    },
    Topic {
        name: "repair-senders",
        args: REPAIR_ARGS,
        summary: "Quarantine records with a wrong sender",
        description: "Lists unread labels stored as senders in messages and file records. \
                      A message with only 'Unread N' stays in place. For an estimated message \
                      with 'time, Unread N', exactly one dated copy must match the clock and \
                      have been sent by capture time. Review repeated text across dates. \
                      Pause the relay before --apply. It quarantines only bad records with \
                      confirmed copies.",
        flags: &[APPLY, PLAN, SYNC_ROOT, QUARANTINE],
        example: "repair-senders --root ~/bus",
    },
    Topic {
        name: "repair-engines",
        args: REPAIR_ARGS,
        summary: "Quarantine copies left by the old reader",
        description: "Finds messages the removed kmsg reader filed again, and moves those copies \
                      to a quarantine folder. The native copies stay.",
        flags: &[APPLY, PLAN, SYNC_ROOT, QUARANTINE],
        example: "repair-engines --root ~/bus",
    },
];

pub fn topics() -> impl Iterator<Item = &'static Topic> {
    SERVICE.iter().chain(MAINTENANCE)
}

pub fn topic(name: &str) -> Option<&'static Topic> {
    topics().find(|topic| topic.name == name)
}

impl Topic {
    pub fn usage(&self) -> String {
        format!("{TOOL} {} {}", self.name, self.args)
            .trim_end()
            .to_string()
    }
}

/// `  <label>  <text>` rows in two aligned columns.
fn columns(report: &mut Report, rows: &[(&str, &str)]) {
    let width = rows.iter().map(|row| cell_width(row.0)).max().unwrap_or(0);
    for (label, text) in rows {
        let pad = " ".repeat(width - cell_width(label));
        report.note(&format!("{label}{pad}  {text}"), Some(Role::Value));
    }
}

const COMMON_FLAGS: [(&str, &str); 3] = [
    ("--color=auto|always|never", "When to use color"),
    ("--ascii", "Use ASCII markers"),
    ("-h, --help", "Show this help and do nothing else"),
];

pub fn help(report: &mut Report) {
    report.header(TOOL, "Help", None).section("Usage", None);
    report
        .note(&format!("{TOOL} [command] [options]"), Some(Role::Value))
        .note(&format!("{TOOL} help <command>"), Some(Role::Value));
    let rows = |topics: &'static [Topic]| topics.iter().map(|topic| (topic.name, topic.summary));
    let mut service = vec![("(no command)", "Run the collection daemon")];
    service.extend(rows(SERVICE));
    report.section("Service", None);
    columns(report, &service);
    report.section("Maintenance", Some("dry runs unless --apply is given"));
    columns(report, &rows(MAINTENANCE).collect::<Vec<_>>());
    report.section("Options", None);
    columns(report, &COMMON_FLAGS);
}

pub fn help_topic(report: &mut Report, topic: &Topic) {
    report
        .header(TOOL, &format!("Help: {}", topic.name), None)
        .section("Usage", None)
        .note(&topic.usage(), Some(Role::Value))
        .section("Description", None)
        .note(topic.description, Some(Role::Value));
    let flags: Vec<_> = topic.flags.iter().chain(&COMMON_FLAGS).copied().collect();
    report.section("Flags", Some(&flags.len().to_string()));
    columns(report, &flags);
    report
        .section("Example", None)
        .note(&format!("{TOOL} {}", topic.example), Some(Role::Accent));
}

// ---------------------------------------------------------------------------
// status

pub struct StatusView<'a> {
    pub paused: bool,
    /// The heartbeat, or `None` when the file does not exist.
    pub heartbeat: Option<&'a Value>,
    pub sync_root: &'a str,
    /// Files with an unanswered KakaoTalk dialog, from the relay's state.
    pub awaiting: usize,
    /// Files whose Save press timed out: a dialog may or may not be open.
    pub unknown_presses: usize,
    pub service: &'a Service,
    pub now: Timestamp,
}

const BUILD_DRIVER: &str =
    "From the checkout, run helpers/agent-kakao-driver/build.sh --no-install \
     and copy helpers/agent-kakao-driver/target/agent-kakao-driver \
     beside the relay executable";
const GRANT_DRIVER: &str = "System Settings > Privacy & Security > Accessibility: turn on \
                            agent-kakao-driver, or remove it and add it again if it is on";

/// The step for a reason KakaoTalk blocks collection, the same in `status`
/// and `doctor`; `None` when the reason names no known state. Tags come
/// first: a reason can also hold a room name.
fn kakao_step(why: &str) -> Option<Step> {
    let holds = |texts: &[&str]| texts.iter().any(|text| why.contains(text));
    let say = |text: &str| Some(Step::Do(text.to_string()));
    if holds(&["[NOT_FRONTMOST]"]) {
        say("Quit or dismiss the app that holds the focus; the relay tries again by itself")
    } else if holds(&[
        "[DIALOG_OPEN]",
        "[DIALOG_LEFT_OPEN]",
        "close any KakaoTalk window",
    ]) {
        say("Close the open dialog in KakaoTalk; the relay tries again by itself")
    } else if holds(&["not installed"]) {
        say(BUILD_DRIVER)
    } else if holds(&["not granted Accessibility"]) {
        say(GRANT_DRIVER)
    } else if holds(&["not running"]) {
        say("Open KakaoTalk on this Mac; install it first if it is missing")
    } else if holds(&["is locked"]) {
        say("Unlock KakaoTalk on this Mac")
    } else if holds(&["login form"]) {
        say("Log in to KakaoTalk on this Mac")
    } else if holds(&["Cannot read the KakaoTalk tab"]) {
        say("Check the driver and its Accessibility permission, then retry")
    } else if holds(&["Unrecognized tab reply"]) {
        say("Check the driver version and update the relay and driver together")
    } else if holds(&["Select Chats in KakaoTalk"]) {
        say("Select Chats in KakaoTalk and retry")
    } else if holds(&["main KakaoTalk window", "not on the Chats tab"]) {
        say(OPEN_CHAT_LIST)
    } else {
        None
    }
}

struct Finding {
    marker: MarkerName,
    text: String,
    steps: Vec<Step>,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthReason {
    ConfigMissing,
    ConfigUnreadable,
    ConfigInvalid,
    HeartbeatMissing,
    HeartbeatUnreadable,
    HeartbeatInvalid,
    HeartbeatFuture,
    FlagsUnreadable,
    HeartbeatStale,
    RenamePending,
    StorageUnwritable,
    MessageStorageFailed,
    PauseMismatch,
    Paused,
}

/// Build the entire wire object from a fixed vocabulary. Never copy errors,
/// names or other heartbeat fields. Keep every applicable reason in priority
/// order, even when a higher-priority problem determines the primary state.
pub fn health(
    heartbeat: Result<&Value, HealthReason>,
    paused: Option<bool>,
    rename_pending: Option<bool>,
    now: Timestamp,
) -> Value {
    use HealthReason::*;
    let mut primary = None;
    let mut reasons = Vec::new();
    let mut record = |state, reason| {
        primary.get_or_insert(state);
        reasons.push(reason);
    };
    let data = heartbeat.as_ref().copied().unwrap_or(&Value::Null);
    let age = time(&data["heartbeat_at"]).map(|at| now.duration_since(at).as_secs());
    let reported_pause = match data["state"].as_str() {
        Some("running") => Some(false),
        Some("paused") => Some(true),
        _ => None,
    };
    let writable = &data["sync_root_writable"];
    let summary = &data["last_cycle_summary"];
    let causes = &summary["causes"];
    let storage_failures = &causes["message_storage_failed"];
    if let Err(reason) = heartbeat {
        record("indeterminate", reason);
    } else if age.is_none()
        || reported_pause.is_none()
        || !(writable.is_null() || writable.is_boolean())
        || !(summary.is_null() || summary.is_object())
        || !(causes.is_null() || causes.is_object())
        || !(storage_failures.is_null() || storage_failures.is_u64())
    {
        record("indeterminate", HeartbeatInvalid);
    }
    if age.is_some_and(|secs| !fresh(secs) && secs < 0) {
        record("indeterminate", HeartbeatFuture);
    }
    if paused.is_none() || rename_pending.is_none() {
        record("indeterminate", FlagsUnreadable);
    }
    if age.is_some_and(|secs| !fresh(secs) && secs > 0) {
        record("stale", HeartbeatStale);
    }
    if rename_pending == Some(true) {
        record("blocked", RenamePending);
    }
    if writable.as_bool() == Some(false) {
        record("blocked", StorageUnwritable);
    }
    if storage_failures.as_u64().is_some_and(|count| count > 0) {
        record("blocked", MessageStorageFailed);
    }
    if let (Some(local), Some(reported)) = (paused, reported_pause) {
        if local != reported {
            record("transitioning", PauseMismatch);
        } else if local {
            record("paused", Paused);
        }
    }
    serde_json::json!({
        "version": 1,
        "state": primary.unwrap_or("running"),
        "heartbeat_age_seconds": age,
        "reasons": reasons,
    })
}

pub fn status(report: &mut Report, view: &StatusView) {
    let doctor = || vec![Step::Run(format!("{TOOL} doctor"))];
    let empty = Value::Null;
    let data = view.heartbeat.unwrap_or(&empty);
    let beat = time(&data["heartbeat_at"]);
    let age = beat.map(|at| view.now.duration_since(at).as_secs());
    let live = age.is_some_and(fresh);
    // A future or unreadable time says nothing about the daemon.
    let undated = view.heartbeat.is_some() && !live && age.is_none_or(|secs| secs < 0);
    let state = match (live, view.paused, data["state"].as_str()) {
        _ if undated && view.paused => "paused, daemon state unknown",
        _ if undated => "daemon state unknown",
        (false, true, _) => "paused, daemon not running",
        (false, false, _) => "daemon not running",
        (true, true, Some("paused")) => "paused",
        (true, true, _) => "pausing",
        (true, false, Some("paused")) => "resuming",
        (true, false, _) => "running",
    };
    let heard = match &beat {
        Some(at) => format!("heartbeat {}", relative(at, &view.now)),
        None if undated => "heartbeat time unreadable".to_string(),
        None => "no heartbeat".to_string(),
    };
    report.header(TOOL, "Status", None);
    report.note(&format!("{state}, {heard}, {}", view.sync_root), None);

    let mut findings = Vec::new();
    let mut add = |marker, text: String, steps| {
        findings.push(Finding {
            marker,
            text,
            steps,
        })
    };
    // What the steps to start the daemon rest on is said with them.
    let unsure = view
        .service
        .unknown()
        .map_or(String::new(), |what| format!(" ({what})"));
    let start = || view.service.steps(Goal::Run);
    if view.heartbeat.is_none() {
        add(
            MarkerName::Fail,
            format!("No heartbeat yet: the daemon has not run with this sync root{unsure}."),
            start(),
        );
    } else if !live {
        // Restarting is for a daemon that is known to be silent.
        let (text, next) = match &beat {
            Some(at) if undated => (
                format!(
                    "The heartbeat is dated {} from now.",
                    span(at.duration_since(view.now).as_secs())
                ),
                vec![Step::Do(format!(
                    "Check this Mac's clock, then run {NEW_HEARTBEAT}"
                ))],
            ),
            Some(at) => (
                format!(
                    "The daemon looks stopped: its last heartbeat was {}{unsure}.",
                    relative(at, &view.now)
                ),
                start(),
            ),
            None => (
                "The heartbeat has no readable time.".into(),
                vec![Step::Do(heartbeat_step())],
            ),
        };
        add(MarkerName::Fail, text, next);
    }
    if data["sync_root_writable"] == false {
        let text = "The relay cannot write to the sync root.".into();
        // Doctor only checks that the folders exist.
        add(
            MarkerName::Fail,
            text,
            vec![Step::Do(SYNC_ROOT_STEP.into())],
        );
    }
    if data["kakao"]["ready"] == false {
        let why = data["kakao"]["detail"].as_str().unwrap_or("no detail");
        // Collection goes on in this one state; every other one blocks it.
        let (marker, steps) = if why.contains(NO_CHAT_UI) {
            (MarkerName::Warn, vec![Step::Do(OPEN_CHAT_LIST.into())])
        } else {
            (
                MarkerName::Fail,
                kakao_step(why).map_or_else(doctor, |step| vec![step]),
            )
        };
        add(marker, format!("KakaoTalk is not ready: {why}"), steps);
    }
    let none = Vec::new();
    let rows = |name: &str| data[name].as_array().unwrap_or(&none).as_slice();
    let slug = |row: &Value| row["slug"].as_str().unwrap_or("(unknown)").to_string();
    let failing = rows("rooms_failing");
    for row in failing {
        let count = row["count"].as_u64().unwrap_or(1) as usize;
        let text = format!(
            "{}: not read for {}",
            slug(row),
            plural(count, "cycle", "cycles in a row")
        );
        add(MarkerName::Fail, text, Vec::new());
    }
    // The heartbeat takes these rooms from that file; it holds no reason.
    if let Some(last) = findings.last_mut().filter(|_| !failing.is_empty()) {
        let text = "See the detail in ~/.agent-kakao-relay/state/rooms-failing.json";
        last.steps = vec![Step::Do(text.into())];
    }
    let mut add = |marker, text: String, steps| {
        findings.push(Finding {
            marker,
            text,
            steps,
        })
    };
    let rooms = rows("rooms");
    let failed = |row: &&Value| row["error"].is_string();
    for row in rooms.iter().filter(failed) {
        if !failing.iter().any(|other| other["slug"] == row["slug"]) {
            let text = format!("{}: an error in the last cycle", slug(row));
            add(MarkerName::Warn, text, Vec::new());
        }
    }
    // One pointer to the reasons covers these rooms.
    if let Some(last) = findings.last_mut().filter(|last| last.steps.is_empty()) {
        last.steps = vec![Step::Run(format!("{TOOL} status --json"))];
    }
    let before = findings.len();
    let truncated = |row: &&Value| row["truncated"] == true;
    for row in rooms.iter().filter(truncated) {
        findings.push(Finding {
            marker: MarkerName::Warn,
            text: format!("{}: the last read may miss older messages", slug(row)),
            steps: Vec::new(),
        });
    }
    // Recovering them is not something the relay does.
    if let Some(last) = findings[before..].last_mut() {
        last.steps = vec![Step::Do("Read them in KakaoTalk".into())];
    }
    if view.awaiting > 0 {
        findings.push(Finding {
            marker: MarkerName::Warn,
            text: format!(
                "{} for an answer in KakaoTalk.",
                plural(view.awaiting, "file waits", "files wait")
            ),
            steps: vec![Step::Do("Answer the save dialog in KakaoTalk".into())],
        });
    }
    if view.unknown_presses > 0 {
        findings.push(Finding {
            marker: MarkerName::Warn,
            text: format!(
                "{} after a Save press that timed out.",
                plural(
                    view.unknown_presses,
                    "file has not arrived",
                    "files have not arrived"
                )
            ),
            steps: vec![Step::Do(
                "Answer the save dialog if KakaoTalk shows one; otherwise download the file there \
                 by hand"
                    .into(),
            )],
        });
    }
    if let Some(error) = data["last_error"].as_str().filter(|text| !text.is_empty()) {
        // `push_error` puts the time in front.
        let stamped = error.split_once(' ').and_then(|(at, rest)| {
            let at = crate::state::parse_rfc3339(at)?;
            Some(format!("Last error, {}: {rest}", relative(&at, &view.now)))
        });
        findings.push(Finding {
            marker: MarkerName::Warn,
            text: stamped.unwrap_or_else(|| format!("Last error: {error}")),
            steps: Vec::new(),
        });
    }
    if !findings.is_empty() {
        report.section("Attention", Some(&findings.len().to_string()));
        for finding in &findings {
            bullet(report, finding.marker, &finding.text, false);
            for next in &finding.steps {
                step(report, next);
            }
        }
    }

    if view.heartbeat.is_none() {
        return;
    }
    let when = |name: &str| time(&data[name]).map(|at| relative(&at, &view.now));
    let started = when("last_cycle_started");
    let cycle = if live && data["schedule"]["running"] == true {
        format!(
            "running, started {}",
            started.as_deref().unwrap_or("just now")
        )
    } else {
        when("last_cycle_finished").map_or("none since the daemon started".into(), |at| {
            format!("finished {at}")
        })
    };
    let next = time(&data["next_run_at"])
        .or_else(|| time(&data["next_poll_at"]))
        .map_or("not scheduled".into(), |at| {
            if at <= view.now {
                "due".into()
            } else {
                relative(&at, &view.now)
            }
        });
    let news = |row: &&Value| row["new"].as_u64().unwrap_or(0) > 0;
    let failures = rooms.iter().filter(failed).count();
    let counts = if rooms.is_empty() {
        "none in the last cycle".to_string()
    } else {
        format!(
            "{} read, {} with news, {failures} failed, {} truncated",
            rooms.len() - failures,
            rooms.iter().filter(news).count(),
            rooms.iter().filter(truncated).count()
        )
    };
    let files = data["files_captured_last_cycle"].as_u64().unwrap_or(0);
    let send = match data["send_enabled"].as_bool() {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    report.section("Collection", None).kv(
        &[
            ("State", state.to_string()),
            ("Last cycle", cycle),
            ("Next run", next),
            ("Rooms", counts),
            ("Files", format!("{files} captured in the last cycle")),
            ("Send", send.to_string()),
        ],
        2,
        &KvOptions::default(),
    );
}

// ---------------------------------------------------------------------------
// doctor

/// What the probes found. `doctor` in `main.rs` collects it.
pub struct DoctorFacts {
    pub config_path: String,
    pub config: Result<(), ConfigError>,
    pub sync_root: String,
    pub sync: Result<(), String>,
    pub managed_rooms: usize,
    /// How many processes System Events listed.
    pub automation: Result<usize, String>,
    pub files_enabled: bool,
    /// Why file collection has no safe backend, when it has none.
    pub files: Result<(), String>,
    pub driver: Option<String>,
    /// The driver's own Accessibility answer; `None` without a driver.
    pub trusted: Option<Result<bool, String>>,
    pub kakao: KakaoProbe,
}

struct Check {
    name: &'static str,
    marker: MarkerName,
    detail: String,
    step: Option<Step>,
}

fn doctor_checks(facts: &DoctorFacts) -> Vec<Check> {
    use MarkerName::{Absent, Fail, Ok as Good, Unknown, Warn};
    let check = |name, marker, detail: String, step| Check {
        name,
        marker,
        detail,
        step,
    };
    let say = |text: &str| Some(Step::Do(text.to_string()));
    // Name the path unless the error already does.
    let at = |path: &str, err: &str| {
        if err.contains(path) {
            err.to_string()
        } else {
            format!("{path}: {err}")
        }
    };
    let mut checks = Vec::new();
    let configured = facts.config.is_ok();
    checks.push(match &facts.config {
        Ok(()) => check("Config", Good, facts.config_path.clone(), None),
        Err(err) => check(
            "Config",
            Fail,
            at(&facts.config_path, &err.to_string()),
            say(&config_step(err)),
        ),
    });
    if configured {
        checks.push(match &facts.sync {
            Ok(()) => check(
                "Sync root",
                Good,
                format!("{} (writable)", facts.sync_root),
                None,
            ),
            Err(err) => check(
                "Sync root",
                Fail,
                at(&facts.sync_root, err),
                say(SYNC_ROOT_STEP),
            ),
        });
        let rooms = plural(facts.managed_rooms, "managed room", "managed rooms");
        checks.push(if facts.managed_rooms == 0 {
            check(
                "Rooms",
                Warn,
                rooms,
                say("Add a room in the web UI, or under chats in the config"),
            )
        } else {
            check("Rooms", Good, rooms, None)
        });
    } else {
        for name in ["Sync root", "Rooms", "File collection"] {
            let detail = "not checked, the config did not load".into();
            checks.push(check(name, Unknown, detail, None));
        }
    }
    checks.push(match &facts.automation {
        Ok(count) => check(
            "Automation",
            Good,
            format!("System Events granted ({count} processes visible)"),
            None,
        ),
        Err(err) => check(
            "Automation",
            Fail,
            format!("System Events did not answer: {err}"),
            say(
                "System Settings > Privacy & Security > Automation: allow agent-kakao-relay to \
                 control System Events; if it is allowed already, run doctor again",
            ),
        ),
    });
    let driver_ok = match (&facts.driver, &facts.trusted) {
        (Some(path), Some(Ok(true))) => {
            let detail = format!("Accessibility granted, {path}");
            checks.push(check("Driver", Good, detail, None));
            true
        }
        // No answer is not a denial.
        (Some(path), Some(Err(err))) => {
            let detail = format!("cannot tell whether Accessibility is granted to {path}: {err}");
            let next =
                format!("Run doctor again. If it still fails, rebuild the driver. {BUILD_DRIVER}");
            checks.push(check("Driver", Fail, detail, say(&next)));
            false
        }
        (Some(path), _) => {
            let detail = format!("Accessibility is not granted to {path}");
            checks.push(check("Driver", Fail, detail, say(GRANT_DRIVER)));
            false
        }
        (None, _) => {
            let detail = format!("{DRIVER_NAME} is not installed");
            checks.push(check("Driver", Fail, detail, say(BUILD_DRIVER)));
            false
        }
    };
    if configured {
        checks.push(match (facts.files_enabled, &facts.files) {
            (false, _) => check("File collection", Absent, "off in the config".into(), None),
            (true, Ok(())) => check("File collection", Good, "on".into(), None),
            (true, Err(why)) => check(
                "File collection",
                Fail,
                why.trim_start_matches("files: ").to_string(),
                if why.contains("binary found") {
                    say(BUILD_DRIVER)
                } else {
                    say("Set files.helper to auto in the config")
                },
            ),
        });
    }
    let probe = &facts.kakao;
    checks.push(match (&probe.block, probe.ready) {
        // The driver check already names this failure and its step. Anything
        // else the status command found is a problem of its own.
        (Some(why), _)
            if !driver_ok
                && (why.contains("not installed") || why.contains("not granted Accessibility")) =>
        {
            check(
                "KakaoTalk",
                Unknown,
                "not read, the driver check failed".into(),
                None,
            )
        }
        (Some(why), _) => {
            // Else the driver's status command failed or gave no usable answer.
            let next = kakao_step(why).or_else(|| {
                say(&format!(
                    "Open KakaoTalk and run doctor again. If it still fails, rebuild the driver. {BUILD_DRIVER}"
                ))
            });
            check("KakaoTalk", Fail, format!("blocks collection: {why}"), next)
        }
        (None, Some(true)) => check("KakaoTalk", Good, format!("ready, {}", probe.detail), None),
        (None, Some(false)) => check(
            "KakaoTalk",
            Warn,
            format!("not ready, {}", probe.detail),
            say(OPEN_CHAT_LIST),
        ),
        (None, None) => check("KakaoTalk", Unknown, probe.detail.clone(), None),
    });
    checks
}

/// Fill the report; true when no check failed.
pub fn doctor(report: &mut Report, facts: &DoctorFacts) -> bool {
    let checks = doctor_checks(facts);
    report.header(TOOL, "Doctor", None);
    let count = |marker| checks.iter().filter(|check| check.marker == marker).count();
    let (failed, warnings) = (count(MarkerName::Fail), count(MarkerName::Warn));
    if failed + warnings > 0 {
        report.section("Attention", Some(&(failed + warnings).to_string()));
        for marker in [MarkerName::Fail, MarkerName::Warn] {
            for check in checks.iter().filter(|check| check.marker == marker) {
                bullet(
                    report,
                    marker,
                    &format!("{}: {}", check.name, check.detail),
                    false,
                );
                if let Some(next) = &check.step {
                    step(report, next);
                }
            }
        }
    }
    report.section("Checks", None);
    for check in &checks {
        let detail = match check.marker {
            MarkerName::Fail => "failed",
            MarkerName::Warn => "needs attention",
            _ => &check.detail,
        };
        bullet(
            report,
            check.marker,
            &format!("{}: {detail}", check.name),
            false,
        );
    }
    report.summary(&Counts {
        failed: failed as i64,
        warnings: warnings as i64,
        unknown: count(MarkerName::Unknown) as i64,
        ok: count(MarkerName::Ok) as i64,
    });
    failed == 0
}

// ---------------------------------------------------------------------------
// install, pause, resume

pub fn installed(report: &mut Report, replaced: bool, service: &Service) {
    let note = if replaced {
        " (replaced the existing one)"
    } else {
        ""
    };
    let wrote = format!("Wrote {}{note}", service.plist_path);
    bullet(report, MarkerName::Ok, &wrote, false);
    if service.launchd == Launchd::Unknown {
        let text = "Service state unknown: macOS did not say whether the relay is loaded";
        bullet(report, MarkerName::Unknown, text, false);
    }
    report.section("Next steps", None);
    for next in service.steps(Goal::Reload) {
        step(report, &next);
    }
    report.next(&format!("{TOOL} doctor")).note(
        "doctor checks the two grants macOS asks for: Accessibility for agent-kakao-driver \
         and Automation (System Events) for agent-kakao-relay.",
        Some(Role::Value),
    );
}

pub fn paused(report: &mut Report, paused: bool, changed: bool) {
    let text = match (paused, changed) {
        (true, true) => "Paused. The daemon picks this up within a second.",
        (false, true) => "Resumed. The daemon picks this up within a second.",
        (true, false) => "Already paused. Nothing changed.",
        (false, false) => "Not paused. Nothing changed.",
    };
    bullet(report, MarkerName::Ok, text, false);
}

// ---------------------------------------------------------------------------
// import-export

pub fn import_export(
    report: &mut Report,
    counts: &crate::import_export::Report,
    evidence: crate::export_parser::EnglishEvidence,
    apply: bool,
) {
    use crate::export_parser::EnglishEvidence;
    let language = match evidence {
        EnglishEvidence::UnnamedDeletion => "English (undated deletion)",
        EnglishEvidence::Confirmed => "English (--english)",
        EnglishEvidence::DriverLabels => "English (driver labels and completion)",
    };
    report.header(
        TOOL,
        "Import messages",
        Some(if apply { "applied" } else { "dry run" }),
    );
    let rows = [
        ("Export language", language.into()),
        ("Missing messages", counts.missing.to_string()),
        ("Messages written", counts.written.to_string()),
        ("Time corrections", counts.times.to_string()),
        ("Matched", counts.matched.to_string()),
        ("Other folders", counts.other_folder.to_string()),
        ("Stored only", counts.stored_only.to_string()),
        ("Existing re-saves", counts.resaves.to_string()),
        ("Conflicts", counts.conflicts.to_string()),
        ("Incomplete", counts.incomplete.to_string()),
        ("Ambiguous", counts.ambiguous.to_string()),
        ("Out of range", counts.out_of_range.to_string()),
        ("Outstanding files", counts.attachments.files.to_string()),
        ("Outstanding photos", counts.attachments.photos.to_string()),
        (
            "Ambiguous attachments",
            counts.attachments.ambiguous.to_string(),
        ),
        ("Late links", counts.attachments.links.to_string()),
        ("Unlinked files", counts.attachments.unlinked.to_string()),
        (
            "Expired attachments",
            counts.attachments.expired.to_string(),
        ),
        (
            "Unavailable attachments",
            counts.attachments.unavailable.to_string(),
        ),
        ("Plan ID", counts.plan_id.clone()),
    ];
    report
        .section("Summary", None)
        .kv(&rows, 2, &KvOptions::default());
    if !counts.per_month.is_empty() {
        let months: Vec<_> = counts
            .per_month
            .iter()
            .map(|(month, total)| (month.as_str(), total.to_string()))
            .collect();
        report
            .section("Missing messages by month", None)
            .kv(&months, 2, &KvOptions::default());
    }
    if !apply && counts.has_pending_writes() {
        report.note(
            &format!(
                "After review, repeat with --apply --plan {}",
                counts.plan_id
            ),
            Some(Role::Accent),
        );
    }
}

// ---------------------------------------------------------------------------
// repair-*

/// A path as text. One that the terminal cannot show as it is gets its
/// escaped, quoted form, so two files never look the same.
pub fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    if printable(path) && !text.starts_with('"') {
        text
    } else {
        format!("{path:?}")
    }
}

fn relative_path(path: &Path, root: &Path) -> String {
    shown(path.strip_prefix(root).unwrap_or(path))
}

fn repair_header(report: &mut Report, name: &str, apply: bool, rows: &[(&str, String)]) {
    report.header(TOOL, name, None);
    let mode = if apply {
        "moves the listed records"
    } else {
        "dry run, nothing is moved"
    };
    report
        .note(mode, None)
        .section("Summary", None)
        .kv(rows, 2, &KvOptions::default());
}

/// One row per record, the action word first. Moves come before kept records.
fn records(report: &mut Report, rows: &[(bool, String)]) {
    if rows.is_empty() {
        return;
    }
    let moves = rows.iter().filter(|row| row.0).count();
    let count = format!("{moves} to move, {} to keep", rows.len() - moves);
    report.section("Records", Some(&count));
    let (first, last): (Vec<_>, Vec<_>) = rows.iter().partition(|row| row.0);
    for (moved, text) in first.into_iter().chain(last) {
        let (marker, action) = if *moved {
            (MarkerName::Pending, "move")
        } else {
            (MarkerName::Absent, "keep")
        };
        bullet(report, marker, &format!("{action}  {text}"), false);
    }
}

pub fn repair_messages(report: &mut Report, plan: &RepairPlan, apply: bool) {
    let stats = &plan.stats;
    let rows = [
        ("Messages folder", plan.messages_root.display().to_string()),
        ("Scanned", stats.files_scanned.to_string()),
        ("Keep", stats.kept.to_string()),
        ("Move", stats.quarantined.to_string()),
        ("Unparseable (kept)", stats.skipped_unparseable.to_string()),
        ("Ambiguous groups", stats.ambiguous_groups.to_string()),
    ];
    repair_header(report, "Repair messages", apply, &rows);
    let mut per_room: Vec<_> = stats.per_room.iter().collect();
    per_room.sort();
    if !per_room.is_empty() {
        let rows: Vec<Vec<_>> = per_room
            .into_iter()
            .map(|(slug, (kept, moved))| {
                vec![
                    slug.as_str().into(),
                    kept.to_string().into(),
                    moved.to_string().into(),
                ]
            })
            .collect();
        report.section("Rooms", None);
        // A long slug wraps; every path below is whole.
        let whole = std::mem::take(&mut report.options.keep_tokens_whole);
        report
            .table(
                &["Room", "Keep", "Move"],
                &rows,
                Some(0),
                &TableOptions::default(),
            )
            .expect("three columns");
        report.options.keep_tokens_whole = whole;
    }
    let path = |path: &Path| relative_path(path, &plan.messages_root);
    let mut rows: Vec<_> = plan
        .quarantine
        .iter()
        .map(|file| (true, path(file)))
        .collect();
    rows.sort();
    let mut skipped: Vec<_> = plan
        .skipped
        .iter()
        .map(|(file, err)| (false, format!("{} ({err})", path(file))))
        .collect();
    skipped.sort();
    rows.extend(skipped);
    // Last, so a large store does not push the moves out of sight above.
    let mut kept: Vec<_> = plan.keep.iter().map(|file| (false, path(file))).collect();
    kept.sort();
    rows.extend(kept);
    records(report, &rows);
}

pub fn repair_senders(report: &mut Report, plan: &SenderRepairPlan, apply: bool) {
    fn counts<T>(records: &[(T, String, bool)]) -> String {
        let fixed = records.iter().filter(|record| record.2).count();
        format!(
            "{} bad, {fixed} with a corrected copy, {} without",
            records.len(),
            records.len() - fixed
        )
    }
    let rows = [
        ("Sync root", plan.sync_root.display().to_string()),
        ("Envelopes", counts(&plan.envelopes)),
        ("Manifest lines", counts(&plan.manifest_lines)),
        ("Unreadable (kept)", plan.unreadable.to_string()),
    ];
    repair_header(report, "Repair senders", apply, &rows);
    if !apply && !plan.envelopes.is_empty() {
        report.note(
            "Messages with only 'Unread N' stay. For 'time, Unread N' with an estimated \
             date, check for repeated text at the same clock time on other days.",
            None,
        );
    }
    // Render two-line labels and narrow spaces on one line.
    let sender = |raw: &str| raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut rows = Vec::new();
    for (path, raw, corrected) in &plan.envelopes {
        let path = relative_path(path, &plan.sync_root);
        rows.push((*corrected, format!("{path} (sender: {})", sender(raw))));
    }
    for (index, raw, corrected) in &plan.manifest_lines {
        let line = format!("{}:{}", crate::repair::MANIFEST, index + 1);
        rows.push((*corrected, format!("{line} (sender: {})", sender(raw))));
    }
    records(report, &rows);
}

pub fn repair_engines(report: &mut Report, plan: &EngineRepairPlan, apply: bool) {
    let rows = [
        ("Sync root", plan.sync_root.display().to_string()),
        ("Copies to move", plan.pairs.len().to_string()),
        ("kmsg envelopes", plan.kmsg_scanned.to_string()),
        ("Native envelopes", plan.native_scanned.to_string()),
        ("Unreadable (kept)", plan.unreadable.to_string()),
    ];
    repair_header(report, "Repair engines", apply, &rows);
    let mut rows: Vec<_> = plan
        .pairs
        .iter()
        .map(|(kmsg, native, hours)| {
            let gap = if *hours == 0 {
                "same time"
            } else {
                "12 hours apart"
            };
            let kmsg = relative_path(kmsg, &plan.sync_root);
            let native = relative_path(native, &plan.sync_root);
            (true, format!("{kmsg} (copy of {native}, {gap})"))
        })
        .collect();
    let natives: BTreeSet<_> = plan.pairs.iter().map(|pair| &pair.1).collect();
    rows.extend(natives.into_iter().map(|native| {
        let native = relative_path(native, &plan.sync_root);
        (false, format!("{native} (native copy)"))
    }));
    records(report, &rows);
}

/// Whether a printed command can carry `path`: the terminal output drops
/// control characters, so such a path would name another folder.
pub fn printable(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|text| terminal_text(text, true) == text)
}

fn quoted(path: &Path) -> String {
    shell_quote(&path.display().to_string())
}

/// The dry run that shows the records as they are now, for a new folder.
pub fn repair_dry_run(command: &str, root: &Path) -> String {
    format!("{TOOL} {command} --root {}", quoted(root))
}

/// The command that applies the plan just shown: the same folders, and the id
/// that makes it refuse when the store has changed since.
pub fn repair_apply(command: &str, root: &Path, dir: &Path, plan: &str) -> String {
    format!(
        "{TOOL} {command} --apply --plan {plan} --root {} --quarantine {}",
        quoted(root),
        quoted(dir)
    )
}

/// How a dry run ends.
pub fn repair_next(report: &mut Report, moves: usize, next: &str) {
    if moves == 0 {
        nothing_to_move(report);
    } else {
        report.section("Next step", None).next(next);
    }
}

/// How `--apply` ends when every record was moved.
pub fn repair_moved(report: &mut Report, moves: usize, dir: &Path) {
    if moves == 0 {
        return nothing_to_move(report);
    }
    report.section("Result", None);
    let moved = plural(moves, "record", "records");
    let text = format!("Moved {moved} to {}", dir.display());
    bullet(report, MarkerName::Ok, &text, false);
}

pub fn nothing_to_move(report: &mut Report) {
    report.section("Result", None);
    bullet(report, MarkerName::Ok, "Nothing to move.", false);
}

/// Why `--apply` stopped, and what it had moved by then.
pub fn repair_failure(failure: &Failure, dir: &Path) -> String {
    let why = &failure.why;
    match failure.moved {
        0 => format!("{why}; no record was quarantined"),
        1 => format!("{why}; 1 record was already moved to {}", dir.display()),
        n => format!("{why}; {n} records were already moved to {}", dir.display()),
    }
}
