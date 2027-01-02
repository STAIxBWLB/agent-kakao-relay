//! Message extraction from the `agent-kakao-driver read` dump.
//!
//! The Swift helper stays a dumb, fast AX dump; every recognition rule
//! lives here so it can be unit-tested against `fixtures/native/*.json`
//! instead of against KakaoTalk.
//!
//! The rules mirror kmsg's, with deliberate differences: an English
//! `6:52 PM` keeps its meridiem (kmsg drops it and mis-dates afternoon
//! messages), attachment rows are emitted as messages instead of being
//! dropped as system rows, and an unlabelled bubble takes its run's time
//! label from below, where KakaoTalk prints it, rather than the last label
//! seen above.

use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::config::RoomKind;
use crate::kakao::{RawMessage, ReadOutput, SELF_AUTHOR, UNKNOWN_AUTHOR};

mod export {
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::fs::{self, File, Metadata};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::time::Duration;

    use rustix::fs::{openat, unlinkat, AtFlags, Mode, OFlags};

    use std::io::{ErrorKind, Read, Write};
    use std::path::PathBuf;

    const STATE_ERROR: &str =
        "Cannot verify the export history. Check state/exports before retrying.";
    const REVIEW_ERROR: &str =
        "Cannot verify the export history. Check that state/exports is readable and is not a symlink.";

    /// The stable slug follows a room rename. Keeping the completion separate
    /// means reviewing an interruption cannot reset the seven-day interval.
    pub(crate) struct ExportState {
        pending: PathBuf,
        completed: PathBuf,
    }

    impl ExportState {
        pub(crate) fn new(state_dir: &Path, slug: &str) -> Self {
            let dir = state_dir.join("exports");
            Self {
                pending: dir.join(format!("{slug}.pending")),
                completed: dir.join(format!("{slug}.completed")),
            }
        }

        pub(crate) fn pending(&self) -> bool {
            !matches!(self.pending.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
        }

        pub(crate) fn due(&self, now: jiff::Timestamp) -> Result<bool, String> {
            if self.pending.parent().is_some_and(Path::is_symlink) {
                return Err(STATE_ERROR.into());
            }
            if self.pending() {
                return Ok(false);
            }
            let file = match crate::atomic_file::open_regular(&self.completed) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
                Err(_) => return Err(STATE_ERROR.into()),
            };
            let mut stamp = String::new();
            file.take(128)
                .read_to_string(&mut stamp)
                .map_err(|_| STATE_ERROR)?;
            let last = stamp.parse::<jiff::Timestamp>().map_err(|_| STATE_ERROR)?;
            Ok(now.duration_since(last) >= jiff::SignedDuration::from_hours(7 * 24))
        }

        fn begin(
            &self,
            write: impl FnOnce(&mut File) -> std::io::Result<()>,
        ) -> Result<(), String> {
            let parent = self.pending.parent().ok_or(STATE_ERROR)?;
            if parent.is_symlink() {
                return Err(STATE_ERROR.into());
            }
            crate::atomic_file::create_private_dir_all(parent).map_err(|_| STATE_ERROR)?;
            // A failed write or sync must never publish an empty hold.
            let mut marker = tempfile::NamedTempFile::new_in(parent).map_err(|_| STATE_ERROR)?;
            write(marker.as_file_mut()).map_err(|_| STATE_ERROR)?;
            marker.as_file().sync_all().map_err(|_| STATE_ERROR)?;
            marker
                .persist_noclobber(&self.pending)
                .map_err(|_| STATE_ERROR)?;
            Ok(())
        }

        pub(crate) fn completed(&self, now: jiff::Timestamp) -> Result<(), String> {
            crate::atomic_file::write_atomic_private(&self.completed, now.to_string().as_bytes())
                .map_err(|_| {
                    "Export kept. Cannot record the completion time in state/exports.".into()
                })
        }
    }

    #[test]
    fn export_marker_is_only_visible_after_a_complete_write_and_never_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let state = ExportState::new(tmp.path(), "sample");
        assert!(state
            .begin(|file| {
                file.write_all(b"partial")?;
                assert!(!state.pending());
                Err(std::io::Error::other("injected write failure"))
            })
            .is_err());
        assert!(!state.pending());
        state.begin(|file| file.write_all(b"Sample")).unwrap();
        assert!(state.begin(|file| file.write_all(b"Other")).is_err());
        assert_eq!(fs::read(&state.pending).unwrap(), b"Sample");
        assert_eq!(fs::metadata(&state.pending).unwrap().mode() & 0o777, 0o600);
    }

    /// An unreadable marker still identifies a held slug, even with no
    /// heartbeat or room registry. The filename carries the stable slug.
    pub fn export_reviews(state_dir: &Path) -> Result<Vec<String>, String> {
        let dir = state_dir.join("exports");
        if dir.is_symlink() {
            return Err(REVIEW_ERROR.into());
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(REVIEW_ERROR.into()),
        };
        let mut rooms = Vec::new();
        for entry in entries {
            let path = entry.map_err(|_| REVIEW_ERROR)?.path();
            let Some(slug) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| crate::rooms::valid_slug(s))
            else {
                continue;
            };
            if path.extension().is_none_or(|ext| ext != "pending") {
                continue;
            }
            let mut title = String::new();
            if crate::atomic_file::open_regular(&path)
                .and_then(|file| file.take(4096).read_to_string(&mut title))
                .is_err()
                || title.is_empty()
            {
                title = slug.to_string();
            }
            rooms.push(format!("{title:?} (state/exports/{slug}.pending)"));
        }
        rooms.sort();
        Ok(rooms)
    }

    #[test]
    fn export_state_errors_block_input_before_any_probe() {
        for linked in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let exports = dir.join("exports");
            if linked {
                std::os::unix::fs::symlink(dir, exports).unwrap();
            } else {
                fs::write(exports, "not a directory").unwrap();
            }
            assert_eq!(export_reviews(dir), Err(REVIEW_ERROR.to_string()));
            let error =
                check_export_ui_with(&dir.join("unused"), dir, |_| panic!("unexpected probe"));
            assert_eq!(error, Err(REVIEW_ERROR.to_string()));
        }
    }

    const OPEN: &str = "A settings window, sheet or menu is open. Close it in KakaoTalk. The relay will check again.";
    const INCOMPLETE: &str = "The export window check was incomplete. Check Accessibility access, bring KakaoTalk to the front and reopen the main window if closed. The relay will check again.";
    const UPDATE: &str = "[OUTDATED_DRIVER] Update the driver and relay together for text export.";

    fn unknown_command(error: &str, command: &str) -> bool {
        let expected = format!(
            r#"{} {command}: unknown command "{command}""#,
            crate::files::DRIVER_NAME
        );
        error
            .strip_prefix(&expected)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with("; expected "))
    }

    enum Screen {
        Clear,
        Background,
    }

    /// Only a positively identified open control calls for manual closure.
    /// Timeouts, truncated walks and malformed replies are incomplete reads.
    fn export_screen(driver: &Path) -> Result<Screen, &'static str> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Reply {
            Clear(bool),
            BackgroundEmpty(bool),
        }
        let raw = crate::files::run_driver(driver, &["export-check"], Duration::from_secs(10))
            .map_err(|error| {
                if unknown_command(&error, "export-check") {
                    UPDATE
                } else {
                    INCOMPLETE
                }
            })?;
        match serde_json::from_str(&raw) {
            Ok(Reply::Clear(true)) => Ok(Screen::Clear),
            Ok(Reply::Clear(false)) => Err(OPEN),
            Ok(Reply::BackgroundEmpty(true)) => Ok(Screen::Background),
            _ => Err(INCOMPLETE),
        }
    }

    fn require_clear(driver: &Path) -> Result<(), &'static str> {
        match export_screen(driver)? {
            Screen::Clear => Ok(()),
            Screen::Background => Err(INCOMPLETE),
        }
    }

    pub(crate) fn check_export_ui(driver: &Path, state_dir: &Path) -> Result<(), String> {
        check_export_ui_with(driver, state_dir, |background| {
            !background
                || crate::kakao::idle_ready(driver, || !crate::send_queue::dispatch_held(state_dir))
        })
    }

    /// Only an explicitly empty background window list permits the existing
    /// readiness probe to activate the app. Recheck before any input. During
    /// idle recovery the probe keeps its stricter pending-send conditions.
    pub(crate) fn check_export_ui_with(
        driver: &Path,
        state_dir: &Path,
        probe: impl FnOnce(bool) -> bool,
    ) -> Result<(), String> {
        let rooms = export_reviews(state_dir)?;
        if rooms.is_empty() {
            return if probe(false) {
                Ok(())
            } else {
                Err(INCOMPLETE.into())
            };
        }
        let reason = |detail: &str| format!("Export review for {}. {detail}", rooms.join(", "));
        let background = matches!(export_screen(driver).map_err(reason)?, Screen::Background);
        let ready = probe(background);
        if background {
            require_clear(driver).map_err(reason)?;
        }
        if !ready {
            return Err(reason(INCOMPLETE));
        }
        Ok(())
    }

    const FOLDER: &str = "Use an absolute export.folder owned by this account, with mode 0700 and no symlinks. Choose a distinctive name and save there once by hand to add it to the save panel's list.";
    const CHANGED: &str = "Export not removed. The new file is missing, changed or ambiguous. Check for another folder with the same name.";

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Receipt {
        file: String,
        device: u64,
        inode: u64,
        size: u64,
    }

    pub(crate) struct Saved {
        pub file: File,
        directory: File,
        name: OsString,
        stamp: Metadata,
    }

    impl Saved {
        pub(crate) fn verify(&self) -> Result<(), String> {
            let current = open_export(&self.directory, &self.name)?
                .metadata()
                .map_err(|_| CHANGED)?;
            let m = self.file.metadata().map_err(|_| CHANGED)?;
            if m.dev() != current.dev()
                || m.ino() != current.ino()
                || m.nlink() != 1
                || m.len() != self.stamp.len()
                || (m.ctime(), m.ctime_nsec()) != (self.stamp.ctime(), self.stamp.ctime_nsec())
                || m.modified().ok() != self.stamp.modified().ok()
            {
                return Err(CHANGED.into());
            }
            Ok(())
        }

        pub(crate) fn remove(self, state: &ExportState) -> Result<(), String> {
            self.verify()?;
            unlinkat(&self.directory, &self.name, AtFlags::empty())
                .map_err(|_| "Import completed. Export kept because removal failed.")?;
            fs::remove_file(&state.pending).map_err(|_| {
                "Import completed and export removed. Check the pending marker.".into()
            })
        }
    }

    fn open_export(directory: &File, name: &OsString) -> Result<File, String> {
        Ok(File::from(
            openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| CHANGED)?,
        ))
    }

    fn contents(folder: &Path) -> Result<HashSet<OsString>, String> {
        fs::read_dir(folder)
            .map_err(|_| FOLDER)?
            .map(|entry| entry.map(|e| e.file_name()).map_err(|_| FOLDER.into()))
            .collect()
    }

    fn driver_error(error: String) -> String {
        // Never forward untrusted driver text, which can include a title or path.
        const GENERAL: &str = "[REFUSED] Export stopped. Check the settings window and any existing file. Nothing was removed.";
        let command = format!("{} export-text: ", crate::files::DRIVER_NAME);
        let Some(message) = error.strip_prefix(&command) else {
            return GENERAL.into();
        };
        let (kind, detail) = message.split_once(' ').unwrap_or((message, ""));
        if let Some(step) = detail.strip_prefix("export-step:") {
            let tag = match kind {
                "[REFUSED]" => "[REFUSED]",
                "[TIMEOUT]" => "[TIMEOUT]",
                "[NOT_FRONTMOST]" => "[NOT_FRONTMOST]",
                _ => return GENERAL.into(),
            };
            let label = match step {
                "menu" => "at the room Menu button",
                "settings" => "at Chatroom Settings",
                "menu-close" => "at closing the room menu",
                "dialog" => "at the settings window",
                "pane" => "at the settings pane",
                "document" => "at Save as a text file",
                "panel" => "at the save panel",
                "folder-open" => "while opening the folder list",
                "folder-choose" => "while choosing the export folder",
                "folder-close" => "while closing the folder list",
                "cancel" => "at Cancel",
                "save" => "at Save",
                "completion" => "at the completion sheet",
                "file" => "at the exported file check",
                "ok" => "at OK",
                "close" => "at the settings window close button",
                _ => return GENERAL.into(),
            };
            return format!("{tag} Export stopped {label}. Any export was left in place.");
        }
        // Recognize the previous driver's full messages, never a substring
        // of an unknown outcome or a folder title.
        match message {
            "[REFUSED] export-folder:unavailable"
            | "[REFUSED] folder mismatch. Save once by hand in the configured private export folder." =>
                "[REFUSED] The export folder could not be selected. Save once by hand in the configured private folder to add it to the save panel's list.".into(),
            "[REFUSED] export-folder:repeated" =>
                "[REFUSED] The folder name appears more than once in the save panel. Use a folder with a distinctive name.".into(),
            "[REFUSED] export missing. Check for another folder with the same name. Nothing was deleted." =>
                format!("[REFUSED] {CHANGED}"),
            _ if detail.starts_with("export-") => GENERAL.into(),
            _ if kind == "[TIMEOUT]" =>
                "[TIMEOUT] Export outcome unknown. Any export was left in place.".into(),
            _ if kind == "[NOT_FRONTMOST]" =>
                "[NOT_FRONTMOST] Export stopped. Any export was left in place.".into(),
            _ => GENERAL.into(),
        }
    }

    #[test]
    fn export_folder_diagnostics_require_exact_codes_and_never_echo_titles() {
        let diagnose = |message: &str| {
            driver_error(format!(
                "{} export-text: {message}",
                crate::files::DRIVER_NAME
            ))
        };
        let general = diagnose("[REFUSED] unknown");
        for message in [
            "[REFUSED] export-folder:unavailable hidden-value-z",
            "[REFUSED] export-folder:repeated-hidden-value-z",
            "[REFUSED] export-folder:unknown",
            "[TIMEOUT] export-folder:repeated",
            "[NOT_FRONTMOST] export-folder:unavailable",
            "[REFUSED] export-step:folder-open hidden-value-z",
            "[REFUSED] export-step:folder-choose-again",
            "[REFUSED] export-step:folder-CLOSE",
            "[REFUSED] folder mismatch hidden-value-z",
            "[REFUSED] export missing hidden-value-z",
        ] {
            assert_eq!(diagnose(message), general);
        }
    }

    #[derive(Debug)]
    pub(crate) enum ExportError {
        /// The UI could still be open. No more input in this cycle.
        Window(String),
        /// The driver closed its menu and the screen is clear. Subsequent
        /// rooms may have the same menu, so defer their exports this cycle.
        MenuClosed,
        /// Local errors or a refusal known to leave the screen clear.
        Local(String),
    }

    impl From<String> for ExportError {
        fn from(reason: String) -> Self {
            Self::Local(reason)
        }
    }

    impl From<&str> for ExportError {
        fn from(reason: &str) -> Self {
            Self::Local(reason.into())
        }
    }

    pub(crate) fn export_text(
        driver: &Path,
        title: &str,
        folder: &Path,
        state: &ExportState,
    ) -> Result<Saved, ExportError> {
        let path = folder.to_str().ok_or(FOLDER)?;
        if !folder.is_absolute()
            || folder.file_name().is_none()
            || folder.ancestors().any(Path::is_symlink)
            || folder
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(FOLDER.into());
        }
        let directory = File::from(
            rustix::fs::open(
                folder,
                OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| FOLDER)?,
        );
        let dir = directory.metadata().map_err(|_| FOLDER)?;
        if dir.mode() & 0o7777 != 0o700 || dir.uid() != rustix::process::geteuid().as_raw() {
            return Err(FOLDER.into());
        }
        let before = contents(folder)?;
        state.begin(|marker| marker.write_all(title.as_bytes()))?;
        let reply = match crate::files::run_driver(
            driver,
            &["export-text", title, "--folder", path],
            // Ten 3-second waits, up to 60 seconds for completion and
            // six seconds for the other driver work.
            Duration::from_secs(96),
        ) {
            Ok(reply) => reply,
            // A driver that does not implement this command cannot have
            // opened anything, and does not support export-check either.
            Err(error) if unknown_command(&error, "export-text") => {
                fs::remove_file(&state.pending).map_err(|_| STATE_ERROR)?;
                return Err(UPDATE.into());
            }
            Err(error) => return Err(ExportError::Window(driver_error(error))),
        };

        // Serde also accepts arrays for structs. Only object receipts
        // can release a pending export.
        if !reply.starts_with('{') {
            return Err(ExportError::Window(CHANGED.into()));
        }
        // A verified Escape is distinct from refusing before any press.
        // Both replies require a fresh check before further input.
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Closed {
            menu_closed: bool,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Refusal {
            pressed: bool,
            error: String,
        }
        let stopped = if let Ok(Closed { menu_closed: true }) = serde_json::from_str(&reply) {
            ExportError::MenuClosed
        } else if let Ok(Refusal {
            pressed: false,
            error,
        }) = serde_json::from_str(&reply)
        {
            let reason = if error == "[REFUSED] export-step:menu" {
                "[REFUSED] Export skipped before the first press. Check the room Menu button."
            } else if error.starts_with("[NOT_FRONTMOST] ") {
                "[NOT_FRONTMOST] Export skipped before the first press. Check that KakaoTalk is in front."
            } else if error.starts_with("[REFUSED] ") {
                "[REFUSED] Export skipped before the first press. Check the selected room and English controls."
            } else {
                return Err(ExportError::Window(CHANGED.into()));
            };
            ExportError::Local(reason.into())
        } else {
            return verify_receipt(folder, directory, title, &reply, before)
                .map_err(ExportError::Window);
        };
        fs::remove_file(&state.pending).map_err(|_| ExportError::Window(STATE_ERROR.into()))?;
        require_clear(driver)
            .map_err(|reason| ExportError::Window(format!("[REFUSED] {reason}")))?;
        Err(stopped)
    }

    fn verify_receipt(
        folder: &Path,
        directory: File,
        title: &str,
        reply: &str,
        before: HashSet<OsString>,
    ) -> Result<Saved, String> {
        let receipt: Receipt = serde_json::from_str(reply).map_err(|_| CHANGED)?;
        if receipt.file.contains('/') {
            return Err(CHANGED.into());
        }
        let prefix = format!(
            "KakaoTalk_Chat_{}_",
            crate::rooms::nfc(title).replace('/', ":")
        );
        let expected = crate::rooms::nfc(&receipt.file);
        let date = expected
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".csv"))
            .ok_or(CHANGED)?;
        if date.len() != 19 || jiff::civil::DateTime::strptime("%Y-%m-%d-%H-%M-%S", date).is_err() {
            return Err(CHANGED.into());
        }
        let after = contents(folder).map_err(|_| CHANGED)?;
        let mut new = after.difference(&before);
        let name = new.next().ok_or(CHANGED)?;
        if new.next().is_some() || name.to_str().map(crate::rooms::nfc).as_ref() != Some(&expected)
        {
            return Err(CHANGED.into());
        }
        // Use the original directory handle and the actual on-disk spelling.
        let file = open_export(&directory, name)?;
        let stamp = file.metadata().map_err(|_| CHANGED)?;
        if !stamp.is_file()
            || stamp.uid() != rustix::process::geteuid().as_raw()
            || stamp.nlink() != 1
            || stamp.len() == 0
            || (stamp.dev(), stamp.ino(), stamp.len())
                != (receipt.device, receipt.inode, receipt.size)
        {
            return Err(CHANGED.into());
        }
        Ok(Saved {
            file,
            directory,
            name: name.clone(),
            stamp,
        })
    }
}

pub use export::export_reviews;
pub(crate) use export::{
    check_export_ui, check_export_ui_with, export_text, ExportError, ExportState, Saved,
};

