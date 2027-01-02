//! Single-photo downloads. Only newly published messages enter this path.
//! A private intent precedes UI input. An interrupted press is never repeated.
use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{append_capture, protect_download, run_driver, Captured, FileRing, MANIFEST_SCHEMA};
use crate::atomic_file::{open_regular, write_atomic_private};
use crate::config::Config;
use crate::kakao::{MessageBody, RawMessage};

const JOURNAL: &str = "photo-pending.json";
// Bound experimental downloads to one minute until live observations in #15 can guide the timeout.
const PHOTO_ARRIVAL_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const REVIEW: &str = "Photo review pending. Room input and queued sends are held. Check the menu, the download folder and state/photo-pending.json before continuing.";
const BUDGET_SPENT: &str = "room time budget too short to start a photo download";
const UNCERTAIN: &str = "Photo download outcome uncertain. Check the room menu, any warning and the download folder, then move photo-pending.json aside after review. Do not repeat the press.";

#[derive(Deserialize, Serialize)]
struct Attempt {
    root: PathBuf,
    id: String,
    pressed_at: String,
    identity: Option<String>,
    verified: Option<Captured>,
}

/// A ready driver does not prove an interrupted photo action is safe.
pub(crate) fn pending(state: &Path) -> bool {
    journal_may_exist(state.join(JOURNAL).symlink_metadata())
}

fn journal_may_exist(lookup: io::Result<fs::Metadata>) -> bool {
    !matches!(lookup, Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
}

fn save(state: &Path, attempt: &Attempt) -> Result<(), String> {
    let bytes = serde_json::to_vec(attempt).map_err(|err| err.to_string())?;
    write_atomic_private(&state.join(JOURNAL), &bytes)
}

fn has_link(root: &Path, id: &str) -> Result<bool, String> {
    let file = match open_regular(&root.join("media/captured.jsonl")) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(super::manifest_error("read", &err)),
    };
    let captures = super::current_captures(std::io::BufReader::new(file))
        .map_err(|err| super::manifest_error("read", &err))?;
    Ok(captures
        .iter()
        .any(|record| record.message_id.as_deref() == Some(id)))
}

fn clear(state: &Path) -> Result<(), String> {
    fs::remove_file(state.join(JOURNAL))
        .map_err(|err| format!("Cannot clear {JOURNAL}: {err}. Check state folder permissions."))
}

/// Only retry the manifest write, never the menu action. Never guess which
/// later file might belong to an interrupted press.
pub(crate) fn recover(config: &Config, state: &Path, ring: &mut FileRing) -> Result<(), String> {
    let file = match open_regular(&state.join(JOURNAL)) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("Cannot read {JOURNAL}: {err}. {UNCERTAIN}")),
    };
    let attempt: Attempt = serde_json::from_reader(file.take(65536))
        .map_err(|err| format!("Invalid {JOURNAL}: {err}. {UNCERTAIN}"))?;
    let entry = attempt.verified.ok_or(UNCERTAIN)?;
    if let Some(error) = &ring.read_error {
        return Err(format!("{error}. {UNCERTAIN}"));
    }
    let saved = Path::new(&entry.saved_path);
    if config.sync_root() != attempt.root
        || !config
            .chat(&entry.chat)
            .is_some_and(|chat| config.files.allows_photos(chat))
        || entry.schema != MANIFEST_SCHEMA
        || entry.message_id.as_ref() != Some(&attempt.id)
        || !config
            .files_download_dir()
            .is_some_and(|dir| saved.parent() == Some(dir.as_path()))
        || saved.file_name().and_then(|name| name.to_str()) != Some(entry.name.as_str())
        || Some(check_image(saved, config.files.max_mb).map_err(|_| UNCERTAIN)?) != entry.size_bytes
        || attempt.identity.as_ref() != Some(&super::file_identity(saved).map_err(|_| UNCERTAIN)?)
    {
        return Err(UNCERTAIN.into());
    }
    // The same receipt identifies a retry if the process stopped after
    // appending the manifest but before persisting the claim.
    append_capture(&attempt.root, &entry, Some((ring, &attempt.id)))?;
    if !has_link(&attempt.root, &attempt.id)? {
        return Err(format!(
            "Cannot verify the photo manifest link. {UNCERTAIN}"
        ));
    }
    ring.persist()?;
    clear(state)
}

