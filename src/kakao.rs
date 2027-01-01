//! The relay's KakaoTalk client: every KakaoTalk interaction (status, chats,
//! open + read, send) goes through the signed `agent-kakao-driver`, plus the
//! pure parsers and the `kakao-msg/v1` envelope builder. There is no other
//! reader: the kmsg engine, its fallback and compare mode were removed, and
//! `resolve` fails without the driver.
//!
//! All parsing is developed against the fixtures in `fixtures/`; a real
//! driver is never executed by the test suite (the fake-driver rigs are
//! shell scripts).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use jiff::{civil::Date, ZonedDateTime};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

use crate::config::{Config, RoomKind};
use crate::state::fmt_time;

// 200 rows left managed rooms outside the scan; 500 rows took about 18 s,
// inside the existing 60 s read bound.
const CHATS_LIMIT: u32 = 500;
/// The driver's `open` scans the whole chat list before a select, a Return
/// and its window waits. A whole-list pass of over 1,000 rows measured
/// about 15 s, and 29 s after a KakaoTalk relaunch, so count 15-30 s. An open makes at most two passes: a row that moved during the
/// first, or rows still unreadable after their second read, take one more,
/// never both. Two 30 s passes, KakaoTalk's activation, the guard
/// waits before the select and the Return (up to 1 s each) and the window
/// wait (up to 4 s) come to about 70 s; 90 s leaves room for a slow AX
/// reply. A cut-off `open` is final. `read` is the AX dump of up to
/// 60 rows.
const DRIVER_OPEN_TIMEOUT: Duration = Duration::from_secs(90);
const DRIVER_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// `status` waits up to 5 s for a launched KakaoTalk, 8 s for its chat UI
/// (3 s when it was already running), and caps a snapshot walk at 10 s.
const DRIVER_STATUS_TIMEOUT: Duration = Duration::from_secs(30);
const DRIVER_TAB_TIMEOUT: Duration = Duration::from_secs(10);
/// `send`'s worst case, about 85 s: closing a
/// window already titled like the room and waiting for the main window
/// (about 5 s), `open` (up to two whole-list passes of 15-30 s each plus its
/// input and window waits, as above: about 70 s), then the transcript
/// settling (2 s), the focus, read-back and press waits (up to 3 s) and the
/// wait for the new row (5 s). 120 s leaves room for a slow AX reply
/// without cutting a send off after its press.
const DRIVER_SEND_TIMEOUT: Duration = Duration::from_secs(120);
/// `expand`: its guard reads, the 2 s dialog wait and the 1 s close
/// wait, with room for a slow AX reply. A call cut off at this bound may
/// have left the dialog open, so it blocks like `[DIALOG_LEFT_OPEN]`.
const DRIVER_EXPAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Delay before the stale-dump retry re-`open`s the room: long enough for
/// KakaoTalk to re-render its virtualized table, short enough to stay well
/// inside the per-room budget.
const STALE_RETRY_DELAY: Duration = Duration::from_secs(2);

/// One KakaoTalk automation at a time: the driver and System Events
/// (osascript, see `kakao_window`) share the app's search field and window
/// focus, so running two drivers concurrently corrupts both. Every driver
/// invocation and every osascript call holds this for its own duration;
/// neither may call into the other while holding it.
pub static AUTOMATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Reserves the KakaoTalk UI for an entire workflow, not just one driver
/// call: held for the whole collection cycle by the poller, and for the
/// whole UI-driven operation (scan, add, send test) by the UI. A UI operation
/// only ever `try_lock`s this and refuses instead of waiting, so it never
/// blocks behind a running cycle — it just reports the cycle is in progress.
pub static WORKFLOW: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ---------------------------------------------------------------------------
// Errors

#[derive(Debug, Error)]
pub enum KakaoError {
    #[error("{0}")]
    MissingBinary(String),
    #[error("KakaoTalk is not running: {0}")]
    NotRunning(String),
    #[error("the driver could not focus KakaoTalk: {0}")]
    FocusFail(String),
    #[error("the driver failed: {0}")]
    Failed(String),
    #[error("cannot parse driver output: {0}")]
    Parse(String),
    /// The driver refused to act on the room (see `DRIVER_REFUSALS`). Final for the room this cycle.
    #[error("driver refused: {0}")]
    Refused(String),
    /// `open` found KakaoTalk not frontmost after its activation, before any
    /// chat-list pass and any input (`[NOT_FRONTMOST]`): an
    /// environment block like the chats-tab guard's, not a refusal; the poller retries it, then blocks the cycle.
    #[error("{0}")]
    NotFrontmost(String),
    /// `expand` may have left KakaoTalk's long-message dialog open: any
    /// failure but `[REFUSED]` and `[EXPAND_MISMATCH]`
    /// (`expand_failure`): the poller skips the room's files pass and blocks the cycle.
    #[error("{0}")]
    DialogLeftOpen(String),
}

/// The driver's tag for `NotFrontmost`.
const NOT_FRONTMOST: &str = "[NOT_FRONTMOST]";

impl KakaoError {
    /// The same error with `context` before its detail: a failed stale
    /// retry names the first dump's counts. `context` holds no `[`,
    /// so `blocker_cause` still finds the driver's tag.
    fn with_context(self, context: &str) -> Self {
        let wrap = |detail: String| format!("{context}{detail}");
        match self {
            KakaoError::MissingBinary(detail) => KakaoError::MissingBinary(wrap(detail)),
            KakaoError::NotRunning(detail) => KakaoError::NotRunning(wrap(detail)),
            KakaoError::FocusFail(detail) => KakaoError::FocusFail(wrap(detail)),
            KakaoError::Failed(detail) => KakaoError::Failed(wrap(detail)),
            KakaoError::Parse(detail) => KakaoError::Parse(wrap(detail)),
            KakaoError::Refused(detail) => KakaoError::Refused(wrap(detail)),
            KakaoError::NotFrontmost(detail) => KakaoError::NotFrontmost(wrap(detail)),
            KakaoError::DialogLeftOpen(detail) => KakaoError::DialogLeftOpen(wrap(detail)),
        }
    }

    /// A refusal over the room's title not being unique (`[AMBIGUOUS]`, or a
    /// window with the title open while another row shares it). The driver
    /// opened nothing, and a window with that title may be the other room's,
    /// so nothing is closed by that title afterwards.
    pub fn title_shared(&self) -> bool {
        matches!(self, KakaoError::Refused(detail)
            if detail.contains("[AMBIGUOUS]") || detail.contains("shares the title"))
    }

    /// Why this read error blocks the room, from the driver's tag and
    /// the start of its reason sentence (DriverCore `planOpen`,
    /// `planChatList` and `guardedInput`, and `openBySelecting`'s moved-row
    /// refusals in `main.swift`). Only the start is matched: the room's title
    /// follows it and may hold any text.
    pub fn blocker_cause(&self) -> BlockerCause {
        if matches!(self, KakaoError::NotFrontmost(_)) {
            return BlockerCause::NotFrontmost;
        }
        let KakaoError::Refused(detail) = self else {
            return BlockerCause::ReadFailed;
        };
        let tagged = detail.find('[').map_or("", |at| &detail[at..]);
        if let Some(reason) = tagged.strip_prefix("[AMBIGUOUS] ") {
            let counted = reason.trim_start_matches(|c: char| c.is_ascii_digit());
            if reason.starts_with("a window titled '") {
                return BlockerCause::OpenWindowSharedTitle;
            }
            if counted.starts_with(" chat-list rows are titled '") {
                return BlockerCause::SeveralRows;
            }
            if counted.starts_with(" chat-list rows could not be read") {
                return BlockerCause::UnreadableRows;
            }
            if reason.starts_with("the kind of the chat-list row titled '") {
                return BlockerCause::UnreadableKind;
            }
            if reason.starts_with("the chat list read 0 rows on the rescan") {
                return BlockerCause::ListUnreadable;
            }
        } else if let Some(reason) = tagged.strip_prefix("[REFUSED] ") {
            if reason.starts_with("a window titled '") {
                return BlockerCause::OpenWindowSharedTitle;
            }
            if reason.starts_with("the chat-list row titled '") {
                return BlockerCause::RowMoved;
            }
        } else if tagged.starts_with("[SEARCH_MISS]") {
            return BlockerCause::SearchMiss;
        }
        BlockerCause::RefusedOther
    }
}

/// Why a room's last cycle failed, kept in `rooms-failing.json` and
/// shown with the operator's step for it. The relay itself never closes,
/// reopens or retries a refused room: the refusal stays final for the cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockerCause {
    /// A window titled like the room is open while another chat-list row
    /// shares the title: it may be either room's.
    OpenWindowSharedTitle,
    SeveralRows,
    UnreadableRows,
    UnreadableKind,
    /// The rescan read 0 rows.
    ListUnreadable,
    /// The row moved between the scan and the select.
    RowMoved,
    SearchMiss,
    /// The poller's cycle-start chats pass marked the title.
    SharedTitleAtCycleStart,
    /// A read error that is not a refusal.
    ReadFailed,
    /// A new envelope could not be written or an existing one verified.
    MessageStorageFailed,
    /// `[NOT_FRONTMOST]`. It blocks the cycle rather than failing
    /// the room, so it names the step in `kakao.block`, not in
    /// `rooms-failing.json`.
    NotFrontmost,
    /// Also what a cause written by a newer relay reads as.
    #[serde(other)]
    RefusedOther,
}

impl BlockerCause {
    /// What the operator does about it. The `OpenWindowSharedTitle` step
    /// was verified against KakaoTalk.
    pub fn step(self) -> &'static str {
        match self {
            Self::OpenWindowSharedTitle => {
                "Close every KakaoTalk chat window titled exactly this room (it may belong to the other room with the same title), then select the room in the web UI and start collection or wait for the next cycle."
            }
            Self::SeveralRows | Self::SharedTitleAtCycleStart => {
                "Several chat-list rows carry this title: set the room's kind (direct/group) if they differ, or rename one in KakaoTalk."
            }
            Self::UnreadableRows | Self::UnreadableKind | Self::ListUnreadable | Self::RowMoved => {
                "The chat list could not be read reliably this time; the next cycle tries again."
            }
            Self::SearchMiss => {
                "No chat-list row carries this title (and kind, when one is set): the room was renamed or left, or its configured kind does not match; update or disable it."
            }
            Self::NotFrontmost => {
                "Another app held focus, so KakaoTalk could not be brought to the front before the chat-list scan; the cycle retries by itself. If this persists, quit or dismiss the app named after \"focused:\"."
            }
            Self::MessageStorageFailed => {
                "Check message folder permissions, free space and any conflicting file. The next collection retries from the saved position."
            }
            Self::RefusedOther | Self::ReadFailed => "See the detail.",
        }
    }
}

/// Driver outcomes that are final for the room (exactly one
/// chat-list row carries the title, or nothing is done; a failure after UI
/// input but before that check is final too): several rows, no row, a search
/// left open that could not be closed, and an input guard's refusal.
const DRIVER_REFUSALS: &[&str] = &[
    "[AMBIGUOUS]",
    "[SEARCH_MISS]",
    "[SEARCH_ACTIVE]",
    "[REFUSED]",
];

/// One driver subcommand, with the driver's own `{"error": "[FOCUS_FAIL] …"}`
/// classified so a busy KakaoTalk window stays a focus failure rather than an
/// opaque one, and a refusal (`DRIVER_REFUSALS`) becomes `KakaoError::Refused`.
fn run_driver(driver: &Path, args: &[&str], timeout: Duration) -> Result<String, KakaoError> {
    run_driver_with_input(driver, args, None, timeout)
}

fn run_driver_with_input(
    driver: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<String, KakaoError> {
    crate::files::run_driver_with_input(driver, args, input, timeout).map_err(|err| {
        // The driver's own tag is the first `[` (the prefix names only the
        // subcommand): a room title holding the tag inside a refusal stays
        // a refusal.
        let tagged = |tag: &str| err.find('[').is_some_and(|at| err[at..].starts_with(tag));
        if tagged(NOT_FRONTMOST) {
            return KakaoError::NotFrontmost(err);
        }
        if DRIVER_REFUSALS.iter().any(|code| err.contains(code)) {
            return KakaoError::Refused(err);
        }
        classify_output(&err).unwrap_or(KakaoError::Failed(err))
    })
}

/// `open`'s reply: the strategy that produced the window, how many
/// chat-list rows needed a second read, whether rows still unreadable
/// made it scan the whole list once more, and the milliseconds its
/// whole-list passes took, each pass's in order and the rows in the
/// list the plan used. An older driver prints none of them.
#[derive(Default, Deserialize)]
struct OpenReply {
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default)]
    unreadable_rows: u32,
    #[serde(default)]
    rescans: u32,
    #[serde(default)]
    scan_ms: Option<u64>,
    #[serde(default)]
    passes_ms: Vec<u64>,
    #[serde(default)]
    list_rows: u64,
    /// From the activation to KakaoTalk found frontmost.
    #[serde(default)]
    activation_ms: Option<u64>,
    /// The kind `open` matched, echoed only when it was given one.
    #[serde(default)]
    kind: Option<String>,
}

fn classify_output(detail: &str) -> Option<KakaoError> {
    let lower = detail.to_lowercase();
    if lower.contains("focus_fail") || lower.contains("focus fail") || lower.contains("focusfail") {
        return Some(KakaoError::FocusFail(detail.to_string()));
    }
    if lower.contains("not running") || lower.contains("is not running") {
        return Some(KakaoError::NotRunning(detail.to_string()));
    }
    None
}

