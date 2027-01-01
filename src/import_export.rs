//! Offline, format-neutral import. Only the counts and the review token
//! leave the planner. An apply scans again while holding both writer locks.
use crate::{
    atomic_file,
    config::Config,
    files::outstanding,
    kakao::{self, normalize_hash_input, RawMessage},
    poller, recover, repair, rooms, state,
};
use jiff::{civil::Date, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Read},
    path::Path,
};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Precision {
    Minute,
    Second,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
pub enum Kind {
    Text,
    FilePlaceholder,
    PhotoPlaceholder,
    GroupedPhotos(u32),
    Notice,
    Unknown,
}

#[derive(Clone, Serialize)]
pub struct ExportRecord {
    pub sender: Option<String>,
    pub sent_at: Option<Timestamp>,
    pub may_be_cut: bool,
    pub precision: Precision,
    pub kind: Kind,
    pub text: String,
}

impl ExportRecord {
    /// A group is one message. Keep its size for attachment matching.
    pub fn photo_count(&self) -> u32 {
        match self.kind {
            Kind::PhotoPlaceholder => 1,
            Kind::GroupedPhotos(count) => count,
            _ => 0,
        }
    }
}

#[derive(Default, Debug)]
pub struct Report {
    pub plan_id: String,
    pub missing: usize,
    pub matched: usize,
    pub incomplete: usize,
    pub conflicts: usize,
    pub other_folder: usize,
    pub stored_only: usize,
    pub per_month: BTreeMap<String, usize>,
    pub ambiguous: usize,
    pub out_of_range: usize,
    pub times: usize,
    pub resaves: usize,
    pub written: usize,
    pub attachments: outstanding::Counts,
}

impl Report {
    pub(crate) fn has_pending_writes(&self) -> bool {
        self.missing > 0 || self.times > 0 || self.attachments.pending_writes
    }
}

const TIME_SCHEMA: &str = "kakao-time/v1";
const INVALID_TIMES: &str = "Invalid time history. Restore a complete times.jsonl before retrying.";

#[derive(Deserialize, Serialize)]
struct TimeRecord {
    schema: String,
    message_id: String,
    sent_at: String,
    precision: Precision,
    source: String,
    recorded_at: String,
}

#[derive(Default)]
pub(crate) struct Times {
    bytes: Vec<u8>,
    pub(crate) by_id: HashMap<String, Timestamp>,
}

impl Times {
    pub(crate) fn read(room: &Path) -> io::Result<Self> {
        let mut input = match atomic_file::open_regular(&room.join("times.jsonl")) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut times = Self::default();
        input.read_to_end(&mut times.bytes)?;
        let invalid = || io::Error::other(INVALID_TIMES);
        let text = std::str::from_utf8(&times.bytes).map_err(|_| invalid())?;
        if !text.is_empty() && !text.ends_with('\n') {
            return Err(invalid());
        }
        for line in text.lines() {
            let entry: TimeRecord = serde_json::from_str(line).map_err(|_| invalid())?;
            let sent = state::parse_rfc3339(&entry.sent_at).ok_or_else(invalid)?;
            if entry.schema != TIME_SCHEMA
                || entry.source != kakao::ENGINE_EXPORT
                || state::parse_rfc3339(&entry.recorded_at).is_none()
                || times.by_id.insert(entry.message_id, sent).is_some()
            {
                return Err(invalid());
            }
        }
        Ok(times)
    }

    pub(crate) fn supplement(&self, history: &mut [recover::Record]) {
        for old in history {
            if let Some(sent) = self.by_id.get(&old.id) {
                if old.sent_at_estimated {
                    old.sent_at = *sent;
                    old.sent_at_estimated = false;
                    old.supplemented = true;
                }
            }
        }
    }

    fn append(mut self, room: &Path, entries: &[TimeRecord]) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        // Commit the entire suffix together. A short write must leave the
        // original bytes intact and no partial final line for the next run.
        for entry in entries {
            serde_json::to_writer(&mut self.bytes, entry)
                .map_err(|_| "Cannot encode time records. Check the input and retry.")?;
            self.bytes.push(b'\n');
        }
        atomic_file::write_atomic(&room.join("times.jsonl"), &self.bytes).map_err(|_| {
            "Cannot save time records. Check free space and permissions, then plan again.".into()
        })
    }
}

