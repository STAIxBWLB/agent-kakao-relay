//! Offline, format-neutral import. Only the counts and the review token
//! leave the planner. An apply scans again while holding both writer locks.
use crate::{
    atomic_file,
    config::Config,
    kakao::{self, normalize_hash_input, RawMessage},
    poller, recover, repair, rooms, state,
};
use jiff::{civil::Date, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::{
    collections::HashMap,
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
    Notice,
    Unknown,
}

#[derive(Clone, Serialize)]
pub struct ExportRecord {
    pub sender: String,
    pub sent_at: Timestamp,
    pub precision: Precision,
    pub kind: Kind,
    pub text: String,
}

#[derive(Default, Debug)]
pub struct Report {
    pub plan_id: String,
    pub missing: usize,
    pub matched: usize,
    pub ambiguous: usize,
    pub out_of_range: usize,
    pub times: usize,
    pub resaves: usize,
    pub written: usize,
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

fn run(
    config: &Config,
    state_dir: &Path,
    slug: &str,
    records: &[ExportRecord],
    since: Option<Date>,
    reviewed: Option<&str>,
) -> Result<Report, String> {
    let own = config
        .kakao
        .own_name
        .as_deref()
        .map(normalize_hash_input)
        .filter(|n| !n.is_empty())
        .ok_or("Set kakao.own_name in the private configuration before importing.")?;
    let root = config.sync_root();
    let _store = repair::lock_store(&root)
        .map_err(|_| "Cannot lock the store. Check access and wait for other repairs to finish.")?;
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
    if crate::room_rename::pending(state_dir) {
        return Err(crate::room_rename::BLOCK.into());
    }
    let name = room_name(&root, slug)?;
    let room = root.join("messages").join(slug);
    if root.join("messages").is_symlink() || room.is_symlink() {
        return Err("Linked message history. Check the store before retrying.".into());
    }
    let mut store = poller::DedupeStore::for_import(state_dir, &name)?;
    let mut history = recover::history(&room)?;
    let times = Times::read(&room).map_err(|_| INVALID_TIMES)?;
    let now = config.now();
    let zone = now.time_zone();
    let mut report = Report::default();
    let minute = |ts: Timestamp| ts.as_second().div_euclid(60);
    // Bound the range by the original files, even after a correction.
    let first = history.iter().map(|old| minute(old.sent_at)).min();
    let last = history.iter().map(|old| minute(old.sent_at)).max();
    times.supplement(&mut history);
    // Use the poller's complete transcript for occurrence numbering. A
    // placeholder or notice must never take a text occurrence.
    let mut raw = Vec::new();
    let mut input = Vec::new();
    for record in records {
        let local = record.sent_at.to_zoned_datetime(zone.clone());
        let in_range = last.is_some_and(|end| minute(record.sent_at) <= end)
            && since.map_or_else(
                || first.is_some_and(|start| minute(record.sent_at) >= start),
                |date| local.date() >= date,
            );
        if !in_range {
            report.out_of_range += 1;
        }
        let sender = normalize_hash_input(&record.sender);
        if record.kind != Kind::Text
            || sender.is_empty()
            || sender == kakao::UNKNOWN_AUTHOR
            || (sender == kakao::SELF_AUTHOR && sender != own)
            || normalize_hash_input(&record.text).is_empty()
        {
            report.ambiguous += usize::from(in_range);
            continue;
        }
        raw.push(RawMessage {
            author: if sender == own {
                kakao::SELF_AUTHOR.into()
            } else {
                record.sender.clone()
            },
            body: record.text.clone(),
            date: Some(local.date().to_string()),
            time_raw: local.strftime("%H:%M").to_string(),
            ..Default::default()
        });
        input.push((record, in_range));
    }
    let filing = poller::filing::filing_plan(
        &raw,
        raw.len(),
        &name,
        slug,
        &now,
        kakao::ENGINE_EXPORT,
        &mut store,
    );
    let mut rows = Vec::with_capacity(input.len());
    for (file, (record, in_range)) in filing.into_iter().zip(&input) {
        if file.envelope.message.sent_at_estimated {
            return Err(
                "Unusable local date or time. Check the time zone and export dates.".into(),
            );
        }
        rows.push(recover::Row::new(
            file,
            record.sent_at,
            false,
            false,
            *in_range,
        ));
    }
    let mut matches = recover::Report::default();
    recover::match_messages(&mut rows, &history, &mut matches, recover::Mode::Import);
    report.ambiguous += matches.ambiguous;
    report.resaves = matches.resaves;
    let mut missing = Vec::new();
    let mut additions = Vec::new();
    for (row, (record, _)) in rows.into_iter().zip(input) {
        if !row.candidate {
            continue;
        }
        if let Some(i) = row.matched {
            let old = &history[i];
            report.matched += 1;
            if old.sent_at_estimated {
                let local = record.sent_at.to_zoned_datetime(zone.clone());
                additions.push(TimeRecord {
                    schema: TIME_SCHEMA.into(),
                    message_id: old.id.clone(),
                    sent_at: match record.precision {
                        Precision::Minute => local.strftime("%Y-%m-%dT%H:%M:00%:z").to_string(),
                        Precision::Second => state::fmt_time(&local),
                    },
                    precision: record.precision,
                    source: kakao::ENGINE_EXPORT.into(),
                    recorded_at: state::fmt_time(&now),
                });
            }
        } else {
            missing.push(row.envelope);
        }
    }
    report.missing = missing.len();
    report.times = additions.len();
    // Pin all evidence and ordered inputs, excluding only the wall clock
    // used for captured_at and recorded_at.
    let mut evidence: Vec<_> = history.iter().map(|old| old.digest.to_vec()).collect();
    evidence.push(sha2::Sha256::digest(&times.bytes).to_vec());
    evidence.push(
        serde_json::to_vec(&(&name, slug, since, &own, zone.iana_name(), records))
            .map_err(|_| "Cannot encode import evidence. Check the export records.")?,
    );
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