// ---------------------------------------------------------------------------
// Dump shapes

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Frame {
    fn mid_x(&self) -> f64 {
        self.x + self.w / 2.0
    }

    fn max_x(&self) -> f64 {
        self.x + self.w
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DumpItem {
    pub role: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub help: Option<String>,
    #[serde(default)]
    pub frame: Option<Frame>,
}

impl DumpItem {
    /// The item's text: `value`, else `title`, else `description`. Static
    /// texts and text areas carry `value`; buttons and links carry `title`.
    fn text(&self) -> &str {
        for text in [&self.value, &self.title, &self.description]
            .into_iter()
            .flatten()
        {
            if !text.trim().is_empty() {
                return text;
            }
        }
        ""
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DumpRow {
    pub index: usize,
    #[serde(default)]
    pub frame: Option<Frame>,
    #[serde(default)]
    pub items: Vec<DumpItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReadDump {
    pub chat: String,
    #[serde(default)]
    pub fetched_at: Option<String>,
    #[serde(default)]
    pub transcript: Option<Frame>,
    #[serde(default)]
    pub rows: Vec<DumpRow>,
    /// The driver's counts, numbers only: the dumped rows inside the
    /// viewport and how many of them carry a body or a Save-family button.
    /// An older driver prints neither (0).
    #[serde(default)]
    pub viewport_rows: u32,
    /// The driver's fingerprint of these rows, which `expand` checks
    /// before any input; a driver from before it prints none.
    #[serde(default)]
    pub rows_sha256: Option<String>,
    #[serde(default)]
    pub photo_sha256: Option<String>,
    #[serde(default)]
    pub viewport_readable: u32,
    /// The driver's wait for the rendered transcript: whether this
    /// dump has the rendered shape, how long it waited, how many dumps it
    /// made (more than one: it slept), and this dump's framed and populated
    /// rows and dead (role-less) items. A driver from before the wait
    /// prints none: `ready` is then unknown (None), never "not ready".
    #[serde(default)]
    pub ready: Option<bool>,
    #[serde(default)]
    pub ready_wait_ms: u64,
    #[serde(default)]
    pub polls: u32,
    #[serde(default)]
    pub framed_rows: u32,
    #[serde(default)]
    pub populated_rows: u32,
    #[serde(default)]
    pub dead_items: u32,
}

/// One dump's wait for the rendered transcript, numbers only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DumpWait {
    pub rows: usize,
    pub framed: u32,
    pub populated: u32,
    pub dead: u32,
    /// None from a driver that does not wait.
    pub ready: Option<bool>,
    pub wait_ms: u64,
    /// The dumps the driver made; more than one means it slept.
    pub polls: u32,
}

impl DumpWait {
    /// The poller's line for a dump the driver slept for.
    pub fn note(&self) -> String {
        format!(
            "waited {} ms for the rendered transcript (framed {}/{rows}, populated {}/{rows}, \
             dead {}, ready {})",
            self.wait_ms,
            self.framed,
            self.populated,
            self.dead,
            self.ready
                .map_or("unknown".to_string(), |ready| ready.to_string()),
            rows = self.rows,
        )
    }
}

impl ReadDump {
    /// The dump's size, viewport counts and wait for a stale-retry log line:
    /// numbers only, never content or senders. The wait only from a
    /// driver that waits.
    pub fn readiness(&self) -> String {
        let mut summary = format!(
            "{} rows, {} of {} viewport rows readable",
            self.rows.len(),
            self.viewport_readable,
            self.viewport_rows
        );
        if let Some(ready) = self.ready {
            summary += &format!(
                ", framed {}, populated {}, dead {}, ready {ready}, waited {} ms",
                self.framed_rows, self.populated_rows, self.dead_items, self.ready_wait_ms
            );
        }
        summary
    }

    /// The driver's wait for this dump (`DumpWait`).
    pub fn wait(&self) -> DumpWait {
        DumpWait {
            rows: self.rows.len(),
            framed: self.framed_rows,
            populated: self.populated_rows,
            dead: self.dead_items,
            ready: self.ready,
            wait_ms: self.ready_wait_ms,
            polls: self.polls,
        }
    }

    /// Redacted read structure for stale retries (`first`, `retry`)
    /// and successful shadow reads (`would-skip`). Includes viewport,
    /// readiness, row frames, item roles, geometry, lengths and label flags.
    /// `extract_traced` adds sides, date separators and time sources.
    /// Never include message text, room titles or senders.
    pub fn structure(&self, which: &str) -> serde_json::Value {
        let rows: Vec<serde_json::Value> = self
            .rows
            .iter()
            .map(|row| {
                let items: Vec<serde_json::Value> = row
                    .items
                    .iter()
                    .map(|item| {
                        let text = normalize_ws(item.text());
                        // Judged as the extractor judges it (`label_text`,
                        // `is_time_text`): U+202F before AM/PM, an unread
                        // count fused with the time.
                        let label = label_text(item.text());
                        serde_json::json!({
                            "role": match item.role.as_str() {
                                STATIC_TEXT | TEXT_AREA | IMAGE | BUTTON | LINK | "AXGroup" | "AXRow" | "" => item.role.as_str(),
                                _ => "unknown",
                            },
                            "frame": item.frame,
                            "text_len": text.chars().count(),
                            "time_or_date": is_time_text(label) || is_date_like(label),
                            "time_label": item.role == STATIC_TEXT && is_time_text(label),
                            "date_label": is_date_like(label),
                        })
                    })
                    .collect();
                serde_json::json!({"frame": row.frame, "items": items})
            })
            .collect();
        serde_json::json!({
            "dump": which,
            "stale": is_stale_dump(self),
            "transcript": self.transcript,
            "viewport_rows": self.viewport_rows,
            "viewport_readable": self.viewport_readable,
            "ready": self.ready,
            "ready_wait_ms": self.ready_wait_ms,
            "polls": self.polls,
            "framed_rows": self.framed_rows,
            "populated_rows": self.populated_rows,
            "dead_items": self.dead_items,
            "rows": rows,
        })
    }
}

/// The `chats` dump: the main window's chat-list rows, no `chat` key (the
/// list has no single room title) and no transcript viewport.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatsDump {
    #[serde(default)]
    pub fetched_at: Option<String>,
    #[serde(default)]
    pub rows: Vec<DumpRow>,
}

pub fn parse_dump(json: &str) -> Result<ReadDump, String> {
    serde_json::from_str(json).map_err(|err| format!("native dump: {err}"))
}

pub fn parse_chats_dump(json: &str) -> Result<ChatsDump, String> {
    serde_json::from_str(json).map_err(|err| format!("native chats dump: {err}"))
}

/// True when the dump looks like the stale table KakaoTalk intermittently
/// returns right after its window opens, so extraction would drop
/// everything the room actually holds. A dump with any dead item (no role)
/// is stale: both stale copies had them, the 30 rendered dumps on
/// hand none. So is a dump that frames some rows and not others, and
/// one in which a row other than the last (the viewport-sized aggregate)
/// has no items: the skeletons on hand trip these.
///
/// Past those checks, a dump of more than one row that frames every row
/// has the driver's rendered shape and is not stale: all 20 stale
/// copies taken later were fully framed, populated, dead-free and identical
/// on retry, their viewports photos, cards or a downloaded file, while the
/// true stale dumps on hand are skeletons the checks above catch. A fully
/// frameless dump (and a 0- or 1-row one) keeps the legacy fallback: not
/// stale only when a frameless row carries a body or a Save control.
pub fn is_stale_dump(dump: &ReadDump) -> bool {
    if has_dead_item(dump) || has_mixed_frames(dump) || has_empty_row_before_last(dump) {
        return true;
    }
    if dump.rows.len() > 1 && dump.rows.iter().all(|row| row.frame.is_some()) {
        // Framed cells with no text anywhere (never observed):
        // still stale, so a half-realized table never advances the mark.
        let before_last = &dump.rows[..dump.rows.len() - 1];
        return !before_last
            .iter()
            .any(|row| row.items.iter().any(|item| !item.text().trim().is_empty()));
    }
    !dump
        .rows
        .iter()
        .any(|row| row.frame.is_none() && has_body_or_save(row))
}

/// Whether any dumped item has no role: an element KakaoTalk has not
/// realized yet.
fn has_dead_item(dump: &ReadDump) -> bool {
    dump.rows
        .iter()
        .any(|row| row.items.iter().any(|item| item.role.trim().is_empty()))
}

/// Whether some rows have a frame and others do not: a table KakaoTalk has
/// only partly realized.
fn has_mixed_frames(dump: &ReadDump) -> bool {
    let framed = dump.rows.iter().filter(|row| row.frame.is_some()).count();
    framed > 0 && framed < dump.rows.len()
}

/// Whether a row other than the last (the aggregate) has no items: a row
/// KakaoTalk has not realized yet.
fn has_empty_row_before_last(dump: &ReadDump) -> bool {
    let before_last = &dump.rows[..dump.rows.len().saturating_sub(1)];
    before_last.iter().any(|row| row.items.is_empty())
}

fn has_body_or_save(row: &DumpRow) -> bool {
    row.items.iter().any(|item| {
        (item.role == TEXT_AREA && !item.text().trim().is_empty())
            || (item.role == BUTTON && SAVE_TITLES.contains(&item.text().trim()))
    })
}

// ---------------------------------------------------------------------------
// Recognition rules

const STATIC_TEXT: &str = "AXStaticText";
const TEXT_AREA: &str = "AXTextArea";
const IMAGE: &str = "AXImage";
const BUTTON: &str = "AXButton";
const LINK: &str = "AXLink";

/// Button titles that mark a file bubble. `Save As` opens a panel and is
/// never pressed, but it identifies the row just as well.
const SAVE_TITLES: &[&str] = &["Save", "저장", "Save As", "다른 이름으로 저장"];

/// A static text ending in one of these is the attachment's filename.
const ATTACHMENT_EXTENSIONS: &[&str] = &[
    "pdf", "png", "jpg", "jpeg", "gif", "webp", "zip", "hwp", "hwpx", "doc", "docx", "ppt", "pptx",
    "xls", "xlsx", "csv", "txt", "md", "json", "mp4", "mov", "m4a", "mp3", "wav", "key", "numbers",
    "pages", "ipynb", "py",
];

/// Smallest image that counts as a photo rather than a decoration.
const MIN_IMAGE_SIDE: f64 = 48.0;
const MIN_IMAGE_AREA: f64 = 2304.0;
/// An image at most this wide and tall, sitting left of the body, is the
/// sender's avatar.
const MAX_AVATAR_SIDE: f64 = 72.0;
/// Slack around a bubble edge when deciding that an image sits beside it.
const SIDE_MARGIN: f64 = 10.0;
const LEFT_RATIO: f64 = 0.56;
const RIGHT_RATIO: f64 = 0.62;
/// Title of the button in the avatar column beside another member's first
/// bubble (every saved English-UI driver dump; the Korean UI's title is
/// unverified, so such rows fall through to the time label).
const PROFILE_TITLES: &[&str] = &["Profile"];
/// A bubble ending within this of the transcript's right edge is
/// right-aligned. Saved driver dumps (transcript x 24, w 760): the user's
/// own text areas end 18 short of it in every row, other members' at least
/// 80 short.
const RIGHT_EDGE_SLACK: f64 = 40.0;
/// ...provided it starts at least this far into the transcript, clear of
/// the avatar column: other members' text areas start 60 in (x 84, beside
/// the avatar at x 34-70), the widest own text area 94 in.
const MIN_RIGHT_INSET: f64 = 77.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
    Unknown,
}

/// Collapse whitespace runs to single spaces. U+202F (narrow no-break space,
/// which KakaoTalk puts before `AM`/`PM`) is whitespace, so this normalizes
/// it too.
fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// kmsg's body preference: longest wins, with bonuses that make a real
/// message beat a one-word label. Counted in characters, not bytes, so a
/// Korean body is not favoured over an English one of the same length.
fn body_score(text: &str) -> i64 {
    let mut score = (text.chars().count() as i64 * 10).min(500);
    if text.contains('\n') {
        score += 60;
    }
    if text.contains(' ') {
        score += 40;
    }
    if text.contains("http") {
        score += 180;
    }
    score
}

fn take_digits(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text.split_at(end)
}

fn strip_date_separator(text: &str) -> Option<&str> {
    text.strip_prefix(['-', '.', '/'])
}

/// `오전|오후 H:MM`, anchored: a timestamp label holds nothing else, and a
/// loose match would push stray text into the envelope hash.
fn is_korean_time(text: &str) -> bool {
    let Some(rest) = text
        .strip_prefix("오전")
        .or_else(|| text.strip_prefix("오후"))
    else {
        return false;
    };
    let (hour, rest) = take_digits(rest.trim_start());
    if hour.is_empty() || hour.len() > 2 || hour.starts_with('0') {
        return false;
    }
    if !(1..=12).contains(&hour.parse::<u32>().unwrap_or(0)) {
        return false;
    }
    let Some(rest) = rest.strip_prefix(':') else {
        return false;
    };
    is_minutes(rest)
}

/// `H:MM`, `HH:MM`, optionally followed by `AM`/`PM`.
fn is_english_time(text: &str) -> bool {
    let (hour, rest) = take_digits(text);
    if hour.is_empty() || hour.len() > 2 || hour.parse::<u32>().unwrap_or(99) > 23 {
        return false;
    }
    let Some(rest) = rest.strip_prefix(':') else {
        return false;
    };
    let (minute, rest) = take_digits(rest);
    if minute.len() != 2 || !minute.starts_with(['0', '1', '2', '3', '4', '5']) {
        return false;
    }
    matches!(rest, "" | "AM" | "PM" | " AM" | " PM")
}

/// Exactly two digits, `00`-`59`, and nothing after them.
fn is_minutes(text: &str) -> bool {
    text.len() == 2
        && text.starts_with(['0', '1', '2', '3', '4', '5'])
        && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_time_label(text: &str) -> bool {
    is_korean_time(text) || is_english_time(text)
}

/// Trim static labels and keep only the clock of a joined unread label
/// when the native reader accepts it. Both extraction and stale-dump
/// diagnostics reject looser clock variants such as "pm" and "3:5".
fn label_text(text: &str) -> &str {
    let text = text.trim();
    let stripped = crate::kakao::strip_unread_prefix(text);
    if stripped.len() != text.len() && is_time_text(stripped) {
        stripped
    } else {
        text
    }
}

/// Whether a label (`label_text`) is a time label, whitespace-normalized
/// first: the English UI puts U+202F before AM/PM.
pub(crate) fn is_time_text(label: &str) -> bool {
    is_time_label(&normalize_ws(label))
}

/// `YYYY-M-D` / `YYYY.M.D` / `YYYY/M/D` at the start of `text`.
fn parse_ymd_prefix(text: &str) -> Option<((i16, i8, i8), &str)> {
    let (year, rest) = take_digits(text);
    if year.len() != 4 {
        return None;
    }
    let (month, rest) = take_digits(strip_date_separator(rest)?);
    if month.is_empty() || month.len() > 2 {
        return None;
    }
    let (day, rest) = take_digits(strip_date_separator(rest)?);
    if day.is_empty() || day.len() > 2 {
        return None;
    }
    Some((
        (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?),
        rest,
    ))
}

/// `M월 D일` at the start of `text`.
fn parse_korean_md_prefix(text: &str) -> Option<((i8, i8), &str)> {
    let (month, rest) = take_digits(text);
    if month.is_empty() || month.len() > 2 {
        return None;
    }
    let (day, rest) = take_digits(rest.strip_prefix('월')?.trim_start());
    if day.is_empty() || day.len() > 2 {
        return None;
    }
    let rest = rest.strip_prefix('일')?;
    Some(((month.parse().ok()?, day.parse().ok()?), rest))
}

fn is_date_like(text: &str) -> bool {
    parse_ymd_prefix(text).is_some() || parse_korean_md_prefix(text).is_some()
}

/// What may follow a date separator: nothing, or one more token (the weekday
/// KakaoTalk appends).
fn trailing_token_ok(rest: &str) -> bool {
    if rest.is_empty() {
        return true;
    }
    let trimmed = rest.trim_start();
    rest.len() != trimmed.len() && !trimmed.is_empty() && !trimmed.contains(char::is_whitespace)
}

/// A body that is really a date separator between bubbles, as `YYYY-MM-DD`.
/// `M월 D일` carries no year: it is this year, or last year when that would
/// put the separator in the future.
fn parse_date_separator(text: &str, today: Date) -> Option<String> {
    if let Some(((year, month, day), rest)) = parse_ymd_prefix(text) {
        if trailing_token_ok(rest) {
            return Date::new(year, month, day).ok().map(fmt_date);
        }
    }
    let ((month, day), rest) = parse_korean_md_prefix(text)?;
    if !trailing_token_ok(rest) {
        return None;
    }
    let date = Date::new(today.year(), month, day).ok()?;
    if date > today + jiff::Span::new().days(2) {
        return Date::new(today.year() - 1, month, day).ok().map(fmt_date);
    }
    Some(fmt_date(date))
}

/// The date in an AXHelp string, as `YYYY-MM-DD`. A Korean UI puts
/// `2026. 9. 10.` there, an English one the US short date `9/10/26`.
fn parse_help_date(help: &str) -> Option<String> {
    let bytes = help.as_bytes();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() || (start > 0 && bytes[start - 1].is_ascii_digit()) {
            continue;
        }
        let rest = &help[start..];
        if let Some(date) = parse_dotted_ymd(rest).or_else(|| parse_us_short_date(rest)) {
            return Some(fmt_date(date));
        }
    }
    None
}

/// `2026. 9. 10.`
fn parse_dotted_ymd(text: &str) -> Option<Date> {
    let (year, rest) = take_digits(text);
    if year.len() != 4 {
        return None;
    }
    let (month, rest) = take_digits(rest.strip_prefix('.')?.trim_start());
    if month.is_empty() || month.len() > 2 {
        return None;
    }
    let (day, _) = take_digits(rest.strip_prefix('.')?.trim_start());
    if day.is_empty() || day.len() > 2 {
        return None;
    }
    Date::new(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?).ok()
}

/// `8/31/26` or `8/31/2026`: month, day, then a two- or four-digit year.
fn parse_us_short_date(text: &str) -> Option<Date> {
    let (month, rest) = take_digits(text);
    if month.is_empty() || month.len() > 2 {
        return None;
    }
    let (day, rest) = take_digits(rest.strip_prefix('/')?);
    if day.is_empty() || day.len() > 2 {
        return None;
    }
    let (year, _) = take_digits(rest.strip_prefix('/')?);
    let year: i16 = match year.len() {
        2 => 2000 + year.parse::<i16>().ok()?,
        4 => year.parse().ok()?,
        _ => return None,
    };
    Date::new(year, month.parse().ok()?, day.parse().ok()?).ok()
}

fn fmt_date(date: Date) -> String {
    date.to_string()
}

fn has_attachment_extension(text: &str) -> bool {
    match text.trim().rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty() && ATTACHMENT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
        }
        None => false,
    }
}

/// A file bubble's fixed labels. The lone middle dot between them counts,
/// exactly as in kmsg's `isLikelyAttachmentMetadataToken`, so it cannot be
/// read as the author.
fn is_metadata_label(text: &str) -> bool {
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    trimmed == "·"
        || trimmed == "•"
        || lower.contains("expiry")
        || lower.contains("size:")
        || trimmed.contains("만료")
        || trimmed.contains("용량")
}

/// A file bubble's own labels: never a sender name, never a body.
fn is_attachment_metadata(text: &str) -> bool {
    is_metadata_label(text) || has_attachment_extension(text)
}