pub fn plan(
    config: &Config,
    state_dir: &Path,
    slug: &str,
    records: &[ExportRecord],
    since: Option<Date>,
) -> Result<Report, String> {
    run(config, state_dir, slug, records, since, None)
}

pub fn apply(
    config: &Config,
    state_dir: &Path,
    slug: &str,
    records: &[ExportRecord],
    since: Option<Date>,
    plan_id: &str,
) -> Result<Report, String> {
    run(config, state_dir, slug, records, since, Some(plan_id))
}

fn room_name(root: &Path, slug: &str) -> Result<String, String> {
    let unknown = "Unknown room. Check the slug against the room registry.";
    let registry = rooms::read_registry(root)?.ok_or(unknown)?;
    let room = registry
        .rooms
        .iter()
        .find(|r| r.slug == slug)
        .ok_or(unknown)?;
    let name = rooms::nfc(&room.name);
    if room.ambiguous
        || !rooms::valid_slug(slug)
        || name.trim().is_empty()
        || registry
            .rooms
            .iter()
            .filter(|r| r.slug == slug || rooms::nfc(&r.name) == name)
            .count()
            != 1
    {
        return Err("Ambiguous room. Check the registry for duplicate titles or slugs.".into());
    }
    Ok(room.name.clone())
}

// The registry selects the destination. Old folders can outlive their
// registry entries, so only the title in each envelope is evidence here.
fn include_other_folders(
    root: &Path,
    slug: &str,
    name: &str,
    history: &mut Vec<recover::Record>,
    evidence: &mut Vec<Vec<u8>>,
) -> Result<(), String> {
    let messages = root.join("messages");
    if !messages
        .try_exists()
        .map_err(|_| "Cannot inspect messages. Check store access.")?
    {
        return Ok(());
    }
    let title = rooms::nfc(name);
    for entry in recover::entries(&messages, "message folders")? {
        let kind = entry
            .file_type()
            .map_err(|_| "Cannot inspect a message folder. Check store access.")?;
        if kind.is_symlink() {
            return Err("Linked message folder. Check the store before retrying.".into());
        }
        if !kind.is_dir() || entry.file_name() == slug {
            continue;
        }
        let mut other = recover::history_for_title(&entry.path(), Some(&title))?;
        if !other.is_empty() {
            let times = Times::read(&entry.path()).map_err(|_| INVALID_TIMES)?;
            times.supplement(&mut other);
            let mut digest = sha2::Sha256::new();
            digest.update(entry.file_name().as_encoded_bytes());
            digest.update(&times.bytes);
            evidence.push(digest.finalize().to_vec());
            history.append(&mut other);
        }
    }
    Ok(())
}

// Native IDs use what the text area shows, before whitespace and NFC
// normalization. A UTF-16 cut inside a surrogate pair has no known spelling.
fn identity_body(text: &str) -> Option<String> {
    let mut units = 0;
    for (end, ch) in text.char_indices() {
        if units == 500 {
            return Some(format!(
                "{}{}",
                &text[..end],
                crate::native::PREVIEW_ELLIPSIS
            ));
        }
        units += ch.len_utf16();
        if units > 500 {
            return None;
        }
    }
    Some(text.to_owned())
}

fn run(
    config: &Config,
    state_dir: &Path,
    slug: &str,
    records: &[ExportRecord],
    since: Option<Date>,
    reviewed: Option<&str>,
) -> Result<Report, String> {
    let own = own_name(config)?;
    let _store = lock_store(config)?;
    // A dry run must not create a profile or a lock file. An apply always
    // takes the collector's stable lock, even on a fresh profile.
    let _collector = if reviewed.is_some() {
        Some(state::collection_lock(state_dir)?)
    } else {
        match atomic_file::open_regular(&state_dir.join("collection.lock")) {
            Ok(file) => {
                file.try_lock().map_err(|_| state::COLLECTION_BUSY)?;
                Some(state::StateLock(file))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err("Cannot open the collection lock. Check state access.".into()),
        }
    };
    let name = checked_room(config, state_dir, slug)?;
    run_locked(
        config,
        state_dir,
        (&name, slug, &own),
        records,
        since,
        reviewed,
    )
}

fn own_name(config: &Config) -> Result<String, String> {
    config
        .kakao
        .own_name
        .as_deref()
        .map(normalize_hash_input)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "Set kakao.own_name in the private configuration before importing.".into())
}