/// How the relay takes a failed `expand`, from the error
/// `files::run_driver` gave or a reply without text. Only two outcomes are
/// certain to have left no window open: `[REFUSED]` (refused before any
/// input) and `[EXPAND_MISMATCH]` (the dialog was seen and seen closed),
/// each the driver's tag right after the `agent-kakao-driver expand: `
/// prefix. Everything else (`[DIALOG_LEFT_OPEN]`, `[EXPAND_UNCERTAIN]`, a
/// timeout, a crash, a spawn or I/O failure, a reply that does not parse,
/// any other tag or none) is `DialogLeftOpen`, which blocks the cycle; the
/// step to end it is added when the driver did not give one.
fn expand_failure(err: &str) -> KakaoError {
    let tag = err
        .strip_prefix(&format!("{} expand: ", crate::files::DRIVER_NAME))
        .unwrap_or_default();
    if tag.starts_with("[REFUSED]") {
        return KakaoError::Refused(err.to_string());
    }
    if tag.starts_with("[EXPAND_MISMATCH]") {
        return KakaoError::Failed(err.to_string());
    }
    if tag.starts_with("[DIALOG_LEFT_OPEN]") || tag.starts_with("[EXPAND_UNCERTAIN]") {
        return KakaoError::DialogLeftOpen(err.to_string());
    }
    KakaoError::DialogLeftOpen(format!(
        "{err}; the long-message window may be open: close any KakaoTalk window titled 'Window'; the relay blocks collection until no KakaoTalk dialog is open"
    ))
}

// ---------------------------------------------------------------------------
// Read shapes

/// Envelope `engine` value of the removed kmsg reader. Kept for
/// the historical envelopes already on the bus and for the repair commands'
/// duplicate pairing; nothing writes it any more.
pub const ENGINE_KMSG: &str = "kmsg";
/// Envelope `engine` value for a read that came from the native driver.
pub const ENGINE_NATIVE: &str = crate::files::DRIVER_NAME;
/// Offline exports use the same dated identities as native reads.
pub const ENGINE_EXPORT: &str = "kakao-export";
pub(crate) const LEGACY_ENGINE_NATIVE: &str = "maru-kakao-driver";

/// The first native capture bounds recovery, even across a driver rename.
pub(crate) fn is_native_engine(engine: &str) -> bool {
    matches!(engine, ENGINE_NATIVE | LEGACY_ENGINE_NATIVE | ENGINE_EXPORT)
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReadOutput {
    /// Centred notices omitted before limiting the read.
    #[serde(skip)]
    pub skipped_notices: usize,
    pub chat: String,
    #[serde(default)]
    pub count: Option<u64>,
    #[serde(default)]
    pub fetched_at: Option<String>,
    #[serde(default)]
    pub messages: Vec<RawMessage>,
    /// Which engine produced this read. Set by the client and carried into
    /// the envelope.
    #[serde(skip)]
    pub engine: String,
    /// The stale-dump guard fired and the read was retried once: the reason,
    /// carried so the poller — which owns the state dir — can log it.
    #[serde(skip)]
    pub stale_retry: Option<String>,
    /// The strategy the driver's `open` reported for the window it read
    /// (`existing`, `list_select`, `late`), for the poller to log.
    #[serde(skip)]
    pub open_strategy: Option<String>,
    /// Chat-list rows whose first read failed during that `open`'s scan
    /// (each was read again), for the poller to log when above zero.
    #[serde(skip)]
    pub open_unreadable_rows: u32,
    /// Whole chat-list rescans that `open` made because rows stayed
    /// unreadable, for the poller to log when above zero.
    #[serde(skip)]
    pub open_rescans: u32,
    /// Milliseconds `open` spent in whole-list passes, all summed, for
    /// the poller's strategy line; None from a driver that does not say.
    #[serde(skip)]
    pub open_scan_ms: Option<u64>,
    /// Each of those passes' milliseconds, in order (both opens' after a
    /// stale retry), and the chat-list rows the last plan used, for
    /// the same line; empty and 0 from a driver that does not say.
    #[serde(skip)]
    pub open_passes_ms: Vec<u64>,
    #[serde(skip)]
    pub open_list_rows: u64,
    /// `open`'s `activation_ms`, the larger of both opens' after a
    /// stale retry; None from a driver that does not say.
    #[serde(skip)]
    pub open_activation_ms: Option<u64>,
    /// The dump's `rows_sha256`, passed to `expand` so a row index
    /// never lands on another message; None from a driver without it.
    #[serde(skip)]
    pub rows_sha256: Option<String>,
    /// Full row geometry, labels and image positions for a photo-only read.
    #[serde(skip)]
    pub photo_sha256: Option<String>,
}

/// The whole-list scan time a refused or failed `open` names in its message:
/// the driver ends each such message with `(...; scan N ms)` or
/// `(scan N ms)`, so only a `scan N ms` right after `(` or `; ` and right
/// before `)` or `;` counts, the last one (the driver's own, after any
/// room title in the message); 0 when there is none.
fn scan_ms_in(detail: &str) -> u64 {
    detail
        .match_indices("scan ")
        .filter_map(|(at, _)| {
            let before = &detail[..at];
            let rest = &detail[at + "scan ".len()..];
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let after = &rest[digits..];
            rest[..digits].parse::<u64>().ok().filter(|_| {
                (before.ends_with('(') || before.ends_with("; "))
                    && (after.starts_with(" ms)") || after.starts_with(" ms;"))
            })
        })
        .last()
        .unwrap_or(0)
}

/// The driver's `status` reply. Ungranted, it carries `granted` only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DriverStatus {
    pub granted: bool,
    pub running: Option<bool>,
    #[serde(default)]
    pub launched: bool,
    pub main_window: Option<bool>,
    pub chat_ui: Option<bool>,
    /// True on the normal chat UI, false on the login form, else null.
    pub logged_in: Option<bool>,
    /// False on the normal chat UI, else null: no lock screen detector yet.
    pub locked: Option<bool>,
    pub snapshot: Option<String>,
}

/// The driver's bounded, structured report of the selected main-window tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriverTab {
    Chats,
    OpenChat,
    Other,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabReadError {
    Failed,
    InvalidReply,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DriverTabReply<'a> {
    tab: &'a str,
}

/// Old or malformed replies cannot release the queue. Never fall back to
/// status, which may launch the app. An active retry cannot request another.
pub(crate) fn idle_ready(driver: &Path, may_activate: impl FnOnce() -> bool) -> bool {
    #[derive(serde::Deserialize)]
    struct Reply {
        ok: bool,
        ready: bool,
        background_empty: bool,
    }
    let probe = |args: &[&str]| {
        let raw = crate::files::run_driver(driver, args, DRIVER_STATUS_TIMEOUT).ok()?;
        let reply: Reply = serde_json::from_str(&raw).ok()?;
        reply.ok.then_some((reply.ready, reply.background_empty))
    };
    match probe(&["probe"]) {
        Some((true, false)) => true,
        Some((false, true)) if may_activate() => {
            probe(&["probe", "--activate"]) == Some((true, false))
        }
        _ => false,
    }
}

/// `agent-kakao-driver status`, saving any snapshot under `snapshot_dir`.
pub fn driver_status(driver: &Path, snapshot_dir: &Path) -> Result<DriverStatus, String> {
    let dir = snapshot_dir.to_string_lossy();
    let raw = crate::files::run_driver(
        driver,
        &["status", "--snapshot-dir", &dir],
        DRIVER_STATUS_TIMEOUT,
    )?;
    serde_json::from_str(&raw).map_err(|err| {
        let head: String = raw.chars().take(200).collect();
        format!("{ENGINE_NATIVE} status: bad reply {head:?}: {err}")
    })
}

/// The probe detail of a main window that shows something else than the
/// normal chat UI: not ready, but collection goes on.
pub const NO_CHAT_UI: &str = "main window without the chat UI";

/// What a cycle makes of the driver's `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KakaoProbe {
    /// `kakao.ready`: true on the normal chat UI, false on a block or when
    /// that UI is positively absent, null when the state cannot be read.
    pub ready: Option<bool>,
    /// Why the cycle blocks, when it does.
    pub block: Option<String>,
    pub detail: String,
}