fn snapshot(dir: &Path) -> Result<HashSet<PathBuf>, String> {
    fs::read_dir(dir)
        .and_then(|entries| entries.map(|entry| entry.map(|e| e.path())).collect())
        .map_err(|err| {
            format!("Cannot read photo download folder: {err}. Check files.download_dir.")
        })
}

/// A video can look exactly like an image before the press. Do not trust
/// the extension alone, and never unlink rejected or ambiguous arrivals.
fn check_image(path: &Path, max_mb: u64) -> Result<u64, CaptureError> {
    use std::os::unix::fs::MetadataExt;
    use CaptureError::{Rejected, Uncertain};
    let failed = |err| {
        Uncertain(format!(
            "Cannot inspect downloaded photo: {err}. {UNCERTAIN}"
        ))
    };
    let file = open_regular(path).map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if meta.nlink() != 1 || meta.len() == 0 {
        return Err(Uncertain(format!("Empty or shared download. {UNCERTAIN}")));
    }
    if meta.len() > max_mb.saturating_mul(1024 * 1024) {
        return Err(Rejected(
            "Download exceeds files.max_mb. Inspect the retained file.".into(),
        ));
    }
    let mut header = Vec::new();
    file.take(32).read_to_end(&mut header).map_err(failed)?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let image = match extension.as_str() {
        "jpg" | "jpeg" => header.starts_with(&[255, 216, 255]),
        "png" => header.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]),
        "gif" => header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a"),
        "webp" => header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP"),
        "heic" => header.get(4..12) == Some(b"ftypheic"),
        _ => false,
    };
    if !image {
        return Err(Rejected(
            "Unexpected photo type. Inspect the retained video or unsupported image.".into(),
        ));
    }
    Ok(meta.len())
}

/// The room budget gates new presses. Once Download was pressed, give that
/// one photo the full verification window after the driver reply. Cutting
/// it short would leave an uncertain journal that blocks all further input.
#[derive(Clone, Copy)]
pub(crate) struct PhotoWait {
    room_deadline: Option<Instant>,
    timeout: Duration,
    quiet: Duration,
}

impl PhotoWait {
    pub(crate) fn new(room_deadline: Option<Instant>) -> Self {
        Self {
            room_deadline,
            timeout: PHOTO_ARRIVAL_TIMEOUT,
            quiet: Duration::from_secs(3),
        }
    }

    fn arrival(
        &self,
        dir: &Path,
        before: &HashSet<PathBuf>,
        wait: impl FnMut(Duration) -> Instant,
    ) -> Result<(PathBuf, String), String> {
        self.poll_file(
            dir,
            before,
            |path| {
                let meta = path.symlink_metadata()?;
                // A new path can retain an old timestamp. Use the snapshot
                // for arrival and the timestamp only to check stability.
                if !meta.is_file() {
                    return Err(io::Error::other(
                        "Unexpected download. Check the photo folder.",
                    ));
                }
                let identity = super::file_identity(path)?;
                Ok((meta.len() > 0).then_some(identity))
            },
            wait,
        )
    }