fn lock_store(config: &Config) -> Result<std::fs::File, String> {
    repair::lock_store(&config.sync_root()).map_err(|_| {
        "Cannot lock the store. Check access and wait for other repairs to finish.".into()
    })
}

fn checked_room(config: &Config, state_dir: &Path, slug: &str) -> Result<String, String> {
    if crate::room_rename::pending(state_dir) {
        return Err(crate::room_rename::BLOCK.into());
    }
    room_name(&config.sync_root(), slug)
}

/// Called only inside a collection pass, which already holds collection.lock.
/// Recheck the registry after UI input. Never route by the exported filename.
pub(crate) fn collect_export(
    config: &Config,
    state_dir: &Path,
    client: &kakao::KakaoClient,
    state: &crate::native::ExportState,
    title: &str,
    slug: &str,
) -> Result<(Report, crate::export_parser::EnglishEvidence), crate::native::ExportError> {
    let own = own_name(config)?;
    let check_title = || {
        let registered = checked_room(config, state_dir, slug)?;
        if rooms::nfc(&registered) != rooms::nfc(title) {
            return Err("Export room changed. Check the registry before continuing.".to_string());
        }
        Ok(registered)
    };
    check_title()?;
    let folder = config
        .export
        .folder
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or("Set export.folder to the private export directory.")?;
    let saved = crate::native::export_text(
        client.driver(),
        title,
        &crate::config::expand_tilde(folder),
        state,
    )?;
    let import = || {
        let input = crate::export_parser::read_driver_export(&saved, &config.time_zone())?;
        let _store = lock_store(config)?;
        let name = check_title()?;
        let run = |id: Option<&str>| {
            run_locked(
                config,
                state_dir,
                (&name, slug, &own),
                &input.records,
                None,
                id,
            )
        };
        let preview = run(None)?;
        run(Some(&preview.plan_id)).map(|report| (report, input.english))
    };
    let report = import().map_err(|reason| format!("Export kept. Import failed. {reason}"))?;
    // Start the interval only after applying the import. A later cleanup
    // failure must not erase that history when the marker is reviewed.
    state.completed(config.now().timestamp())?;
    saved.remove(state)?;
    Ok(report)
}