/// Any `name.ext` on a row already known to be an attachment: the extension
/// list only has to recognise the row, not every extension a file can carry.
fn looks_like_filename(text: &str) -> bool {
    let trimmed = text.trim();
    if is_metadata_label(trimmed) || is_time_text(trimmed) || is_date_like(trimmed) {
        return false;
    }
    match trimmed.rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty()
                && (1..=5).contains(&ext.chars().count())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

fn is_left_of(frame: &Frame, body: &Frame) -> bool {
    frame.mid_x() + SIDE_MARGIN < body.x
}

fn is_avatar(frame: &Frame, body: Option<&Frame>) -> bool {
    frame.w <= MAX_AVATAR_SIDE
        && frame.h <= MAX_AVATAR_SIDE
        && body.is_some_and(|body| is_left_of(frame, body))
}

/// A text row's speech bubble is an undescribed image that encloses the text
/// area (8 px inset in real dumps), not a photo.
fn is_bubble_background(frame: &Frame, body: Option<&Frame>) -> bool {
    const TOLERANCE: f64 = 2.0;
    body.is_some_and(|body| {
        frame.x <= body.x + TOLERANCE
            && frame.y <= body.y + TOLERANCE
            && frame.max_x() >= body.max_x() - TOLERANCE
            && frame.y + frame.h >= body.y + body.h - TOLERANCE
    })
}

/// What KakaoTalk ends a long message's 500-character preview with.
pub const PREVIEW_ELLIPSIS: char = '…';

/// The button KakaoTalk puts directly below a long message's preview
/// (as observed; DriverCore `isExpandButton`): no title and no
/// description, its top within 2 points of the text area's bottom, its x
/// range containing the text area's, 30 to 40 points high.
fn is_expand_button(item: &DumpItem, area: &Frame) -> bool {
    let blank = |text: &Option<String>| text.as_deref().is_none_or(|text| text.trim().is_empty());
    item.role == BUTTON
        && blank(&item.title)
        && blank(&item.description)
        && item.frame.is_some_and(|button| {
            (button.y - (area.y + area.h)).abs() <= 2.0
                && button.x <= area.x
                && button.max_x() >= area.max_x()
                && (30.0..=40.0).contains(&button.h)
        })
}

/// Whether `body` is a long message's preview: its text ends with
/// `…` and exactly one `is_expand_button` sits below it, judged from the
/// frames, never from the text alone.
fn is_long_preview(body: &DumpItem, items: &[DumpItem]) -> bool {
    let Some(area) = body.frame.as_ref() else {
        return false;
    };
    body.text().ends_with(PREVIEW_ELLIPSIS)
        && items
            .iter()
            .filter(|item| is_expand_button(item, area))
            .count()
            == 1
}

/// Which side of the transcript the bubble sits on, from the first signal
/// that decides: an image left of the text area (the avatar) or a
/// profile button left of the bubble (left), an image right of the text
/// area (right); the row's time label, which sits left of the user's own
/// bubbles and right of everyone else's; the bubble's right edge at the
/// transcript's right margin (right); then the bubble's horizontal
/// position. `body` is the text area, `row` the stand-in for a row without
/// one (its file bubble's content, else the row frame).
fn side_of(
    items: &[DumpItem],
    body: Option<&Frame>,
    row: Option<&Frame>,
    time: Option<&Frame>,
    transcript: Option<&Frame>,
) -> Side {
    if let Some(body) = body {
        for frame in items
            .iter()
            .filter(|item| item.role == IMAGE)
            .filter_map(|item| item.frame.as_ref())
        {
            if is_left_of(frame, body) {
                return Side::Left;
            }
            if frame.mid_x() > body.max_x() + SIDE_MARGIN {
                return Side::Right;
            }
        }
    }
    let Some(frame) = body.or(row) else {
        return Side::Unknown;
    };
    if items
        .iter()
        .filter(|item| item.role == BUTTON && PROFILE_TITLES.contains(&item.text().trim()))
        .filter_map(|item| item.frame.as_ref())
        .any(|profile| is_left_of(profile, frame))
    {
        return Side::Left;
    }
    if let Some(time) = time {
        if time.max_x() <= frame.x {
            return Side::Right;
        }
        if time.x >= frame.max_x() {
            return Side::Left;
        }
    }
    let Some(transcript) = transcript.filter(|transcript| transcript.w > 0.0) else {
        return Side::Unknown;
    };
    if transcript.max_x() - frame.max_x() <= RIGHT_EDGE_SLACK
        && frame.x - transcript.x >= MIN_RIGHT_INSET
    {
        return Side::Right;
    }
    let ratio = (frame.mid_x() - transcript.x) / transcript.w;
    if ratio <= LEFT_RATIO {
        Side::Left
    } else if ratio >= RIGHT_RATIO {
        Side::Right
    } else {
        Side::Unknown
    }
}

/// `https?://\S+` matches: one per whitespace-separated token that holds a
/// scheme.
fn count_urls(text: &str) -> u32 {
    text.split_whitespace()
        .filter(|token| token.contains("http://") || token.contains("https://"))
        .count() as u32
}

fn minutes_of_day(time_raw: &str) -> Option<u32> {
    crate::kakao::parse_time_raw(time_raw).map(|(hour, minute)| hour * 60 + minute)
}

/// A left chain only continues forward in time; an unknown time on either
/// side is not evidence that it broke.
fn non_decreasing(anchor: Option<u32>, current: Option<u32>) -> bool {
    match (anchor, current) {
        (Some(anchor), Some(current)) => current >= anchor,
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Extraction

/// Turn one `agent-kakao-driver read` dump into the `ReadOutput` the relay already
/// consumes, keeping the last `limit` messages in transcript order.
pub fn extract_messages(dump: &ReadDump, limit: u32) -> ReadOutput {
    extract_at(dump, limit, crate::rooms::today_local())
}

/// `chat_` + first 12 hex of sha256 over the title filtered to its
/// alphanumeric characters and lowercased, NFC first. This is the scheme
/// of kmsg's own chat ids; hashing the plain NFC title instead would
/// change every room id.
pub fn chat_id_for(title: &str) -> String {
    let normalized: String = normalize_ws(title)
        .nfc()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    format!("chat_{:x}", hasher.finalize())[..17].to_string()
}

/// The chat-list row's own title: the first static text before the
/// row's scroll area, not the unread count and not the date label. Every
/// live row observed carries its title as the first static; a row whose
/// statics are only count-like or date-like has no rendered title.
fn row_title(items: &[DumpItem]) -> Option<&str> {
    row_labels(items).find(|text| is_title_label(text))
}

/// A row's static texts in reading order, blank ones left out.
fn row_labels(items: &[DumpItem]) -> impl Iterator<Item = &str> {
    items
        .iter()
        .filter(|item| item.role == STATIC_TEXT)
        .map(|item| item.text())
        .filter(|text| !text.trim().is_empty())
}

/// Not an unread count and not a date label: a row title.
fn is_title_label(text: &str) -> bool {
    let trimmed = text.trim();
    !crate::kakao::is_unread_number(trimmed) && !crate::rooms::looks_like_timestamp_or_date(trimmed)
}

/// A chat-list row's kind, the driver's `rowKind`:
/// a group row's first static text after the title is its member count,
/// digits only (never `300+`); a 1:1 row's is the date label, and any
/// unread count follows the date. None when the row has no title.
pub fn row_kind(items: &[DumpItem]) -> Option<RoomKind> {
    let mut labels = row_labels(items);
    labels.find(|text| is_title_label(text))?;
    Some(
        if labels
            .next()
            .is_some_and(|label| crate::kakao::is_unread_number(label.trim()))
        {
            RoomKind::Group
        } else {
            RoomKind::Direct
        },
    )
}

/// One `agent-kakao-driver chats` dump into the single-pass scan the room list is
/// built from. One snapshot needs no cross-pass
/// alignment checks and cannot reorder, so this builds the [`JoinedScan`]
/// directly — a monotonic recency check would reject the pinned room at the
/// top of the sidebar (its date can sit "older" than the unpinned rooms
/// below it).
/// Rows that share a title are all kept, each with its kind: telling them
/// apart, or marking the title ambiguous, is `rooms::by_title`'s.
pub fn extract_chats(dump: &ChatsDump, today: Date) -> Result<crate::rooms::JoinedScan, String> {
    let mut rooms: Vec<crate::rooms::ScanRow> = Vec::new();
    let mut unnamed_rows = 0u32;
    for row in &dump.rows {
        let Some(title) = row_title(&row.items) else {
            unnamed_rows += 1;
            continue;
        };
        let title = normalize_ws(title);
        // The date label is the first date-like static at or after the
        // title: counts and overflow labels ("300+") are not date-like, so
        // the room title can never be parsed as a date.
        let date = row
            .items
            .iter()
            .filter(|item| item.role == STATIC_TEXT)
            .map(|item| item.text())
            .skip_while(|text| text.trim() != title)
            .find(|text| crate::rooms::looks_like_timestamp_or_date(text.trim()))
            .and_then(|text| crate::rooms::parse_sidebar_date(text, today));
        rooms.push(crate::rooms::ScanRow {
            chat_id: chat_id_for(&title),
            last_message: row
                .items
                .iter()
                .find(|item| item.role == TEXT_AREA)
                .map(|item| normalize_ws(item.text()))
                .filter(|text| !text.is_empty()),
            last_activity: date,
            row: rooms.len() as u32,
            kind: row_kind(&row.items),
            title,
        });
    }
    if rooms.is_empty() {
        return Err(
            "native chats returned no named rooms; existing room configuration was preserved"
                .to_string(),
        );
    }
    Ok(crate::rooms::JoinedScan {
        rooms,
        unnamed_rows,
        passes: 1,
    })
}

/// What the look-ahead pass needs to know about one emitted message:
/// its side, its resolved author, its own time label if it carried one, and
/// whether a date separator row stood between it and the message before it.
struct TimeMeta {
    side: Side,
    author: String,
    // Text/file look-ahead uses the context author above.
    // Photo look-ahead can follow the longer inherited sender chain.
    photo_author: Option<String>,
    explicit: Option<String>,
    separator_before: bool,
    date: Option<String>,
    row_index: usize,
    position: usize,
    message_index: Option<usize>,
}

impl TimeMeta {
    fn sender_for(&self, photo: bool) -> &str {
        if photo {
            self.photo_author.as_deref().unwrap_or(&self.author)
        } else {
            &self.author
        }
    }
}

/// `extract_messages` with the reference day pinned, so date separators
/// without a year are testable.
pub(crate) fn extract_at(dump: &ReadDump, limit: u32, today: Date) -> ReadOutput {
    extract_with_row_times(dump, limit, today, None, false).0
}

/// Only these measurements survive extraction. No label text or position.
#[derive(Debug, Clone)]
pub struct LabelShape {
    len: usize,
    size: Option<(f64, f64)>,
    known: bool,
}

/// Count the final read, after clock borrowing, photo filtering and the limit.
pub(crate) fn missing_time_summary(messages: &[RawMessage]) -> Option<String> {
    let mut missing = 0;
    let mut known_date = 0;
    let mut labels = Vec::new();
    for row in messages {
        if row.body.is_empty() || crate::kakao::parse_time_raw(&row.time_raw).is_some() {
            continue;
        }
        missing += 1;
        known_date += usize::from(row.date.is_some());
        for label in &row.missing_time_labels {
            let size = label
                .size
                .map_or_else(|| "?".into(), |(w, h)| format!("{w}x{h}"));
            labels.push(format!(
                "len={} size={size} known={}",
                label.len, label.known
            ));
        }
    }
    (missing > 0).then(|| {
        format!(
            "native read: missing_time={missing} known_date={known_date} labels=[{}]",
            labels.join(", ")
        )
    })
}

/// File capture uses the same sender and time rules on its flattened snapshot.
pub(crate) struct FileContext {
    pub author: String,
    pub time_raw: String,
}

pub(crate) fn file_row_context(dump: &ReadDump) -> std::collections::HashMap<usize, FileContext> {
    extract_with_row_times(
        dump,
        u32::MAX,
        jiff::ZonedDateTime::now().date(),
        None,
        true,
    )
    .1
}

/// Trace only the successful read requested by the shadow poller. Source
/// positions are zero-based offsets in the copy, independent of AX indices.
#[cfg(test)]
fn extract_traced(dump: &ReadDump, limit: u32, copy: &mut serde_json::Value) -> ReadOutput {
    extract_traced_at(dump, limit, crate::rooms::today_local(), copy)
}

pub(crate) fn extract_traced_at(
    dump: &ReadDump,
    limit: u32,
    today: Date,
    copy: &mut serde_json::Value,
) -> ReadOutput {
    *copy = dump.structure("would-skip");
    extract_with_row_times(dump, limit, today, Some(&mut copy["rows"]), false).0
}

/// These long forms are button descriptions only. A text bubble with
/// the same words is still a message. Jiff checks the English weekday.
fn parse_button_date(description: &str) -> Option<String> {
    let date = if description.ends_with("요일") {
        const WEEKDAYS: [&str; 7] = [
            "월요일",
            "화요일",
            "수요일",
            "목요일",
            "금요일",
            "토요일",
            "일요일",
        ];
        let (ymd, weekday) = description.rsplit_once(' ')?;
        let date = Date::strptime("%Y년 %m월 %d일", ymd).ok()?;
        if weekday != WEEKDAYS[date.weekday().to_monday_zero_offset() as usize]
            || date.strftime("%Y년 %-m월 %-d일").to_string() != ymd
        {
            return None;
        }
        date
    } else {
        let date = Date::strptime("%A, %B %d, %Y", description).ok()?;
        // strptime alone also accepts short years and missing spaces.
        if date.strftime("%A, %B %-d, %Y").to_string() != description {
            return None;
        }
        date
    };
    Some(fmt_date(date))
}

enum ButtonRow {
    Separator(Option<String>),
    Marker,
    Other,
}

fn classify_button_row(row: &DumpRow, transcript: Option<&Frame>) -> ButtonRow {
    let mut items = row
        .items
        .iter()
        .filter(|item| !matches!(item.role.as_str(), "AXCell" | "AXUnknown" | "unknown"));
    let (Some(button), None, Some(transcript)) = (items.next(), items.next(), transcript) else {
        return ButtonRow::Other;
    };
    let (Some(row_frame), Some(frame)) = (row.frame, button.frame) else {
        return ButtonRow::Other;
    };
    if button.role != BUTTON
        || (frame.mid_x() - transcript.mid_x()).abs() > 2.0
        || [&button.value, &button.title, &button.help]
            .into_iter()
            .flatten()
            .any(|text| !text.trim().is_empty())
    {
        return ButtonRow::Other;
    }
    let description = button.description.as_deref().unwrap_or_default().trim();
    if description.is_empty() {
        return ButtonRow::Separator(None);
    }
    let date = parse_button_date(description);
    if date.is_none() && frame.w >= row_frame.w {
        return ButtonRow::Marker;
    }
    ButtonRow::Separator(date)
}

/// Notices have a single centred text area, sometimes with links. The
/// surrounding cell is full width even for ordinary bubbles. A short
/// message may also be 15 points high, so require all three signals.
fn is_notice(row: &DumpRow, transcript: Option<&Frame>) -> bool {
    let Some(transcript) = transcript.filter(|f| f.w > 0.0) else {
        return false;
    };
    let mut body = None;
    for item in &row.items {
        match item.role.as_str() {
            "AXCell" | LINK => (),
            TEXT_AREA if body.is_none() => body = Some(item),
            _ => return false,
        }
    }
    let Some(body) = body.filter(|item| !item.text().is_empty()) else {
        return false;
    };
    body.frame.is_some_and(|f| {
        f.h == 15.0
            && f.w > 0.0
            && f.w < transcript.w
            && (f.mid_x() - transcript.mid_x()).abs() <= 2.0
    })
}

fn extract_with_row_times(
    dump: &ReadDump,
    limit: u32,
    today: Date,
    mut trace: Option<&mut serde_json::Value>,
    for_files: bool,
) -> (ReadOutput, std::collections::HashMap<usize, FileContext>) {
    let transcript = dump.transcript.as_ref();
    let mut skipped_notices = 0;
    let mut messages: Vec<RawMessage> = Vec::new();
    let mut metas: Vec<TimeMeta> = Vec::new();
    let mut date: Option<String> = None;
    // Only a dated separator establishes this. A matching tooltip can
    // confirm it, but a day change or an undated boundary ends it.
    let mut separator_date = false;
    // Set by a date separator row, consumed by the next emitted message.
    let mut pending_separator = false;
    // The last left-side sender, and the time of the row that named them:
    // consecutive bubbles from one sender only label the first one.
    let mut left_anchor: Option<(String, Option<u32>)> = None;
    let mut photo_anchor = None;
    let mut last_time: Option<(usize, String)> = None;
    let mut last_left_time: Option<(usize, String)> = None;
    let mut last_right_time: Option<(usize, String)> = None;

    for (position, row) in dump.rows.iter().enumerate() {
        if let Some(found) = row
            .items
            .iter()
            .filter(|item| item.role == STATIC_TEXT)
            .find_map(|item| item.help.as_deref().and_then(parse_help_date))
        {
            if date.as_ref() != Some(&found) {
                separator_date = false;
            }
            date = Some(found);
        }

        let mut body_item: Option<&DumpItem> = None;
        for item in row.items.iter().filter(|item| item.role == TEXT_AREA) {
            let text = item.text();
            if text.trim().is_empty() {
                continue;
            }
            let better = match body_item {
                None => true,
                Some(best) => body_score(text) > body_score(best.text()),
            };
            if better {
                body_item = Some(item);
            }
        }
        let body_frame = body_item.and_then(|item| item.frame);

        // Like a notice, a marker must not consume either anchor or a
        // pending separator. A separator can end a run without a date.
        let separator = match classify_button_row(row, transcript) {
            ButtonRow::Marker => continue,
            ButtonRow::Separator(day) => Some(day),
            ButtonRow::Other => body_item
                .and_then(|item| parse_date_separator(item.text().trim(), today))
                .map(Some),
        };
        if let Some(day) = separator {
            if let Some(rows) = trace.as_deref_mut() {
                rows[position]["date_separator"] = true.into();
            }
            separator_date = day.is_some();
            date = day;
            left_anchor = None;
            photo_anchor = None;
            pending_separator = true;
            last_time = None;
            last_left_time = None;
            last_right_time = None;
            continue;
        }

        // Ignore notices before consuming either anchor or a pending
        // separator. They cannot carry a tooltip (no static text).
        if is_notice(row, transcript) {
            skipped_notices += 1;
            continue;
        }
        let previous_photo = photo_anchor.take();

        // A time joined to an unread count in either order is
        // the row's time label, never its author (`label_text`).
        let labels: Vec<(&DumpItem, &str)> = row
            .items
            .iter()
            .filter(|item| item.role == STATIC_TEXT)
            .map(|item| (item, label_text(item.text())))
            .filter(|(_, text)| !text.is_empty())
            .collect();
        let statics: Vec<&str> = labels.iter().map(|(_, text)| *text).collect();

        let has_attachment = row
            .items
            .iter()
            .any(|item| item.role == BUTTON && SAVE_TITLES.contains(&item.text().trim()))
            || statics.iter().any(|text| is_attachment_metadata(text));
        // Once the row is known to be a file bubble, any `name.ext` on it is
        // the filename; off such a row only the known extensions count.
        let filenames: Vec<&str> = statics
            .iter()
            .copied()
            .filter(|text| {
                has_attachment && looks_like_filename(text) || has_attachment_extension(text)
            })
            .collect();

        // The label on this row, if any. The left-chain guard compares only
        // labelled times, as kmsg's `isForwardTimeProgress` does.
        let time_label = labels.iter().find(|(_, text)| is_time_text(text));
        let explicit_time = time_label.map(|(_, text)| normalize_ws(text));
        let minutes = explicit_time.as_deref().and_then(minutes_of_day);

        // In a file snapshot the last non-label text can be a filename
        // without an extension. Use its frame for side detection and keep
        // it out of the sender chain. Published message IDs still depend
        // on the original name and side rules.
        let file_label = if for_files && has_attachment {
            labels.iter().rposition(|(_, text)| {
                !crate::files::is_row_noise(text)
                    && !is_time_text(text)
                    && !is_date_like(text)
                    && !crate::kakao::is_ui_label(text)
                    && *text != "•"
                    && !text.contains("용량")
            })
        } else {
            None
        };
        // A sender label and the filename can have identical text.
        let named = statics
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != file_label)
            .map(|(_, text)| *text)
            .find(|text| {
                !is_time_text(text)
                    && !crate::kakao::is_unread_count(text)
                    && !crate::kakao::is_ui_label(text)
                    && !is_date_like(text)
                    && !is_attachment_metadata(text)
                    && !(has_attachment && looks_like_filename(text))
                    && !(for_files && has_attachment && crate::files::is_row_noise(text))
            });
        let standalone = body_item.is_none() && !has_attachment;
        let mut photos: Vec<&Frame> = row
            .items
            .iter()
            .filter(|item| item.role == IMAGE)
            .filter_map(|item| item.frame.as_ref())
            .filter(|frame| {
                frame.w >= MIN_IMAGE_SIDE
                    && frame.h >= MIN_IMAGE_SIDE
                    && frame.w * frame.h >= MIN_IMAGE_AREA
                    && !is_avatar(frame, body_frame.as_ref())
                    && !is_bubble_background(frame, body_frame.as_ref())
            })
            .collect();
        // A row without a text area (a file bubble) takes its side from the
        // bubble's own content, the filename else the largest photo: the
        // full-width row frame sits mid-transcript and reads as left.
        let content_frame = match file_label {
            Some(index) => labels[index].0.frame.as_ref(),
            None => row
                .items
                .iter()
                .filter(|item| item.role == STATIC_TEXT)
                .find(|item| filenames.first() == Some(&item.text().trim()))
                .and_then(|item| item.frame.as_ref()),
        }
        .or_else(|| {
            photos
                .iter()
                .copied()
                .max_by(|a, b| (a.w * a.h).total_cmp(&(b.w * b.h)))
        });
        let side = side_of(
            &row.items,
            body_frame.as_ref(),
            content_frame.or(row.frame.as_ref()),
            time_label.and_then(|(item, _)| item.frame.as_ref()),
            transcript,
        );

        if let Some(rows) = trace.as_deref_mut() {
            rows[position]["side"] = match side {
                Side::Left => "left",
                Side::Right => "right",
                Side::Unknown => "unknown",
            }
            .into();
            rows[position]["has_time"] = explicit_time.is_some().into();
        }

        // Small standalone images still locate the bubble for the look-ahead.
        // Exclude
        // avatar-sized frames only from emission, after resolving the side.
        if standalone {
            photos.retain(|frame| frame.w > MAX_AVATAR_SIDE || frame.h > MAX_AVATAR_SIDE);
        }

        // Keep the author a skipped row has on its own, before restoring
        // any sender inherited through the photo chain.
        let context_author = || match (named, side) {
            (Some(name), _) => name.to_string(),
            (None, Side::Right) => SELF_AUTHOR.to_string(),
            (None, Side::Left) => left_anchor
                .as_ref()
                .map(|(name, _)| name.clone())
                .unwrap_or_else(|| UNKNOWN_AUTHOR.to_string()),
            (None, Side::Unknown) => UNKNOWN_AUTHOR.to_string(),
        };
        // A blank text area can still have a large bubble background.
        // Only rows with no text area at all can be standalone photos.
        let context_only = standalone
            && (photos.is_empty() || row.items.iter().any(|item| item.role == TEXT_AREA));
        // A text, file or context row can carry a photo run's final label.
        // Inherit only for photo lookup, leaving the old context author intact.
        let mut photo_author = None;
        if (context_only || !standalone) && named.is_none() && side == Side::Left {
            if let Some((name, anchor)) = previous_photo.as_ref().or(left_anchor.as_ref()) {
                if non_decreasing(*anchor, minutes) {
                    if explicit_time.is_none() {
                        photo_anchor = Some((name.clone(), *anchor));
                    }
                    photo_author = Some(name.clone());
                }
            }
        }
        if context_only {
            metas.push(TimeMeta {
                side,
                author: context_author(),
                explicit: explicit_time,
                separator_before: std::mem::take(&mut pending_separator),
                date: date.clone(),
                row_index: row.index,
                position,
                photo_author,
                message_index: None,
            });
            left_anchor = match (named, side) {
                (Some(name), Side::Left) => Some((name.to_string(), minutes)),
                _ => None,
            };
            continue;
        }

        let original_author = standalone.then(context_author);
        if standalone {
            left_anchor = left_anchor.or(previous_photo);
        }
        let body = match body_item {
            Some(item) => item.text().to_string(),
            None if standalone => String::new(),
            None => filenames.first().copied().unwrap_or_default().to_string(),
        };

        // Consecutive bubbles sent in the same minute carry one label between
        // them, printed on the run's last bubble. The first pass can only see
        // the labels above, so an unlabelled row provisionally takes the last
        // label seen on this side, then the last label seen anywhere; the
        // second pass below re-dates it to the run's label underneath when
        // that label is reachable. `time_raw` feeds the envelope hash,
        // so anything else mints a new id for every unlabelled row.
        let resolved = match &explicit_time {
            // Photo labels already participate in look-ahead. Keep them out
            // of the fallback for later text and file rows, whose ids it would
            // change.
            Some(time) if standalone => Some((position, time.clone())),
            Some(time) => {
                last_time = Some((position, time.clone()));
                match side {
                    Side::Left => last_left_time = Some((position, time.clone())),
                    Side::Right => last_right_time = Some((position, time.clone())),
                    Side::Unknown => {}
                }
                Some((position, time.clone()))
            }
            None => match side {
                Side::Left => last_left_time.clone(),
                Side::Right => last_right_time.clone(),
                Side::Unknown => None,
            }
            .or_else(|| last_time.clone()),
        };
        if let Some(rows) = trace.as_deref_mut() {
            rows[position]["time_source"] = resolved.as_ref().map(|(pos, _)| *pos).into();
        }
        let time_raw = resolved.map(|(_, time)| time).unwrap_or_default();

        let author = match named {
            Some(name) => {
                left_anchor = match side {
                    Side::Left => Some((name.to_string(), minutes)),
                    _ => None,
                };
                name.to_string()
            }
            None => {
                let inherited = match (&left_anchor, side) {
                    (Some((name, anchor)), Side::Left) if non_decreasing(*anchor, minutes) => {
                        Some((name.clone(), minutes.or(*anchor)))
                    }
                    _ => None,
                };
                match inherited {
                    Some((name, anchor)) => {
                        left_anchor = Some((name.clone(), anchor));
                        name
                    }
                    // Never guess the user: only a right-side bubble
                    // is the user's own.
                    None => {
                        left_anchor = None;
                        match side {
                            Side::Right => SELF_AUTHOR,
                            Side::Left | Side::Unknown => UNKNOWN_AUTHOR,
                        }
                        .to_string()
                    }
                }
            }
        };

        if standalone && named.is_none() {
            photo_anchor = left_anchor.take();
        }
        let image_count = photos.len() as u32;
        let links = row.items.iter().filter(|item| item.role == LINK).count() as u32;
        let urls = count_urls(&body) + statics.iter().map(|text| count_urls(text)).sum::<u32>();

        let long_preview_row = body_item
            .filter(|item| is_long_preview(item, &row.items))
            .map(|_| row.index);
        let missing_time_labels = if !for_files && !body.is_empty() && minutes.is_none() {
            labels
                .iter()
                .filter_map(|&(item, text)| {
                    if Some(text) == named || filenames.contains(&text) {
                        return None;
                    }
                    Some(LabelShape {
                        len: normalize_ws(item.text()).chars().count(),
                        size: item.frame.map(|frame| (frame.w, frame.h)),
                        known: crate::kakao::is_ui_label(text)
                            || crate::kakao::is_unread_count(text)
                            || is_time_text(text)
                            || is_date_like(text)
                            || is_metadata_label(text),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        messages.push(RawMessage {
            author: author.clone(),
            body,
            time_raw,
            has_attachment,
            has_image: image_count > 0,
            attachment_count: if has_attachment {
                filenames.len().max(1) as u32
            } else {
                0
            },
            image_count,
            link_count: links.max(urls),
            date: date.clone(),
            separator_date,
            missing_time_labels,
            attachment_names: if has_attachment {
                filenames.iter().map(|name| name.to_string()).collect()
            } else {
                Vec::new()
            },
            long_preview_row,
            photo_row: (standalone && image_count == 1).then_some(row.index),
        });
        let author = if let Some(original) = original_author {
            photo_author = Some(author);
            original
        } else {
            author
        };
        metas.push(TimeMeta {
            side,
            author,
            explicit: explicit_time,
            separator_before: std::mem::take(&mut pending_separator),
            date: date.clone(),
            row_index: row.index,
            position,
            photo_author,
            message_index: Some(messages.len() - 1),
        });
    }

    // A segment can begin above its first tooltip, even at the top of
    // the dump. Fill both the emitted date and the date the
    // look-ahead compares.
    // Seed a time only where the forward pass had no fallback. A matching
    // run below still takes precedence in the next pass.
    let mut next_date = None;
    let mut next_label = None;
    for meta in metas.iter_mut().rev() {
        if meta.date.is_none() {
            meta.date.clone_from(&next_date);
        } else if meta.date != next_date {
            // Tooltips alone can mark a day change with no separator row.
            next_label = None;
            next_date.clone_from(&meta.date);
        }
        if let Some(time) = &meta.explicit {
            next_label = Some((meta.position, time));
        }
        if let Some(index) = meta.message_index {
            let message = &mut messages[index];
            message.date = meta.date.clone();
            if message.time_raw.is_empty() {
                if let Some((source, time)) = next_label {
                    message.time_raw = time.clone();
                    if let Some(rows) = trace.as_deref_mut() {
                        rows[meta.position]["time_source"] = source.into();
                    }
                }
            }
        }
        if meta.separator_before {
            next_date = None;
            next_label = None;
        }
    }

    // KakaoTalk prints a same-minute run's time on the run's LAST
    // bubble, below the others, so an unlabelled bubble takes the next label
    // below it on the same side — as long as no other-side row, date
    // separator, day change (dates can come from tooltips alone, with no
    // separator row) or row from another sender comes between. Otherwise the
    // provisional label stands (above, or below on any side when there
    // was none above). An unknown side cannot establish a run.
    for start in 0..metas.len() {
        let Some(message_index) = metas[start].message_index else {
            continue;
        };
        if metas[start].explicit.is_some() || metas[start].side == Side::Unknown {
            continue;
        }
        let photo = messages[message_index].is_photo_only();
        let sender = metas[start].sender_for(photo);
        for next in (start + 1)..metas.len() {
            let row = &metas[next];
            if row.separator_before
                || row.side != metas[start].side
                || row.sender_for(photo) != sender
                || row.date != metas[start].date
            {
                break;
            }
            if let Some(time) = &row.explicit {
                messages[message_index].time_raw = time.clone();
                if let Some(rows) = trace.as_deref_mut() {
                    rows[metas[start].position]["time_source"] = row.position.into();
                }
                break;
            }
        }
    }

    let file_context = metas
        .iter()
        .filter_map(|meta| {
            let message = &messages[meta.message_index?];
            message.has_attachment.then(|| {
                (
                    meta.row_index,
                    FileContext {
                        author: message.author.clone(),
                        time_raw: message.time_raw.clone(),
                    },
                )
            })
        })
        .collect();
    // Keep photos as context until both time passes and all indexed lookups
    // finish. Without a time they would advance the mark to the read time.
    // Keep timed photos without a date to avoid losing last night's leading
    // rows. On the first night, an older photo can thus get a recent date.
    messages.retain(|m| !m.is_photo_only() || !m.time_raw.is_empty());
    let excess = messages.len().saturating_sub(limit as usize);
    messages.drain(..excess);
    (
        ReadOutput {
            skipped_notices,
            chat: dump.chat.clone(),
            count: Some(messages.len() as u64),
            fetched_at: dump.fetched_at.clone(),
            messages,
            // The driver is the only reader left.
            engine: crate::kakao::ENGINE_NATIVE.to_string(),
            stale_retry: None,
            open_strategy: None,
            open_unreadable_rows: 0,
            open_rescans: 0,
            open_scan_ms: None,
            open_passes_ms: Vec::new(),
            open_list_rows: 0,
            open_activation_ms: None,
            rows_sha256: dump.rows_sha256.clone(),
            photo_sha256: dump.photo_sha256.clone(),
        },
        file_context,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_TO_ONE_EN: &str = include_str!("../fixtures/native/one-to-one-en.json");
    const GROUP_LEFT_CHAIN: &str = include_str!("../fixtures/native/group-left-chain.json");
    const KOREAN_TIMES: &str = include_str!("../fixtures/native/korean-times.json");
    const IMAGE_CAPTION: &str = include_str!("../fixtures/native/image-caption.json");
    const FILE_AND_LINK: &str = include_str!("../fixtures/native/file-and-link.json");
    const ENGLISH_UI_GROUP: &str = include_str!("../fixtures/native/english-ui-group.json");
    const CHATS_LIST: &str = include_str!("../fixtures/native/chats-list.json");
    const UNREAD_TIME_LABEL: &str = include_str!("../fixtures/native/unread-time-label.json");
    const UNREAD_ENGLISH: &str = include_str!("../fixtures/native/unread-english-labels.json");
    const EDITED_LABEL: &str = include_str!("../fixtures/native/edited-label.json");
    const OWN_FILE_ROW: &str = include_str!("../fixtures/native/own-file-row.json");
    const OWN_FILE_RUN_LABEL: &str = include_str!("../fixtures/native/own-file-run-label.json");
    const WIDE_OWN_ROW: &str = include_str!("../fixtures/native/wide-own-row.json");
    const PHOTO_ANCHOR: &str = include_str!("../fixtures/native/photo-anchor.json");
    const LONG_MESSAGE: &str = include_str!("../fixtures/native/long-message.json");

    fn today() -> Date {
        Date::new(2026, 9, 11).unwrap()
    }

    /// A Sunday, so the "Yesterday" case lands on a Saturday and the
    /// weekday cases have known answers.
    fn chats_today() -> Date {
        Date::new(2026, 9, 20).unwrap()
    }

    /// (author, body, time_raw, date) for every message, in order.
    fn plain(output: &ReadOutput) -> Vec<(&str, &str, &str, Option<&str>)> {
        output
            .messages
            .iter()
            .map(|message| {
                (
                    message.author.as_str(),
                    message.body.as_str(),
                    message.time_raw.as_str(),
                    message.date.as_deref(),
                )
            })
            .collect()
    }

    fn frame(x: f64, w: f64) -> Frame {
        Frame {
            x,
            y: 400.0,
            w,
            h: 40.0,
        }
    }

    /// Real frames, invented names and text:
    /// two long messages with the button below their preview (one also has
    /// reaction buttons), a reaction row, a link preview whose title ends in
    /// `…` and a 500-character message without `…` that keeps the button
    /// shape below it. Only the two previews are flagged, each with its row.
    #[test]
    fn only_a_preview_with_its_button_below_is_a_long_message() {
        let dump = parse_dump(LONG_MESSAGE).unwrap();
        let out = extract_at(&dump, 30, today());
        let flagged: Vec<(Option<usize>, usize, bool)> = out
            .messages
            .iter()
            .map(|message| {
                (
                    message.long_preview_row,
                    message.body.chars().count(),
                    message.body.ends_with(PREVIEW_ELLIPSIS),
                )
            })
            .collect();
        assert_eq!(
            flagged,
            [
                (Some(0), 501, true),
                (Some(1), 501, true),
                (None, 58, false),
                (None, 53, true),
                (None, 500, false),
            ]
        );
        assert_eq!(out.messages[0].author, "Minji Han");
        assert_eq!(out.messages[0].date.as_deref(), Some("2026-11-22"));
        // A text area alone, with no button below it, is not one.
        let mut row = dump.rows[0].clone();
        row.items
            .retain(|item| item.role != BUTTON || item.frame.is_some_and(|f| f.h != 35.0));
        let alone = ReadDump {
            rows: vec![row],
            ..dump.clone()
        };
        assert_eq!(
            extract_at(&alone, 30, today()).messages[0].long_preview_row,
            None
        );
    }

    #[test]
    fn one_to_one_english_room() {
        let dump = parse_dump(ONE_TO_ONE_EN).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(out.chat, "Sample Buddy");
        assert_eq!(out.count, Some(3));
        assert_eq!(out.fetched_at.as_deref(), Some("2026-09-11T01:00:00.000Z"));
        assert_eq!(
            plain(&out),
            vec![
                (
                    "Sample Buddy",
                    "Are we still on for tomorrow?",
                    "6:52 PM",
                    Some("2026-09-10")
                ),
                ("(me)", "Yes, 10am works.", "6:55 PM", Some("2026-09-10")),
                (
                    "Sample Buddy",
                    "See you then.",
                    "7:01 PM",
                    Some("2026-09-10")
                ),
            ]
        );
        assert!(out
            .messages
            .iter()
            .all(|message| !message.has_image && !message.has_attachment));
    }

    #[test]
    fn group_room_left_chain() {
        let dump = parse_dump(GROUP_LEFT_CHAIN).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                (
                    "Minsu Kim",
                    "Sharing the agenda for today.",
                    "9:05 AM",
                    Some("2026-09-11")
                ),
                // No sender label: inherited from the row above (left chain).
                (
                    "Minsu Kim",
                    "Slides are in the drive folder.",
                    "9:06 AM",
                    Some("2026-09-11")
                ),
                (
                    "Jiyoung Park",
                    "Lovely, taking a look now.",
                    "9:10 AM",
                    Some("2026-09-11")
                ),
                ("(me)", "Let's start at 10.", "9:12 AM", Some("2026-09-11")),
                // The right-side row above reset the anchor, so an unlabelled
                // left row has no sender: (unknown), never (me).
                (
                    "(unknown)",
                    "Anchor was reset by the row above.",
                    "9:15 AM",
                    Some("2026-09-11")
                ),
            ]
        );
    }

    /// The own file-run fixture preserves the intervening member's labelled
    /// row from the observed dump shape; names and text are invented. The
    /// trailing unlabelled own row is synthetic.
    #[test]
    fn an_unlabelled_own_row_takes_the_runs_label_below() {
        let dump = parse_dump(OWN_FILE_RUN_LABEL).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                (
                    "(me)",
                    "The watering run already used 85% of the tank.",
                    "4:40 PM",
                    None
                ),
                // The next member label closes this same-side run.
                (
                    "Sora Kim",
                    "Asking what happens when it runs dry.",
                    "4:48 PM",
                    None
                ),
                ("Sora Kim", "Here is the reply.", "4:48 PM", None),
                // Unlabelled own file rows above the run's labelled bubble
                // take its time, not the 4:40 PM above.
                ("(me)", "survey-notes-draft.pdf", "4:51 PM", None),
                ("(me)", "survey-data-appendix.xlsx", "4:51 PM", None),
                ("(me)", "Same bucket both times.", "4:51 PM", None),
                // Nothing labelled below on its side: the label above stands.
                ("(me)", "Tell me which one opens.", "4:51 PM", None),
            ]
        );
        assert_eq!(out.messages[3].attachment_count, 1);
        assert_eq!(out.messages[4].attachment_count, 1);
    }

    #[test]
    fn small_own_image_keeps_the_side_and_label_of_the_preceding_text() {
        let mut dump = parse_dump(OWN_FILE_RUN_LABEL).unwrap();
        dump.rows.swap(5, 6);
        let last = &mut dump.rows[6];
        last.items.retain(|item| item.role != TEXT_AREA);
        let image = last
            .items
            .iter_mut()
            .find(|item| item.role == IMAGE)
            .unwrap();
        let frame = image.frame.as_mut().unwrap();
        frame.w = 60.0;
        frame.h = 60.0;
        let mut copy = serde_json::Value::Null;
        let out = extract_traced(&dump, 30, &mut copy);
        assert_eq!(out.messages.len(), 6);
        assert_eq!(out.messages[5].author, SELF_AUTHOR);
        assert_eq!(out.messages[5].time_raw, "4:51 PM");
        assert_eq!(copy["rows"][6]["side"], "right");
        assert_eq!(copy["rows"][5]["time_source"], 6);
    }

    #[test]
    fn photo_rows_are_time_sources_and_side_barriers() {
        let base = parse_dump(OWN_FILE_RUN_LABEL).unwrap();
        // A left context row interrupts an own file run even though it is
        // not emitted. Its geometry/name comes from the member fixture row.
        let mut interrupted = base.clone();
        let mut photo = base.rows[1].clone();
        photo.items.retain(|item| item.role != TEXT_AREA);
        interrupted.rows.insert(5, photo);
        let out = extract_at(&interrupted, 30, today());
        assert_eq!(out.messages[3].time_raw, "4:40 PM");
        assert_eq!(out.messages[4].time_raw, "4:40 PM");

        // The last labelled bubble may itself be an own photo. Its
        // label is still the end of the same-side run, not invisible context.
        let mut source = base.clone();
        source.rows[5].items.retain(|item| item.role != TEXT_AREA);
        // A photo content frame, not the tiny decorative text bubble.
        for item in &mut source.rows[5].items {
            if item.role == IMAGE {
                if let Some(frame) = &mut item.frame {
                    frame.w = 96.0;
                    frame.h = 96.0;
                }
            }
        }
        let out = extract_at(&source, 30, today());
        assert_eq!(out.messages[3].time_raw, "4:51 PM");
        assert_eq!(out.messages[4].time_raw, "4:51 PM");
    }

    /// The look-ahead stops at a labelled row from another sender and
    /// at a date separator; in both cases the unlabelled row keeps the label
    /// above. Frames from the group-left-chain fixture's rows.
    #[test]
    fn another_sender_or_a_separator_below_stops_the_look_ahead() {
        let json = r#"{"chat":"G","transcript":{"x":24,"y":391,"w":760,"h":692},"rows":[
          {"index":0,"frame":{"x":24,"y":400,"w":760,"h":64},"items":[
            {"role":"AXStaticText","value":"Minsu Kim","frame":{"x":80,"y":400,"w":90,"h":16}},
            {"role":"AXImage","frame":{"x":32,"y":400,"w":36,"h":36}},
            {"role":"AXTextArea","value":"Sharing the agenda for today.","frame":{"x":80,"y":420,"w":240,"h":40}},
            {"role":"AXStaticText","value":"9:05 AM","frame":{"x":330,"y":450,"w":60,"h":14}}]},
          {"index":1,"frame":{"x":24,"y":470,"w":760,"h":48},"items":[
            {"role":"AXTextArea","value":"Slides are in the drive folder.","frame":{"x":80,"y":470,"w":240,"h":40}}]},
          {"index":2,"frame":{"x":24,"y":524,"w":760,"h":64},"items":[
            {"role":"AXStaticText","value":"Jiyoung Park","frame":{"x":80,"y":524,"w":90,"h":16}},
            {"role":"AXImage","frame":{"x":32,"y":524,"w":36,"h":36}},
            {"role":"AXTextArea","value":"Lovely, taking a look now.","frame":{"x":80,"y":544,"w":240,"h":40}},
            {"role":"AXStaticText","value":"9:10 AM","frame":{"x":330,"y":574,"w":60,"h":14}}]},
          {"index":3,"frame":{"x":24,"y":594,"w":760,"h":48},"items":[
            {"role":"AXTextArea","value":"Same sender, one more file.","frame":{"x":80,"y":594,"w":240,"h":40}}]},
          {"index":4,"frame":{"x":24,"y":648,"w":760,"h":32},"items":[
            {"role":"AXTextArea","value":"2026-09-12","frame":{"x":340,"y":648,"w":120,"h":20}}]},
          {"index":5,"frame":{"x":24,"y":686,"w":760,"h":64},"items":[
            {"role":"AXStaticText","value":"Jiyoung Park","frame":{"x":80,"y":686,"w":90,"h":16}},
            {"role":"AXImage","frame":{"x":32,"y":686,"w":36,"h":36}},
            {"role":"AXTextArea","value":"Back again the next day.","frame":{"x":80,"y":706,"w":240,"h":40}},
            {"role":"AXStaticText","value":"8:01 AM","frame":{"x":330,"y":736,"w":60,"h":14}}]}]}"#;
        let out = extract_at(&parse_dump(json).unwrap(), 30, today());
        assert_eq!(
            plain(&out),
            vec![
                (
                    "Minsu Kim",
                    "Sharing the agenda for today.",
                    "9:05 AM",
                    None
                ),
                // The label below is Jiyoung Park's: the label above stands.
                (
                    "Minsu Kim",
                    "Slides are in the drive folder.",
                    "9:05 AM",
                    None
                ),
                (
                    "Jiyoung Park",
                    "Lovely, taking a look now.",
                    "9:10 AM",
                    None
                ),
                // A date separator stands between this row and the labelled
                // same-sender row below: the label above stands.
                (
                    "Jiyoung Park",
                    "Same sender, one more file.",
                    "9:10 AM",
                    None
                ),
                (
                    "Jiyoung Park",
                    "Back again the next day.",
                    "8:01 AM",
                    Some("2026-09-12")
                ),
            ]
        );
    }

    /// A member's photo-only bubble keeps the sender chain — the
    /// next unlabelled bubble inherits the name the photo carried, time
    /// included, and an unnamed skipped row still clears the anchor. Frames
    /// from a saved driver dump (a group room's photo rows and the bubbles
    /// around them), names and text invented.
    #[test]
    fn a_named_photo_only_row_keeps_the_sender_chain() {
        let dump = parse_dump(PHOTO_ANCHOR).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                (
                    "Hana Seo",
                    "The trail map is finally ready.",
                    "5:40 PM",
                    Some("2026-09-23")
                ),
                ("Dohyun Kim", "", "5:43 PM", Some("2026-09-23")),
                (
                    "Dohyun Kim",
                    "Uploading the photos from yesterday too.",
                    "5:43 PM",
                    Some("2026-09-23")
                ),
                // The unnamed skipped row above cleared the anchor, as before.
                (
                    "(unknown)",
                    "Which trailhead are we meeting at?",
                    "5:50 PM",
                    Some("2026-09-23")
                ),
                ("Mira Jung", "", "5:55 PM", Some("2026-09-23")),
                (
                    "Mira Jung",
                    "This one is from the summit.",
                    "5:58 PM",
                    Some("2026-09-23")
                ),
            ]
        );
    }

    // Only the frames come from a read. All names and content are synthetic.
    const BUTTON_DAYS: &str = include_str!("../tests/fixtures/button-separator.json");
    const DESCRIBED_DAYS: &str = include_str!("../fixtures/native/described-days.json");

    #[test]
    fn empty_button_fixtures_keep_their_message_ids() {
        let reference = "2026-09-11T12:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let mut ids = Sha256::new();
        for fixture in [
            BUTTON_DAYS,
            PHOTO_ANCHOR,
            include_str!("../fixtures/native/single-file-transcript.json"),
            include_str!("../fixtures/native/downloaded-file-viewport.json"),
            include_str!("../fixtures/native/rendered-photo-viewport.json"),
        ] {
            let dump = parse_dump(fixture).unwrap();
            for message in &extract_at(&dump, u32::MAX, today()).messages {
                let envelope = crate::kakao::build_envelope(
                    &dump.chat,
                    "room",
                    message,
                    &reference,
                    1,
                    crate::kakao::ENGINE_NATIVE,
                );
                ids.update(envelope.message.id);
            }
        }
        // Pinned before recognising described buttons, including dated IDs.
        assert_eq!(
            format!("{:x}", ids.finalize()),
            "1457c49c87d7a6fb4a185af78630f2e32719bc2a3e744f670087c12289276a1d"
        );
    }

    #[test]
    fn separator_date_ends_at_a_new_tooltip_day_and_never_backfills() {
        let dump = parse_dump(
            r#"{"chat":"sample","rows":[
            {"index":0,"items":[{"role":"AXTextArea","value":"before"}]},
            {"index":1,"items":[{"role":"AXTextArea","value":"tooltip only"},
                                {"role":"AXStaticText","value":"Edited","help":"9/8/26"}]},
            {"index":2,"items":[{"role":"AXTextArea","value":"2026-09-09"}]},
            {"index":3,"items":[{"role":"AXTextArea","value":"under separator"}]},
            {"index":4,"items":[{"role":"AXTextArea","value":"confirmed"},
                                {"role":"AXStaticText","value":"Edited","help":"9/9/26"}]},
            {"index":5,"items":[{"role":"AXTextArea","value":"day changed"},
                                {"role":"AXStaticText","value":"Edited","help":"9/10/26"}]},
            {"index":6,"items":[{"role":"AXTextArea","value":"after"}]},
            {"index":7,"items":[{"role":"AXTextArea","value":"same date again"},
                                {"role":"AXStaticText","value":"Edited","help":"9/9/26"}]}
        ]}"#,
        )
        .unwrap();
        let read = extract_at(&dump, 30, today());
        let dates: Vec<_> = read
            .messages
            .iter()
            .map(|m| (m.date.as_deref(), m.separator_date))
            .collect();
        assert_eq!(
            dates,
            [
                (Some("2026-09-08"), false),
                (Some("2026-09-08"), false),
                (Some("2026-09-09"), true),
                (Some("2026-09-09"), true),
                (Some("2026-09-10"), false),
                (Some("2026-09-10"), false),
                (Some("2026-09-09"), false),
            ]
        );
    }

    #[test]
    fn missing_time_summary_reports_only_unnamed_label_shapes_for_text_and_files() {
        let dump = parse_dump(
            r#"{"chat":"private-room-z","rows":[
            {"index":0,"items":[
                {"role":"AXStaticText","value":"private-sender-z"},
                {"role":"AXTextArea","value":"private-body-z"},
                {"role":"AXStaticText","title":"Edited","frame":{"w":37,"h":14}},
                {"role":"AXStaticText","description":"opaque-z","frame":{"w":56,"h":15}}
            ]},
            {"index":1,"items":[{"role":"AXTextArea","value":"2026-09-10"}]},
            {"index":2,"items":[
                {"role":"AXStaticText","value":"private-sender-z"},
                {"role":"AXStaticText","value":"private-file-z.pdf"},
                {"role":"AXStaticText","value":"Unread 7"},
                {"role":"AXButton","title":"Save"}
            ]}
        ]}"#,
        )
        .unwrap();
        let read = extract_at(&dump, 30, today());
        assert!(read.messages[1].has_attachment);
        assert_eq!(
            missing_time_summary(&read.messages).as_deref(),
            Some("native read: missing_time=2 known_date=1 labels=[len=6 size=37x14 known=true, len=8 size=56x15 known=false, len=8 size=? known=true]")
        );
    }

    #[test]
    fn missing_time_summary_uses_the_final_clock_after_borrowing() {
        let dump = parse_dump(BUTTON_DAYS).unwrap();
        let mut read = extract_at(&dump, 30, today());
        assert!(read.messages.iter().all(|m| !m.separator_date));
        assert_eq!(read.messages[0].time_raw, "4:15 PM");
        assert_eq!(missing_time_summary(&read.messages), None);
        read.messages[0].time_raw = "unusable".into();
        assert_eq!(
            missing_time_summary(&read.messages).as_deref(),
            Some("native read: missing_time=1 known_date=1 labels=[]")
        );
    }

    #[test]
    fn described_days_keep_their_runs_with_or_without_tooltips() {
        for korean in [false, true] {
            let mut dump = parse_dump(DESCRIBED_DAYS).unwrap();
            if korean {
                dump.rows[0].items[0].description = Some("2026년 9월 9일 수요일".into());
                dump.rows[2].items[1].description = Some("2026년 9월 10일 목요일".into());
            }
            for tooltips in [false, true] {
                if tooltips {
                    dump.rows[1].items[2].help = Some("9/9/26".into());
                    dump.rows[6].items[1].help = Some("2026. 9. 10.".into());
                }
                let mut trace = serde_json::Value::Null;
                let out = extract_traced_at(&dump, 30, today(), &mut trace);
                assert_eq!(
                    plain(&out),
                    [
                        ("Sender A", "Earlier", "5:30 PM", Some("2026-09-09")),
                        ("Sender B", "First", "9:15 AM", Some("2026-09-10")),
                        ("Sender B", "Second", "9:15 AM", Some("2026-09-10")),
                        ("Sender B", "", "9:16 AM", Some("2026-09-10")),
                    ]
                );
                assert!(out.messages[3].is_photo_only());
                assert!(out.messages.iter().all(|m| m.separator_date));
                assert_eq!(trace["rows"][2]["date_separator"], true);
                assert_eq!(trace["rows"][4]["time_source"], 6);
                for marker in [3, 5] {
                    assert!(trace["rows"][marker].get("side").is_none());
                    assert!(trace["rows"][marker].get("date_separator").is_none());
                }
            }
        }
    }

    #[test]
    fn a_described_boundary_clears_the_previous_sender_and_clock() {
        let mut dump = parse_dump(DESCRIBED_DAYS).unwrap();
        dump.rows.truncate(5);
        dump.rows[4].items.remove(0);
        for (description, expected) in [
            ("Thursday, September 10, 2026", Some("2026-09-10")),
            ("Wednesday, September 10, 2026", None),
            ("Tuesday, February 30, 2026", None),
            ("Since Thursday, September 10, 2026", None),
            ("Thursday, September 10, 2026 extra", None),
            ("Thursday,September10,2026", None),
            ("2026년 9월 10일 수요일", None),
            ("2026년 9월 31일 목요일", None),
            ("2026년 9월 10일 목요일 이후", None),
            ("Details", None),
        ] {
            dump.rows[2].items[1].description = Some(description.into());
            let out = extract_at(&dump, 30, today());
            assert_eq!(
                plain(&out)[1],
                (UNKNOWN_AUTHOR, "First", "", expected),
                "{description}"
            );
        }
    }

    #[test]
    fn a_marker_preserves_the_sender_between_photos() {
        let mut dump = parse_dump(DESCRIBED_DAYS).unwrap();
        let mut marker = dump.rows[3].clone();
        marker.index = 8;
        let mut photo = dump.rows[7].clone();
        photo.index = 9;
        dump.rows.extend([marker, photo]);
        let out = extract_at(&dump, 30, today());
        assert_eq!(out.messages.len(), 5);
        for message in &out.messages[3..] {
            assert!(message.is_photo_only());
            assert_eq!(message.author, "Sender B");
            assert_eq!(message.time_raw, "9:16 AM");
        }
    }

    #[test]
    fn full_width_buttons_are_markers_only_for_nonempty_non_dates() {
        let dump = parse_dump(DESCRIBED_DAYS).unwrap();
        let mut row = dump.rows[3].clone();
        let classify = |row: &DumpRow| classify_button_row(row, dump.transcript.as_ref());
        assert!(matches!(classify(&row), ButtonRow::Marker));
        row.items[0].description = Some(" ".into());
        assert!(matches!(classify(&row), ButtonRow::Separator(None)));
        row.items[0].description = Some("Thursday, February 29, 2024".into());
        assert!(matches!(classify(&row), ButtonRow::Separator(Some(date)) if date == "2024-02-29"));
        row.items[0].title = Some("Details".into());
        assert!(matches!(classify(&row), ButtonRow::Other));
    }

    #[test]
    fn long_dates_in_text_bubbles_are_messages() {
        let mut dump = parse_dump(DESCRIBED_DAYS).unwrap();
        dump.rows.truncate(2);
        for body in ["Thursday, September 10, 2026", "2026년 9월 10일 목요일"] {
            dump.rows[1].items[1].value = Some(body.into());
            let out = extract_at(&dump, 30, today());
            assert_eq!(
                plain(&out),
                [("Sender A", body, "5:30 PM", Some("2026-09-09"))]
            );
        }
    }

    #[test]
    fn centred_notices_are_transparent_to_a_message_run() {
        let dump = parse_dump(include_str!("../tests/fixtures/centred-notices.json")).unwrap();
        let mut trace = serde_json::Value::Null;
        let out = extract_traced(&dump, 30, &mut trace);
        assert_eq!(out.skipped_notices, 2);
        assert_eq!(out.messages.len(), 3);
        for (index, message) in out.messages.iter().enumerate() {
            assert_eq!(message.author, "Parker");
            assert_eq!(message.date.as_deref(), Some("2026-09-11"));
            assert_eq!(message.time_raw, "9:25 AM");
            assert_eq!(message.body, ["First", "OK", "Third"][index]);
        }
        for i in [0, 2, 4] {
            assert_eq!(trace["rows"][i]["time_source"], 4);
        }
        for i in [1, 3] {
            assert!(trace["rows"][i].get("time_source").is_none());
        }
        assert_eq!(extract_messages(&dump, 1).skipped_notices, 2);
    }

    #[test]
    fn uncertain_notice_shapes_remain_messages() {
        let dump = parse_dump(include_str!("../tests/fixtures/centred-notices.json")).unwrap();
        let transcript = dump.transcript.as_ref();
        let row = &dump.rows[1];
        assert!(is_notice(row, transcript));
        assert!(!is_notice(row, None));
        for role in [STATIC_TEXT, BUTTON, IMAGE, TEXT_AREA, "AXUnknown"] {
            let mut extra = row.clone();
            extra.items.push(DumpItem {
                role: role.into(),
                ..Default::default()
            });
            assert!(!is_notice(&extra, transcript));
        }
        let mut bubble = row.clone();
        let area = bubble
            .items
            .iter()
            .position(|i| i.role == TEXT_AREA)
            .unwrap();
        bubble.items[area].frame.as_mut().unwrap().h = 16.0;
        assert!(!is_notice(&bubble, transcript));
        bubble.items[area].frame = None;
        assert!(!is_notice(&bubble, transcript));
    }

    #[test]
    fn button_days_backfill_the_leading_run_and_trace_each_source() {
        let dump = parse_dump(BUTTON_DAYS).unwrap();
        let mut copy = serde_json::Value::Null;
        let out = extract_traced(&dump, 30, &mut copy);
        assert_eq!(out.messages.len(), 4);
        for (pair, source, time, date) in [
            (0, 1, "4:15 PM", "2026-09-10"),
            (2, 4, "9:25 AM", "2026-09-11"),
        ] {
            for message in &out.messages[pair..pair + 2] {
                assert_eq!(message.time_raw, time);
                assert_eq!(message.date.as_deref(), Some(date));
            }
            assert_eq!(copy["rows"][source - 1]["time_source"], source);
        }
        assert_eq!(copy["rows"][2]["date_separator"], true);
        assert!(!copy.to_string().contains("Morgan"));
    }

    #[test]
    fn only_a_single_blank_centred_button_separates_days() {
        let dump = parse_dump(BUTTON_DAYS).unwrap();
        let mut row = dump.rows[2].clone();
        let matches = |r: &DumpRow| {
            matches!(
                classify_button_row(r, dump.transcript.as_ref()),
                ButtonRow::Separator(_)
            )
        };
        assert!(matches!(classify_button_row(&row, None), ButtonRow::Other));
        row.items.push(DumpItem {
            role: "AXUnknown".into(),
            ..Default::default()
        });
        row.items[1].frame.as_mut().unwrap().h = 31.0;
        row.items[1].frame.as_mut().unwrap().x += 2.0;
        assert!(matches(&row));
        row.items[1].frame.as_mut().unwrap().x += 0.1;
        assert!(!matches(&row));
        for field in ["title", "value", "description", "help"] {
            let mut r = dump.rows[2].clone();
            let button = &mut r.items[1];
            let text = match field {
                "title" => &mut button.title,
                "value" => &mut button.value,
                "description" => &mut button.description,
                _ => &mut button.help,
            };
            *text = Some("Details".into());
            assert_eq!(matches(&r), field == "description");
        }
        let mut r = dump.rows[2].clone();
        r.items.push(DumpItem {
            role: IMAGE.into(),
            ..Default::default()
        });
        assert!(!matches(&r));
        r.items.pop();
        r.items[1].frame = None;
        assert!(!matches(&r));
        let mut r = dump.rows[2].clone();
        r.frame = None;
        assert!(!matches(&r));
    }

    #[test]
    fn a_segment_without_labels_inherits_nothing_from_either_day() {
        let mut dump = parse_dump(BUTTON_DAYS).unwrap();
        let mut middle = dump.rows[3].clone();
        middle.items.remove(0);
        dump.rows.splice(3..3, [middle, dump.rows[2].clone()]);
        let out = extract_at(&dump, 30, today());
        let m = &out.messages[2];
        assert_eq!(m.author, UNKNOWN_AUTHOR);
        assert!(m.date.is_none() && m.time_raw.is_empty());
    }

    #[test]
    fn reverse_fallback_respects_tooltip_days_without_a_separator() {
        for (tooltip, expected) in [("9/11/26", ""), ("9/10/26", "9:25 AM")] {
            let mut dump = parse_dump(BUTTON_DAYS).unwrap();
            dump.rows.remove(2);
            dump.rows.remove(0);
            // A photo label dates the following text but does not supply
            // its fallback time. The next label is on the opposite side.
            dump.rows[0].items[0].value = Some("5:00 PM".into());
            dump.rows[0].items[1] = DumpItem {
                role: IMAGE.into(),
                frame: Some(Frame {
                    x: 83.0,
                    y: 400.0,
                    w: 180.0,
                    h: 150.0,
                }),
                ..Default::default()
            };
            dump.rows[2].items[0].help = Some(tooltip.into());
            dump.rows[2].items[1].frame.as_mut().unwrap().x = 540.0;
            let mut copy = serde_json::Value::Null;
            let out = extract_traced(&dump, 30, &mut copy);
            assert!(out.messages[0].is_photo_only());
            assert_eq!(out.messages[2].author, SELF_AUTHOR);
            assert_eq!(out.messages[1].date.as_deref(), Some("2026-09-10"));
            assert_eq!(out.messages[1].time_raw, expected);
            assert_eq!(
                copy["rows"][1]["time_source"].as_u64(),
                (!expected.is_empty()).then_some(2)
            );
            // An unlabelled photo in that position is omitted if the
            // only available fallback belongs to another day.
            dump.rows[1].items[1] = dump.rows[0].items[1].clone();
            let photos = extract_at(&dump, 30, today());
            assert_eq!(
                photos.messages.len(),
                if expected.is_empty() { 2 } else { 3 }
            );
            if !expected.is_empty() {
                assert!(photos.messages[1].is_photo_only());
                assert_eq!(photos.messages[1].time_raw, expected);
            }
        }
    }

    #[test]
    fn first_row_can_take_a_label_from_the_opposite_side_only_in_its_segment() {
        let mut dump = parse_dump(BUTTON_DAYS).unwrap();
        dump.rows[4].items[1].frame.as_mut().unwrap().x = 540.0;
        let mut copy = serde_json::Value::Null;
        let out = extract_traced(&dump, 30, &mut copy);
        assert_eq!(out.messages[3].author, SELF_AUTHOR);
        assert_eq!(out.messages[2].time_raw, "9:25 AM");
        assert_eq!(copy["rows"][3]["time_source"], 4);
    }

    #[test]
    fn korean_times_and_date_separator() {
        let dump = parse_dump(KOREAN_TIMES).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                (
                    "박마루",
                    "오늘 산책 시간표를 다시 봐 주세요.",
                    "오전 9:05",
                    Some("2026-09-04")
                ),
                (
                    "(me)",
                    "네, 잘 읽었습니다.",
                    "오후 2:27",
                    Some("2026-09-04")
                ),
                ("박마루", "고맙습니다.", "오후 2:30", Some("2026-09-04")),
            ]
        );
    }

    #[test]
    fn blank_text_area_with_a_background_is_only_sender_context() {
        let mut dump = parse_dump(PHOTO_ANCHOR).unwrap();
        dump.rows.truncate(3);
        let mut blank = dump.rows[2]
            .items
            .iter()
            .find(|item| item.role == TEXT_AREA)
            .unwrap()
            .clone();
        blank.value = Some("  ".into());
        let row = &mut dump.rows[1];
        let image = row
            .items
            .iter_mut()
            .find(|item| item.role == IMAGE)
            .unwrap();
        let frame = image.frame.as_mut().unwrap();
        frame.h = 88.0;
        blank.frame = Some(Frame {
            x: frame.x + 8.0,
            y: frame.y + 8.0,
            w: frame.w - 16.0,
            h: 72.0,
        });
        row.items.push(blank);
        let out = extract_at(&dump, 30, today());
        assert_eq!(out.messages.len(), 2);
        assert_eq!(out.messages[0].author, "Hana Seo");
        assert_eq!(out.messages[0].time_raw, "5:40 PM");
        assert_eq!(out.messages[1].author, "Dohyun Kim");
        assert_eq!(out.messages[1].time_raw, "5:43 PM");
        assert!(out.messages.iter().all(|m| !m.body.is_empty()));
    }

    #[test]
    fn standalone_photos_count_each_image_but_never_the_avatar() {
        let mut dump = parse_dump(IMAGE_CAPTION).unwrap();
        let avatar = dump.rows[0]
            .items
            .iter()
            .find(|item| item.role == IMAGE)
            .unwrap()
            .clone();
        let photo = dump.rows[1].items[0].clone();
        dump.rows[1].items = vec![avatar];
        assert_eq!(extract_at(&dump, 30, today()).messages.len(), 2);
        dump.rows[1].items.extend([photo.clone(), photo]);
        let out = extract_at(&dump, 30, today());
        let message = &out.messages[1];
        assert_eq!(message.image_count, 2);
        assert!(message.body.is_empty());
        assert_eq!(crate::kakao::attachments_for(message).len(), 2);
    }

    #[test]
    fn image_caption_and_standalone_photo() {
        let dump = parse_dump(IMAGE_CAPTION).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                ("이하늬", "여기 사진이요", "오후 1:10", None),
                ("(me)", "", "오후 1:12", None),
                ("(me)", "잘 받았습니다", "오후 1:12", None),
            ]
        );
        let captioned = &out.messages[0];
        assert!(captioned.has_image);
        // The 64 px avatar left of the bubble is not the photo.
        assert_eq!(captioned.image_count, 1);
        assert!(out.messages[1].has_image);
        assert!(!out.messages[2].has_image);
    }

    #[test]
    fn extensionless_names_never_anchor_file_senders_or_change_messages() {
        let attachment = |index, labels: &[&str], x| {
            let mut row = labelled_row(index, labels);
            // The full-width cell is left by the legacy rule, even when
            // the actual file is on the right. A false name then leaks.
            row.frame = Some(frame(0.0, 600.0));
            row.items.last_mut().unwrap().frame = Some(frame(x, 120.0));
            row.items.push(DumpItem {
                role: STATIC_TEXT.into(),
                value: Some("Size: 1KB".into()),
                ..Default::default()
            });
            row
        };
        let mut first = labelled_row(0, &["Brook", "3:10 PM"]);
        first.items.push(DumpItem {
            role: TEXT_AREA.into(),
            value: Some("Two files".into()),
            frame: Some(frame(70.0, 120.0)),
            ..Default::default()
        });
        let dump = ReadDump {
            chat: "Garden".into(),
            transcript: Some(frame(0.0, 600.0)),
            rows: vec![
                first,
                attachment(1, &["Seed"], 70.0),
                attachment(2, &["Soil"], 70.0),
                attachment(3, &["notes.pdf"], 70.0),
                attachment(4, &["Reed", "Leaves"], 70.0),
                attachment(5, &["Mine"], 460.0),
                attachment(6, &["after.pdf"], 70.0),
                attachment(7, &["Ivy", "3:15 PM", "Roots"], 70.0),
                attachment(8, &["3:05 PM", "Older"], 70.0),
            ],
            ..Default::default()
        };
        // Pin the existing message hash inputs, even where a filename was
        // historically emitted as an author. Only file metadata changes.
        let output = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&output),
            [
                ("Brook", "Two files", "3:10 PM", None),
                ("Seed", "", "3:10 PM", None),
                ("Soil", "", "3:10 PM", None),
                ("Soil", "notes.pdf", "3:10 PM", None),
                ("Reed", "", "3:10 PM", None),
                ("Mine", "", "3:10 PM", None),
                ("Mine", "after.pdf", "3:10 PM", None),
                ("Ivy", "", "3:15 PM", None),
                ("Older", "", "3:05 PM", None),
            ]
        );
        let id = |row: usize| {
            let raw = &output.messages[row];
            let time = crate::kakao::identity_time_key(raw, None);
            crate::kakao::identity_hash(&dump.chat, raw, time, 1)
        };
        assert_eq!(
            id(1),
            "e0fc4917c04016d9c8ccf669b03bedf445402d17ba5840c0fa1ac67081c39d8a"
        );
        assert_eq!(
            id(3),
            "d161d7627d4d38a8b8fd26d4df3c8bf7f15930e127330a3ec1b28b90a6e4b7c0"
        );
        let context = file_row_context(&dump);
        assert_eq!(
            (1..=8)
                .map(|index| context[&index].author.as_str())
                .collect::<Vec<_>>(),
            [
                "Brook",
                "Brook",
                "Brook",
                "Reed",
                SELF_AUTHOR,
                UNKNOWN_AUTHOR,
                "Ivy",
                UNKNOWN_AUTHOR
            ]
        );
    }

    #[test]
    fn file_row_and_links() {
        let dump = parse_dump(FILE_AND_LINK).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                ("박마루", "회의자료_초안.pdf", "오후 3:13", None),
                (
                    "김노을",
                    "여기 링크입니다 https://example.com/agenda",
                    "오후 3:20",
                    None
                ),
                (
                    "(me)",
                    "링크 둘 https://a.example.com https://b.example.com",
                    "오후 3:22",
                    None
                ),
            ]
        );
        let file = &out.messages[0];
        assert!(file.has_attachment);
        assert_eq!(file.attachment_count, 1);
        assert_eq!(file.link_count, 0);
        // One AXLink item, one URL in the body: counted once.
        assert_eq!(out.messages[1].link_count, 1);
        // No AXLink items, two URLs in the body.
        assert_eq!(out.messages[2].link_count, 2);
        assert!(!out.messages[1].has_attachment);

        // The filename reaches the envelope's file attachment;
        // `existing_fixture_ids_are_unchanged` pins the ids of this fixture.
        assert_eq!(file.attachment_names, ["회의자료_초안.pdf"]);
        assert!(out.messages[1].attachment_names.is_empty());
        let reference = "2026-09-11T12:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let envelope = crate::kakao::build_envelope(
            &dump.chat,
            "room",
            file,
            &reference,
            1,
            crate::kakao::ENGINE_NATIVE,
        );
        let attachment = &envelope.message.attachments[0];
        assert_eq!(attachment.kind, "file");
        assert_eq!(attachment.name.as_deref(), Some("회의자료_초안.pdf"));
        assert!(attachment.path.is_none());
    }

    /// An unread count fused with the time label (`"2\n3:55 PM"`)
    /// is the row's own time on a file row and on a text row, and never the
    /// author: the file row inherits the left-side sender, the right-side
    /// text row is `(me)`.
    #[test]
    fn unread_count_fused_with_the_time_is_the_row_time() {
        let dump = parse_dump(UNREAD_TIME_LABEL).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                ("Nari Cho", "Sending the budget sheet now.", "3:50 PM", None),
                ("Nari Cho", "budget-2026.xlsx", "3:55 PM", None),
                ("(me)", "Got it, thanks.", "3:56 PM", None),
                ("(me)", "No label of its own.", "3:56 PM", None),
            ]
        );
        assert!(out.messages.iter().all(|m| !m.author.contains('\n')));
        assert!(out.messages[1].has_attachment);
        assert_eq!(out.messages[1].attachment_count, 1);
    }

    #[test]
    fn english_unread_labels_supply_only_their_own_time_and_never_an_author() {
        let dump = parse_dump(UNREAD_ENGLISH).unwrap();
        let out = extract_at(&dump, 30, today());
        let date = Some("2026-10-03");
        assert_eq!(out.messages[1].author, "Sample A");
        assert_eq!(
            plain(&out),
            vec![
                ("Sample A", "sample-a", "3:50 PM", date),
                ("Sample A", "sample-b", "3:55 PM", date),
                ("Sample B", "sample-c", "3:56 PM", date),
                ("Sample C", "sample-d", "15:57", date),
                ("Sample C", "3:55 PM, Unread 7", "3:58 PM", date),
                ("Sample C", "Unread 7", "3:58 PM", date),
                ("Sample C", "sample-g", "3:58 PM", date),
            ]
        );
    }

    #[test]
    fn unread_label_without_a_name_or_neighbours_does_not_invent_a_sender() {
        let dump = parse_dump(UNREAD_ENGLISH).unwrap();
        for (index, time) in [(1, "3:55 PM"), (5, "")] {
            let row = dump.rows[index].clone();
            let single = ReadDump {
                rows: vec![row],
                ..dump.clone()
            };
            let out = extract_at(&single, 30, today());
            assert_eq!(out.messages[0].author, UNKNOWN_AUTHOR);
            assert_eq!(out.messages[0].time_raw, time);
        }
    }

    #[test]
    fn comma_unread_and_plain_clocks_have_the_same_native_identity() {
        let reference = "2026-10-03T17:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let read = |clock: &str| {
            let mut dump = parse_dump(UNREAD_ENGLISH).unwrap();
            dump.rows[1].items[1].value = Some(clock.into());
            let out = extract_at(&dump, 30, today());
            let raw = &out.messages[1];
            assert_eq!(raw.author, "Sample A");
            let envelope =
                crate::kakao::build_envelope(&dump.chat, "sample", raw, &reference, 1, &out.engine);
            (
                raw.time_raw.clone(),
                envelope.message.sent_at,
                envelope.message.id,
            )
        };
        for clock in ["3:55 PM", "3:55 PM", "3:55PM", "11:55AM", "15:55"] {
            let plain = read(clock);
            assert_eq!(plain.0, normalize_ws(clock));
            assert_eq!(read(&format!("{clock}, Unread 7")), plain);
        }
    }

    #[test]
    fn unread_lookalikes_remain_names_and_bodies() {
        for text in ["Unread Kim", "3:55 PM, lunch", "Unread", "3:55 PM, Unread"] {
            let mut dump = parse_dump(UNREAD_ENGLISH).unwrap();
            dump.rows[0].items[0].value = Some(text.into());
            dump.rows[0].items[1].value = Some(text.into());
            let out = extract_at(&dump, 30, today());
            assert_eq!(out.messages[0].author, text);
            assert_eq!(out.messages[0].body, text);
        }
    }

    /// The `Edited` label on an unnamed row is never its
    /// author. The right-side row (the verified live shape) is `(me)`; the
    /// left-side row inherits the named sender above it.
    #[test]
    fn the_edited_label_is_never_the_author() {
        let dump = parse_dump(EDITED_LABEL).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                (
                    "(me)",
                    "Happy holidays to everyone on the team.",
                    "12:39 PM",
                    None
                ),
                (
                    "Hana Seo",
                    "Same to you, see you next week.",
                    "12:41 PM",
                    None
                ),
                (
                    "Hana Seo",
                    "Fixed the date in my last line.",
                    "12:42 PM",
                    None
                ),
            ]
        );
        assert!(crate::kakao::is_ui_label(" Edited "));
        assert!(crate::kakao::is_ui_label("수정됨"));
        assert!(!crate::kakao::is_ui_label("Edited by Hana"));
    }

    #[test]
    fn unread_prefix_with_an_unaccepted_time_variant_is_left_alone() {
        let json = r#"{"chat":"G","fetched_at":"2026-10-03T07:00:00.000Z",
          "transcript":{"x":24,"y":391,"w":760,"h":692},
          "rows":[{"index":0,"frame":{"x":24,"y":400,"w":760,"h":64},"items":[
            {"role":"AXStaticText","value":"1\n3:55 pm","frame":{"x":80,"y":400,"w":80,"h":16}},
            {"role":"AXTextArea","value":"hello","frame":{"x":80,"y":420,"w":240,"h":40}}]}]}"#;
        let dump = parse_dump(json).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(out.messages.len(), 1);
        assert_eq!(out.messages[0].author, "1\n3:55 pm");
    }

    /// The envelope ids every pre-existing fixture produces,
    /// pinned before the unread-prefix change. A rule change that alters any
    /// author, time or body here would re-mint those messages on the bus.
    #[test]
    fn existing_fixture_legacy_ids_are_unchanged() {
        let mut ids = Sha256::new();
        for fixture in [
            ONE_TO_ONE_EN,
            GROUP_LEFT_CHAIN,
            KOREAN_TIMES,
            IMAGE_CAPTION,
            FILE_AND_LINK,
            ENGLISH_UI_GROUP,
        ] {
            let dump = parse_dump(fixture).unwrap();
            for (index, message) in extract_at(&dump, 30, today()).messages.iter().enumerate() {
                // Only this row was absent from the original ID sequence.
                if fixture == IMAGE_CAPTION && index == 1 {
                    assert!(message.body.is_empty() && message.has_image);
                    continue;
                }
                let time = crate::kakao::identity_time_key(message, None);
                let hash = crate::kakao::identity_hash(&dump.chat, message, time, 1);
                ids.update(format!("sha256:{hash}").as_bytes());
                ids.update(b"\n");
            }
        }
        // Pinned over the invented fixtures: a change here means these
        // messages get new ids, so they would be filed again.
        assert_eq!(
            format!("{:x}", ids.finalize()),
            "c4ab8f34853db1a377bab14dd7f2029eecd44c0a2924efc1bd052f3bfbfa70c1"
        );
    }

    /// An unlabelled row with no anchor is the user's own
    /// only on the right; on the left (top of the dump) or the undecidable
    /// middle it is `(unknown)`, and its envelope is not `is_me`. The middle
    /// row is synthetic: no avatar or profile button, no time label, not at
    /// the right margin and a dead-band ratio (0.59), so no signal decides.
    #[test]
    fn an_unlabelled_row_without_an_anchor_is_me_only_on_the_right() {
        let json = r#"{"chat":"G","transcript":{"x":24,"y":391,"w":760,"h":692},"rows":[
          {"index":0,"frame":{"x":24,"y":400,"w":760,"h":48},"items":[
            {"role":"AXTextArea","value":"left, top of dump","frame":{"x":80,"y":400,"w":240,"h":40}}]},
          {"index":1,"frame":{"x":24,"y":450,"w":760,"h":48},"items":[
            {"role":"AXTextArea","value":"middle","frame":{"x":400,"y":450,"w":140,"h":40}}]},
          {"index":2,"frame":{"x":24,"y":500,"w":760,"h":48},"items":[
            {"role":"AXTextArea","value":"right","frame":{"x":520,"y":500,"w":240,"h":40}}]}]}"#;
        let out = extract_at(&parse_dump(json).unwrap(), 30, today());
        let authors: Vec<&str> = out.messages.iter().map(|m| m.author.as_str()).collect();
        assert_eq!(authors, [UNKNOWN_AUTHOR, UNKNOWN_AUTHOR, SELF_AUTHOR]);
        let reference = "2026-09-11T12:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let is_me: Vec<bool> = out
            .messages
            .iter()
            .map(|m| {
                crate::kakao::build_envelope("G", "room", m, &reference, 1, "x")
                    .message
                    .is_me
            })
            .collect();
        assert_eq!(is_me, [false, false, true]);
    }

    /// A file row has no text area, so its side comes from the
    /// bubble's filename, not the full-width row frame (x 24, w 760: ratio
    /// 0.5, left). Frames from saved driver dumps, text anonymized: another
    /// member's file row (filename x 88, time right of it) at the top of the
    /// dump with no name and no anchor stays `(unknown)`; the user's own file
    /// rows (filename x 550) are `(me)`, from the time label left of the
    /// filename, and without a label of their own (a same-minute
    /// follow-up) from the filename's ratio (0.80).
    #[test]
    fn a_file_row_takes_its_side_from_the_bubble() {
        let dump = parse_dump(OWN_FILE_ROW).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                ("(unknown)", "minutes-draft.pdf", "4:41 PM", None),
                ("(me)", "report-final.pdf", "4:46 PM", None),
                ("(me)", "budget-appendix.xlsx", "4:46 PM", None),
            ]
        );
        assert!(out.messages.iter().all(|m| m.attachment_count == 1));
        let reference = "2026-10-03T17:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let is_me: Vec<bool> = out
            .messages
            .iter()
            .map(|m| {
                crate::kakao::build_envelope(&dump.chat, "room", m, &reference, 1, "x")
                    .message
                    .is_me
            })
            .collect();
        assert_eq!(is_me, [false, true, true]);

        // No filename on the row (synthetic): the largest photo decides.
        let json = r#"{"chat":"G","transcript":{"x":24,"y":391,"w":760,"h":692},"rows":[
          {"index":0,"frame":{"x":24,"y":400,"w":760,"h":220},"items":[
            {"role":"AXButton","title":"Save","frame":{"x":500,"y":580,"w":48,"h":24}},
            {"role":"AXImage","frame":{"x":560,"y":404,"w":212,"h":160}}]}]}"#;
        let out = extract_at(&parse_dump(json).unwrap(), 30, today());
        assert_eq!(out.messages[0].author, SELF_AUTHOR);
    }

    /// The user's own wide bubbles sit right-aligned but their
    /// midpoint ratio (0.55, 0.58) reads as left or the dead band. Frames
    /// from saved driver dumps, text anonymized: the time label left of the
    /// bubble makes them `(me)`, not the named sender above nor
    /// `(unknown)`. The unlabelled left row after them has no anchor (the
    /// user's rows reset it) and stays `(unknown)`.
    #[test]
    fn a_wide_own_row_is_me() {
        let dump = parse_dump(WIDE_OWN_ROW).unwrap();
        let out = extract_at(&dump, 30, today());
        let authors: Vec<&str> = out.messages.iter().map(|m| m.author.as_str()).collect();
        assert_eq!(
            authors,
            ["Doyun Lim", SELF_AUTHOR, SELF_AUTHOR, UNKNOWN_AUTHOR]
        );
        let times: Vec<&str> = out.messages.iter().map(|m| m.time_raw.as_str()).collect();
        assert_eq!(times, ["2:01 PM", "2:06 PM", "2:07 PM", "2:09 PM"]);
    }

    #[test]
    fn english_ui_group_room() {
        let dump = parse_dump(ENGLISH_UI_GROUP).unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(
            plain(&out),
            vec![
                (
                    "Nari Cho",
                    "Sending the draft over now.",
                    "2:21 PM",
                    Some("2026-08-31")
                ),
                // No label of its own: the run's label sits on the file row
                // below, same side and same sender, so it takes that time,
                // not the 2:21 PM above.
                (
                    "Nari Cho",
                    "Two files, the second one is large.",
                    "2:23 PM",
                    Some("2026-08-31")
                ),
                // A downloaded file row: no Save button, no text area, and a
                // lone middle dot that must not become the author.
                (
                    "Nari Cho",
                    "quarterly-brief.pdf",
                    "2:23 PM",
                    Some("2026-08-31")
                ),
                ("(me)", "Got it, thanks.", "11:51 AM", Some("2026-09-07")),
            ]
        );
        let file = &out.messages[2];
        assert!(file.has_attachment);
        assert_eq!(file.attachment_count, 1);
    }

    #[test]
    fn help_dates_parse_both_ui_languages() {
        assert_eq!(
            parse_help_date("2026. 9. 10.").as_deref(),
            Some("2026-09-10")
        );
        assert_eq!(parse_help_date("8/31/26").as_deref(), Some("2026-08-31"));
        assert_eq!(parse_help_date("9/7/26").as_deref(), Some("2026-09-07"));
        assert_eq!(parse_help_date("9/7/2026").as_deref(), Some("2026-09-07"));
        assert_eq!(
            parse_help_date("Sent 8/31/26 at 2:21 PM").as_deref(),
            Some("2026-08-31")
        );
        assert_eq!(parse_help_date("13/40/26"), None);
        assert_eq!(parse_help_date("no date here"), None);
    }

    #[test]
    fn an_unlabelled_row_takes_the_label_below_then_above_per_side() {
        let dump = parse_dump(ENGLISH_UI_GROUP).unwrap();
        let out = extract_at(&dump, 30, today());
        // The unlabelled left row takes the run's label below it.
        assert_eq!(out.messages[1].time_raw, "2:23 PM");
        // The left side's time never leaks into a right-side bubble.
        assert_eq!(out.messages[3].time_raw, "11:51 AM");
    }

    #[test]
    fn csv_attachment_row_uses_the_filename_as_body_not_author() {
        // A downloaded file whose extension is not in ATTACHMENT_EXTENSIONS:
        // the Expiry/Size/dot labels are what mark the row.
        let json = r#"{
          "chat": "Sample Ops Group",
          "transcript": {"x": 24, "y": 391, "w": 760, "h": 692},
          "rows": [{"index": 0, "frame": {"x": 80, "y": 400, "w": 420, "h": 96}, "items": [
            {"role": "AXStaticText", "value": "2:23 PM"},
            {"role": "AXButton", "title": "Share"},
            {"role": "AXStaticText", "value": "trail-map-feedback-2031-01-02-sample.csv"},
            {"role": "AXStaticText", "value": "Expiry : ~9/14/2026"},
            {"role": "AXStaticText", "value": "Size: 118.6KB"},
            {"role": "AXStaticText", "value": "· "},
            {"role": "AXButton", "title": "Open"},
            {"role": "AXButton", "title": "Show in Finder"}
          ]}]
        }"#;
        let out = extract_at(&parse_dump(json).unwrap(), 30, today());
        let message = &out.messages[0];
        assert_eq!(message.body, "trail-map-feedback-2031-01-02-sample.csv");
        // A left-side row with no name and no anchor.
        assert_eq!(message.author, UNKNOWN_AUTHOR);
        assert_eq!(message.time_raw, "2:23 PM");
        assert!(message.has_attachment);
        assert_eq!(message.attachment_count, 1);
        // An unlisted extension is still a filename on a file row.
        assert!(looks_like_filename("meeting-recording.aiff"));
        assert!(!looks_like_filename("Size: 118.6KB"));
        assert!(!looks_like_filename("Nari Cho"));
    }

    #[test]
    fn the_lone_middle_dot_is_attachment_metadata() {
        assert!(is_attachment_metadata("· "));
        assert!(is_attachment_metadata("•"));
        assert!(!is_attachment_metadata("Nari Cho"));
        assert!(!is_attachment_metadata("A · B"));
    }

    #[test]
    fn time_labels_keep_the_meridiem() {
        assert!(is_time_label("6:52 PM"));
        assert!(is_time_label("오후 2:27"));
        assert!(is_time_label("09:05"));
        assert!(is_time_label("23:59"));
        assert!(!is_time_label("24:00"));
        assert!(!is_time_label("6:52 pm"));
        assert!(!is_time_label("오후 2:27 확인"));
        assert!(!is_time_label("2026-09-11"));
        // U+202F before the meridiem is normalized to a plain space, and the
        // meridiem survives into time_raw (kmsg drops it).
        assert_eq!(normalize_ws("11:51\u{202f}AM"), "11:51 AM");
        assert!(is_time_label(&normalize_ws("11:51\u{202f}AM")));
    }

    #[test]
    fn side_falls_back_to_the_transcript_ratio() {
        let transcript = Frame {
            x: 24.0,
            y: 391.0,
            w: 760.0,
            h: 692.0,
        };
        // ratio 0.23 -> left, 0.59 -> the dead band, 0.77 -> right (ending
        // 64 short of the transcript's right edge, so not the edge rule).
        let left = frame(80.0, 240.0);
        let middle = frame(400.0, 140.0);
        let right = frame(500.0, 220.0);
        assert_eq!(
            side_of(&[], Some(&left), None, None, Some(&transcript)),
            Side::Left
        );
        assert_eq!(
            side_of(&[], Some(&middle), None, None, Some(&transcript)),
            Side::Unknown
        );
        assert_eq!(
            side_of(&[], Some(&right), None, None, Some(&transcript)),
            Side::Right
        );
        // No transcript, no frames: unknown.
        assert_eq!(side_of(&[], None, None, None, None), Side::Unknown);
    }

    /// The profile button, the time label and the right margin decide
    /// before the midpoint ratio. Frames from saved driver dumps: a wide own
    /// text area (x 173, w 593, ratio 0.59) with its time at x 118.5.
    #[test]
    fn time_label_profile_and_right_edge_decide_before_the_ratio() {
        let transcript = Frame {
            x: 24.0,
            y: 388.0,
            w: 760.0,
            h: 692.0,
        };
        let wide_own = frame(173.0, 593.0);
        let own_time = frame(118.5, 45.5);
        assert_eq!(
            side_of(
                &[],
                Some(&wide_own),
                None,
                Some(&own_time),
                Some(&transcript)
            ),
            Side::Right
        );
        // Same bubble without a label (a same-minute follow-up): it ends 18
        // short of the transcript's right edge and starts clear of the
        // avatar column.
        assert_eq!(
            side_of(&[], Some(&wide_own), None, None, Some(&transcript)),
            Side::Right
        );
        // A dead-band bubble with its time on the right, or a profile
        // button on its left, is another member's.
        let middle = frame(400.0, 140.0);
        let other_time = frame(550.0, 45.0);
        assert_eq!(
            side_of(
                &[],
                Some(&middle),
                None,
                Some(&other_time),
                Some(&transcript)
            ),
            Side::Left
        );
        let profile = DumpItem {
            role: BUTTON.to_string(),
            title: Some("Profile".to_string()),
            frame: Some(frame(34.0, 36.0)),
            ..Default::default()
        };
        assert_eq!(
            side_of(&[profile], Some(&middle), None, None, Some(&transcript)),
            Side::Left
        );
        // A bubble reaching the right margin from the avatar column's edge
        // (x 84) is not right-aligned: the ratio (0.53) decides.
        let wide_left = frame(84.0, 680.0);
        assert_eq!(
            side_of(&[], Some(&wide_left), None, None, Some(&transcript)),
            Side::Left
        );
    }

    #[test]
    fn avatar_beside_the_bubble_decides_the_side() {
        let body = frame(300.0, 240.0);
        let avatar = DumpItem {
            role: IMAGE.to_string(),
            frame: Some(Frame {
                x: 240.0,
                y: 400.0,
                w: 36.0,
                h: 36.0,
            }),
            ..Default::default()
        };
        assert_eq!(
            side_of(&[avatar], Some(&body), None, None, None),
            Side::Left
        );

        let own = DumpItem {
            role: IMAGE.to_string(),
            frame: Some(Frame {
                x: 560.0,
                y: 400.0,
                w: 36.0,
                h: 36.0,
            }),
            ..Default::default()
        };
        assert_eq!(side_of(&[own], Some(&body), None, None, None), Side::Right);
    }

    #[test]
    fn avatar_is_not_counted_as_an_image() {
        let dump = parse_dump(IMAGE_CAPTION).unwrap();
        let avatars = dump.rows[0]
            .items
            .iter()
            .filter(|item| item.role == IMAGE)
            .filter_map(|item| item.frame.as_ref())
            .filter(|frame| frame.w >= MIN_IMAGE_SIDE && frame.h >= MIN_IMAGE_SIDE)
            .count();
        // Both the 64 px avatar and the photo clear the size floor; only the
        // photo survives the avatar rule.
        assert_eq!(avatars, 2);
        assert_eq!(extract_at(&dump, 30, today()).messages[0].image_count, 1);
    }

    #[test]
    fn bubble_background_image_is_not_a_photo() {
        // Multi-line left bubble: the undescribed image is the bubble itself,
        // enclosing the text area with an 8 px inset.
        let dump = parse_dump(
            r#"{"chat": "Sample Room", "fetched_at": "2026-09-11T04:10:00.000Z",
            "transcript": {"x": 14, "y": 100, "w": 700, "h": 600},
            "rows": [{"index": 0, "frame": {"x": 14, "y": 120, "w": 700, "h": 120}, "items": [
              {"role": "AXButton", "description": "Profile", "frame": {"x": 20, "y": 120, "w": 40, "h": 40}},
              {"role": "AXStaticText", "value": "Alex", "frame": {"x": 66, "y": 120, "w": 40, "h": 16}},
              {"role": "AXImage", "frame": {"x": 66, "y": 140, "w": 300, "h": 90}},
              {"role": "AXTextArea", "value": "line one\nline two\nline three", "frame": {"x": 74, "y": 148, "w": 284, "h": 74}},
              {"role": "AXStaticText", "value": "1:10 PM", "frame": {"x": 380, "y": 210, "w": 60, "h": 14}}
            ]}]}"#,
        )
        .unwrap();
        let out = extract_at(&dump, 30, today());
        assert_eq!(out.messages.len(), 1);
        assert_eq!(out.messages[0].author, "Alex");
        assert!(!out.messages[0].has_image);
        assert_eq!(out.messages[0].image_count, 0);
    }

    #[test]
    fn date_carries_forward_to_later_rows() {
        let dump = parse_dump(ONE_TO_ONE_EN).unwrap();
        // Only the first row carries an AXHelp date in the fixture.
        assert_eq!(
            dump.rows
                .iter()
                .filter(|row| row.items.iter().any(|item| item.help.is_some()))
                .count(),
            1
        );
        let out = extract_at(&dump, 30, today());
        assert!(out
            .messages
            .iter()
            .all(|message| message.date.as_deref() == Some("2026-09-10")));
    }

    #[test]
    fn date_separators_resolve_the_year() {
        assert_eq!(
            parse_date_separator("2026-09-04", today()).as_deref(),
            Some("2026-09-04")
        );
        assert_eq!(
            parse_date_separator("2026.9.4 금요일", today()).as_deref(),
            Some("2026-09-04")
        );
        assert_eq!(
            parse_date_separator("9월 4일", today()).as_deref(),
            Some("2026-09-04")
        );
        // More than two days ahead of today: last year's separator.
        assert_eq!(
            parse_date_separator("12월 31일", today()).as_deref(),
            Some("2025-12-31")
        );
        // Within the two-day slack (clock skew), this year.
        assert_eq!(
            parse_date_separator("9월 12일", today()).as_deref(),
            Some("2026-09-12")
        );
        assert_eq!(parse_date_separator("Lunch at 9월", today()), None);
        assert_eq!(parse_date_separator("2026-09-04 금 요일", today()), None);
    }

    #[test]
    fn limit_keeps_the_last_messages() {
        let dump = parse_dump(GROUP_LEFT_CHAIN).unwrap();
        let out = extract_at(&dump, 2, today());
        assert_eq!(out.count, Some(2));
        assert_eq!(
            plain(&out)
                .iter()
                .map(|message| message.1)
                .collect::<Vec<_>>(),
            vec!["Let's start at 10.", "Anchor was reset by the row above."]
        );
        // A limit above the row count keeps everything.
        assert_eq!(extract_at(&dump, 30, today()).messages.len(), 5);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let json = r#"{
          "chat": "Sample Buddy",
          "engine": "axhelper",
          "fetched_at": "2026-09-11T01:00:00.000Z",
          "transcript": {"x": 24, "y": 391, "w": 760, "h": 692, "screen": 1},
          "rows": [{"index": 0, "depth": 2, "frame": {"x": 80, "y": 400, "w": 400, "h": 40},
            "items": [
              {"role": "AXStaticText", "value": "Sample Buddy", "identifier": "name"},
              {"role": "AXTextArea", "value": "hello", "frame": {"x": 80, "y": 420, "w": 240, "h": 40}}
            ]}]
        }"#;
        let out = extract_at(&parse_dump(json).unwrap(), 30, today());
        assert_eq!(plain(&out), vec![("Sample Buddy", "hello", "", None)]);
    }

    #[test]
    fn malformed_json_is_an_error() {
        let err = parse_dump("{\"chat\": ").unwrap_err();
        assert!(err.starts_with("native dump:"), "{err}");
        assert!(parse_dump("{\"rows\": []}").is_err(), "chat is required");
    }

    // -----------------------------------------------------------------
    // Stale-dump guard: KakaoTalk's
    // virtualized AX table intermittently returns rows without rendered
    // content right after the window opens.

    #[test]
    fn a_healthy_fixture_dump_is_not_stale() {
        // Every fixture frames and realizes every row; the guard
        // must not retry healthy reads.
        for fixture in [
            ONE_TO_ONE_EN,
            GROUP_LEFT_CHAIN,
            KOREAN_TIMES,
            IMAGE_CAPTION,
            FILE_AND_LINK,
            ENGLISH_UI_GROUP,
        ] {
            let dump = parse_dump(fixture).unwrap();
            assert!(!is_stale_dump(&dump), "{} judged stale", dump.chat);
        }
    }

    #[test]
    fn a_downloaded_file_viewport_is_not_stale() {
        // Sanitized live geometry: the bottom viewport holds one body and
        // one downloaded file, plus an empty virtualized table sentinel.
        let dump = parse_dump(include_str!(
            "../fixtures/native/downloaded-file-viewport.json"
        ))
        .unwrap();
        assert!(!is_stale_dump(&dump));
        let out = extract_at(&dump, 30, today());
        assert_eq!(out.messages.len(), 2);
        assert_eq!(out.messages[1].body, "workshop-outline.pdf");
        assert!(out.messages[1].has_attachment);

        // Where a framed row sits no longer decides; the frames do.
        let mut offscreen = dump.clone();
        offscreen.rows[2].frame.as_mut().unwrap().y = -1000.0;
        assert!(!is_stale_dump(&offscreen));
        let mut frameless = dump.clone();
        frameless.rows[2].frame = None;
        assert!(is_stale_dump(&frameless));
    }

    #[test]
    fn an_incomplete_downloaded_file_in_a_framed_dump_is_not_stale() {
        // A fully framed, realized dump is rendered whatever its file
        // row shows.
        let dump = parse_dump(include_str!(
            "../fixtures/native/downloaded-file-viewport.json"
        ))
        .unwrap();
        for missing in ["workshop-outline.pdf", "Open", "Show in Finder", "metadata"] {
            let mut incomplete = dump.clone();
            incomplete.rows[2].items.retain(|item| {
                if missing == "metadata" {
                    item.role != STATIC_TEXT || !is_metadata_label(item.text())
                } else {
                    item.text().trim() != missing
                }
            });
            assert!(!is_stale_dump(&incomplete), "missing {missing}");
        }
    }

    #[test]
    fn a_complete_single_file_transcript_is_not_stale() {
        let dump = parse_dump(include_str!(
            "../fixtures/native/single-file-transcript.json"
        ))
        .unwrap();
        assert!(!is_stale_dump(&dump));
        let out = extract_at(&dump, 30, today());
        assert_eq!(out.messages.len(), 1);
        assert_eq!(out.messages[0].body, "project-proposal.docx");
        assert!(out.messages[0].has_attachment);

        let mut downloaded = dump.clone();
        for item in &mut downloaded.rows[1].items {
            if item.role == BUTTON {
                if item.text() == "Save" {
                    item.title = Some("Open".into());
                    item.description = Some("Open".into());
                } else if item.text() == "Save As" {
                    item.title = Some("Show in Finder".into());
                    item.description = Some("Show in Finder".into());
                }
            }
        }
        assert!(!is_stale_dump(&downloaded));
        downloaded.rows[1].frame = None;
        assert!(is_stale_dump(&downloaded));
    }

    #[test]
    fn a_single_file_transcript_is_stale_only_by_its_structure() {
        let dump = parse_dump(include_str!(
            "../fixtures/native/single-file-transcript.json"
        ))
        .unwrap();
        // The content and geometry of framed, realized rows no longer
        // decide.
        for missing in ["filename", "metadata", "controls"] {
            let mut incomplete = dump.clone();
            incomplete.rows[1].items.retain(|item| match missing {
                "filename" => item.text() != "project-proposal.docx",
                "metadata" => item.role != STATIC_TEXT || !is_metadata_label(item.text()),
                _ => item.role != BUTTON,
            });
            assert!(!is_stale_dump(&incomplete), "missing {missing}");
        }
        let mut partial = dump.clone();
        partial.rows[1].frame.as_mut().unwrap().y = 610.0;
        assert!(!is_stale_dump(&partial));
        let mut wrong_aggregate = dump.clone();
        wrong_aggregate.rows[3].frame.as_mut().unwrap().h -= 1.0;
        assert!(!is_stale_dump(&wrong_aggregate));
        let mut extra_spacer = dump.clone();
        extra_spacer.rows.insert(2, dump.rows[2].clone());
        assert!(!is_stale_dump(&extra_spacer));
        let mut body_only = dump.clone();
        body_only.rows[1].items = vec![DumpItem {
            role: TEXT_AREA.into(),
            value: Some("first body only".into()),
            ..Default::default()
        }];
        assert!(!is_stale_dump(&body_only));
        // The structural checks still catch a partly realized table.
        let mut frameless = dump.clone();
        frameless.rows[2].frame = None;
        assert!(is_stale_dump(&frameless));
        let mut skeleton = dump.clone();
        skeleton.rows[2].items.clear();
        assert!(is_stale_dump(&skeleton));
    }

    /// `rendered-photo-viewport.json` keeps the frames, roles and rows of a
    /// rendered dump (names and text invented): the viewport holds own photos, a downloaded file and date
    /// separators, and the text bodies sit above it. It is rendered.
    #[test]
    fn a_rendered_photo_viewport_is_not_stale() {
        let dump = parse_dump(include_str!(
            "../fixtures/native/rendered-photo-viewport.json"
        ))
        .unwrap();
        assert!(!is_stale_dump(&dump));
        let out = extract_at(&dump, 30, today());
        let bodies: Vec<&str> = out.messages.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies.len(), 8);
        assert!(bodies.contains(&"The agenda for Thursday is in the shared folder."));
        assert!(bodies.contains(&"workshop_plan_v2.pdf"));
        let photos: Vec<_> = out.messages.iter().filter(|m| m.body.is_empty()).collect();
        assert!(photos
            .iter()
            .all(|m| m.has_image && m.image_count == 1 && !m.has_attachment));
        assert_eq!(
            photos.iter().map(|m| m.author.as_str()).collect::<Vec<_>>(),
            ["Minji Park", "(me)", "(me)", "(me)"]
        );
    }

    #[test]
    fn a_frameless_dump_without_a_body_is_stale() {
        // The legacy fallback for a fully frameless dump: rows exist (the
        // table skeleton), but none carries a body or a Save button.
        let json = r#"{
          "chat": "Big Room",
          "transcript": {"x": 24, "y": 191, "w": 760, "h": 692},
          "rows": [
            {"index": 0, "items": [
              {"role": "AXStaticText", "value": "Big Room", "frame": {"x": 80, "y": 191, "w": 100, "h": 16}}
            ]},
            {"index": 1, "items": [
              {"role": "AXImage", "description": "", "frame": {"x": 32, "y": 250, "w": 36, "h": 36}}
            ]}
          ]
        }"#;
        let dump = parse_dump(json).unwrap();
        assert!(is_stale_dump(&dump));
        assert_eq!(extract_at(&dump, 30, today()).messages.len(), 0);
    }

    #[test]
    fn framed_rows_without_any_text_are_stale() {
        // Cells realized before their bubbles would pass
        // every structural check; with no text before the aggregate the
        // dump stays stale.
        let json = r#"{
          "chat": "Big Room",
          "transcript": {"x": 24, "y": 191, "w": 760, "h": 692},
          "rows": [
            {"index": 0, "frame": {"x": 24, "y": 191, "w": 760, "h": 48}, "items": [
              {"role": "AXCell", "frame": {"x": 24, "y": 191, "w": 760, "h": 48}}
            ]},
            {"index": 1, "frame": {"x": 24, "y": 239, "w": 760, "h": 36}, "items": [
              {"role": "AXCell", "frame": {"x": 24, "y": 239, "w": 760, "h": 36}},
              {"role": "AXButton", "frame": {"x": 296, "y": 243, "w": 200, "h": 28}}
            ]},
            {"index": 2, "frame": {"x": 24, "y": 191, "w": 760, "h": 692}, "items": []}
          ]
        }"#;
        assert!(is_stale_dump(&parse_dump(json).unwrap()));
    }

    #[test]
    fn two_framed_realized_rows_are_rendered() {
        // More than one row, every one framed and realized, is the
        // rendered shape whatever the viewport holds (one body here).
        let json = r#"{
          "chat": "Big Room",
          "transcript": {"x": 24, "y": 191, "w": 760, "h": 692},
          "rows": [
            {"index": 0, "frame": {"x": 24, "y": 400, "w": 760, "h": 48}, "items": [
              {"role": "AXTextArea", "value": "first message only", "frame": {"x": 80, "y": 400, "w": 240, "h": 40}}
            ]},
            {"index": 1, "frame": {"x": 24, "y": 500, "w": 760, "h": 48}, "items": [
              {"role": "AXStaticText", "value": "stale row", "frame": {"x": 80, "y": 500, "w": 100, "h": 16}}
            ]}
          ]
        }"#;
        let dump = parse_dump(json).unwrap();
        assert!(!is_stale_dump(&dump));
    }

    #[test]
    fn a_single_framed_row_or_none_is_stale() {
        // A 0- or 1-row dump cannot show the rendered shape: one framed row
        // is stale even with a live body, and so is an empty table.
        let json = r#"{
          "chat": "Big Room",
          "transcript": {"x": 24, "y": 191, "w": 760, "h": 692},
          "rows": [
            {"index": 0, "frame": {"x": 24, "y": -2000, "w": 760, "h": 48}, "items": [
              {"role": "AXTextArea", "value": "scrolled out, but live", "frame": {"x": 80, "y": -2000, "w": 240, "h": 40}}
            ]}
          ]
        }"#;
        assert!(is_stale_dump(&parse_dump(json).unwrap()));
        assert!(is_stale_dump(
            &parse_dump(r#"{"chat":"Big Room","rows":[]}"#).unwrap()
        ));
    }

    /// The driver's viewport counts parse, and a dump from a driver
    /// before them still does, with zeros; the summary is numbers only.
    #[test]
    fn the_viewport_counts_parse_and_default_for_an_older_driver() {
        let old = parse_dump(ONE_TO_ONE_EN).unwrap();
        assert_eq!((old.viewport_rows, old.viewport_readable), (0, 0));
        let new = parse_dump(
            r#"{"chat":"Big Room","rows":[{"index":0,"items":[]}],"viewport_rows":9,"viewport_readable":7}"#,
        )
        .unwrap();
        assert_eq!((new.viewport_rows, new.viewport_readable), (9, 7));
        assert_eq!(new.readiness(), "1 rows, 7 of 9 viewport rows readable");
        // No wait fields: the wait is unknown, never "not ready".
        assert_eq!(
            new.wait(),
            DumpWait {
                rows: 1,
                ..DumpWait::default()
            }
        );
    }

    /// The driver's wait for the rendered transcript parses into the
    /// summary, the wait and the structural copy, numbers only.
    #[test]
    fn the_rendered_shape_wait_parses() {
        let dump = parse_dump(
            r#"{"chat":"Big Room","rows":[{"index":0,"items":[]},{"index":1,"items":[]}],
                "viewport_rows":2,"viewport_readable":0,"ready":false,"ready_wait_ms":4000,
                "polls":17,"framed_rows":1,"populated_rows":0,"dead_items":5}"#,
        )
        .unwrap();
        assert_eq!(
            dump.readiness(),
            "2 rows, 0 of 2 viewport rows readable, framed 1, populated 0, dead 5, ready false, \
             waited 4000 ms"
        );
        let wait = dump.wait();
        assert_eq!(
            wait,
            DumpWait {
                rows: 2,
                framed: 1,
                populated: 0,
                dead: 5,
                ready: Some(false),
                wait_ms: 4000,
                polls: 17,
            }
        );
        assert_eq!(
            wait.note(),
            "waited 4000 ms for the rendered transcript (framed 1/2, populated 0/2, dead 5, \
             ready false)"
        );
        let copy = dump.structure("first");
        for (key, value) in [
            ("ready", serde_json::json!(false)),
            ("ready_wait_ms", serde_json::json!(4000)),
            ("polls", serde_json::json!(17)),
            ("framed_rows", serde_json::json!(1)),
            ("populated_rows", serde_json::json!(0)),
            ("dead_items", serde_json::json!(5)),
        ] {
            assert_eq!(copy[key], value, "{key}");
        }
    }

    /// A dead item (no role) makes a dump stale whatever else it
    /// holds, here a healthy fixture with one role-less item added to a
    /// framed row inside the viewport.
    #[test]
    fn a_dump_with_a_dead_item_is_stale() {
        let mut dump = parse_dump(ONE_TO_ONE_EN).unwrap();
        assert!(!is_stale_dump(&dump));
        dump.rows[1].items.push(DumpItem::default());
        assert!(is_stale_dump(&dump));
    }

    /// The skeleton rules (dead items, mixed frames, an empty row
    /// before the last) change no rendered fixture's verdict: no read dump
    /// under `fixtures/native/` but the skeleton trips any of them (the
    /// chats-list dump is not a read dump and is skipped). The skeleton is
    /// stale by all three.
    #[test]
    fn only_the_skeleton_fixture_trips_the_skeleton_rules() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/native");
        let mut read_dumps = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let Ok(dump) = parse_dump(&std::fs::read_to_string(&path).unwrap()) else {
                continue;
            };
            read_dumps += 1;
            let skeleton = path.ends_with("unrealized-skeleton.json");
            assert_eq!(has_dead_item(&dump), skeleton, "{}", path.display());
            assert_eq!(has_mixed_frames(&dump), skeleton, "{}", path.display());
            assert_eq!(
                has_empty_row_before_last(&dump),
                skeleton,
                "{}",
                path.display()
            );
        }
        assert!(read_dumps >= 10, "{read_dumps} read dumps");
    }

    /// `unrealized-skeleton.json` is the structure of a stale
    /// dump (row frames, item roles and frames, the
    /// viewport; no text, an invented title): 60 rows, 2 framed, 1 with
    /// children, 5 role-less items. It is stale, and stays stale by its
    /// mixed frames alone once the dead items are gone.
    #[test]
    fn the_unrealized_skeleton_is_stale() {
        let mut dump =
            parse_dump(include_str!("../fixtures/native/unrealized-skeleton.json")).unwrap();
        assert_eq!(dump.rows.len(), 60);
        assert!(is_stale_dump(&dump));
        for row in &mut dump.rows {
            row.items.retain(|item| !item.role.is_empty());
        }
        assert!(!has_dead_item(&dump));
        assert!(is_stale_dump(&dump));
        assert_eq!(extract_at(&dump, 30, today()).messages.len(), 0);
    }

    /// A rendered fixture whose middle row lost its items is stale,
    /// while its last row (the aggregate) may have none.
    #[test]
    fn an_empty_row_before_the_last_is_stale() {
        let dump = parse_dump(include_str!("../fixtures/native/group-left-chain.json")).unwrap();
        assert!(!is_stale_dump(&dump));
        let mut empty_middle = dump.clone();
        empty_middle.rows[2].items.clear();
        assert!(is_stale_dump(&empty_middle));
        // The single-file transcript keeps its itemless aggregate last.
        let single = parse_dump(include_str!(
            "../fixtures/native/single-file-transcript.json"
        ))
        .unwrap();
        assert!(single.rows.last().unwrap().items.is_empty());
        assert!(!is_stale_dump(&single));
    }

    /// A dump that frames some rows and not others is stale whatever
    /// its readable viewport count: a healthy fixture with one frameless
    /// row added.
    #[test]
    fn mixed_frames_are_stale_whatever_the_viewport_shows() {
        let mut dump = parse_dump(ONE_TO_ONE_EN).unwrap();
        assert!(!is_stale_dump(&dump));
        dump.rows.push(DumpRow {
            index: dump.rows.len(),
            ..Default::default()
        });
        assert!(is_stale_dump(&dump));
    }

    #[test]
    fn unnamed_photo_between_texts_uses_only_a_forward_label_and_preserves_text_ids() {
        for (last, expected, source) in [("5:43 PM", "5:43 PM", 2), ("5:39 PM", "5:40 PM", 0)] {
            let mut dump = parse_dump(PHOTO_ANCHOR).unwrap();
            dump.rows.truncate(3);
            dump.rows[1].items.retain(|item| {
                item.role == IMAGE || item.role == "AXCell" || item.text() == "Share"
            });
            let label = dump.rows[2]
                .items
                .iter_mut()
                .find(|item| item.role == STATIC_TEXT)
                .unwrap();
            label.value = Some(last.into());
            let mut copy = serde_json::Value::Null;
            let out = extract_traced(&dump, 30, &mut copy);
            let messages = &out.messages;
            assert_eq!(messages.len(), 3);
            assert_eq!(messages[1].author, "Hana Seo");
            assert!(messages[1].is_photo_only());
            assert_eq!(messages[1].time_raw, expected);
            assert_eq!(copy["rows"][1]["time_source"], source);
            // The text rows keep all three original ID inputs.
            assert_eq!(messages[0].author, "Hana Seo");
            assert_eq!(messages[0].body, "The trail map is finally ready.");
            assert_eq!(messages[0].time_raw, "5:40 PM");
            assert_eq!(messages[2].author, UNKNOWN_AUTHOR);
            assert_eq!(messages[2].body, "Uploading the photos from yesterday too.");
            assert_eq!(messages[2].time_raw, last);
        }
    }

    #[test]
    fn mixed_photo_run_uses_the_final_text_or_file_label_without_changing_its_sender() {
        for file in [false, true] {
            let mut dump = parse_dump(PHOTO_ANCHOR).unwrap();
            dump.rows.truncate(3);
            let mut photo = dump.rows[1].clone();
            photo.items.retain(|item| {
                item.role == IMAGE || item.role == "AXCell" || item.text() == "Share"
            });
            dump.rows.insert(2, photo);
            if file {
                let items = &mut dump.rows[3].items;
                items.retain(|item| item.role != IMAGE);
                let body = items
                    .iter_mut()
                    .find(|item| item.role == TEXT_AREA)
                    .unwrap();
                body.role = STATIC_TEXT.into();
                body.value = Some("example.pdf".into());
                let mut save = body.clone();
                save.role = BUTTON.into();
                save.value = Some("Save".into());
                items.push(save);
            }
            let mut copy = serde_json::Value::Null;
            let out = extract_traced(&dump, 30, &mut copy);
            assert_eq!(out.messages.len(), 4);
            assert_eq!(out.messages[3].author, UNKNOWN_AUTHOR);
            assert_eq!(out.messages[3].has_attachment, file);
            for i in [1, 2] {
                assert_eq!(out.messages[i].author, "Dohyun Kim");
                assert_eq!(out.messages[i].time_raw, "5:43 PM");
                assert_eq!(copy["rows"][i]["time_source"], 3);
            }
            // The label can be several bubbles away. Keep the intervening
            // text's original unknown sender and its normal look-ahead.
            let mut longer = dump.clone();
            let mut text = parse_dump(PHOTO_ANCHOR).unwrap().rows[2].clone();
            text.items.retain(|item| item.role != STATIC_TEXT);
            longer.rows.insert(3, text);
            let out = extract_traced(&longer, 30, &mut copy);
            for i in [1, 2, 3] {
                assert_eq!(out.messages[i].time_raw, "5:43 PM");
                assert_eq!(copy["rows"][i]["time_source"], 4);
            }
            assert_eq!(out.messages[3].author, UNKNOWN_AUTHOR);

            // End the run on an unnamed photo instead: that row
            // supplies its label to the unknown text/file in the middle.
            let mut ending = dump.clone();
            let mut last = ending.rows[2].clone();
            let items = &mut ending.rows[3].items;
            let label = items
                .iter()
                .position(|item| item.text() == "5:43 PM")
                .unwrap();
            last.items.push(items.remove(label));
            ending.rows.push(last);
            let out = extract_traced(&ending, 30, &mut copy);
            let middle = &out.messages[3];
            assert_eq!(middle.author, UNKNOWN_AUTHOR);
            assert_eq!(middle.has_attachment, file);
            assert_eq!(
                middle.body,
                if file {
                    "example.pdf"
                } else {
                    "Uploading the photos from yesterday too."
                }
            );
            assert_eq!(middle.time_raw, "5:43 PM");
            assert_eq!(copy["rows"][3]["time_source"], 4);
            for i in [1, 2, 4] {
                assert_eq!(out.messages[i].author, "Dohyun Kim");
                assert_eq!(out.messages[i].time_raw, "5:43 PM");
                assert_eq!(copy["rows"][i]["time_source"], 4);
            }

            // A different named sender must still stop the look-ahead.
            let other = dump.rows[0]
                .items
                .iter()
                .find(|item| item.text() == "Hana Seo")
                .unwrap()
                .clone();
            dump.rows[3].items.insert(0, other);
            let out = extract_traced(&dump, 30, &mut copy);
            assert_eq!(out.messages[3].author, "Hana Seo");
            for i in [1, 2] {
                assert_eq!(out.messages[i].time_raw, "5:40 PM");
                assert_eq!(copy["rows"][i]["time_source"], 0);
            }
        }
    }

    #[test]
    fn short_left_runs_keep_legacy_text_ids_and_photo_label_sources() {
        // Text, photo or blank text area, each with or without a name and
        // label. Hiding the photo recreates the old context-only row.
        let mut dump = parse_dump(PHOTO_ANCHOR).unwrap();
        let templates = dump.rows.clone();
        let name = templates[1]
            .items
            .iter()
            .find(|item| item.text() == "Dohyun Kim")
            .unwrap();
        let label = templates[2]
            .items
            .iter()
            .find(|item| item.role == STATIC_TEXT)
            .unwrap();
        for len in 1..=4 {
            for order in 0..12usize.pow(len) {
                dump.rows.clear();
                let mut legacy = dump.clone();
                let mut labels = Vec::new();
                let mut photos = 0;
                for i in 0..len {
                    let flags = (order / 12usize.pow(i)) % 12;
                    let photo = flags / 4 == 1;
                    let blank = flags / 4 == 2;
                    photos += usize::from(photo);
                    let mut row = templates[if photo || blank { 1 } else { 2 }].clone();
                    if blank {
                        let mut area = templates[2]
                            .items
                            .iter()
                            .find(|item| item.role == TEXT_AREA)
                            .unwrap()
                            .clone();
                        area.value = Some(" ".into());
                        row.items.push(area);
                    }
                    row.index = i as usize;
                    row.items.retain(|item| item.role != STATIC_TEXT);
                    if flags & 1 != 0 {
                        row.items.push(name.clone());
                    }
                    if flags & 2 != 0 {
                        let mut time = label.clone();
                        time.value = Some(format!("5:4{i} PM"));
                        labels.push(i);
                        row.items.push(time);
                    }
                    for item in &mut row.items {
                        item.help = None;
                    }
                    dump.rows.push(row.clone());
                    if photo {
                        row.items.retain(|item| item.role != IMAGE);
                    }
                    legacy.rows.push(row);
                }
                let out = extract_at(&dump, 10, today());
                let old = extract_at(&legacy, 10, today());
                let text: Vec<_> = plain(&out)
                    .into_iter()
                    .filter(|m| !m.1.is_empty())
                    .collect();
                assert_eq!(text, plain(&old), "len={len} order={order}");
                // A named first bubble and a single closing label define
                // a same-sender run whatever the intervening bubble types.
                if order & 1 != 0 && labels == [len - 1] {
                    assert_eq!(
                        out.messages.iter().filter(|m| m.is_photo_only()).count(),
                        photos,
                        "len={len} order={order}"
                    );
                    for msg in out.messages.iter().filter(|msg| msg.is_photo_only()) {
                        assert_eq!(msg.author, "Dohyun Kim", "len={len} order={order}");
                        assert_eq!(
                            msg.time_raw,
                            format!("5:4{} PM", len - 1),
                            "len={len} order={order}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn shadow_trace_links_each_photo_to_the_last_label_in_the_run() {
        // Two anonymous photos, four photos, or a text and three photos.
        for first in [None, Some(1), Some(0)] {
            let mut dump = parse_dump(PHOTO_ANCHOR).unwrap();
            let mut middle = dump.rows[1].clone();
            middle.items.retain(|item| {
                item.role == IMAGE || item.role == "AXCell" || item.text() == "Share"
            });
            let mut last = middle.clone();
            last.items.push(
                dump.rows[2]
                    .items
                    .iter()
                    .find(|item| item.role == STATIC_TEXT)
                    .unwrap()
                    .clone(),
            );
            let mut run = vec![middle.clone(), last];
            if let Some(index) = first {
                let mut start = dump.rows[index].clone();
                start
                    .items
                    .retain(|item| !is_time_text(label_text(item.text())));
                run.insert(0, middle);
                run.insert(0, start);
            }
            dump.rows = run;
            // All rows share the same date and have non-positional AX indices.
            for (i, row) in dump.rows.iter_mut().enumerate() {
                row.index = i + 40;
                for item in &mut row.items {
                    item.help = None;
                }
            }
            let mut copy = serde_json::Value::Null;
            let out = extract_traced(&dump, 30, &mut copy);
            let source = dump.rows.len() - 1;
            assert_eq!(out.messages.len(), dump.rows.len());
            for (i, msg) in out.messages.iter().enumerate() {
                assert_eq!(
                    msg.author,
                    match first {
                        Some(0) => "Hana Seo",
                        Some(_) => "Dohyun Kim",
                        None => UNKNOWN_AUTHOR,
                    }
                );
                if first == Some(0) && i == 0 {
                    // The text cannot follow the photo run by sender, but
                    // has no label above and uses the next label below.
                    assert!(!msg.body.is_empty());
                } else {
                    assert!(msg.has_image && msg.body.is_empty());
                }
                assert_eq!(msg.time_raw, "5:43 PM");
                assert_eq!(copy["rows"][i]["side"], "left");
                assert_eq!(copy["rows"][i]["has_time"], i == source);
                assert_eq!(copy["rows"][i]["time_source"], source);
            }
        }
    }

    #[test]
    fn shadow_trace_keeps_label_sources_without_driver_strings() {
        let dump = parse_dump(r#"{"chat":"private-room","rows_sha256":"private-hash",
            "transcript":{"x":0,"y":0,"w":800,"h":400},"rows":[
            {"index":41,"items":[{"role":"AXTextArea","value":"2026-12-20"}]},
            {"index":44,"items":[{"role":"AXStaticText","value":"private-author"},
                {"role":"AXTextArea","value":"private-first","frame":{"x":30,"y":50,"w":100,"h":20}}]},
            {"index":45,"items":[{"role":"AXTextArea","value":"private-second","frame":{"x":30,"y":80,"w":100,"h":20}},
                {"role":"AXStaticText","value":"7\n3:55 PM","help":"private-help"},
                {"role":"AXButton","title":"private-title","description":"private-description"},
                {"role":"private-role"}]},
            {"index":48,"items":[{"role":"AXTextArea","value":"private-third","frame":{"x":30,"y":110,"w":100,"h":20}}]}
        ]}"#).unwrap();
        let mut copy = serde_json::Value::Null;
        let traced = extract_traced(&dump, 30, &mut copy);
        assert_eq!(plain(&traced), plain(&extract_messages(&dump, 30)));
        let rows = &copy["rows"];
        assert_eq!(rows[0]["date_separator"], true);
        assert_eq!(rows[1]["side"], "left");
        assert_eq!(rows[1]["has_time"], false);
        assert_eq!(rows[2]["has_time"], true);
        assert_eq!(rows[2]["items"][1]["time_label"], true);
        for n in [1, 2, 3] {
            assert_eq!(rows[n]["time_source"], 2);
        }
        for marker in ["private-", "3:55", "2026-12-20"] {
            assert!(!copy.to_string().contains(marker));
        }
    }

    /// A stale dump's structural copy keeps roles, frames, text
    /// lengths and the time/date flag, never a text, a sender or the title.
    #[test]
    fn a_stale_dump_copy_carries_structure_and_no_text() {
        let dump = parse_dump(
            r#"{"chat":"Big Room","transcript":{"x":24,"y":191,"w":760,"h":692},
                "viewport_rows":1,"viewport_readable":0,
                "rows":[{"index":0,"frame":{"x":24,"y":400,"w":760,"h":48},"items":[
                  {"role":"AXStaticText","value":"Hana Seo","frame":{"x":80,"y":400,"w":100,"h":16}},
                  {"role":"AXStaticText","value":"6:52 PM"},
                  {"role":"AXStaticText","value":"2026-10-09"},
                  {"role":"AXStaticText","value":"11:51\u202fAM"},
                  {"role":"AXStaticText","value":"2:21\u202fPM","help":"8/31/26","frame":{"x":330,"y":450,"w":60,"h":14}},
                  {"role":"AXStaticText","value":"2\n3:55 PM","frame":{"x":330,"y":530,"w":60,"h":28}}]}]}"#,
        )
        .unwrap();
        let copy = dump.structure("first");
        let text = copy.to_string();
        for secret in [
            "Big Room",
            "Hana Seo",
            "6:52",
            "2026-10-09",
            "11:51",
            "2:21",
            "8/31/26",
            "3:55",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(copy["dump"], "first");
        assert_eq!(copy["stale"], true);
        assert_eq!(copy["viewport_rows"], 1);
        assert_eq!(copy["transcript"]["h"], 692.0);
        let items = &copy["rows"][0]["items"];
        assert_eq!(items[0]["role"], "AXStaticText");
        assert_eq!(items[0]["frame"]["w"], 100.0);
        assert_eq!(
            [&items[0], &items[1], &items[2], &items[3], &items[4], &items[5]].map(|item| (
                item["text_len"].as_u64().unwrap(),
                item["time_or_date"].as_bool().unwrap()
            )),
            // U+202F before AM/PM (the second as in `english-ui-group.json`),
            // then an unread count fused with the time, as in
            // `unread-time-label.json`.
            [
                (8, false),
                (7, true),
                (10, true),
                (8, true),
                (7, true),
                (9, true)
            ]
        );
    }

    #[test]
    fn a_readable_row_without_a_frame_is_not_stale() {
        let json = r#"{
          "chat": "Big Room",
          "transcript": {"x": 24, "y": 191, "w": 760, "h": 692},
          "rows": [
            {"index": 0, "items": [
              {"role": "AXTextArea", "value": "no frame, still live", "frame": {"x": 80, "y": 400, "w": 240, "h": 40}}
            ]}
          ]
        }"#;
        assert!(!is_stale_dump(&parse_dump(json).unwrap()));
    }

    // -----------------------------------------------------------------
    // Chat-list scan: extract_chats

    fn chats_dump() -> ChatsDump {
        parse_chats_dump(CHATS_LIST).unwrap()
    }

    #[test]
    fn extracts_the_chat_list_fixture_into_a_single_pass_scan() {
        let scan = extract_chats(&chats_dump(), chats_today()).unwrap();

        assert_eq!(scan.passes, 1);
        assert_eq!(scan.unnamed_rows, 0);
        let titles: Vec<&str> = scan.rooms.iter().map(|room| room.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "가람마을과 책읽기모임",
                "김가온, 김노을, 김다래, 김하람, 서마루",
                "마루상점",
                "나래산악친구들",
                "AB Sample",
            ]
        );
        // Sidebar order preserved in `row`.
        assert_eq!(
            scan.rooms.iter().map(|room| room.row).collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4]
        );
    }

    /// kmsg's own chat ids are `chat_` + 12 hex over the alnum-only,
    /// lowercased NFC title. The titles are invented; the ids follow from
    /// that rule.
    #[test]
    fn chat_ids_match_the_reverse_engineered_scheme() {
        assert_eq!(chat_id_for("가람마을과 책읽기모임"), "chat_e34a799f4e45");
        assert_eq!(
            chat_id_for("김가온, 김노을, 김다래, 김하람, 서마루"),
            "chat_5249d7e0f7fa"
        );
        assert_eq!(chat_id_for("마루상점"), "chat_499e4b068e2e");
        assert_eq!(chat_id_for("나래산악친구들"), "chat_5a5f9fdc59f1");
        // Punctuation and case are dropped: "AB Sample" == "absample".
        assert_eq!(chat_id_for("AB Sample"), "chat_224be898bd4c");
        assert_eq!(chat_id_for("absample"), "chat_224be898bd4c");

        let scan = extract_chats(&chats_dump(), chats_today()).unwrap();
        let ids: Vec<&str> = scan
            .rooms
            .iter()
            .map(|room| room.chat_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "chat_e34a799f4e45",
                "chat_5249d7e0f7fa",
                "chat_499e4b068e2e",
                "chat_5a5f9fdc59f1",
                "chat_224be898bd4c",
            ]
        );
    }

    #[test]
    fn unread_word_in_the_room_list_is_neither_a_count_nor_a_group_size() {
        let label = |text: &str| DumpItem {
            role: STATIC_TEXT.into(),
            value: Some(text.into()),
            ..Default::default()
        };
        let mut preview = label("Unread 8");
        preview.role = TEXT_AREA.into();
        let mut dump = chats_dump();
        dump.rows.truncate(1);
        dump.rows[0].items = vec![label("Unread 7"), label("Unread 6"), preview];
        let scan = extract_chats(&dump, chats_today()).unwrap();
        let row = &scan.rooms[0];
        assert_eq!(row.title, "Unread 7");
        assert_eq!(row.kind, Some(RoomKind::Direct));
        assert_eq!(row.last_message.as_deref(), Some("Unread 8"));
    }

    /// The row title is the first non-count, non-date static text — not the
    /// unread count and not the date label, which are also static texts.
    #[test]
    fn row_title_ignores_counts_and_date_labels() {
        let dump = chats_dump();
        // 가람마을과 책읽기모임 row: [title, "10", "Sep 16", ...].
        assert_eq!(
            row_title(&dump.rows[0].items),
            Some("가람마을과 책읽기모임")
        );
        // 마루상점 row has no count before the date label.
        assert_eq!(row_title(&dump.rows[2].items), Some("마루상점"));

        // A row of only count-like and date-like statics has no title.
        let count_only = DumpRow {
            index: 0,
            frame: None,
            items: vec![
                DumpItem {
                    role: STATIC_TEXT.to_string(),
                    value: Some("94".to_string()),
                    ..Default::default()
                },
                DumpItem {
                    role: STATIC_TEXT.to_string(),
                    value: Some("Yesterday".to_string()),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(row_title(&count_only.items), None);
    }

    /// Unread counts can sit after the text area (마루상점: [title, date,
    /// preview, "94"]; 김가온: [title, count, date, preview, "71"]). The
    /// title must still win, and a date immediately after the title must
    /// still be found.
    #[test]
    fn dates_are_found_when_counts_follow_the_text_area() {
        let scan = extract_chats(&chats_dump(), chats_today()).unwrap();
        let shop = &scan.rooms[2];
        assert_eq!(shop.title, "마루상점");
        // Yesterday with a Sunday reference = Saturday 2026-09-19.
        assert_eq!(shop.last_activity, Date::new(2026, 9, 19).ok());
        // 김가온 row: count before the date label does not hide it.
        assert_eq!(scan.rooms[1].last_activity, Date::new(2026, 9, 19).ok());
    }

    /// "300+" is an unread overflow, not a date: the row keeps a real date
    /// label and the overflow must not be parsed as one.
    #[test]
    fn unread_overflow_does_not_hide_the_date() {
        let scan = extract_chats(&chats_dump(), chats_today()).unwrap();
        assert_eq!(scan.rooms[3].title, "나래산악친구들");
        assert_eq!(scan.rooms[3].last_activity, Date::new(2026, 9, 19).ok());
    }

    #[test]
    fn parses_absolute_date_labels() {
        let scan = extract_chats(&chats_dump(), chats_today()).unwrap();
        assert_eq!(scan.rooms[0].last_activity, Date::new(2026, 9, 16).ok());
        assert_eq!(scan.rooms[4].last_activity, Date::new(2026, 8, 30).ok());
    }

    /// The pinned room at the top of the sidebar can be older than the rooms
    /// below it. A monotonic recency check would reject that, so
    /// extract_chats builds the scan directly — this is the regression test.
    #[test]
    fn pinned_room_older_than_the_rooms_below_it_is_accepted() {
        let scan = extract_chats(&chats_dump(), chats_today()).unwrap();
        assert!(scan.rooms[0].last_activity.unwrap() < scan.rooms[1].last_activity.unwrap());
    }

    /// A room with no text area, or only a blank one, has no preview.
    #[test]
    fn preview_comes_from_the_text_area() {
        let scan = extract_chats(&chats_dump(), chats_today()).unwrap();
        assert_eq!(
            scan.rooms[0].last_message.as_deref(),
            Some("내일 모임 7시 30분 부터 하겠습니다.")
        );
        // AB Sample row's text area holds only the truncated preview body.
        assert_eq!(
            scan.rooms[4].last_message.as_deref(),
            Some("[도토리 만료 안내] 반갑습니다. AB Sample입니다. …")
        );
        assert_eq!(
            scan.rooms[1].last_message.as_deref(),
            Some("[박다온 책 소식지] Moa, 이번 주 가장 많이 사람들이 빌려 간 도서 목록 …")
        );

        let no_preview = DumpRow {
            index: 0,
            frame: None,
            items: vec![
                DumpItem {
                    role: TEXT_AREA.to_string(),
                    value: Some("   ".to_string()),
                    ..Default::default()
                },
                DumpItem {
                    role: STATIC_TEXT.to_string(),
                    value: Some("Quiet Room".to_string()),
                    ..Default::default()
                },
            ],
        };
        let dump = ChatsDump {
            fetched_at: None,
            rows: vec![no_preview],
        };
        let scan = extract_chats(&dump, chats_today()).unwrap();
        assert_eq!(scan.rooms[0].last_message, None);
    }

    #[test]
    fn counts_rows_without_a_title_as_unnamed() {
        let dump = chats_dump();
        let mut rows = dump.rows.clone();
        rows.push(DumpRow {
            index: 5,
            frame: None,
            items: vec![DumpItem {
                role: STATIC_TEXT.to_string(),
                value: Some("Aug 30".to_string()),
                ..Default::default()
            }],
        });
        let scan = extract_chats(
            &ChatsDump {
                fetched_at: None,
                rows,
            },
            chats_today(),
        )
        .unwrap();
        assert_eq!(scan.unnamed_rows, 1);
        assert_eq!(scan.rooms.len(), 5);
    }

    /// A chat-list row of static texts in reading order.
    fn labelled_row(index: usize, labels: &[&str]) -> DumpRow {
        DumpRow {
            index,
            frame: None,
            items: labels
                .iter()
                .map(|label| DumpItem {
                    role: STATIC_TEXT.to_string(),
                    value: Some(label.to_string()),
                    ..Default::default()
                })
                .collect(),
        }
    }

    /// Rows that share a title are all kept, each with its kind; which
    /// one stands for the title, if any, is `rooms::by_title`'s call.
    #[test]
    fn rows_sharing_a_title_are_kept_with_their_kinds() {
        let dump = ChatsDump {
            fetched_at: None,
            rows: vec![
                labelled_row(0, &["Same Room", "12", "Sep 16"]),
                labelled_row(1, &["Other Room", "Yesterday"]),
                labelled_row(2, &["Same Room", "Sep 15", "3"]),
            ],
        };
        let scan = extract_chats(&dump, chats_today()).unwrap();
        let rows: Vec<(&str, Option<RoomKind>, u32)> = scan
            .rooms
            .iter()
            .map(|room| (room.title.as_str(), room.kind, room.row))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("Same Room", Some(RoomKind::Group), 0),
                ("Other Room", Some(RoomKind::Direct), 1),
                ("Same Room", Some(RoomKind::Direct), 2),
            ]
        );
    }

    /// The driver's `rowKind` cases (DriverCoreTests), on dump items.
    #[test]
    fn row_kind_matches_the_driver() {
        let kind = |labels: &[&str]| row_kind(&labelled_row(0, labels).items);
        assert_eq!(kind(&["Garden Club", "8:05 PM"]), Some(RoomKind::Direct));
        assert_eq!(kind(&["Garden Club"]), Some(RoomKind::Direct));
        assert_eq!(
            kind(&["Garden Club", "114", "8:05 PM"]),
            Some(RoomKind::Group)
        );
        assert_eq!(
            kind(&["Garden Club", "114", "8:05 PM", "228"]),
            Some(RoomKind::Group)
        );
        assert_eq!(
            kind(&["Garden Club", "Yesterday", "3"]),
            Some(RoomKind::Direct)
        );
        assert_eq!(
            kind(&["Garden Club", "300+", "Sep 16"]),
            Some(RoomKind::Direct)
        );
        assert_eq!(
            kind(&["5", "Garden Club", "Sep 16"]),
            Some(RoomKind::Direct)
        );
        // A blank static is not a label.
        assert_eq!(
            kind(&["Garden Club", " ", "57", "Sep 16"]),
            Some(RoomKind::Group)
        );
        assert_eq!(kind(&["Sep 16", "3"]), None);
        assert_eq!(kind(&[]), None);
        // The fixture's group rooms carry a member count after the title.
        let dump = chats_dump();
        assert_eq!(row_kind(&dump.rows[0].items), Some(RoomKind::Group));
        assert_eq!(row_kind(&dump.rows[2].items), Some(RoomKind::Direct));
    }

    #[test]
    fn empty_scan_is_rejected() {
        let dump = ChatsDump {
            fetched_at: None,
            rows: vec![DumpRow {
                index: 0,
                frame: None,
                items: vec![DumpItem {
                    role: STATIC_TEXT.to_string(),
                    value: Some("Aug 30".to_string()),
                    ..Default::default()
                }],
            }],
        };
        let error = extract_chats(&dump, chats_today()).unwrap_err();
        assert!(error.contains("no named rooms"), "{error}");
        assert!(error.contains("preserved"), "{error}");
    }
}