/// The cycle-start decision over `status` (`None`: no driver installed). A
/// failed `status`, KakaoTalk not running after the launch, `locked` true
/// and `logged_in` false block, and, as there is no other reader to stand
/// in, so do a missing and an ungranted driver; a driver too old to
/// have `status` (deploy keeps the installed one when it cannot build) and
/// null fields never do.
///
/// `ready: false` without a block has one cause, and its detail holds
/// [`NO_CHAT_UI`]; the heartbeat publishes only `ready` and the detail.
pub fn kakao_probe(status: Option<Result<DriverStatus, String>>) -> KakaoProbe {
    let blocked = |reason: String| KakaoProbe {
        ready: Some(false),
        block: Some(reason.clone()),
        detail: reason,
    };
    let unknown = |detail: String| KakaoProbe {
        ready: None,
        block: None,
        detail,
    };
    let status = match status {
        None => return blocked(format!("{ENGINE_NATIVE} not installed")),
        // What an older driver prints for a command it lacks.
        Some(Err(err)) if err.contains("unknown command \"status\"") => {
            return unknown(format!("{ENGINE_NATIVE} has no status command; update it"))
        }
        Some(Err(err)) => return blocked(err),
        Some(Ok(status)) => status,
    };
    if !status.granted {
        return blocked(format!("{ENGINE_NATIVE} is not granted Accessibility"));
    }
    if status.running == Some(false) {
        return blocked("KakaoTalk is not running after launch".to_string());
    }
    if status.locked == Some(true) {
        return blocked("KakaoTalk is locked".to_string());
    }
    if status.logged_in == Some(false) {
        return blocked("KakaoTalk shows its login form".to_string());
    }
    let ready = if status.running == Some(true)
        && status.logged_in == Some(true)
        && status.locked == Some(false)
    {
        Some(true)
    } else if status.chat_ui == Some(false) {
        Some(false)
    } else {
        None
    };
    let mut detail = [
        match (status.running, status.launched) {
            (Some(true), true) => "launched",
            (Some(true), false) => "running",
            _ => "running unknown",
        },
        match (status.main_window, status.chat_ui) {
            (_, Some(true)) => "chat UI",
            (_, Some(false)) => NO_CHAT_UI,
            (Some(true), None) => "main window",
            _ => "no main window",
        },
    ]
    .join(", ");
    if let Some(path) = &status.snapshot {
        detail.push_str(&format!(", snapshot {path}"));
    }
    KakaoProbe {
        ready,
        block: None,
        detail,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawMessage {
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub time_raw: String,
    #[serde(default)]
    pub has_attachment: bool,
    #[serde(default)]
    pub has_image: bool,
    #[serde(default)]
    pub attachment_count: u32,
    #[serde(default)]
    pub image_count: u32,
    #[serde(default)]
    pub link_count: u32,
    #[serde(default)]
    pub date: Option<String>,
    /// The current date is backed by a dated separator in this read.
    #[serde(skip)]
    pub separator_date: bool,
    /// Structural diagnostics for rows without a usable clock of their own.
    #[serde(skip)]
    pub missing_time_labels: Vec<crate::native::LabelShape>,
    /// The filenames the native reader saw on a file row, in row order: the
    /// n-th names the n-th `file` attachment.
    #[serde(default)]
    pub attachment_names: Vec<String>,
    /// The read dump's row index when the body is a long message's
    /// 500-character preview (`native::is_long_preview`): the row the
    /// driver's `expand` presses for the whole text.
    #[serde(default)]
    pub long_preview_row: Option<usize>,
    /// The original driver index survives filtering and the read limit.
    #[serde(skip)]
    pub photo_row: Option<usize>,
}

/// The author string for messages written by the local user.
pub const SELF_AUTHOR: &str = "(me)";
/// The sender when the reader cannot tell who wrote a message. Never
/// the local user: `is_me` stays false.
pub const UNKNOWN_AUTHOR: &str = "(unknown)";

/// KakaoTalk's own labels that sit where a sender name would: an edited
/// message carries `Edited` / `수정됨`. Never a sender.
const UI_LABELS: &[&str] = &["Edited", "수정됨"];

pub fn is_ui_label(text: &str) -> bool {
    UI_LABELS.contains(&text.trim())
}

// ---------------------------------------------------------------------------
// Pure parsers

/// Parse a `time_raw` label into 24h `(hour, minute)`: "2:27", "14:27",
/// "2:27 PM", and the Korean forms KakaoTalk renders for a Korean UI —
/// "오후 2:27" / "2:27 오후" (also 오전). Returns `None` when unparseable.
pub fn parse_time_raw(raw: &str) -> Option<(u32, u32)> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    let mut pm: Option<bool> = None;
    let mut time_idx: Option<usize> = None;
    for (i, token) in tokens.iter().enumerate() {
        let marker = match token.to_ascii_lowercase().as_str() {
            "am" | "오전" => Some(false),
            "pm" | "오후" => Some(true),
            _ => None,
        };
        if let Some(is_pm) = marker {
            if pm.is_some() {
                return None;
            }
            pm = Some(is_pm);
        } else if token.contains(':') {
            if time_idx.is_some() {
                return None;
            }
            time_idx = Some(i);
        } else {
            return None;
        }
    }
    let time_token = tokens.get(time_idx?)?;
    let mut parts = time_token.split(':');
    let mut hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    if minute > 59 {
        return None;
    }
    match pm {
        Some(false) if hour == 12 => hour = 0,
        Some(true) if hour < 12 => hour += 12,
        _ => {}
    }
    if hour > 23 {
        return None;
    }
    Some((hour, minute))
}

/// The chat list's member counts and the older two-line label only use
/// digits. Callers trim the whole label before checking its parts.
pub(crate) fn is_unread_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn is_worded_unread_count(text: &str) -> bool {
    text.strip_prefix("Unread ").is_some_and(is_unread_number)
}

/// A standalone bubble count, with or without the English label.
pub fn is_unread_count(text: &str) -> bool {
    let text = text.trim();
    is_unread_number(text) || is_worded_unread_count(text)
}

/// Use the native reader's exact clock grammar, including AM/PM without
/// a space. Preserve the original clock bytes for the file capture key.
pub(crate) fn comma_unread_time(text: &str) -> Option<&str> {
    let (time, count) = text.trim().split_once(", ")?;
    (is_worded_unread_count(count) && time.trim_end() == time && crate::native::is_time_text(time))
        .then_some(time)
}

/// Return the clock from either joined label. Keep the existing two-line
/// grammar and leave every other input untouched.
pub fn strip_unread_prefix(text: &str) -> &str {
    if let Some(time) = comma_unread_time(text) {
        return time;
    }
    if let Some((count, time)) = text.split_once('\n') {
        if is_unread_number(count.trim()) && parse_time_raw(time).is_some() {
            return time.trim();
        }
    }
    text
}

// ---------------------------------------------------------------------------
// sent_at derivation (exact when the read supplies a per-message date,
// approximate otherwise: a message exposes a time of day, and only some
// messages carry a date)

/// Combine the local date of the read with `time_raw`. If the result is in the
/// future relative to the read, the message is assumed to be from the previous
/// day. THIS IS APPROXIMATE — messages older than ~24h, or read around
/// midnight, can be dated incorrectly. When the read carries a per-message
/// date, `sent_at_with_date` is exact instead.
pub fn derive_sent_at(time_raw: &str, reference: &ZonedDateTime) -> ZonedDateTime {
    let Some(candidate) = on_date(reference.date(), time_raw, reference) else {
        return reference.clone();
    };
    if candidate > *reference {
        // Rebuild the displayed time on the previous date. Shifting a
        // candidate already adjusted through a DST gap would change it.
        reference
            .date()
            .yesterday()
            .ok()
            .and_then(|date| on_date(date, time_raw, reference))
            .unwrap_or_else(|| reference.clone())
    } else {
        candidate
    }
}

fn on_date(date: Date, time_raw: &str, reference: &ZonedDateTime) -> Option<ZonedDateTime> {
    // parse_time_raw already checks the hour and minute ranges.
    let (hour, minute) = parse_time_raw(time_raw)?;
    reference
        .time_zone()
        .to_zoned_datetime(date.at(hour as i8, minute as i8, 0, 0))
        .ok()
}

/// Derive sent_at from a per-message date and time_raw, when available.
/// When the read carries a date (YYYY-MM-DD), this produces an exact sent_at.
/// If date is missing or unparseable, falls back to derive_sent_at.
pub fn sent_at_with_date(
    date: &Option<String>,
    time_raw: &str,
    reference: &ZonedDateTime,
) -> ZonedDateTime {
    dated_time(date.as_deref(), time_raw, reference)
        .unwrap_or_else(|| derive_sent_at(time_raw, reference))
}

fn dated_time(
    date: Option<&str>,
    time_raw: &str,
    reference: &ZonedDateTime,
) -> Option<ZonedDateTime> {
    let date = Date::strptime("%Y-%m-%d", date?).ok()?;
    on_date(date, time_raw, reference)
}

// ---------------------------------------------------------------------------
// kakao-msg/v1 envelope

pub const ENVELOPE_SCHEMA: &str = "kakao-msg/v1";

#[derive(Debug, Clone, Serialize)]
pub struct Attachment {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageBody {
    pub id: String,
    pub chat: String,
    pub room_slug: String,
    pub sender: String,
    pub is_me: bool,
    pub text: String,
    pub sent_at: String,
    /// True when `sent_at` was inferred from the read time rather than read
    /// from the message (no usable per-message date in the read). Consumers
    /// must not treat an estimated sent_at as observed evidence.
    pub sent_at_estimated: bool,
    pub captured_at: String,
    pub engine: String,
    pub attachments: Vec<Attachment>,
    /// True when `text` is a long message's 500-character preview because
    /// the driver's `expand` failed or was refused; left out
    /// otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Envelope {
    pub schema: String,
    pub provider: String,
    pub kind: String,
    pub message: MessageBody,
}

/// Canonical `HH:MM` (24h) form of a message's `time_raw`, used only as a
/// hash input. Falls back to the trimmed raw string when the time is
/// unparseable.
pub fn canonical_time_key(raw: &str) -> String {
    match parse_time_raw(raw) {
        Some((hour, minute)) => format!("{hour:02}:{minute:02}"),
        None => raw.trim().to_string(),
    }
}

/// Keep the published input unless a pipe can shift the sender/text boundary.
pub fn message_hash(chat: &str, time_key: &str, sender: &str, text: &str) -> String {
    if !needs_framing(sender, text) {
        return legacy_message_hash(chat, time_key, sender, text);
    }
    let mut hasher = Sha256::new();
    // A leading 0xff cannot occur in the older UTF-8 input.
    hasher.update([u8::MAX]);
    for field in [chat, time_key, sender, text] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

pub(crate) fn needs_framing(sender: &str, text: &str) -> bool {
    sender.contains('|') || text.contains('|')
}

pub(crate) fn legacy_message_hash(chat: &str, time_key: &str, sender: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(chat.as_bytes());
    hasher.update(b"|");
    hasher.update(time_key.as_bytes());
    hasher.update(b"|");
    hasher.update(sender.as_bytes());
    hasher.update(b"|");
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Normalize a sender/text before it enters the hash (and the envelope):
/// trim, collapse whitespace runs, strip zero-width characters, and fold to
/// Unicode NFC. The AX tree has been observed to render the same message with
/// byte-level differences across reads (NFD hangul, trailing spaces,
/// zero-width joiners), and any such drift mints a new message id every
/// cycle.
pub fn normalize_hash_input(input: &str) -> String {
    let stripped: String = input
        .chars()
        .filter(|c| !matches!(*c, '\u{200b}'..='\u{200d}' | '\u{feff}'))
        .collect();
    stripped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .nfc()
        .collect()
}

/// Attachment placeholders from the reader's flags. The n-th `file`
/// attachment is named after the n-th entry of `attachment_names` when the
/// reader saw one; every other `name`, and every `path`, is null. The
/// file is not saved yet at read time, and its manifest line points back at
/// this envelope by `message_id` instead.
pub fn attachments_for(raw: &RawMessage) -> Vec<Attachment> {
    let mut out = Vec::new();
    if raw.has_image {
        for _ in 0..raw.image_count.max(1) {
            out.push(Attachment {
                kind: "photo".to_string(),
                name: None,
                path: None,
            });
        }
    }
    if raw.has_attachment || raw.attachment_count > 0 {
        for n in 0..raw.attachment_count.max(1) as usize {
            out.push(Attachment {
                kind: "file".to_string(),
                name: raw.attachment_names.get(n).cloned(),
                path: None,
            });
        }
    }
    out
}

impl RawMessage {
    pub(crate) fn is_photo_only(&self) -> bool {
        self.has_image && self.body.is_empty() && !self.has_attachment
    }
}

/// Keep empty photos separate from empty files and group equal-size runs
/// the same way for both occurrence counting and the final hash.
pub(crate) fn identity_time_key(raw: &RawMessage, sent: Option<&str>) -> String {
    let minute = sent.map_or_else(|| canonical_time_key(&raw.time_raw), |s| s[..16].to_owned());
    if raw.is_photo_only() {
        format!("photo:{}:{minute}", raw.image_count.max(1))
    } else {
        minute
    }
}

pub(crate) fn numbered_time(mut time: String, occurrence: u32) -> String {
    if occurrence > 1 {
        time.push_str(&format!("#{occurrence}"));
    }
    time
}

pub(crate) fn identity_hash(chat: &str, raw: &RawMessage, time: String, occurrence: u32) -> String {
    message_hash(
        chat,
        &numbered_time(time, occurrence),
        &normalize_hash_input(&raw.author),
        &normalize_hash_input(&raw.body),
    )
}

/// Build the `kakao-msg/v1` envelope for one raw message.
///
/// `sent_at` is exact when the read carries a per-message date; approximate
/// otherwise (derived from the local date of the read with the message's
/// time of day).
///
/// `occurrence` counts equal minute, sender and body from one. Dated
/// messages use the whole read and include the date. Estimates retain
/// the window-relative occurrence and time-of-day id.
///
/// `engine` is the reader that produced `raw` (`ReadOutput::engine`): it is
/// recorded in the envelope and is not part of the id, so the same message
/// read by either engine keeps one id.
pub fn build_envelope(
    chat: &str,
    room_slug: &str,
    raw: &RawMessage,
    reference: &ZonedDateTime,
    occurrence: u32,
    engine: &str,
) -> Envelope {
    let dated = dated_time(raw.date.as_deref(), &raw.time_raw, reference);
    let sent_at_estimated = dated.is_none();
    let sent_at = fmt_time(&dated.unwrap_or_else(|| derive_sent_at(&raw.time_raw, reference)));
    let captured_at =
        fmt_time(&jiff::Timestamp::now().to_zoned_datetime(reference.time_zone().clone()));
    let time_key = identity_time_key(raw, (!sent_at_estimated).then_some(&sent_at));
    let hash = identity_hash(chat, raw, time_key, occurrence);
    Envelope {
        schema: ENVELOPE_SCHEMA.to_string(),
        provider: "kakao".to_string(),
        kind: "message".to_string(),
        message: MessageBody {
            id: format!("sha256:{hash}"),
            chat: chat.to_string(),
            room_slug: room_slug.to_string(),
            sender: raw.author.clone(),
            is_me: normalize_hash_input(&raw.author) == SELF_AUTHOR,
            text: raw.body.clone(),
            sent_at,
            sent_at_estimated,
            captured_at,
            engine: engine.to_string(),
            attachments: attachments_for(raw),
            text_truncated: false,
        },
    }
}

/// First 8 hex chars of the envelope hash, used in the envelope filename.
pub fn hash8(envelope: &Envelope) -> &str {
    id_prefix(&envelope.message.id)
}

pub(crate) fn id_prefix(id: &str) -> &str {
    id.strip_prefix("sha256:")
        .unwrap_or(id)
        .get(..8)
        .unwrap_or("00000000")
}

// ---------------------------------------------------------------------------
// Client

pub struct KakaoClient {
    /// The native driver. Required: there is no other
    /// reader, so `resolve` fails without one.
    driver: PathBuf,
    timezone: jiff::tz::TimeZone,
    /// Delay before the stale-dump retry re-`open`s the room: long enough
    /// for KakaoTalk to re-render its virtualized table, short enough to
    /// stay well inside the per-room budget. The poller's tests zero it.
    pub(crate) stale_retry_delay: Duration,
    /// `DRIVER_OPEN_TIMEOUT`, shortened by the tests.
    open_timeout: Duration,
    /// The last `read_native`'s opens' whole-list scan time (`read_scan_ms`).
    /// Atomic only so a client stays `Sync`: reads are one at a time (the
    /// poller's cycle and the UI's operations hold `WORKFLOW`).
    read_scan_ms: AtomicU64,
    /// The last `read_native`'s stale dumps, as structural copies
    /// (`take_stale_dumps`).
    stale_dumps: std::sync::Mutex<Vec<serde_json::Value>>,
    /// The last `read_native`'s dumps' waits (`read_waits`).
    read_waits: std::sync::Mutex<Vec<crate::native::DumpWait>>,
}

impl KakaoClient {
    /// A client over the driver at `driver` (the tests stand up a fake one).
    pub fn new(driver: PathBuf) -> Self {
        Self {
            driver,
            timezone: jiff::tz::TimeZone::system(),
            stale_retry_delay: STALE_RETRY_DELAY,
            open_timeout: DRIVER_OPEN_TIMEOUT,
            read_scan_ms: AtomicU64::new(0),
            stale_dumps: std::sync::Mutex::new(Vec::new()),
            read_waits: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The last `read_native`'s dumps' waits for the rendered transcript,
    /// in order, each kept as soon as it parsed: a read that fails
    /// later (a still-stale dump, a failed retry) still has them.
    pub fn read_waits(&self) -> Vec<crate::native::DumpWait> {
        self.read_waits
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// Milliseconds the last `read_native`'s opens spent in whole chat-list
    /// passes: every open's, a successful one's from its reply and a
    /// refused or failed one's from its message, so a read that fails after
    /// them (a `read` failure, a malformed or still-stale dump, a refused
    /// stale-retry re-open) still counts the opens before. An open cut off
    /// at its bound names no scan: its wall time counts, an upper bound.
    pub fn read_scan_ms(&self) -> u64 {
        self.read_scan_ms.load(Ordering::Relaxed)
    }

    /// The last `read_native`'s stale dumps as redacted structural copies
    /// (`ReadDump::structure`): the first dump of a stale retry, and
    /// the retry's when it was stale too; empty otherwise. Taken here, so
    /// the caller that owns the state dir saves them, whether the read
    /// recovered or failed.
    pub fn take_stale_dumps(&self) -> Vec<serde_json::Value> {
        std::mem::take(
            &mut *self
                .stale_dumps
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
        )
    }

    /// The installed driver, or the error that blocks the cycle (without
    /// consuming the daily run) until one is installed.
    pub fn resolve(config: &Config) -> Result<Self, KakaoError> {
        crate::files::driver_path()
            .map(|driver| Self {
                timezone: config.time_zone(),
                ..Self::new(driver)
            })
            .ok_or_else(|| KakaoError::MissingBinary(format!("{ENGINE_NATIVE} not installed")))
    }

    pub fn driver(&self) -> &Path {
        &self.driver
    }

    /// Only a successful inspection can report a tab. Never propagate
    /// driver output, including the labels returned by older drivers.
    pub(crate) fn tab(&self) -> Result<DriverTab, TabReadError> {
        let raw = crate::files::run_driver(&self.driver, &["tab"], DRIVER_TAB_TIMEOUT)
            .map_err(|_| TabReadError::Failed)?;
        // Serde also decodes structs from positional arrays.
        if !raw.starts_with('{') {
            return Err(TabReadError::InvalidReply);
        }
        match serde_json::from_str::<DriverTabReply>(&raw).map(|reply| reply.tab) {
            Ok("chats") => Ok(DriverTab::Chats),
            Ok("open_chat") => Ok(DriverTab::OpenChat),
            Ok("other") => Ok(DriverTab::Other),
            Ok("unknown") => Ok(DriverTab::Unknown),
            _ => Err(TabReadError::InvalidReply),
        }
    }

    /// One `agent-kakao-driver chats` pass over the main window's chat list,
    /// extracted into a [`crate::rooms::JoinedScan`] with `last_activity`
    /// included. One snapshot needs no cross-pass
    /// alignment work. Also the cycle-start pass that marks ambiguous rooms.
    pub fn chats_native(&self) -> Result<crate::rooms::JoinedScan, String> {
        self.chats_native_at(
            jiff::Timestamp::now()
                .to_zoned_datetime(self.timezone.clone())
                .date(),
        )
    }

    pub(crate) fn chats_native_at(&self, today: Date) -> Result<crate::rooms::JoinedScan, String> {
        let limit = CHATS_LIMIT.to_string();
        let raw = crate::files::run_driver(
            &self.driver,
            &["chats", "--limit", &limit],
            DRIVER_READ_TIMEOUT,
        )?;
        let dump = crate::native::parse_chats_dump(&raw).map_err(|error| error.to_string())?;
        crate::native::extract_chats(&dump, today)
    }

    /// Read a room: `agent-kakao-driver open <chat>` to bring the room's
    /// window up, then `read` to dump its transcript, extracted into a
    /// `ReadOutput`. `keep_window` leaves the window open for
    /// the file-capture pass.
    ///
    /// KakaoTalk's virtualized AX table intermittently serves a stale table
    /// right after `open`: rows lack their AXTextArea and extraction drops
    /// nearly every message the room holds. A read that comes back stale is
    /// retried after a short delay; the retry re-`open`s so KakaoTalk
    /// re-renders the table.
    /// `kind` makes `open` tell the room apart from a same-titled room
    /// of the other kind.
    pub fn read_native(
        &self,
        chat: &str,
        limit: u32,
        keep_window: bool,
        kind: Option<RoomKind>,
    ) -> Result<ReadOutput, KakaoError> {
        self.read_native_with_structure(
            chat,
            limit,
            keep_window,
            kind,
            None,
            jiff::Timestamp::now()
                .to_zoned_datetime(self.timezone.clone())
                .date(),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_native_with_structure(
        &self,
        chat: &str,
        limit: u32,
        keep_window: bool,
        kind: Option<RoomKind>,
        structure: Option<&mut serde_json::Value>,
        today: Date,
        pin_photos: bool,
    ) -> Result<ReadOutput, KakaoError> {
        // Every open below adds its scan time (`read_scan_ms`), every
        // dump its wait (`read_waits`).
        self.read_scan_ms.store(0, Ordering::Relaxed);
        self.take_stale_dumps();
        let waits = || {
            self.read_waits
                .lock()
                .unwrap_or_else(|err| err.into_inner())
        };
        waits().clear();
        let open = |chat: &str| -> Result<OpenReply, KakaoError> {
            let mut open_args = vec!["open", chat];
            if let Some(kind) = kind {
                open_args.extend(["--kind", kind.as_str()]);
            }
            let add_scan = |ms: u64| {
                self.read_scan_ms.fetch_add(ms, Ordering::Relaxed);
            };
            let started = std::time::Instant::now();
            let reply = run_driver(&self.driver, &open_args, self.open_timeout).map_err(|err| {
                match err {
                    // Cut off at the bound, `open` may already have selected
                    // a row or posted Return: final, like a refusal. It never
                    // named its scan, so its wall time counts instead, an
                    // upper bound of the scan.
                    KakaoError::Failed(detail) if detail.contains(crate::files::DRIVER_TIMEOUT) => {
                        add_scan(started.elapsed().as_millis() as u64);
                        KakaoError::Refused(detail)
                    }
                    other => other,
                }
            });
            let reply = reply.inspect_err(|err| add_scan(scan_ms_in(&err.to_string())))?;
            let opened: OpenReply = serde_json::from_str(reply.trim()).unwrap_or_default();
            add_scan(opened.scan_ms.unwrap_or_default());
            // An older driver ignores `--kind` and opens by title
            // alone: without the kind echoed back, the window may be the
            // same-titled room of the other kind. Final.
            if let Some(kind) = kind {
                if opened.kind.as_deref() != Some(kind.as_str()) {
                    return Err(KakaoError::Refused(format!(
                        "{ENGINE_NATIVE} open: reply kind {:?} is not the configured {:?}",
                        opened.kind,
                        kind.as_str()
                    )));
                }
            }
            Ok(opened)
        };
        let mut opened = open(chat)?;
        let limit_arg = limit.to_string();
        let mut args = vec!["read", chat, "--limit", &limit_arg];
        if keep_window {
            args.push("--keep-window");
        }
        if pin_photos {
            args.push("--pin-photos");
        }
        let mut raw = run_driver(&self.driver, &args, DRIVER_READ_TIMEOUT)?;
        let mut dump = crate::native::parse_dump(&raw).map_err(KakaoError::Parse)?;
        waits().push(dump.wait());
        let mut stale_retry: Option<String> = None;
        if crate::native::is_stale_dump(&dump) {
            // Numbers only: both dumps' counts and both opens' scan
            // time, the second being what the retry costs.
            let first = format!(
                "{}, after open scan {} ms",
                dump.readiness(),
                opened.scan_ms.unwrap_or_default()
            );
            let keep = |dump: &crate::native::ReadDump, which: &str| {
                self.stale_dumps
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .push(dump.structure(which));
            };
            keep(&dump, "first");
            // A retry that fails names the first dump's counts too, so every
            // stale-retry attempt shows as `stale dump (` in the log.
            let failed_retry = |err: KakaoError| {
                err.with_context(&format!("stale dump ({first}); retry failed: "))
            };
            thread::sleep(self.stale_retry_delay);
            let again = open(chat).map_err(failed_retry)?;
            let reopen_scan = again.scan_ms.unwrap_or_default();
            // Both opens count: the larger rescan count and the pass time
            // summed, both opens' passes in order; the rest is the
            // retry's.
            opened = OpenReply {
                rescans: opened.rescans.max(again.rescans),
                scan_ms: match (opened.scan_ms, again.scan_ms) {
                    (Some(first), Some(second)) => Some(first + second),
                    (first, second) => first.or(second),
                },
                passes_ms: [opened.passes_ms, again.passes_ms].concat(),
                activation_ms: opened.activation_ms.max(again.activation_ms),
                ..again
            };
            raw = run_driver(&self.driver, &args, DRIVER_READ_TIMEOUT).map_err(failed_retry)?;
            dump = crate::native::parse_dump(&raw)
                .map_err(KakaoError::Parse)
                .map_err(failed_retry)?;
            waits().push(dump.wait());
            let retry = format!(
                "stale dump ({first}); retried once: re-open scan {reopen_scan} ms, retry dump {}",
                dump.readiness()
            );
            if crate::native::is_stale_dump(&dump) {
                keep(&dump, "retry");
                return Err(KakaoError::Failed(format!(
                    "native read {chat}: dump still stale after retry: {retry}"
                )));
            }
            stale_retry = Some(retry);
        }
        // Keep one row beyond even a photo-filled window at any limit.
        // Dated rows above the window are eligible for filing too.
        let output_limit = crate::config::MAX_READ_LIMIT + 1;
        let mut output = match structure {
            Some(copy) => crate::native::extract_traced_at(&dump, output_limit, today, copy),
            None => crate::native::extract_at(&dump, output_limit, today),
        };
        output.stale_retry = stale_retry;
        output.open_strategy = opened.strategy;
        output.open_unreadable_rows = opened.unreadable_rows;
        output.open_rescans = opened.rescans;
        output.open_scan_ms = opened.scan_ms;
        output.open_passes_ms = opened.passes_ms;
        output.open_list_rows = opened.list_rows;
        output.open_activation_ms = opened.activation_ms;
        Ok(output)
    }

    /// A long message's whole text, and the milliseconds its dialog took to
    /// show, through the driver's `expand`:
    /// `row`, `rows_sha256` and `preview` come from the last `read` of
    /// `chat` with `limit`, whose window is still open. Only hashes go in
    /// the driver's arguments, never message text. Any failure is final for
    /// the message: never retried this cycle. It is `DialogLeftOpen` unless
    /// it is certain no window was left open (`expand_failure`).
    pub fn expand(
        &self,
        chat: &str,
        row: usize,
        limit: u32,
        rows_sha256: &str,
        preview: &str,
    ) -> Result<(String, u64), KakaoError> {
        let (row, limit) = (row.to_string(), limit.to_string());
        let hash: String = Sha256::digest(preview.nfc().collect::<String>().as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let args = [
            "expand",
            chat,
            "--index",
            &row,
            "--limit",
            &limit,
            "--rows-sha256",
            rows_sha256,
            "--preview-sha256",
            &hash,
        ];
        let reply = crate::files::run_driver(&self.driver, &args, DRIVER_EXPAND_TIMEOUT)
            .map_err(|err| expand_failure(&err))?;
        #[derive(Deserialize)]
        struct ExpandReply {
            text: Option<String>,
            #[serde(default)]
            dialog_ms: u64,
        }
        match serde_json::from_str::<ExpandReply>(reply.trim()) {
            Ok(ExpandReply {
                text: Some(text),
                dialog_ms,
            }) if !text.is_empty() => Ok((text, dialog_ms)),
            _ => Err(expand_failure(&format!(
                "{ENGINE_NATIVE} expand: no text in its reply ({} bytes)",
                reply.len()
            ))),
        }
    }

    /// Text through the driver's `send`, the text on its stdin, with
    /// `--kind` when the room has one: the driver opens the room with
    /// `open`'s checks and succeeds only on the new row. Any failure is
    /// final: never retried, since a send cut off after its press may still
    /// have gone out.
    pub fn send(&self, chat: &str, text: &str, kind: Option<RoomKind>) -> Result<(), KakaoError> {
        let mut args = vec!["send", chat];
        if let Some(kind) = kind {
            args.extend(["--kind", kind.as_str()]);
        }
        let reply = run_driver_with_input(
            &self.driver,
            &args,
            Some(text.as_bytes()),
            DRIVER_SEND_TIMEOUT,
        )?;
        #[derive(Deserialize)]
        struct SendReply {
            #[serde(default)]
            sent: bool,
        }
        match serde_json::from_str::<SendReply>(reply.trim()) {
            Ok(SendReply { sent: true }) => Ok(()),
            _ => Err(KakaoError::Failed(format!(
                "{ENGINE_NATIVE} send: no confirmation in {reply:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::kst;

    const NATIVE_DUMP: &str = include_str!("../fixtures/native/one-to-one-en.json");

    fn kst_datetime(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> ZonedDateTime {
        jiff::civil::date(y, mo, d)
            .at(h, mi, 0, 0)
            .to_zoned_datetime(kst())
            .unwrap()
    }

    #[test]
    fn time_raw_parses_24h_and_12h() {
        assert_eq!(parse_time_raw("2:27"), Some((2, 27)));
        assert_eq!(parse_time_raw("14:05"), Some((14, 5)));
        assert_eq!(parse_time_raw("2:27 PM"), Some((14, 27)));
        assert_eq!(parse_time_raw("12:00 AM"), Some((0, 0)));
        assert_eq!(parse_time_raw("12:30 PM"), Some((12, 30)));
        assert_eq!(parse_time_raw("garbage"), None);
        assert_eq!(parse_time_raw("25:00"), None);
    }

    #[test]
    fn time_raw_parses_korean_ampm() {
        // Korean UI renders both "오후 1:59" and "1:59 오후"; both must parse,
        // otherwise the raw string entered the hash and capture-day sent_at.
        assert_eq!(parse_time_raw("오전 1:59"), Some((1, 59)));
        assert_eq!(parse_time_raw("오후 1:59"), Some((13, 59)));
        assert_eq!(parse_time_raw("1:59 오전"), Some((1, 59)));
        assert_eq!(parse_time_raw("1:59 오후"), Some((13, 59)));
        assert_eq!(parse_time_raw("오후 12:00"), Some((12, 0)));
        assert_eq!(parse_time_raw("오전 12:00"), Some((0, 0)));
        assert_eq!(parse_time_raw("오후 12:30"), Some((12, 30)));
        assert_eq!(parse_time_raw("오후 garbage"), None);
    }

    #[test]
    fn sent_at_uses_read_date_when_time_is_in_the_past() {
        // A 3:35 message is in the future relative to a 00:41 read, so it
        // must roll to the previous day.
        let reference = kst_datetime(2026, 7, 30, 0, 41);
        let sent = derive_sent_at("3:35", &reference);
        assert_eq!((sent.day(), sent.hour(), sent.minute()), (29, 3, 35));
    }

    #[test]
    fn sent_at_stays_today_when_time_is_before_the_read() {
        let reference = kst_datetime(2026, 7, 30, 15, 0);
        let sent = derive_sent_at("10:46", &reference);
        assert_eq!((sent.day(), sent.hour(), sent.minute()), (30, 10, 46));
    }

    #[test]
    fn sent_at_falls_back_to_reference_for_unparseable_time() {
        let reference = kst_datetime(2026, 7, 30, 15, 0);
        assert_eq!(derive_sent_at("??", &reference), reference);
    }

    #[test]
    fn envelope_matches_kakao_msg_v1_schema() {
        let raw = RawMessage {
            author: "테스터C".to_string(),
            body: "산책로 사진".to_string(),
            time_raw: "2:27".to_string(),
            has_image: true,
            image_count: 1,
            ..Default::default()
        };
        let reference = kst_datetime(2026, 7, 30, 0, 41);
        let envelope = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        let json = serde_json::to_value(&envelope).unwrap();

        assert_eq!(json["schema"], "kakao-msg/v1");
        assert_eq!(json["provider"], "kakao");
        assert_eq!(json["kind"], "message");
        let msg = &json["message"];
        assert!(msg["id"].as_str().unwrap().starts_with("sha256:"));
        assert_eq!(msg["chat"], "Garden Club");
        assert_eq!(msg["room_slug"], "garden-club");
        assert_eq!(msg["sender"], "테스터C");
        assert_eq!(msg["is_me"], false);
        assert_eq!(msg["engine"], "agent-kakao-driver");
        assert!(msg["sent_at"].as_str().unwrap().ends_with("+09:00"));
        assert!(msg["captured_at"].as_str().unwrap().ends_with("+09:00"));
        let attachments = msg["attachments"].as_array().unwrap();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0]["type"], "photo");
        assert!(attachments[0]["name"].is_null());
        assert!(attachments[0]["path"].is_null());
        // Exact key set — no drift from the contract.
        let mut keys: Vec<&str> = msg
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "attachments",
                "captured_at",
                "chat",
                "engine",
                "id",
                "is_me",
                "room_slug",
                "sender",
                "sent_at",
                "sent_at_estimated",
                "text"
            ]
        );
    }

    #[test]
    fn self_authored_message_is_marked_is_me() {
        let raw = RawMessage {
            author: SELF_AUTHOR.to_string(),
            body: "hello".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let reference = kst_datetime(2026, 7, 30, 15, 0);
        let envelope = build_envelope(
            "Notes to Self",
            "notes-to-self",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        assert!(envelope.message.is_me);
    }

    /// The envelopes the removed kmsg reader wrote carry
    /// `engine: "kmsg"`. Building one must keep working so repair tooling
    /// and the readers of those historical bus files agree on the value;
    /// nothing writes it any more.
    #[test]
    fn the_historical_kmsg_engine_value_still_builds_an_envelope() {
        let raw = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let reference = kst_datetime(2026, 10, 3, 15, 0);
        let envelope = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_KMSG,
        );
        assert_eq!(envelope.message.engine, "kmsg");
        assert!(envelope.message.id.starts_with("sha256:"));
    }

    #[test]
    fn attachment_placeholders_cover_photos_and_files() {
        let raw = RawMessage {
            has_image: true,
            image_count: 2,
            has_attachment: true,
            attachment_count: 1,
            ..Default::default()
        };
        let attachments = attachments_for(&raw);
        assert_eq!(attachments.len(), 3);
        assert_eq!(attachments.iter().filter(|a| a.kind == "photo").count(), 2);
        assert_eq!(attachments.iter().filter(|a| a.kind == "file").count(), 1);
    }

    #[test]
    fn error_classification() {
        assert!(matches!(
            classify_output("Error: FOCUS_FAIL could not focus KakaoTalk").unwrap(),
            KakaoError::FocusFail(_)
        ));
        assert!(matches!(
            classify_output("KakaoTalk is not running").unwrap(),
            KakaoError::NotRunning(_)
        ));
        assert!(classify_output("some other failure").is_none());
    }

    #[test]
    fn korean_text_round_trips_through_envelope_json() {
        let raw = RawMessage {
            author: "소식봇".to_string(),
            body: "김가온님, 산책 시간표를 다시 봐 주세요.".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let reference = kst_datetime(2026, 7, 30, 15, 0);
        let envelope = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        let json = serde_json::to_string(&envelope).unwrap();
        let back: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(back["message"]["text"].as_str().unwrap(), raw.body);
        assert_eq!(back["message"]["sender"], "소식봇");
    }

    #[test]
    fn pipe_free_hashes_keep_the_published_encoding() {
        for (minute, sender, text, expected) in [
            (
                "09:25",
                "A",
                "B",
                "2eb212d1a76f11739677b25dee9dc5e1dab91f9d591729c8ffd731e5d31198d8",
            ),
            (
                "2026-09-11T09:25",
                "A",
                "B",
                "45c5fc18b1dc09296562f226b9ca745cd1968b135d1f79e00b42c79f4f72df91",
            ),
            (
                "photo:2:09:25#2",
                "A",
                "",
                "2d7fc61c00b1b9352a96f9cff4d91fd254bd019940918a7aa8855ef1cf2a2dc0",
            ),
            (
                "09:25#2",
                "열매",
                "봄",
                "0e1822f75ccc3e2a974c0e67aa11a1af0efe8934142bd189e9b8ce20d670721c",
            ),
        ] {
            assert_eq!(message_hash("Orchard", minute, sender, text), expected);
        }
    }

    #[test]
    fn pipe_hashes_preserve_the_sender_boundary() {
        let hash = |sender, text| message_hash("Orchard", "2026-09-11T09:25", sender, text);
        assert_eq!(
            hash("A|B", "C"),
            "984299ecfd61fdda3834b7972e1dd5f51f1c262767637f9f182cf9042b45e752"
        );
        assert_eq!(
            hash("A", "B|C"),
            "3076f4b709a47904dbae9c05936bba68df68693f3ed181f7c14eb491cecc5e25"
        );
        assert_eq!(
            hash("열매", "봄|밤"),
            "6c8e6f63cd40c57b87598eac9f160a84d9c0f5ff413123d3ad68de0c1d094434"
        );
    }

    #[test]
    fn message_id_is_stable_across_read_dates() {
        let raw = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let reference1 = kst_datetime(2026, 8, 16, 3, 0);
        let reference2 = kst_datetime(2026, 8, 23, 3, 0);
        let envelope1 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference1,
            1,
            ENGINE_NATIVE,
        );
        let envelope2 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference2,
            1,
            ENGINE_NATIVE,
        );
        assert_eq!(envelope1.message.id, envelope2.message.id);
        assert_ne!(envelope1.message.sent_at, envelope2.message.sent_at);
    }

    #[test]
    fn message_id_changes_with_displayed_time() {
        let raw1 = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let mut raw2 = raw1.clone();
        raw2.time_raw = "2:28".to_string();
        let reference = kst_datetime(2026, 8, 16, 3, 0);
        let envelope1 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw1,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        let envelope2 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw2,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        assert_ne!(envelope1.message.id, envelope2.message.id);
    }

    #[test]
    fn occurrence_distinguishes_identical_messages_in_one_window() {
        let raw = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let reference = kst_datetime(2026, 8, 16, 3, 0);
        let single = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        let first = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        let second = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            2,
            ENGINE_NATIVE,
        );
        // occurrence == 1 leaves the id unchanged from before this parameter existed.
        assert_eq!(single.message.id, first.message.id);
        assert_ne!(first.message.id, second.message.id);
    }

    #[test]
    fn canonical_time_key_normalises_formats() {
        assert_eq!(canonical_time_key("2:27 PM"), "14:27");
        assert_eq!(canonical_time_key("14:27"), "14:27");
        assert_eq!(canonical_time_key("2:27"), "02:27");
        assert_eq!(canonical_time_key("not a time"), "not a time");
    }

    #[test]
    fn parse_time_raw_accepts_narrow_no_break_space() {
        assert_eq!(parse_time_raw("11:51\u{202f}AM"), Some((11, 51)));
    }

    #[test]
    fn strip_unread_prefix_keeps_only_the_time() {
        assert_eq!(strip_unread_prefix("1\n3:55\u{202f}PM"), "3:55\u{202f}PM");
        assert_eq!(strip_unread_prefix("12\n오후 3:55"), "오후 3:55");
        assert_eq!(strip_unread_prefix(" 2 \n 14:05 "), "14:05");
        // Anything else comes back unchanged.
        assert_eq!(strip_unread_prefix("3:55 PM"), "3:55 PM");
        assert_eq!(strip_unread_prefix("1\nhello"), "1\nhello");
        assert_eq!(strip_unread_prefix("a1\n3:55 PM"), "a1\n3:55 PM");
        assert_eq!(strip_unread_prefix("\n3:55 PM"), "\n3:55 PM");
        assert_eq!(strip_unread_prefix("1\n"), "1\n");
    }

    #[test]
    fn only_a_whole_comma_unread_label_gives_a_clock() {
        assert_eq!(strip_unread_prefix(" 3:55 PM, Unread 7 "), "3:55 PM");
        for text in [
            "3:55 PM, lunch",
            "3:55 PM, Unread",
            "3:55 PM, 7",
            "3:55 PM, unread 7",
            "3:55 PM, Unread 7 more",
            "3:55 PM, Unread  7",
            "3:55 PM, Unread ７",
            "3:55 PM,Unread 7",
            "3:55 PM , Unread 7",
            "3:55 PM,  Unread 7",
            "3:55 pm, Unread 7",
            "3:5, Unread 7",
            "24:00, Unread 7",
            "3:55:00, Unread 7",
            "PM 3:55, Unread 7",
            "Unread 7\n3:55 PM",
            " 3:55 PM ",
        ] {
            assert_eq!(strip_unread_prefix(text), text);
        }
    }

    #[test]
    fn is_unread_count_requires_ascii_digits_and_an_exact_optional_word() {
        assert!(is_unread_count(" Unread 84 "));
        for text in [
            "Unread",
            "unread 7",
            "Unread  7",
            "Unread ７",
            "Unread 7+",
            "Unread Kim",
            "Unread 7 more",
        ] {
            assert!(!is_unread_count(text), "{text:?}");
        }
        assert!(is_unread_count("1"));
        assert!(is_unread_count(" 12 "));
        for text in ["", " ", "300+", "1\n3:55 PM", "a1", "１", "Nari Cho"] {
            assert!(!is_unread_count(text), "{text:?}");
        }
    }

    #[test]
    fn sent_at_with_date_uses_provided_date() {
        // When the read carries a date, sent_at must use it with the time_raw.
        let raw = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "14:05".to_string(),
            date: Some("2026-08-13".to_string()),
            ..Default::default()
        };
        let reference = kst_datetime(2026, 9, 2, 3, 0); // Different date for the read
        let envelope = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        assert!(envelope.message.sent_at.starts_with("2026-08-13T14:05"));
    }

    #[test]
    fn sent_at_without_date_uses_derived_behavior() {
        // Without a date, sent_at falls back to the derived behavior (read's local date).
        let raw = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "14:05".to_string(),
            date: None,
            ..Default::default()
        };
        let reference = kst_datetime(2026, 9, 2, 3, 0);
        let envelope = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        // 14:05 is after 3:00, so the candidate (2026-09-02 14:05) is in the future;
        // it falls back to the previous day (2026-09-01 14:05)
        assert!(envelope.message.sent_at.starts_with("2026-09-01T14:05"));
    }

    #[test]
    fn sent_at_with_unparseable_date_falls_back_to_derived() {
        // An unparseable date should fall back to the derived behavior.
        let raw = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "14:05".to_string(),
            date: Some("13/08/2026".to_string()), // Invalid format
            ..Default::default()
        };
        let reference = kst_datetime(2026, 9, 2, 3, 0);
        let envelope = build_envelope(
            "Garden Club",
            "garden-club",
            &raw,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        // Should fall back to derived behavior: 14:05 is in the future, so previous day
        assert!(envelope.message.sent_at.starts_with("2026-09-01T14:05"));
    }

    #[test]
    fn dated_id_includes_the_observed_date() {
        let raw_without_date = RawMessage {
            author: "Alice".to_string(),
            body: "hello".to_string(),
            time_raw: "14:05".to_string(),
            date: None,
            ..Default::default()
        };
        let mut raw_with_date = raw_without_date.clone();
        raw_with_date.date = Some("2026-08-13".to_string());

        let reference = kst_datetime(2026, 9, 2, 3, 0);
        let envelope1 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw_without_date,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        let envelope2 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw_with_date,
            &reference,
            1,
            ENGINE_NATIVE,
        );

        // Freeze both bus identities independently of the time parser and
        // hash helper. Only an observed date enters the identity.
        assert_eq!(
            envelope1.message.id,
            "sha256:e0745934af9625a7ba191be0368e8d4fd79bd6fa2c836308efca5eca8a755a30"
        );
        assert_eq!(
            envelope2.message.id,
            "sha256:8a1a262f64c49647bcd280f7e5e9196de5fa1708c773f44d7e5b3a5789897cae"
        );
        assert!(envelope1.message.sent_at_estimated);
        assert!(!envelope2.message.sent_at_estimated);
        assert_eq!(envelope1.message.sent_at, "2026-09-01T14:05:00+09:00");
        assert_eq!(envelope2.message.sent_at, "2026-08-13T14:05:00+09:00");
    }

    #[test]
    fn message_id_is_stable_across_ax_rendering_drift() {
        // The same rendered message, with the byte-level drift the AX tree
        // produces across cycles: a Korean 오후 time, NFD hangul, trailing
        // whitespace, a zero-width space, and a double space. Every variant
        // must hash to the same id.
        let reference = kst_datetime(2026, 8, 16, 3, 0);
        let clean = RawMessage {
            author: "정나루".to_string(),
            body: "The message has been deleted.".to_string(),
            time_raw: "오후 1:59".to_string(),
            ..Default::default()
        };
        let dirty = RawMessage {
            author: "정나루 ".to_string(), // trailing space
            body: "The message has been deleted.\u{200b}".to_string(), // zero-width space
            time_raw: "오후 1:59".to_string(),
            ..Default::default()
        };
        // "정나루" decomposed (NFD): every syllable split into its jamo.
        let nfd: String = "정나루".nfd().collect();
        let nfd_raw = RawMessage {
            author: nfd,
            body: "The  message has been deleted.".to_string(), // double space
            time_raw: "1:59 오후".to_string(),                  // marker order flipped
            ..Default::default()
        };
        let ids: Vec<String> = [clean, dirty, nfd_raw]
            .iter()
            .map(|raw| {
                build_envelope("2031-2", "2031-2", raw, &reference, 1, ENGINE_NATIVE)
                    .message
                    .id
            })
            .collect();
        assert_eq!(ids[0], ids[1]);
        assert_eq!(ids[0], ids[2]);
    }

    #[test]
    fn envelope_keeps_raw_text_but_hashes_normalized() {
        // Two bodies that normalize identically (trailing zero-width space)
        // must hash to the same id, but each envelope's text must be the
        // verbatim raw body — multiline structure included.
        let reference = kst_datetime(2026, 8, 16, 3, 0);
        let raw1 = RawMessage {
            author: "Alice".to_string(),
            body: "line one\nline two".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let raw2 = RawMessage {
            author: "Alice".to_string(),
            body: "line one\nline two \u{200b}".to_string(),
            time_raw: "2:27".to_string(),
            ..Default::default()
        };
        let envelope1 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw1,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        let envelope2 = build_envelope(
            "Garden Club",
            "garden-club",
            &raw2,
            &reference,
            1,
            ENGINE_NATIVE,
        );
        assert_eq!(envelope1.message.id, envelope2.message.id);
        assert_eq!(envelope1.message.text, raw1.body);
        assert_eq!(envelope2.message.text, raw2.body);
        assert!(envelope1.message.text.contains('\n'));
    }

    #[test]
    fn sent_at_estimated_flag_tracks_observation() {
        let reference = kst_datetime(2026, 8, 16, 3, 0);
        let observed = build_envelope(
            "2031-2",
            "2031-2",
            &RawMessage {
                author: "Alice".to_string(),
                body: "hello".to_string(),
                time_raw: "오후 1:59".to_string(),
                date: Some("2026-08-13".to_string()),
                ..Default::default()
            },
            &reference,
            1,
            ENGINE_NATIVE,
        );
        assert!(!observed.message.sent_at_estimated);
        assert!(observed.message.sent_at.starts_with("2026-08-13T13:59"));

        // No date: estimated, and the time still parses to the right time of day.
        let estimated = build_envelope(
            "2031-2",
            "2031-2",
            &RawMessage {
                author: "Alice".to_string(),
                body: "hello".to_string(),
                time_raw: "오후 1:59".to_string(),
                ..Default::default()
            },
            &reference,
            1,
            ENGINE_NATIVE,
        );
        assert!(estimated.message.sent_at_estimated);
        // 오후 1:59 = 13:59; the read is at 03:00, so it rolls to the previous day.
        assert!(estimated.message.sent_at.starts_with("2026-08-15T13:59:00"));
    }

    // -----------------------------------------------------------------
    // The cycle-start probe

    #[test]
    fn a_missing_or_ungranted_driver_blocks_the_cycle() {
        // There is no other reader left to stand in, so both block.
        for (status, reason) in [
            (None, "agent-kakao-driver not installed"),
            (
                Some(Ok(DriverStatus {
                    granted: false,
                    ..Default::default()
                })),
                "agent-kakao-driver is not granted Accessibility",
            ),
        ] {
            let probe = kakao_probe(status.clone());
            assert_eq!(probe.ready, Some(false), "{status:?}");
            assert_eq!(probe.block.as_deref(), Some(reason), "{status:?}");
            assert_eq!(probe.detail, reason, "{status:?}");
        }
    }

    #[test]
    fn a_driver_without_a_status_command_and_null_fields_never_block() {
        let probe = kakao_probe(Some(Err(
            "agent-kakao-driver status: unknown command \"status\"; expected rows, press-save, close or check".to_string(),
        )));
        assert_eq!(probe.ready, None);
        assert!(probe.block.is_none());
        assert!(probe.detail.contains("has no status command"), "{probe:?}");

        let probe = kakao_probe(Some(Ok(DriverStatus {
            granted: true,
            running: Some(true),
            main_window: Some(false),
            ..Default::default()
        })));
        assert_eq!(probe.ready, None);
        assert!(probe.block.is_none());
        assert_eq!(probe.detail, "running, no main window");
    }

    // -----------------------------------------------------------------
    // The driver read path

    #[cfg(unix)]
    fn write_script(path: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
        path.to_path_buf()
    }

    /// A driver that answers `open`, prints the fixture dump for `read`, and
    /// records its argv one line per call.
    #[cfg(unix)]
    fn fake_driver(dir: &Path) -> PathBuf {
        let dump = dir.join("dump.json");
        std::fs::write(&dump, NATIVE_DUMP).unwrap();
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  open) printf '{{"ok":true,"title":"%s","opened":true}}\n' "$2" ;;
  read) cat "{dump}" ;;
  *) echo 'unknown driver command' >&2; exit 2 ;;
esac
"#,
            dump = dump.display()
        );
        write_script(&dir.join("agent-kakao-driver"), &body)
    }

    /// A driver whose `open` fails the way a window that never appears does.
    #[cfg(unix)]
    fn failing_driver(dir: &Path) -> PathBuf {
        write_script(
            &dir.join("agent-kakao-driver"),
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.args\"\n\
             printf '{\"error\":\"[WINDOW_NOT_READY] chat window for Exact Room did not open\"}\\n'\nexit 1\n",
        )
    }

    #[cfg(unix)]
    fn recorded_args(binary: &Path) -> Vec<String> {
        std::fs::read_to_string(binary.with_extension("args"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn tab_reads_only_the_four_structured_driver_states() {
        let temp = tempfile::tempdir().unwrap();
        let driver = write_script(
            &temp.path().join("agent-kakao-driver"),
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.args\"\ncat \"$0.reply\"\n",
        );
        let client = KakaoClient::new(driver.clone());
        let invalid = Err(TabReadError::InvalidReply);
        let replies = [
            (r#"{"tab":"chats"}"#, Ok(DriverTab::Chats)),
            (r#"{"tab":"open_chat"}"#, Ok(DriverTab::OpenChat)),
            (r#"{"tab":"other"}"#, Ok(DriverTab::Other)),
            (r#"{"tab":"unknown"}"#, Ok(DriverTab::Unknown)),
            (r#"{"tab":"chats","labels":["private"]}"#, invalid),
            (r#"{"labels":["Chats"]}"#, invalid),
            (r#"{"tab":{"chats":null}}"#, invalid),
            (r#"["chats"]"#, invalid),
            (r#"{"tab":"friends"}"#, invalid),
            ("{}", invalid),
        ];
        for (reply, expected) in replies {
            std::fs::write(driver.with_extension("reply"), reply).unwrap();
            assert_eq!(client.tab(), expected);
        }
        std::fs::remove_file(driver.with_extension("reply")).unwrap();
        assert_eq!(client.tab(), Err(TabReadError::Failed));
        assert_eq!(recorded_args(&driver), vec!["tab"; replies.len() + 1]);
    }

    /// `expand` passes the read's row, limit and rows fingerprint and
    /// the SHA-256 of the NFC preview (no message text in argv), and returns
    /// the whole text and the dialog time.
    #[cfg(unix)]
    #[test]
    fn expand_passes_the_reads_row_and_fingerprint_and_no_text() {
        let temp = tempfile::tempdir().unwrap();
        let driver = write_script(
            &temp.path().join("agent-kakao-driver"),
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\ncat \"$0.reply\"\ngrep -q '\"error\"' \"$0.reply\" && exit 1\nexit 0\n",
        );
        std::fs::write(
            driver.with_extension("reply"),
            r#"{"ok":true,"text":"공지 내용 전체","dialog_ms":412}"#,
        )
        .unwrap();
        let client = KakaoClient::new(driver.clone());
        let preview = "공지 내용…".nfd().collect::<String>();
        let rows = "ab".repeat(32);
        let full = client
            .expand("Sample Room", 7, 30, &rows, &preview)
            .unwrap();
        assert_eq!(full, ("공지 내용 전체".to_string(), 412));
        let args = recorded_args(&driver);
        assert_eq!(
            args,
            [
                "expand",
                "Sample Room",
                "--index",
                "7",
                "--limit",
                "30",
                "--rows-sha256",
                rows.as_str(),
                "--preview-sha256",
                // sha256 of the NFC "공지 내용…", as the driver's `sha256Hex`.
                "8ae1dbc8d3a4270abc479f3775cdbda00c93e8b1918f550e18e1ac2f584fcbed"
            ]
        );
        assert!(!args.iter().any(|arg| arg.contains("공지")), "{args:?}");
    }

    /// Only a refusal before input and a mismatch whose dialog was seen
    /// closed are certain; every other failure, the driver's own or not,
    /// is `DialogLeftOpen` and names the step to end the block.
    #[test]
    fn only_a_refusal_or_a_mismatch_leaves_no_window_open() {
        let step = "close any KakaoTalk window titled 'Window'";
        let table: &[(&str, &str)] = &[
            ("agent-kakao-driver expand: [REFUSED] the room's rows changed since the read ('Sample Room')", "refused"),
            ("agent-kakao-driver expand: [REFUSED] expand needs <room> --index N --limit N --rows-sha256 HEX --preview-sha256 HEX", "refused"),
            ("agent-kakao-driver expand: [EXPAND_MISMATCH] the dialog's text does not start with the preview; it was closed and nothing is returned ('Sample Room'); the relay files the preview", "failed"),
            ("agent-kakao-driver expand: [DIALOG_LEFT_OPEN] the long message's window (titled 'Window') was not seen gone within 1 s of pressing its close button ('Sample Room'): close any KakaoTalk window titled 'Window'; the relay blocks collection until no KakaoTalk dialog is open", "open"),
            ("agent-kakao-driver expand: [EXPAND_UNCERTAIN] the long message's window was not seen within 2 s of the press (a window read failed); nothing more was pressed, and a window may still open ('Sample Room'): close any KakaoTalk window titled 'Window'; the relay blocks collection until no KakaoTalk dialog is open", "open"),
            ("agent-kakao-driver expand: [TIMEOUT] no reply within 30s", "open"),
            ("agent-kakao-driver expand: No such file or directory (os error 2)", "open"),
            ("agent-kakao-driver expand: agent-kakao-driver exited with signal: 11 (SIGSEGV)", "open"),
            ("agent-kakao-driver expand: Fatal error: Index out of range", "open"),
            ("agent-kakao-driver expand: [NOT_FRONTMOST] KakaoTalk is not frontmost", "open"),
            ("agent-kakao-driver expand: [SOMETHING_NEW] x", "open"),
            ("agent-kakao-driver expand: no text in its reply (11 bytes)", "open"),
            // A tag inside a room title is not the driver's tag.
            ("agent-kakao-driver expand: no window ('[REFUSED] Room')", "open"),
        ];
        for (err, want) in table {
            let got = expand_failure(err);
            let kind = match &got {
                KakaoError::Refused(_) => "refused",
                KakaoError::Failed(_) => "failed",
                KakaoError::DialogLeftOpen(_) => "open",
                other => panic!("{err}: {other:?}"),
            };
            assert_eq!(kind, *want, "{err}");
            if kind == "open" {
                assert!(got.to_string().contains(step), "{got}");
                assert_eq!(got.to_string().matches(step).count(), 1, "{got}");
            }
        }
    }

    /// An `expand` reply that does not parse, or a driver that exits
    /// non-zero with nothing readable, blocks too.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_expand_reply_is_uncertain() {
        let temp = tempfile::tempdir().unwrap();
        let rows = "ab".repeat(32);
        for (n, script) in [
            "#!/bin/sh\nprintf 'garbage'\nexit 0\n",
            "#!/bin/sh\nprintf '{\"ok\":true}'\nexit 0\n",
            "#!/bin/sh\nprintf 'garbage'\nexit 3\n",
            "#!/bin/sh\nkill -SEGV $$\n",
        ]
        .into_iter()
        .enumerate()
        {
            let driver = write_script(&temp.path().join(format!("driver-{n}")), script);
            let err = KakaoClient::new(driver)
                .expand("Sample Room", 7, 30, &rows, "x…")
                .unwrap_err();
            assert!(
                matches!(err, KakaoError::DialogLeftOpen(_)),
                "{script}: {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_read_opens_then_reads_and_tags_engine() {
        let temp = tempfile::tempdir().unwrap();
        let driver = fake_driver(temp.path());
        let client = KakaoClient::new(driver.clone());

        let out = client.read_native("Sample Buddy", 30, false, None).unwrap();
        assert_eq!(out.chat, "Sample Buddy");
        assert_eq!(out.engine, ENGINE_NATIVE);
        // A driver that does not wait: one dump, its readiness unknown.
        let waits = client.read_waits();
        assert_eq!(waits.len(), 1);
        assert_eq!((waits[0].ready, waits[0].wait_ms), (None, 0));
        let plain: Vec<(&str, &str, &str)> = out
            .messages
            .iter()
            .map(|m| (m.author.as_str(), m.body.as_str(), m.time_raw.as_str()))
            .collect();
        assert_eq!(
            plain,
            vec![
                ("Sample Buddy", "Are we still on for tomorrow?", "6:52 PM"),
                ("(me)", "Yes, 10am works.", "6:55 PM"),
                ("Sample Buddy", "See you then.", "7:01 PM"),
            ]
        );

        // The file pass needs the window left open; nothing else does.
        client.read_native("Sample Buddy", 30, true, None).unwrap();
        assert_eq!(
            recorded_args(&driver),
            vec![
                "open Sample Buddy",
                "read Sample Buddy --limit 30",
                "open Sample Buddy",
                "read Sample Buddy --limit 30 --keep-window",
            ]
        );
    }

    /// A failed open is the room's error for the cycle — there is no
    /// second reader to stand in.
    #[cfg(unix)]
    #[test]
    fn an_open_failure_is_the_rooms_error_for_the_cycle() {
        let temp = tempfile::tempdir().unwrap();
        let driver = failing_driver(temp.path());
        let client = KakaoClient::new(driver.clone());

        let err = client
            .read_native("Exact Room", 30, false, None)
            .unwrap_err();
        assert!(err.to_string().contains("WINDOW_NOT_READY"), "{err}");
        // The driver never got as far as `read`.
        assert_eq!(recorded_args(&driver), vec!["open Exact Room"]);
    }

    /// A driver whose first `read` serves a stale dump — a single framed
    /// row, which counts as stale — and whose second `read` (after
    /// the guard retried) serves the healthy fixture.
    #[cfg(unix)]
    fn stale_then_healthy_driver(dir: &Path) -> PathBuf {
        let stale = dir.join("stale.json");
        std::fs::write(
            &stale,
            r#"{"chat":"Sample Buddy","transcript":{"x":24,"y":391,"w":760,"h":692},
               "rows":[{"index":0,"frame":{"x":24,"y":400,"w":760,"h":48},"items":[
                 {"role":"AXStaticText","value":"Sample Buddy","frame":{"x":80,"y":400,"w":100,"h":16}}]}],
               "viewport_rows":1,"viewport_readable":0,"ready":false,"ready_wait_ms":4000,"framed_rows":1,"populated_rows":1}"#,
        )
        .unwrap();
        let dump = dir.join("dump.json");
        std::fs::write(&dump, NATIVE_DUMP).unwrap();
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  open) printf '{{"ok":true,"title":"%s","opened":true}}\n' "$2" ;;
  read) if [ -f "{stale}.pending" ]; then rm "{stale}.pending"; cat "{stale}"; else cat "{dump}"; fi ;;
  *) echo 'unknown driver command' >&2; exit 2 ;;
esac
"#,
            stale = stale.display(),
            dump = dump.display()
        );
        write_script(&dir.join("agent-kakao-driver"), &body)
    }

    /// The stale-dump guard: the intermittent
    /// empty table right after `open` must be retried, not turned into a
    /// near-empty read.
    #[cfg(unix)]
    #[test]
    fn native_stale_dump_is_retried_once_and_then_recovered() {
        let temp = tempfile::tempdir().unwrap();
        let driver = stale_then_healthy_driver(temp.path());
        // Seed the marker the fake driver consumes on its first read.
        std::fs::write(temp.path().join("stale.json.pending"), "").unwrap();
        let client = KakaoClient::new(driver.clone());

        let mut structure = serde_json::Value::Null;
        let out = client
            .read_native_with_structure(
                "Sample Buddy",
                30,
                false,
                None,
                Some(&mut structure),
                crate::rooms::today_local(),
                false,
            )
            .unwrap();
        assert_eq!(structure["stale"], false);
        assert_eq!(client.take_stale_dumps()[0]["stale"], true);
        assert_eq!(out.engine, ENGINE_NATIVE);
        assert_eq!(out.messages.len(), 3);
        let reason = out.stale_retry.expect("the retry is carried");
        assert!(reason.contains("stale dump"), "{reason}");

        // open, stale read, re-open, healthy read.
        assert_eq!(
            recorded_args(&driver),
            vec![
                "open Sample Buddy",
                "read Sample Buddy --limit 30",
                "open Sample Buddy",
                "read Sample Buddy --limit 30",
            ]
        );
    }

    /// The stale-dump retry's second `open` does not
    /// erase the first's: the larger `rescans`, the summed `scan_ms`, and the
    /// strategy of the open the read used, as before; both opens' passes in
    /// order and the last list size. The retry's reason carries both
    /// reads' readiness and both opens' scan time, numbers only.
    #[cfg(unix)]
    #[test]
    fn a_stale_retry_keeps_both_opens_scan_figures() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        stale_then_healthy_driver(dir);
        std::fs::write(dir.join("stale.json.pending"), "").unwrap();
        let mut healthy: serde_json::Value = serde_json::from_str(NATIVE_DUMP).unwrap();
        let rows = healthy["rows"].as_array().unwrap().len();
        healthy["viewport_rows"] = 9.into();
        healthy["viewport_readable"] = 7.into();
        healthy["ready"] = true.into();
        healthy["ready_wait_ms"] = 250.into();
        healthy["framed_rows"] = rows.into();
        healthy["populated_rows"] = (rows - 1).into();
        std::fs::write(dir.join("dump.json"), healthy.to_string()).unwrap();
        std::fs::write(
            dir.join("open-1.json"),
            r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","rescans":1,"scan_ms":30000,"passes_ms":[14000,16000],"list_rows":1200}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("open-2.json"),
            r#"{"ok":true,"title":"Sample Buddy","opened":false,"strategy":"existing","rescans":0,"scan_ms":15000,"passes_ms":[15000],"list_rows":1144}"#,
        )
        .unwrap();
        // The first open is the one before the stale read takes the marker.
        let driver = write_script(
            &dir.join("agent-kakao-driver"),
            &format!(
                r#"#!/bin/sh
case "$1" in
  open) if [ -f "{d}/stale.json.pending" ]; then cat "{d}/open-1.json"; else cat "{d}/open-2.json"; fi ;;
  read) if [ -f "{d}/stale.json.pending" ]; then rm "{d}/stale.json.pending"; cat "{d}/stale.json"; else cat "{d}/dump.json"; fi ;;
esac
"#,
                d = dir.display()
            ),
        );
        let mut client = KakaoClient::new(driver);
        client.stale_retry_delay = Duration::ZERO;
        let out = client.read_native("Sample Buddy", 30, false, None).unwrap();
        assert_eq!(
            out.stale_retry.as_deref(),
            Some(
                format!(
                    "stale dump (1 rows, 0 of 1 viewport rows readable, framed 1, populated 1, dead 0, \
                     ready false, waited 4000 ms, after open scan 30000 ms); retried once: re-open scan 15000 ms, \
                     retry dump {rows} rows, 7 of 9 viewport rows readable, framed {rows}, populated {}, \
                     dead 0, ready true, waited 250 ms",
                    rows - 1
                )
                .as_str()
            )
        );
        assert_eq!(out.open_rescans, 1);
        assert_eq!(out.open_scan_ms, Some(45000));
        assert_eq!(client.read_scan_ms(), 45000);
        assert_eq!(out.open_passes_ms, vec![14000, 16000, 15000]);
        assert_eq!(out.open_list_rows, 1144);
        assert_eq!(out.open_strategy.as_deref(), Some("existing"));
        let copies = client.take_stale_dumps();
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0]["dump"], "first");
        assert_eq!(copies[0]["stale"], true);
        // Both dumps' waits, the stale one not rendered.
        let waits = client.read_waits();
        assert_eq!(
            waits
                .iter()
                .map(|wait| (wait.wait_ms, wait.ready))
                .collect::<Vec<_>>(),
            [(4000, Some(false)), (250, Some(true))]
        );
        assert_eq!(copies[0]["ready_wait_ms"], 4000);
    }

    /// A dump still stale after the retry fails as before, with the
    /// same numbers; the client still counts both opens' scan time.
    #[cfg(unix)]
    #[test]
    fn native_dump_still_stale_after_retry_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let stale_dir = tempfile::tempdir().unwrap();
        let stale = stale_dir.path().join("stale.json");
        std::fs::write(
            &stale,
            r#"{"chat":"Sample Buddy","transcript":{"x":24,"y":391,"w":760,"h":692},"rows":[],
               "viewport_rows":9,"viewport_readable":0,"ready":false,"ready_wait_ms":4000,"framed_rows":2,"populated_rows":1}"#,
        )
        .unwrap();
        let body = format!(
            r#"#!/bin/sh
case "$1" in
  open) printf '{{"ok":true,"title":"%s","opened":true,"scan_ms":19000}}\n' "$2" ;;
  read) cat "{}" ;;
  *) echo 'unknown driver command' >&2; exit 2 ;;
esac
"#,
            stale.display()
        );
        let driver = write_script(&temp.path().join("agent-kakao-driver"), &body);
        let mut client = KakaoClient::new(driver);
        client.stale_retry_delay = Duration::ZERO;

        let err = client
            .read_native("Sample Buddy", 30, false, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "dump still stale after retry: stale dump (0 rows, 0 of 9 viewport rows readable, \
                 framed 2, populated 1, dead 0, ready false, waited 4000 ms, after open scan 19000 ms); \
                 retried once: re-open scan 19000 ms, retry dump 0 rows, 0 of 9 viewport rows \
                 readable, framed 2, populated 1, dead 0, ready false, waited 4000 ms"
            ),
            "{err}"
        );
        assert_eq!(client.read_scan_ms(), 38000);
        // The error text is not where the scan is counted.
        assert_eq!(scan_ms_in(&err), 0);
        // Both dumps' waits survive the failed read.
        assert_eq!(
            client
                .read_waits()
                .iter()
                .map(|wait| (wait.wait_ms, wait.ready))
                .collect::<Vec<_>>(),
            [(4000, Some(false)), (4000, Some(false))]
        );
        // Both stale dumps are kept as structural copies.
        let copies = client.take_stale_dumps();
        assert_eq!(
            copies
                .iter()
                .map(|copy| copy["dump"].clone())
                .collect::<Vec<_>>(),
            ["first", "retry"]
        );
        assert!(client.take_stale_dumps().is_empty());
    }

    /// A `read` that fails after a successful open still counts that
    /// open's scan, and the next read starts again from 0.
    #[cfg(unix)]
    #[test]
    fn a_read_failure_keeps_the_scan_of_the_open_before_it() {
        let temp = tempfile::tempdir().unwrap();
        let driver = write_script(
            &temp.path().join("agent-kakao-driver"),
            r#"#!/bin/sh
case "$1" in
  open) printf '{"ok":true,"title":"%s","opened":true,"scan_ms":19000}\n' "$2" ;;
  read) printf '{"error":"[WINDOW_NOT_READY] no window titled %s"}\n' "$2"; exit 1 ;;
esac
"#,
        );
        let client = KakaoClient::new(driver);
        let err = client
            .read_native("Sample Buddy", 30, false, None)
            .unwrap_err();
        assert!(err.to_string().contains("WINDOW_NOT_READY"), "{err}");
        assert_eq!(client.read_scan_ms(), 19000);
        client
            .read_native("Sample Buddy", 30, false, None)
            .unwrap_err();
        assert_eq!(client.read_scan_ms(), 19000);
    }

    /// A stale retry whose re-open is refused counts the first open's
    /// scan from its reply plus the refusal's from its message.
    #[cfg(unix)]
    #[test]
    fn a_refused_stale_retry_reopen_keeps_both_scans() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        stale_then_healthy_driver(dir);
        std::fs::write(dir.join("stale.json.pending"), "").unwrap();
        std::fs::write(
            dir.join("open-1.json"),
            r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","scan_ms":30000}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("open-2.json"),
            r#"{"error":"[REFUSED] the chat-list row titled 'Sample Buddy' moved after a rescan; no time left for another pass (scan 15000 ms)"}"#,
        )
        .unwrap();
        let driver = write_script(
            &dir.join("agent-kakao-driver"),
            &format!(
                r#"#!/bin/sh
case "$1" in
  open) if [ -f "{d}/stale.json.pending" ]; then cat "{d}/open-1.json"; else cat "{d}/open-2.json"; exit 1; fi ;;
  read) rm -f "{d}/stale.json.pending"; cat "{d}/stale.json" ;;
esac
"#,
                d = dir.display()
            ),
        );
        let mut client = KakaoClient::new(driver);
        client.stale_retry_delay = Duration::ZERO;
        let err = client
            .read_native("Sample Buddy", 30, false, None)
            .unwrap_err();
        assert!(matches!(err, KakaoError::Refused(_)), "{err}");
        assert_eq!(client.read_scan_ms(), 45000);
        // The failed retry names the first dump's counts, and the
        // driver's tag still classifies it.
        assert!(
            err.to_string().contains(
                "stale dump (1 rows, 0 of 1 viewport rows readable, framed 1, populated 1, \
                 dead 0, ready false, waited 4000 ms, after open scan 30000 ms); \
                 retry failed: agent-kakao-driver open: [REFUSED]"
            ),
            "{err}"
        );
        assert_eq!(err.blocker_cause(), BlockerCause::RowMoved);
        assert_eq!(client.take_stale_dumps().len(), 1);
        // Only the first dump was made: its wait is the read's.
        assert_eq!(
            client.read_waits(),
            [crate::native::DumpWait {
                rows: 1,
                framed: 1,
                populated: 1,
                ready: Some(false),
                wait_ms: 4000,
                ..Default::default()
            }]
        );
    }

    /// A refused or failed open's scan time is the driver's own
    /// ending, `(...; scan N ms)` or `(scan N ms)`; a room title that
    /// carries the same words does not count.
    #[test]
    fn scan_ms_in_reads_the_scan_time_a_message_names() {
        for (detail, ms) in [
            (
                "[AMBIGUOUS] a window titled 'Sample Buddy' (direct) is open and another chat-list \
                 row shares the title (0 rows unreadable on the first pass; scan 21000 ms; \
                 2 rows titled; direct 1, group 1)",
                21000,
            ),
            (
                "driver refused: [AMBIGUOUS] 2 chat-list rows are titled 'Garden Club' \
                 (0 rows unreadable on the first pass; 1 rescan; scan 40000 ms)",
                40000,
            ),
            (
                "driver refused: [REFUSED] the chat-list row titled 'Garden Club' moved and was not \
                 found exactly once again (AX errors: cannot complete 1; scan 38000 ms)",
                38000,
            ),
            (
                "[WINDOW_NOT_READY] chat window for 'Garden Club' did not open (scan 21000 ms)",
                21000,
            ),
            (
                "[SEARCH_MISS] no chat-list row is titled 'Weekly scan 5 ms; notes' \
                 (1200 rows, 0 rows unreadable on the first pass; scan 19000 ms)",
                19000,
            ),
            ("[SEARCH_MISS] no chat-list row is titled 'scan 5 ms; notes'", 0),
            (
                "[REFUSED] the target row is not titled exactly 'Room (scan 5 ms)' (scan 17000 ms)",
                17000,
            ),
            ("stale dump (after open scan 19000 ms); re-open scan 18000 ms", 0),
            ("[WINDOW_NOT_READY] chat window for 'Garden Club' did not open", 0),
            ("rescans 1, (scan ms), (scan 12ms), (scan -3 ms)", 0),
        ] {
            assert_eq!(scan_ms_in(detail), ms, "{detail}");
        }
    }

    /// A driver whose `open` prints `reply` (and exits 1 when it is an
    /// error) and whose `read` prints the fixture dump.
    #[cfg(unix)]
    fn open_reply_driver(dir: &Path, reply: &str) -> PathBuf {
        let dump = dir.join("dump.json");
        std::fs::write(&dump, NATIVE_DUMP).unwrap();
        let reply_path = dir.join("open-reply.json");
        std::fs::write(&reply_path, reply).unwrap();
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  open) cat "{reply}"; grep -q '"error"' "{reply}" && exit 1; exit 0 ;;
  read) cat "{dump}" ;;