fn run_locked(
    config: &Config,
    state_dir: &Path,
    (name, slug, own): (&str, &str, &str),
    records: &[ExportRecord],
    since: Option<Date>,
    reviewed: Option<&str>,
) -> Result<Report, String> {
    let root = config.sync_root();
    let room = root.join("messages").join(slug);
    if root.join("messages").is_symlink() || room.is_symlink() {
        return Err("Linked message history. Check the store before retrying.".into());
    }
    let mut store = poller::DedupeStore::for_import(state_dir, name)?;
    let mut history = recover::history(&room)?;
    let mut other = Vec::new();
    let mut evidence = Vec::new();
    include_other_folders(&root, slug, name, &mut other, &mut evidence)?;
    let times = Times::read(&room).map_err(|_| INVALID_TIMES)?;
    let now = config.now();
    let zone = now.time_zone();
    let mut report = Report::default();
    let minute = |ts: Timestamp| ts.as_second().div_euclid(60);
    // Only original files in the selected folder set the bounds.
    let first = history.iter().map(|old| minute(old.sent_at)).min();
    let last = history.iter().map(|old| minute(old.sent_at)).max();
    times.supplement(&mut history);
    // Use native bodies when numbering the transcript. A photo has its
    // own count-prefixed time key, a file uses the visible filename.
    let mut raw = Vec::new();
    let mut input = Vec::new();
    for record in records {
        let (Some(author), Some(sent)) = (record.sender.as_deref(), record.sent_at) else {
            report.incomplete += 1;
            continue;
        };
        let sender = normalize_hash_input(author);
        if sender.is_empty() {
            report.incomplete += 1;
            continue;
        }
        let local = sent.to_zoned_datetime(zone.clone());
        let in_range = last.is_some_and(|end| minute(sent) <= end)
            && since.map_or_else(
                || first.is_some_and(|start| minute(sent) >= start),
                |date| local.date() >= date,
            );
        if !in_range {
            report.out_of_range += 1;
        }
        if record.may_be_cut
            || sender == kakao::UNKNOWN_AUTHOR
            || (sender == kakao::SELF_AUTHOR && sender != own)
            || normalize_hash_input(&record.text).is_empty()
        {
            report.ambiguous += usize::from(in_range);
            continue;
        }
        let photos = record.photo_count();
        let body = match record.kind {
            Kind::Text => identity_body(&record.text),
            Kind::FilePlaceholder => {
                let name = record.text.strip_prefix("File: ").unwrap_or(&record.text);
                (!name.trim().is_empty()).then(|| name.to_owned())
            }
            _ if (1..=30).contains(&photos) => Some(String::new()),
            _ => None,
        };
        let Some(body) = body else {
            report.ambiguous += usize::from(in_range);
            continue;
        };
        raw.push(RawMessage {
            has_image: photos != 0,
            image_count: photos,
            has_attachment: record.kind == Kind::FilePlaceholder,
            author: if sender == own {
                kakao::SELF_AUTHOR.into()
            } else {
                author.to_owned()
            },
            body,
            date: Some(local.date().to_string()),
            time_raw: local.strftime("%H:%M").to_string(),
            ..Default::default()
        });
        input.push((sent, record, in_range));
    }
    let filing = poller::filing::filing_plan(
        &raw,
        raw.len(),
        name,
        slug,
        &now,
        kakao::ENGINE_EXPORT,
        &mut store,
    );
    let mut rows = Vec::with_capacity(input.len());
    drop(raw);
    let mut requests = Vec::new();
    let mut text_input = Vec::new();
    for (file, (sent, record, in_range)) in filing.into_iter().zip(input) {
        if file.envelope.message.sent_at_estimated {
            return Err(
                "Unusable local date or time. Check the time zone and export dates.".into(),
            );
        }
        if record.kind != Kind::Text {
            if in_range {
                requests.push(outstanding::Request {
                    message: file.envelope.message,
                    sent,
                    count: record.photo_count(),
                });
            }
            continue;
        }
        text_input.push((sent, record.precision));
        let mut row = recover::Row::new(file, sent, false, false, in_range);
        row.restore_export_text(&record.text);
        rows.push(row);
    }
    let mut matches = recover::Report::default();
    let mut unused =
        recover::match_messages(&mut rows, &history, &mut matches, recover::Mode::Import);
    report.ambiguous += matches.ambiguous;
    report.resaves = matches.resaves;
    let mut additions = Vec::new();
    for (row, (sent, precision)) in rows.iter_mut().zip(text_input) {
        if !row.candidate {
            continue;
        }
        if let Some(i) = row.matched {
            row.candidate = false;
            let old = &history[i];
            report.matched += 1;
            if old.sent_at_estimated {
                let local = sent.to_zoned_datetime(zone.clone());
                additions.push(TimeRecord {
                    schema: TIME_SCHEMA.into(),
                    message_id: old.id.clone(),
                    sent_at: match precision {
                        Precision::Minute => local.strftime("%Y-%m-%dT%H:%M:00%:z").to_string(),
                        Precision::Second => state::fmt_time(&local),
                    },
                    precision,
                    source: kakao::ENGINE_EXPORT.into(),
                    recorded_at: state::fmt_time(&now),
                });
            }
        }
    }
    if !other.is_empty() {
        // Only unresolved rows need a decision from another folder. Keep
        // the full transcript so a copy of occurrence #1 cannot cover #2.
        let mut sibling = recover::Report::default();
        unused.extend(recover::match_messages(
            &mut rows,
            &other,
            &mut sibling,
            recover::Mode::Import,
        ));
        report.ambiguous += sibling.ambiguous;
    }
    let attachments = if requests.is_empty() {
        None
    } else {
        let (plan, digest) = outstanding::plan(
            &root,
            slug,
            zone,
            &history,
            &other,
            requests,
            &mut report.attachments,
        )?;
        evidence.push(digest);
        Some(plan)
    };
    if let Some(plan) = &attachments {
        unused.retain(|old| !plan.includes(&old.id));
    }
    report.conflicts = recover::screen_conflicts(&mut rows, &unused);
    report.stored_only = unused.len() - report.conflicts;
    let mut missing = Vec::new();
    for row in rows.into_iter().filter(|r| r.candidate) {
        if row.matched.is_some() {
            report.other_folder += 1;
        } else {
            *report
                .per_month
                .entry(row.envelope.message.sent_at[..7].to_owned())
                .or_default() += 1;
            missing.push(row.envelope);
        }
    }
    report.missing = missing.len();
    report.times = additions.len();
    // Pin all evidence and ordered inputs, excluding only the wall clock
    // used for captured_at and recorded_at.
    evidence.extend(history.iter().chain(&other).map(|old| old.digest.to_vec()));
    evidence.push(sha2::Sha256::digest(&times.bytes).to_vec());
    let mut input_digest = sha2::Sha256::new();
    serde_json::to_writer(
        &mut input_digest,
        &(name, slug, since, own, zone.iana_name(), records),
    )
    .map_err(|_| "Cannot encode import evidence. Check the export records.")?;
    evidence.push(input_digest.finalize().to_vec());
    for file in &missing {
        evidence.push(format!("{} {}", file.message.id, file.message.sent_at).into_bytes());
    }
    for entry in &additions {
        evidence.push(format!("{} {}", entry.message_id, entry.sent_at).into_bytes());
    }
    report.plan_id = repair::plan_id(&evidence);
    if let Some(id) = reviewed {
        if id != report.plan_id {
            return Err("The import plan has changed. Run the preview again.".into());
        }
        if let Some(plan) = attachments {
            plan.apply(&root, slug)?;
        }
        times.append(&room, &additions)?;
        for envelope in missing {
            let cause = match recover::publish(&root, &envelope) {
                Ok(true) => {
                    report.written += 1;
                    continue;
                }
                Ok(false) => "The destination is occupied.".to_string(),
                Err(err) => err,
            };
            return Err(format!(
                "{cause} Published {} messages and {} time records. Preview again before retrying.",
                report.written, report.times
            ));
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_matches_a_native_message_read_with_a_comma_unread_label() {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            sync_root: tmp.path().join("bus").display().to_string(),
            timezone: Some(state::kst()),
            test_now: Some("2026-10-03T16:00:00+09:00".parse().unwrap()),
            ..Default::default()
        };
        let dump = crate::native::parse_dump(include_str!(
            "../fixtures/native/unread-english-labels.json"
        ))
        .unwrap();
        let read = crate::native::extract_at(&dump, 30, config.now().date());
        let slug = "sample-group";
        let envelope = kakao::build_envelope(
            &read.chat,
            slug,
            &read.messages[1],
            &config.now(),
            1,
            &read.engine,
        );
        poller::write_envelope(&config.sync_root(), &envelope).unwrap();
        let record = ExportRecord {
            sender: Some("Sample A".into()),
            sent_at: Some("2026-10-03T15:55:42+09:00".parse().unwrap()),
            may_be_cut: false,
            precision: Precision::Second,
            kind: Kind::Text,
            text: "sample-b".into(),
        };
        let report = run_locked(
            &config,
            tmp.path(),
            (&read.chat, slug, "Sample Self"),
            &[record],
            None,
            None,
        )
        .unwrap();
        assert_eq!((report.matched, report.missing, report.times), (1, 0, 0));
        assert!(!report.has_pending_writes());
    }
}