    fn poll_file(
        &self,
        dir: &Path,
        before: &HashSet<PathBuf>,
        mut inspect: impl FnMut(&Path) -> io::Result<Option<String>>,
        mut wait: impl FnMut(Duration) -> Instant,
    ) -> Result<(PathBuf, String), String> {
        let mut now = wait(Duration::ZERO);
        let deadline = now + self.timeout;
        let mut last = None;
        let mut unchanged_since = now;
        while now < deadline {
            let current = snapshot(dir)?;
            let mut sample = None;
            let mut vanished = false;
            let mut seen = false;
            for path in current.difference(before) {
                if path.file_name() == Some(std::ffi::OsStr::new(".DS_Store")) {
                    continue;
                }
                let identity = match inspect(path) {
                    Ok(identity) => identity,
                    // The writer can rename a temporary file between listing,
                    // metadata and identity reads. Discard this whole sample.
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        vanished = true;
                        continue;
                    }
                    Err(err) => return Err(err.to_string()),
                };
                if seen {
                    return Err("Multiple new downloads. Cannot identify the photo.".into());
                }
                seen = true;
                sample = identity.map(|id| (path.clone(), id));
            }
            if vanished {
                sample = None;
            }
            if sample != last {
                unchanged_since = now;
                last = sample;
            } else if let Some(stable) =
                sample.filter(|_| now.duration_since(unchanged_since) >= self.quiet)
            {
                return Ok(stable);
            }
            now = wait(super::DOWNLOAD_POLL.min(self.quiet).min(deadline - now));
        }
        Err("No stable photo appeared in time. Check the download folder.".into())
    }
}