esac
"#,
            reply = reply_path.display(),
            dump = dump.display()
        );
        write_script(&dir.join("agent-kakao-driver"), &body)
    }

    /// `open`'s strategy is carried for the poller to log; an
    /// older driver that reports none leaves it empty. So are
    /// `rescans`, 0 when the driver prints none, and `scan_ms`, None.
    #[cfg(unix)]
    #[test]
    fn native_read_carries_the_open_strategy() {
        for (reply, expected) in [
            (
                r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","tried":["existing","list_select"]}"#,
                Some("list_select"),
            ),
            (
                r#"{"ok":true,"title":"Sample Buddy","opened":false,"strategy":"existing","tried":["existing"]}"#,
                Some("existing"),
            ),
            (r#"{"ok":true,"title":"Sample Buddy","opened":true}"#, None),
            (
                r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"late","tried":["existing","list_select"],"unreadable_rows":3}"#,
                Some("late"),
            ),
            (
                r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","tried":["existing","list_select"],"unreadable_rows":3,"rescans":1,"scan_ms":29000,"passes_ms":[14000,15000],"list_rows":1200}"#,
                Some("list_select"),
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let driver = open_reply_driver(temp.path(), reply);
            let client = KakaoClient::new(driver);
            let out = client.read_native("Sample Buddy", 30, false, None).unwrap();
            assert_eq!(out.engine, ENGINE_NATIVE);
            assert_eq!(out.open_strategy.as_deref(), expected, "{reply}");
            let unreadable = if reply.contains("unreadable_rows") {
                3
            } else {
                0
            };
            assert_eq!(out.open_unreadable_rows, unreadable, "{reply}");
            let rescans = u32::from(reply.contains("rescans"));
            assert_eq!(out.open_rescans, rescans, "{reply}");
            let scan_ms = reply.contains("scan_ms").then_some(29000);
            assert_eq!(out.open_scan_ms, scan_ms, "{reply}");
            // Each pass and the list size; none from an older driver.
            let (passes, list_rows) = if reply.contains("passes_ms") {
                (vec![14000, 15000], 1200)
            } else {
                (vec![], 0)
            };
            assert_eq!(out.open_passes_ms, passes, "{reply}");
            assert_eq!(out.open_list_rows, list_rows, "{reply}");
        }
    }

    /// A configured kind reaches the driver's `open`; none, nothing.
    #[cfg(unix)]
    #[test]
    fn native_read_passes_the_room_kind_to_open() {
        let temp = tempfile::tempdir().unwrap();
        let driver = open_reply_driver(
            temp.path(),
            r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","kind":"direct"}"#,
        );
        let client = KakaoClient::new(driver.clone());
        client
            .read_native("Sample Buddy", 30, false, Some(RoomKind::Direct))
            .unwrap();
        client.read_native("Sample Buddy", 30, false, None).unwrap();
        assert_eq!(
            recorded_args(&driver),
            vec![
                "open Sample Buddy --kind direct",
                "read Sample Buddy --limit 30",
                "open Sample Buddy",
                "read Sample Buddy --limit 30",
            ]
        );
    }

    /// A refusal is final for the room: several
    /// rows, no row, a search that would not close, an input guard's refusal.
    #[cfg(unix)]
    #[test]
    fn a_driver_refusal_is_final_for_the_room() {
        for reply in [
            r#"{"error":"[AMBIGUOUS] more than one chat-list row is titled 'Sample Buddy' (0 unreadable rows before the second)"}"#,
            r#"{"error":"[SEARCH_MISS] no chat-list row is titled 'Sample Buddy' (40 rows, 0 unreadable)"}"#,
            r#"{"error":"[SEARCH_ACTIVE] KakaoTalk search field is still open"}"#,
            r#"{"error":"[REFUSED] the key window is not the KakaoTalk main window"}"#,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let driver = open_reply_driver(temp.path(), reply);
            let client = KakaoClient::new(driver.clone());

            let err = client
                .read_native("Sample Buddy", 30, false, None)
                .unwrap_err();
            assert!(matches!(err, KakaoError::Refused(_)), "{err}");
            assert_eq!(recorded_args(&driver), vec!["open Sample Buddy"]);
        }
    }

    /// The pre-scan focus failure is its own error and cause, not a
    /// refusal, and no `read` follows it; a refusal whose title holds the
    /// tag stays a refusal. The cause round-trips as `not_frontmost`, and an
    /// unknown one still reads as `refused_other`.
    #[cfg(unix)]
    #[test]
    fn a_not_frontmost_open_is_its_own_error_and_cause() {
        let temp = tempfile::tempdir().unwrap();
        let driver = open_reply_driver(
            temp.path(),
            r#"{"error":"[NOT_FRONTMOST] KakaoTalk is not frontmost (focused: Sample Clip com.example.clip): quit or dismiss the app holding focus, then retry"}"#,
        );
        let client = KakaoClient::new(driver.clone());
        let err = client
            .read_native("Sample Buddy", 30, false, None)
            .unwrap_err();
        assert!(matches!(err, KakaoError::NotFrontmost(_)), "{err}");
        assert!(
            err.to_string()
                .contains("focused: Sample Clip com.example.clip"),
            "{err}"
        );
        assert_eq!(err.blocker_cause(), BlockerCause::NotFrontmost);
        assert!(!err.title_shared());
        assert_eq!(recorded_args(&driver), vec!["open Sample Buddy"]);

        let temp = tempfile::tempdir().unwrap();
        let driver = open_reply_driver(
            temp.path(),
            r#"{"error":"[REFUSED] the target row is not titled exactly '[NOT_FRONTMOST] x'"}"#,
        );
        let err = KakaoClient::new(driver)
            .read_native("Sample Buddy", 30, false, None)
            .unwrap_err();
        assert!(matches!(err, KakaoError::Refused(_)), "{err}");

        let cause = serde_json::to_value(BlockerCause::NotFrontmost).unwrap();
        assert_eq!(cause, "not_frontmost");
        assert_eq!(
            serde_json::from_value::<BlockerCause>(cause).unwrap(),
            BlockerCause::NotFrontmost
        );
        assert_eq!(
            serde_json::from_value::<BlockerCause>("some_future_cause".into()).unwrap(),
            BlockerCause::RefusedOther
        );
    }

    /// Each refusal the driver prints maps to its cause, by the reason
    /// sentences in DriverCore and `main.swift`; a title that reads like
    /// another reason does not change it.
    #[test]
    fn a_refusal_is_classified_by_its_reason_sentence() {
        use BlockerCause::*;
        let tally = "(0 rows unreadable on the first pass; 2 rows titled; direct 1, group 1)";
        for (error, cause) in [
            (format!("[AMBIGUOUS] a window titled 'Sample Buddy' (direct) is open and another chat-list row shares the title {tally}"), OpenWindowSharedTitle),
            ("[REFUSED] a window titled 'Sample Buddy' is open and another row shares the title".to_string(), OpenWindowSharedTitle),
            (format!("[AMBIGUOUS] 2 chat-list rows are titled 'Sample Buddy' (group) {tally}"), SeveralRows),
            (format!("[AMBIGUOUS] 12 chat-list rows are titled '3 chat-list rows could not be read' {tally}"), SeveralRows),
            (format!("[AMBIGUOUS] 1 chat-list rows could not be read {tally}"), UnreadableRows),
            (format!("[AMBIGUOUS] the kind of the chat-list row titled 'Sample Buddy' (direct) cannot be read {tally}"), UnreadableKind),
            (format!("[AMBIGUOUS] the chat list read 0 rows on the rescan after 1200 on the first pass {tally}"), ListUnreadable),
            ("[REFUSED] the chat-list row titled 'Sample Buddy' moved after a rescan; no time left for another pass".to_string(), RowMoved),
            ("[REFUSED] the chat-list row titled 'Sample Buddy' moved and was not found exactly once again (AX errors: invalid element 1)".to_string(), RowMoved),
            ("[SEARCH_MISS] no chat-list row is titled 'Sample Buddy' (direct) (1200 rows, 0 rows unreadable on the first pass)".to_string(), SearchMiss),
            ("[REFUSED] the target row is not titled exactly 'a window titled 'x''".to_string(), RefusedOther),
            ("[REFUSED] main window is not on the Chats tab".to_string(), RefusedOther),
            ("[SEARCH_ACTIVE] KakaoTalk search field is still open".to_string(), RefusedOther),
            ("[TIMEOUT] no reply within 90s".to_string(), RefusedOther),
        ] {
            let err = KakaoError::Refused(format!("{ENGINE_NATIVE} open: {error}"));
            assert_eq!(err.blocker_cause(), cause, "{error}");
        }
        let kind = KakaoError::Refused(format!(
            "{ENGINE_NATIVE} open: reply kind None is not the configured \"direct\""
        ));
        assert_eq!(kind.blocker_cause(), RefusedOther);
        let failed =
            KakaoError::Failed("native read Sample Buddy: dump still stale after retry".into());
        assert_eq!(failed.blocker_cause(), ReadFailed);
        assert_eq!(
            serde_json::to_value(SharedTitleAtCycleStart).unwrap(),
            "shared_title_at_cycle_start"
        );
    }

    /// An `open` cut off at the relay's bound may already have selected
    /// a row or posted Return, so it is final like a refusal.
    #[cfg(unix)]
    #[test]
    fn an_open_cut_off_at_its_bound_is_final() {
        let temp = tempfile::tempdir().unwrap();
        let driver = write_script(
            &temp.path().join("agent-kakao-driver"),
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.args\"\nexec sleep 5\n",
        );
        let mut client = KakaoClient::new(driver.clone());
        client.open_timeout = Duration::from_millis(1000);

        let err = client
            .read_native("Sample Buddy", 30, false, None)
            .unwrap_err();
        assert!(matches!(err, KakaoError::Refused(_)), "{err}");
        assert!(err.to_string().contains("[TIMEOUT]"), "{err}");
        assert_eq!(recorded_args(&driver), vec!["open Sample Buddy"]);
        // It named no scan, so its wall time counts, the bound at least.
        let scan = client.read_scan_ms();
        assert!((1000..5000).contains(&scan), "{scan}");
    }

    /// With a kind, the reply must echo it; a driver that ignores
    /// `--kind` (an older one) or matched another kind is a final error, before any
    /// read.
    #[cfg(unix)]
    #[test]
    fn a_reply_without_the_configured_kind_is_final() {
        for reply in [
            r#"{"ok":true,"title":"Sample Buddy","opened":true}"#,
            r#"{"ok":true,"title":"Sample Buddy","opened":true,"strategy":"list_select","kind":"group"}"#,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let driver = open_reply_driver(temp.path(), reply);
            let client = KakaoClient::new(driver.clone());

            let err = client
                .read_native("Sample Buddy", 30, false, Some(RoomKind::Direct))
                .unwrap_err();
            assert!(matches!(err, KakaoError::Refused(_)), "{err}");
            assert_eq!(
                recorded_args(&driver),
                vec!["open Sample Buddy --kind direct"]
            );
        }
    }

    /// AUTOMATION must serialize driver calls: two threads driving a slow
    /// fake driver concurrently must never have overlapping process
    /// lifetimes. The fake script records its own high-resolution start/end
    /// (not the caller's, which would include lock-wait time and so always
    /// "overlaps") to a shared log file.
    #[cfg(unix)]
    #[test]
    fn driver_calls_serialize_concurrent_callers() {
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let dump = temp.path().join("dump.json");
        std::fs::write(&dump, NATIVE_DUMP).unwrap();
        let driver = write_script(
            &temp.path().join("agent-kakao-driver"),
            &format!(
                r#"#!/bin/sh
start=$(perl -MTime::HiRes=time -e 'printf "%.6f", time')
sleep 0.3
end=$(perl -MTime::HiRes=time -e 'printf "%.6f", time')
printf '%s %s\n' "$start" "$end" >> "$0.log"
case "$1" in
  open) printf '{{"ok":true,"title":"%s","opened":true}}\n' "$2" ;;
  read) cat "{dump}" ;;
esac
"#,
                dump = dump.display()
            ),
        );

        let client = Arc::new(KakaoClient::new(driver.clone()));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let client = Arc::clone(&client);
                std::thread::spawn(move || {
                    client.read_native("Sample Buddy", 30, false, None).unwrap()
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let log = std::fs::read_to_string(driver.with_extension("log")).unwrap();
        let mut intervals: Vec<(f64, f64)> = log
            .lines()
            .map(|line| {
                let mut parts = line.split_whitespace();
                let start: f64 = parts.next().unwrap().parse().unwrap();
                let end: f64 = parts.next().unwrap().parse().unwrap();
                (start, end)
            })
            .collect();
        assert_eq!(
            intervals.len(),
            4,
            "expected open+read per caller, got {log:?}"
        );
        intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
        for pair in intervals.windows(2) {
            assert!(
                pair[0].1 <= pair[1].0,
                "concurrent driver processes overlapped: {intervals:?}"
            );
        }
    }

    // -----------------------------------------------------------------
    // The chats scan

    /// The chats-list dump the native scan path serves, as a file next to
    /// the fake driver script.
    #[cfg(unix)]
    fn chats_driver(dir: &Path, stdout: &str) -> PathBuf {
        let dump = dir.join("chats.json");
        std::fs::write(&dump, stdout).unwrap();
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  chats) cat "{dump}" ;;
  *) echo 'unknown driver command' >&2; exit 2 ;;