#[derive(Debug)]
pub(crate) enum CaptureError {
    /// No Download was pressed.
    Skipped(String),
    /// The download is complete but unsupported. Its press still counts.
    Rejected(String),
    /// A menu, press or saved file still needs verification before more input.
    Uncertain(String),
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn capture(
    config: &Config,
    state: &Path,
    driver: &Path,
    ring: &mut FileRing,
    raw: &RawMessage,
    message: &MessageBody,
    fingerprint: Option<&str>,
    wait: PhotoWait,
) -> Result<bool, CaptureError> {
    use CaptureError::{Skipped, Uncertain};
    if !config
        .chat(&message.chat)
        .is_some_and(|chat| config.files.allows_photos(chat))
        || !raw.is_photo_only()
        || raw.image_count != 1
    {
        return Ok(false);
    }
    let root = config.sync_root();
    // An earlier unresolved press still owns the screen or download folder.
    recover(config, state, ring).map_err(Uncertain)?;
    if let Some(error) = &ring.read_error {
        return Err(Skipped(error.clone()));
    }
    if has_link(&root, &message.id).map_err(Skipped)? {
        return Ok(false);
    }
    if ring.pending.values().any(|entries| !entries.is_empty()) {
        return Err(Skipped(
            "A file is still downloading. Inspect it before saving photos.".into(),
        ));
    }
    let pin = fingerprint
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            Skipped("Missing photo fingerprint. Update the driver and check the transcript.".into())
        })?;
    let index = raw
        .photo_row
        .ok_or_else(|| Skipped("Photo row missing. Check the transcript.".into()))?
        .to_string();
    let limit = config.read_limit.to_string();
    let dir = config
        .files_download_dir()
        .ok_or_else(|| Skipped("Set files.download_dir before saving photos.".into()))?;
    let before = snapshot(&dir).map_err(Skipped)?;
    let mut attempt = Attempt {
        root,
        id: message.id.clone(),
        pressed_at: super::capture_time(ring),
        identity: None,
        verified: None,
    };
    if wait
        .room_deadline
        .is_some_and(|end| end.saturating_duration_since(Instant::now()) <= wait.quiet)
    {
        return Err(Skipped(BUDGET_SPENT.into()));
    }
    save(state, &attempt).map_err(Skipped)?;
    let reply = run_driver(
        driver,
        &[
            "download-photo",
            &message.chat,
            &index,
            pin,
            "--limit",
            &limit,
        ],
        Duration::from_secs(30),
    );
    let raw_reply = match reply {
        Ok(data) => data,
        Err(error) if error.starts_with("agent-kakao-driver download-photo: [REFUSED]") => {
            // The driver guarantees no press and no unclosed menu of its own.
            clear(state).map_err(Uncertain)?;
            return Err(Skipped(error));
        }
        Err(error) => return Err(Uncertain(format!("{error}. {UNCERTAIN}"))),
    };
    let reply: serde_json::Value =
        serde_json::from_str(&raw_reply).map_err(|_| Uncertain(UNCERTAIN.into()))?;
    if reply["ok"] != true || reply["menu_closed"] != true {
        return Err(Uncertain(UNCERTAIN.into()));
    }
    let (photo, identity) = wait
        .arrival(&dir, &before, |delay| {
            std::thread::sleep(delay);
            Instant::now()
        })
        .map_err(|err| Uncertain(format!("{err} {UNCERTAIN}")))?;
    protect_download(&photo).map_err(Uncertain)?;
    let checked = check_image(&photo, config.files.max_mb);
    if super::file_identity(&photo).ok().as_ref() != Some(&identity) {
        return Err(Uncertain(UNCERTAIN.into()));
    }
    if matches!(checked, Err(CaptureError::Rejected(_))) {
        clear(state).map_err(Uncertain)?;
    }
    let bytes = checked?;
    let name = photo
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Uncertain(UNCERTAIN.into()))?;
    attempt.identity = Some(identity);
    attempt.verified = Some(Captured {
        schema: MANIFEST_SCHEMA.into(),
        chat: message.chat.clone(),
        room_slug: message.room_slug.clone(),
        sender: Some(message.sender.clone()),
        name: name.into(),
        size_label: format!("{bytes} B"),
        size_bytes: Some(bytes),
        expiry: None,
        time_raw: Some(raw.time_raw.clone()),
        saved_path: photo
            .to_str()
            .ok_or_else(|| Uncertain(UNCERTAIN.into()))?
            .to_owned(),
        captured_at: super::capture_time(ring),
        adopted: false,
        message_id: Some(message.id.clone()),
    });
    save(state, &attempt).map_err(Uncertain)?;
    recover(config, state, ring).map_err(Uncertain)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChatConfig, FilesConfig};
    use std::os::unix::fs::PermissionsExt;

    fn setup(dir: &Path) -> (Config, PathBuf) {
        let downloads = dir.join("downloads");
        fs::create_dir(&downloads).unwrap();
        fs::write(dir.join("sample.png"), [137, 80, 78, 71, 13, 10, 26, 10, 1]).unwrap();
        let driver = dir.join("fake-driver");
        fs::write(
            &driver,
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
test "$1" = download-photo || exit 1
echo "$3" >> calls
if test -e refusal; then
  cat refusal
  exit 1
fi
if test -e uncertain; then
  echo '{"error":"[PHOTO_UNKNOWN] verify the download"}'
  exit 1
fi
if test -e warning; then
  echo '{"error":"[PHOTO_UNKNOWN] check the download warning. No dialog was answered."}'
  exit 1
fi
if test -e missing; then
  echo '{"ok":true,"menu_closed":true}'
  exit 0
fi
if test -e unknown; then
  echo '{"ok":true,"menu_closed":false}'
  exit 0
fi
cat sample.png > "downloads/photo-$3.png"
if test -e slow-reply; then sleep 1; fi
if test -e ambiguous; then cat sample.png > "downloads/second.png"; fi
if test -e refuse-manifest; then mkdir media && mkdir media/captured.jsonl; fi
echo '{"ok":true,"menu_closed":true}'
"#,
        )
        .unwrap();
        fs::set_permissions(&driver, fs::Permissions::from_mode(0o700)).unwrap();
        let config = Config {
            sync_root: dir.display().to_string(),
            files: FilesConfig {
                enabled: true,
                photos_enabled: true,
                download_dir: Some(downloads.display().to_string()),
                ..Default::default()
            },
            chats: vec![ChatConfig {
                name: "Garden".into(),
                enabled: true,
                files_allowed: true,
                photos_allowed: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        (config, driver)
    }

    fn photo(row: usize, occurrence: u32) -> (RawMessage, MessageBody) {
        let raw = RawMessage {
            author: "Sender".into(),
            time_raw: "14:12".into(),
            date: Some("2026-10-09".into()),
            has_image: true,
            image_count: 1,
            photo_row: Some(row),
            ..Default::default()
        };
        let at = jiff::civil::date(2026, 10, 9)
            .at(14, 12, 1, 0)
            .to_zoned_datetime(crate::state::kst())
            .unwrap();
        let envelope = crate::kakao::build_envelope(
            "Garden",
            "garden",
            &raw,
            &at,
            occurrence,
            crate::kakao::ENGINE_NATIVE,
        );
        (raw, envelope.message)
    }

    fn attempt(
        config: &Config,
        driver: &Path,
        row: usize,
        occurrence: u32,
    ) -> Result<bool, CaptureError> {
        let state = config.sync_root().join("state");
        let (raw, message) = photo(row, occurrence);
        let mut ring = FileRing::load(&state);
        ring.timezone = Some(jiff::tz::TimeZone::get("Pacific/Kiritimati").unwrap());
        capture(
            config,
            &state,
            driver,
            &mut ring,
            &raw,
            &message,
            Some(&"a".repeat(64)),
            PhotoWait {
                quiet: Duration::from_millis(5),
                timeout: Duration::from_secs(1),
                ..PhotoWait::new(None)
            },
        )
    }

    #[test]
    fn only_missing_or_non_directory_journal_paths_allow_input() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        assert!(!pending(&state));
        fs::write(&state, b"profile is a file").unwrap();
        assert!(!pending(&state));
        fs::remove_file(&state).unwrap();
        fs::create_dir(&state).unwrap();
        fs::write(state.join(JOURNAL), b"{").unwrap();
        assert!(pending(&state));
        assert!(journal_may_exist(Err(ErrorKind::PermissionDenied.into())));
        assert!(journal_may_exist(Err(io::Error::other("lookup failed"))));
    }

    #[test]
    fn no_photo_command_without_every_grant_and_a_read_fingerprint() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, driver) = setup(tmp.path());
        assert!(!FilesConfig::default().photos_enabled);
        assert!(!ChatConfig::default().photos_allowed);
        for i in 0..5 {
            let mut denied = config.clone();
            match i {
                0 => denied.files.enabled = false,
                1 => denied.files.photos_enabled = false,
                2 => denied.chats[0].enabled = false,
                3 => denied.chats[0].files_allowed = false,
                _ => denied.chats[0].photos_allowed = false,
            }
            assert!(!attempt(&denied, &driver, 7, 1).unwrap());
        }
        let (raw, message) = photo(7, 1);
        let result = capture(
            &config,
            tmp.path(),
            &driver,
            &mut FileRing::default(),
            &raw,
            &message,
            None,
            PhotoWait::new(None),
        );
        assert!(matches!(result, Err(CaptureError::Skipped(_))));
        assert!(!tmp.path().join("calls").exists());
    }

    #[test]
    fn a_pending_file_in_another_room_skips_only_the_photo() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, driver) = setup(tmp.path());
        let mut ring = FileRing::default();
        ring.add_pending(
            "Orchard",
            serde_json::from_value(serde_json::json!({
                "key": "example", "slug": "orchard", "name": "example.pdf",
                "size_label": "1 KB", "pressed_at": "2026-10-09T14:12:00+09:00"
            }))
            .unwrap(),
        );
        let (raw, message) = photo(7, 1);
        let result = capture(
            &config,
            tmp.path(),
            &driver,
            &mut ring,
            &raw,
            &message,
            Some(&"a".repeat(64)),
            PhotoWait::new(None),
        );
        assert!(matches!(result, Err(CaptureError::Skipped(_))));
        assert_eq!(ring.pending_for("Orchard").len(), 1);
        assert!(!tmp.path().join("calls").exists());
        assert!(!tmp.path().join(JOURNAL).exists());
    }

    #[test]
    fn has_link_uses_the_current_message_for_each_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let mut entry = crate::files::tests::manifest_sample();
        for id in ["stale", "current"] {
            entry.message_id = Some(id.into());
            crate::files::append_manifest(tmp.path(), &entry).unwrap();
        }
        assert!(!has_link(tmp.path(), "stale").unwrap());
        assert!(has_link(tmp.path(), "current").unwrap());
    }

    #[test]
    fn sparse_same_minute_rows_link_to_their_own_occurrence_across_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let (config, driver) = setup(tmp.path());
        for (row, occurrence) in [(7, 1), (28, 2)] {
            assert!(attempt(&config, &driver, row, occurrence).unwrap());
            assert!(!attempt(&config, &driver, row, occurrence).unwrap());
        }
        let manifest = fs::read_to_string(tmp.path().join("media/captured.jsonl")).unwrap();
        assert_eq!(manifest.lines().count(), 2);
        for (line, (row, occurrence)) in manifest.lines().zip([(7, 1), (28, 2)]) {
            let entry: Captured = serde_json::from_str(line).unwrap();
            assert_eq!(entry.message_id, Some(photo(row, occurrence).1.id));
            assert_eq!(entry.name, format!("photo-{row}.png"));
        }
        assert_eq!(
            fs::read_to_string(tmp.path().join("calls")).unwrap(),
            "7\n28\n"
        );
    }

    #[test]
    fn verified_arrival_can_retry_the_manifest_without_another_press() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (config, driver) = setup(root);
        fs::write(root.join("refuse-manifest"), "").unwrap();
        assert!(attempt(&config, &driver, 7, 1).is_err());
        fs::remove_dir(root.join("media/captured.jsonl")).unwrap();
        let state = root.join("state");
        let journal = fs::read(state.join(JOURNAL)).unwrap();
        let intent: Attempt = serde_json::from_slice(&journal).unwrap();
        assert!(intent.pressed_at.ends_with("+14:00"));
        let entry = intent.verified.unwrap();
        assert!(entry.captured_at.ends_with("+14:00"));
        recover(&config, &state, &mut FileRing::load(&state)).unwrap();
        assert!(FileRing::load(&state).path_claimed(Path::new(&entry.saved_path)));
        // Simulate losing the final claim update just after a successful append.
        fs::remove_file(state.join("files.json")).unwrap();
        fs::write(state.join(JOURNAL), journal).unwrap();
        assert!(!attempt(&config, &driver, 7, 1).unwrap());
        assert!(FileRing::load(&state).path_claimed(Path::new(&entry.saved_path)));
        let manifest = fs::read_to_string(root.join("media/captured.jsonl")).unwrap();
        assert_eq!(manifest.lines().count(), 1);
        assert!(!pending(&state));
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "7\n");
        assert!(has_link(root, &photo(7, 1).1.id).unwrap());
    }

    #[test]
    fn recovery_refuses_a_same_size_replacement_without_another_press() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (config, driver) = setup(root);
        fs::write(root.join("refuse-manifest"), "").unwrap();
        assert!(attempt(&config, &driver, 7, 1).is_err());
        fs::remove_dir(root.join("media/captured.jsonl")).unwrap();
        fs::rename(root.join("sample.png"), root.join("downloads/photo-7.png")).unwrap();
        assert!(matches!(
            attempt(&config, &driver, 7, 1),
            Err(CaptureError::Uncertain(_))
        ));
        assert!(pending(&root.join("state")));
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "7\n");
        assert!(!root.join("media/captured.jsonl").exists());
    }

    #[test]
    fn closed_menu_refusals_skip_only_that_photo_and_clear_the_journal() {
        for refusal in [
            "[REFUSED] photo menu has no Download item. Menu closed without pressing.",
            "[REFUSED] could not verify the active photo menu and Download item. Menu closed without pressing.",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let (config, driver) = setup(root);
            let reply = root.join("refusal");
            fs::write(&reply, serde_json::json!({"error": refusal}).to_string()).unwrap();
            let result = attempt(&config, &driver, 7, 1);
            assert!(matches!(
                &result,
                Err(CaptureError::Skipped(reason)) if reason.ends_with(refusal)
            ), "{result:?}");
            assert!(!pending(&root.join("state")));
            assert!(!root.join("media/captured.jsonl").exists());

            fs::remove_file(reply).unwrap();
            assert!(attempt(&config, &driver, 8, 2).unwrap());
            assert!(has_link(root, &photo(8, 2).1.id).unwrap());
            assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "7\n8\n");
        }
    }

    #[test]
    fn ambiguous_arrivals_and_unconfirmed_menus_stop_input_across_restarts() {
        for mode in ["ambiguous", "unknown", "uncertain", "warning", "missing"] {
            let tmp = tempfile::tempdir().unwrap();
            let (config, driver) = setup(tmp.path());
            fs::write(tmp.path().join(mode), "").unwrap();
            for _ in 0..2 {
                assert!(matches!(
                    attempt(&config, &driver, 7, 1),
                    Err(CaptureError::Uncertain(_))
                ));
            }
            assert!(pending(&tmp.path().join("state")));
            assert_eq!(fs::read_to_string(tmp.path().join("calls")).unwrap(), "7\n");
            assert!(!tmp.path().join("media/captured.jsonl").exists());
        }
    }

    #[test]
    fn a_new_photo_with_a_preserved_modification_time_still_has_to_settle() {
        let dir = tempfile::tempdir().unwrap();
        let before = snapshot(dir.path()).unwrap();
        let path = dir.path().join("fixture.jpg");
        fs::write(&path, [255, 216, 255]).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();

        let wait = PhotoWait::new(None);
        let start = Instant::now();
        let mut elapsed = Duration::ZERO;
        let (saved, _) = wait
            .arrival(dir.path(), &before, |step| {
                elapsed += step;
                start + elapsed
            })
            .unwrap();
        assert_eq!(saved, path);
        assert!(elapsed >= wait.quiet);
    }

    #[test]
    fn finder_metadata_is_ignored_but_another_download_is_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let photo = root.join("fixture.jpg");
        fs::write(&photo, [255, 216, 255]).unwrap();
        fs::write(root.join(".DS_Store"), b"finder").unwrap();
        let wait = PhotoWait::new(None);
        let mut now = Instant::now();
        let mut poll = || {
            wait.arrival(root, &HashSet::new(), |step| {
                now += step;
                now
            })
        };
        assert_eq!(poll().unwrap().0, photo);
        fs::write(root.join(".DS_Store.jpg"), b"other").unwrap();
        assert!(poll().unwrap_err().contains("Multiple new downloads"));
    }

    #[test]
    fn a_vanished_sample_restarts_the_quiet_period_but_never_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.jpg");
        fs::write(&path, [255, 216, 255]).unwrap();
        let wait = PhotoWait::new(None);
        for always_missing in [false, true] {
            let start = Instant::now();
            let mut elapsed = Duration::ZERO;
            let mut samples = 0;
            let result = wait.poll_file(
                dir.path(),
                &HashSet::new(),
                |file| {
                    samples += 1;
                    if always_missing || samples == 3 {
                        return Err(ErrorKind::NotFound.into());
                    }
                    super::super::file_identity(file).map(Some)
                },
                |step| {
                    elapsed += step;
                    start + elapsed
                },
            );
            if always_missing {
                assert!(result.unwrap_err().contains("No stable photo"));
                assert_eq!(elapsed, wait.timeout);
            } else {
                assert_eq!(result.unwrap().0, path);
                assert!(elapsed >= wait.quiet + super::super::DOWNLOAD_POLL * 3);
            }
        }
        let denied = wait.poll_file(
            dir.path(),
            &HashSet::new(),
            |_| Err(ErrorKind::PermissionDenied.into()),
            |step| {
                assert!(step.is_zero(), "do not retry a permission failure");
                Instant::now()
            },
        );
        assert!(denied.is_err());
    }

    #[test]
    fn a_late_photo_must_settle_again_after_a_stall_and_growth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.jpg");
        let wait = PhotoWait::new(None);
        let start = Instant::now();
        let mut elapsed = Duration::ZERO;
        let (saved, _) = wait
            .arrival(dir.path(), &HashSet::new(), |step| {
                elapsed += step;
                if elapsed >= Duration::from_secs(4) && !path.exists() {
                    fs::write(&path, [255, 216, 255]).unwrap();
                }
                if elapsed >= Duration::from_secs(6) && fs::metadata(&path).unwrap().len() == 3 {
                    fs::write(&path, [255, 216, 255, 224]).unwrap();
                }
                start + elapsed
            })
            .unwrap();
        assert_eq!(saved, path);
        assert_eq!(fs::metadata(saved).unwrap().len(), 4);
        assert!(elapsed >= Duration::from_secs(6) + wait.quiet);
    }

    #[test]
    fn photo_wait_uses_the_full_arrival_timeout_after_the_driver_reply() {
        let dir = tempfile::tempdir().unwrap();
        for budget in [None, Some(Duration::from_secs(4))] {
            let start = Instant::now();
            let wait = PhotoWait {
                timeout: Duration::from_secs(8),
                room_deadline: budget.map(|d| start + d),
                ..PhotoWait::new(None)
            };
            let mut elapsed = Duration::ZERO;
            let result = wait.arrival(dir.path(), &HashSet::new(), |step| {
                elapsed += step;
                start + elapsed
            });
            assert!(result.is_err());
            assert_eq!(elapsed, wait.timeout);
        }
    }

    #[test]
    fn photo_pressed_before_the_room_deadline_is_linked_even_if_the_reply_is_late() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (config, driver) = setup(root);
        let state = root.join("state");
        let mut ring = FileRing::load(&state);
        fs::write(root.join("slow-reply"), "").unwrap();
        let (raw, message) = photo(7, 1);
        let deadline = Instant::now() + Duration::from_secs(1);
        let wait = PhotoWait {
            quiet: Duration::from_millis(5),
            ..PhotoWait::new(Some(deadline))
        };
        let pin = "a".repeat(64);
        assert!(capture(
            &config,
            &state,
            &driver,
            &mut ring,
            &raw,
            &message,
            Some(&pin),
            wait
        )
        .unwrap());
        assert!(Instant::now() >= deadline);
        assert!(has_link(root, &message.id).unwrap());
        assert!(!pending(&state));
        let (next, other) = photo(8, 2);
        assert!(matches!(
            capture(&config, &state, &driver, &mut ring, &next, &other, Some(&pin), wait),
            Err(CaptureError::Skipped(reason)) if reason == BUDGET_SPENT
        ));
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "7\n");
        assert!(!pending(&state));
    }

    #[test]
    fn a_single_video_or_oversized_photo_is_kept_and_the_next_photo_can_run() {
        for video in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let (mut config, driver) = setup(root);
            let sample = root.join("sample.png");
            let image = fs::read(&sample).unwrap();
            if video {
                fs::write(&sample, b"0000ftypisom").unwrap();
            } else {
                config.files.max_mb = 1;
                fs::OpenOptions::new()
                    .write(true)
                    .open(&sample)
                    .unwrap()
                    .set_len(1024 * 1024 + 1)
                    .unwrap();
            }
            let result = attempt(&config, &driver, 7, 1);
            assert!(
                matches!(result, Err(CaptureError::Rejected(_))),
                "{result:?}"
            );
            assert!(!pending(&root.join("state")));
            let kept = root.join("downloads/photo-7.png");
            assert_eq!(fs::read(&kept).unwrap(), fs::read(&sample).unwrap());
            assert_eq!(fs::metadata(&kept).unwrap().permissions().mode() & 0o077, 0);
            assert!(!root.join("media/captured.jsonl").exists());
            fs::write(&sample, image).unwrap();
            assert!(attempt(&config, &driver, 8, 2).unwrap());
            assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "7\n8\n");
        }
    }

    #[test]
    fn video_named_as_an_image_and_oversized_images_are_not_linked() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("photo.jpg");
        fs::write(&image, b"0000ftypisom").unwrap();
        assert!(check_image(&image, 50).is_err());
        fs::write(&image, [255, 216, 255, 224]).unwrap();
        assert!(check_image(&image, 0).is_err());
    }
}