esac
"#,
            dump = dump.display()
        );
        write_script(&dir.join("agent-kakao-driver"), &body)
    }

    /// The native path answers `chats` with one dump: one pass, argv
    /// `chats --limit 500`, and the fixture's rooms with activity dates.
    #[cfg(unix)]
    #[test]
    fn native_chats_scan_answers_chats_from_the_driver() {
        let temp = tempfile::tempdir().unwrap();
        let driver = chats_driver(
            temp.path(),
            include_str!("../fixtures/native/chats-list.json"),
        );
        let client = KakaoClient::new(driver.clone());

        let scan = client.chats_native().unwrap();
        assert_eq!(scan.passes, 1);
        assert_eq!(
            scan.rooms
                .iter()
                .map(|room| room.title.as_str())
                .collect::<Vec<_>>(),
            vec![
                "가람마을과 책읽기모임",
                "김가온, 김노을, 김다래, 김하람, 서마루",
                "마루상점",
                "나래산악친구들",
                "AB Sample",
            ]
        );
        assert!(scan.rooms[0].last_activity.is_some());
        assert_eq!(recorded_args(&driver), vec!["chats --limit 500"]);
    }

    /// A chats failure surfaces as itself.
    #[cfg(unix)]
    #[test]
    fn a_chats_failure_surfaces_as_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let failing = write_script(
            &temp.path().join("agent-kakao-driver"),
            "#!/bin/sh\nprintf '{\"error\":\"[DRIVER_DOWN] no chat list\"}\\n'\nexit 1\n",
        );
        let client = KakaoClient::new(failing);

        let err = client.chats_native().unwrap_err();
        assert!(err.contains("DRIVER_DOWN"), "{err}");
    }
}
