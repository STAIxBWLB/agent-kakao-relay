//! Offline recovery of dated messages below a room's high-water mark.
use crate::{
    kakao::{self, normalize_hash_input, Envelope},
    native, poller, rooms, state,
};
use jiff::Timestamp;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
};

#[derive(Default)]
pub struct Report {
    pub read: usize,
    pub candidates: usize,
    pub matched: [usize; 4],
    pub photos: usize,
    pub notices: usize,
    pub ambiguous: usize,
    pub resaves: usize,
    pub missing: usize,
    pub written: usize,
    pub first: Option<String>,
    pub last: Option<String>,
}

#[derive(Deserialize)]
struct Marks {
    high_water: HashMap<String, Mark>,
    #[serde(default)]
    origins: HashMap<String, String>,
}

#[derive(Deserialize)]
struct Mark(#[serde(deserialize_with = "state::deserialize_rfc3339")] Timestamp);

#[derive(Deserialize)]
struct Stored {
    message: Record,
}

#[derive(Deserialize)]
pub(crate) struct Record {
    pub(crate) id: String,
    #[serde(default)]
    chat: String,
    #[serde(default = "legacy_estimate")]
    pub(crate) sent_at_estimated: bool,
    #[serde(default)]
    text_truncated: bool,
    #[serde(default)]
    pub(crate) attachments: Vec<serde_json::Value>,
    #[serde(skip)]
    pub(crate) digest: [u8; 32],
    #[serde(skip)]
    pub(crate) supplemented: bool,
    pub(crate) sender: String,
    text: String,
    #[serde(deserialize_with = "state::deserialize_rfc3339")]
    pub(crate) sent_at: Timestamp,
    #[serde(deserialize_with = "state::deserialize_rfc3339")]
    pub(crate) captured_at: Timestamp,
    #[serde(default)]
    engine: String,
}

fn legacy_estimate() -> bool {
    true
}

fn read_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    source: &str,
) -> Result<(T, Vec<u8>), String> {
    let bytes = fs::read(path).map_err(|e| {
        format!("Cannot read {source} ({e}). Check the location and read permissions.")
    })?;
    // Serde's free-form error can quote a private value.
    let value = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "Invalid {source} ({:?} at line {}, column {}). Check the JSON structure and restore a valid input.",
            e.classify(), e.line(), e.column()
        )
    })?;
    Ok((value, bytes))
}

fn load_json<T: serde::de::DeserializeOwned>(path: &Path, source: &str) -> Result<T, String> {
    read_json(path, source).map(|(value, _)| value)
}

pub(crate) fn entries(path: &Path, source: &str) -> Result<Vec<fs::DirEntry>, String> {
    let mut files = fs::read_dir(path)
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("Cannot list {source} ({e}). Check directory access."))?;
    files.sort_by_key(|e| e.file_name());
    Ok(files)
}

pub(crate) fn history(root: &Path) -> Result<Vec<Record>, String> {
    history_for_title(root, None)
}

pub(crate) fn history_for_title(root: &Path, title: Option<&str>) -> Result<Vec<Record>, String> {
    let mut records = Vec::new();
    if !root.try_exists().map_err(|e| {
        format!("Cannot check message history ({e}). Check bus access and available space.")
    })? {
        return Ok(records);
    }
    if root.is_symlink() {
        return Err("Room history is a symlink. Check the bus directory.".into());
    }
    for day in entries(root, "room history")? {
        let kind = day.file_type().map_err(|e| {
            format!("Cannot inspect message history ({e}). Check bus access and available space.")
        })?;
        if kind.is_symlink() {
            return Err("History contains a symlink. Check the bus directory.".into());
        }
        if !kind.is_dir() {
            continue;
        }
        for item in entries(&day.path(), "daily message history")? {
            if item.path().extension().is_none_or(|e| e != "json") {
                continue;
            }
            if !item
                .file_type()
                .map_err(|e| format!("Cannot inspect an envelope ({e}). Check bus read access."))?
                .is_file()
            {
                return Err(
                    "Non-file envelope. Check the bus history for symlinks or directories.".into(),
                );
            }
            let (stored, bytes) = read_json::<Stored>(&item.path(), "bus envelope")?;
            let mut r = stored.message;
            if title.is_some_and(|name| rooms::nfc(&r.chat) != name) {
                continue;
            }
            // Moving a byte-identical envelope between two known room
            // folders changes which records the selected room may update.
            let mut digest = Sha256::new();
            digest.update(root.file_name().unwrap_or_default().as_encoded_bytes());
            digest.update([0]);
            digest.update(day.file_name().as_encoded_bytes());
            digest.update([0]);
            digest.update(item.file_name().as_encoded_bytes());
            digest.update([0]);
            digest.update(&bytes);
            r.digest = digest.finalize().into();
            r.sender = normalize_hash_input(&r.sender);
            r.text = normalize_hash_input(&r.text);
            records.push(r);
        }
    }
    records.sort_by_key(|r| r.captured_at);
    Ok(records)
}

pub(crate) struct Row {
    pub(crate) envelope: Envelope,
    previous: Option<poller::filing::PreviousPipe>,
    sent: Timestamp,
    sender: String,
    text: String,
    preview: bool,
    export_preview: Option<String>,
    first: bool,
    photo: bool,
    pub(crate) candidate: bool,
    pub(crate) matched: Option<usize>,
}

fn minute(time: Timestamp) -> i64 {
    time.as_second().div_euclid(60)
}

fn same_minute(a: Timestamp, b: Timestamp) -> bool {
    minute(a) == minute(b)
}

impl Row {
    pub(crate) fn new(
        row: poller::filing::FilingRow,
        sent: Timestamp,
        preview: bool,
        photo: bool,
        candidate: bool,
    ) -> Self {
        let msg = &row.envelope.message;
        Self {
            previous: row.previous,
            first: row.first_occurrence,
            sender: normalize_hash_input(&msg.sender),
            text: normalize_hash_input(&msg.text),
            sent,
            preview,
            export_preview: None,
            photo,
            candidate,
            matched: None,
            envelope: row.envelope,
        }
    }

    // The filing plan has already numbered the previews. Match and save
    // the full body, retaining the preview for older, unexpanded estimates.
    pub(crate) fn restore_export_text(&mut self, full: &str) {
        if self.envelope.message.text != full {
            if let Some(previous) = &mut self.previous {
                previous.preview = true;
            }
            self.export_preview = Some(std::mem::replace(
                &mut self.text,
                normalize_hash_input(full),
            ));
            full.clone_into(&mut self.envelope.message.text);
        }
    }

    fn expanded_prefix(&self) -> Option<&str> {
        poller::filing::expanded_prefix(&self.text, self.preview)
    }

    fn same_identity(&self, old: &Record) -> bool {
        self.envelope.message.id == old.id
            || (old.supplemented && self.first && self.fits(old, 0))
            || self.previous.as_ref().is_some_and(|prior| {
                prior.matches_stored(&old.id, &old.sender, &old.text)
                    && same_minute(self.sent, old.sent_at)
            })
    }

    fn conflicting_fields(&self, old: &Record) -> bool {
        self.previous.as_ref().is_some_and(|prior| {
            prior.has_id(&old.id) && !prior.matches_stored(&old.id, &old.sender, &old.text)
        })
    }

    fn fits(&self, old: &Record, pass: usize) -> bool {
        let sender = self.sender == old.sender;
        let eligible = match pass {
            0 => sender && same_minute(self.sent, old.sent_at),
            1 => sender && old.captured_at >= self.sent,
            _ => old.captured_at >= self.sent,
        };
        eligible
            && !self.conflicting_fields(old)
            && poller::filing::matches_text(&self.text, self.preview, &old.text)
    }

    fn could_match(&self, old: &Record) -> bool {
        self.fits(old, 0) || (old.sent_at_estimated && self.fits(old, 1))
    }

    fn uncertain_label(&self, old: &Record) -> bool {
        old.text_truncated && self.text.starts_with(&old.text)
            || (old.text != self.text
                && preview_prefix(&old.text).is_some_and(|p| self.text.starts_with(p)))
            || (!old.attachments.is_empty()
                && (self.text == old.text
                    || (!old.text.is_empty() && self.text.ends_with(&old.text))))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    Recovery,
    Import,
}

fn preview_prefix(text: &str) -> Option<&str> {
    text.strip_suffix(native::PREVIEW_ELLIPSIS)
        .or_else(|| text.strip_suffix("..."))
        .map(str::trim_end)
        .filter(|prefix| !prefix.is_empty())
}

// Only estimated timestamps may be reconciled outside the conflict
// window. A precise later occurrence on another day is independent.
const CONFLICT_OFFSETS: [i64; 5] = [0, -1, 1, -2, 2];

type MinuteKey<'a> = (i64, &'a str, &'a str);

#[derive(Default)]
struct ImportIndex<'a> {
    ids: HashMap<&'a str, Vec<usize>>,
    corrected: HashMap<MinuteKey<'a>, usize>,
    observed: BTreeMap<MinuteKey<'a>, Vec<usize>>,
    estimated: HashMap<(&'a str, &'a str), Vec<usize>>,
    labels: HashMap<(i64, &'a str), Vec<usize>>,
}

impl<'a> ImportIndex<'a> {
    fn new(history: &'a [Record]) -> Self {
        let mut index = Self::default();
        for (i, old) in history.iter().enumerate() {
            index.ids.entry(&old.id).or_default().push(i);
            let when = minute(old.sent_at);
            if old.supplemented {
                index
                    .corrected
                    .entry((when, &old.sender, &old.text))
                    .or_insert(i);
            }
            if old.text_truncated
                || preview_prefix(&old.text).is_some()
                || !old.attachments.is_empty()
            {
                index.labels.entry((when, &old.sender)).or_default().push(i);
            }
        }
        index
    }

    // ID reservations happen before the weaker passes. A large run of
    // identical messages can therefore be replayed using one lookup per ID.
    fn identities<'b>(&'b self, row: &'b Row) -> impl Iterator<Item = usize> + 'b {
        let key = (minute(row.sent), row.sender.as_str(), row.text.as_str());
        let corrected = self.corrected.get(&key).copied().filter(|_| row.first);
        let previous = row.previous.iter().flat_map(|p| p.ids());
        std::iter::once(row.envelope.message.id.as_str())
            .chain(previous)
            .filter_map(|id| self.ids.get(id))
            .flatten()
            .copied()
            .chain(corrected)
    }

    fn remaining(&mut self, history: &'a [Record], used: &[bool]) {
        for (i, old) in history.iter().enumerate().filter(|(i, _)| !used[*i]) {
            let when = minute(old.sent_at);
            if old.sent_at_estimated {
                self.estimated
                    .entry((&old.sender, &old.text))
                    .or_default()
                    .push(i);
            } else {
                self.observed
                    .entry((when, &old.sender, &old.text))
                    .or_default()
                    .push(i);
            }
        }
        for indices in self.estimated.values_mut() {
            indices.sort_by_key(|&i| std::cmp::Reverse(history[i].captured_at));
        }
    }

    // Two plausible candidates already make a row ambiguous. Do not
    // enumerate a cross-product of common short replies and their estimates.
    fn possible(&self, row: &Row, history: &[Record]) -> Vec<usize> {
        let pair = (row.sender.as_str(), row.text.as_str());
        let dated = self.observed.get(&(minute(row.sent), pair.0, pair.1));
        let estimates = self
            .estimated
            .get(&pair)
            .into_iter()
            .flatten()
            .take_while(|&&i| minute(history[i].captured_at) >= minute(row.sent));
        dated
            .into_iter()
            .flatten()
            .chain(estimates)
            .copied()
            .filter(|&i| row.could_match(&history[i]))
            .take(2)
            .collect()
    }

    fn label_conflict(&self, row: &Row, history: &[Record]) -> bool {
        let key = (minute(row.sent), row.sender.as_str());
        // Before text_truncated, an estimate could contain only the
        // preview. Its read minute need not be the actual send minute.
        if let Some(preview) = row.export_preview.as_deref() {
            if self
                .estimated
                .get(&(key.1, preview))
                .and_then(|ids| ids.first())
                .is_some_and(|&i| history[i].captured_at >= row.sent)
            {
                return true;
            }
        }
        if self
            .labels
            .get(&key)
            .into_iter()
            .flatten()
            .any(|&i| row.uncertain_label(&history[i]))
        {
            return true;
        }
        if let Some(prefix) = preview_prefix(&row.text) {
            return self
                .observed
                .range((key.0, key.1, prefix)..)
                .next()
                .is_some_and(|(&(when, sender, text), _)| {
                    when == key.0 && sender == key.1 && text != row.text && text.starts_with(prefix)
                });
        }
        false
    }
}

// Defer conflicts until both folders have reserved their matches. Otherwise
// a close local time can consume a record with an exact match elsewhere.
pub(crate) fn screen_conflicts(rows: &mut [Row], unused: &[&Record]) -> usize {
    let mut counts = HashMap::new();
    for old in unused {
        *counts
            .entry((old.text.as_str(), minute(old.sent_at)))
            .or_insert(0usize) += 1;
    }
    let mut conflicts = 0;
    for row in rows
        .iter_mut()
        .filter(|r| r.candidate && r.matched.is_none())
    {
        for offset in CONFLICT_OFFSETS {
            let key = (row.text.as_str(), minute(row.sent) + offset);
            if let Some(count) = counts.get_mut(&key).filter(|n| **n > 0) {
                *count -= 1;
                row.candidate = false;
                conflicts += 1;
                break;
            }
        }
    }
    conflicts
}

// Reject weak or many-to-one evidence before the usual matching passes.
// Include out-of-range records when deciding if an estimate is unique.
fn screen_import(
    rows: &mut [Row],
    history: &[Record],
    index: &ImportIndex<'_>,
    report: &mut Report,
) -> Vec<Vec<usize>> {
    let mut claims = vec![0usize; history.len()];
    let options: Vec<_> = rows
        .iter()
        .map(|row| {
            let possible = index.possible(row, history);
            for &i in &possible {
                claims[i] += 1;
            }
            possible
        })
        .collect();
    for (row, possible) in rows
        .iter_mut()
        .zip(&options)
        .filter(|(row, _)| row.candidate)
    {
        let id = row.envelope.message.id.as_str();
        let mut ambiguous = row.matched.is_none() && index.ids.contains_key(id);
        if row.matched.is_some() {
            report.resaves += possible
                .iter()
                .filter(|&&i| {
                    claims[i] == 1
                        && (history[i].sent_at_estimated || row.same_identity(&history[i]))
                })
                .count();
        }
        for i in row.matched.into_iter().chain(possible.iter().copied()) {
            let old = &history[i];
            ambiguous |= claims[i] > 1
                || old.text != row.text
                || old.text_truncated
                || !old.attachments.is_empty()
                || (old.sent_at_estimated && (!row.first || index.ids[old.id.as_str()].len() > 1));
        }
        if possible.len() + usize::from(row.matched.is_some()) > 1
            || ambiguous
            || (row.matched.is_none() && index.label_conflict(row, history))
        {
            report.ambiguous += 1;
            row.candidate = false;
        }
    }
    options
}

// Imports return unclaimed records for a final conflict check across folders.
pub(crate) fn match_messages<'a>(
    rows: &mut [Row],
    history: &'a [Record],
    report: &mut Report,
    mode: Mode,
) -> Vec<&'a Record> {
    let mut used = vec![false; history.len()];
    let mut index = (mode == Mode::Import).then(|| ImportIndex::new(history));
    // Reserve exact IDs before allocating identical occurrences. The
    // second of two equal rows can be the only one already on the bus.
    for row in rows.iter_mut() {
        let available = |&i: &usize| !used[i] && row.same_identity(&history[i]);
        row.matched = match &index {
            Some(index) => index.identities(row).find(available),
            None => (0..history.len()).find(available),
        };
        if let Some(i) = row.matched {
            used[i] = true;
            report.matched[0] += 1;
        }
    }
    let options = index.as_mut().map(|index| {
        index.remaining(history, &used);
        screen_import(rows, history, index, report)
    });
    // Only recovery may fall back to a different sender, a different
    // observed date, or a sender-minute with no text evidence.
    let passes = if mode == Mode::Import { 2 } else { 3 };
    for (pass, matched) in report.matched[..passes].iter_mut().enumerate() {
        for (n, row) in rows.iter_mut().enumerate() {
            if row.matched.is_some() || (mode == Mode::Import && !row.candidate) {
                continue;
            }
            let available = |&i: &usize| !used[i] && row.fits(&history[i], pass);
            row.matched = match &options {
                Some(options) => options[n].iter().copied().find(available),
                None => (0..history.len()).find(available),
            };
            if let Some(i) = row.matched {
                used[i] = true;
                *matched += 1;
            }
        }
    }
    if mode == Mode::Import {
        return history
            .iter()
            .zip(used)
            .filter_map(|(old, taken)| (!taken).then_some(old))
            .collect();
    }

    // A consumed expansion cannot establish that a second preview is missing.
    let mut groups = HashMap::new();
    for row in rows.iter_mut().filter(|r| r.matched.is_none() && !r.photo) {
        if row.expanded_prefix().is_some()
            && history
                .iter()
                .any(|old| row.fits(old, 0) || row.fits(old, 2))
        {
            row.candidate = false;
            report.ambiguous += 1;
            continue;
        }
        groups
            .entry((row.sender.clone(), row.sent.as_second().div_euclid(60)))
            .or_insert_with(Vec::new)
            .push(row);
    }
    // Pass 4 has no text evidence. Decide the entire sender-minute together.
    for ((sender, minute), group) in groups {
        let available = history
            .iter()
            .zip(&used)
            .filter(|(old, taken)| {
                !**taken
                    && old.sender == sender
                    && old.sent_at.as_second().div_euclid(60) == minute
                    && !group.iter().any(|row| row.conflicting_fields(old))
            })
            .count();
        if available == 0 {
            continue;
        }
        if available < group.len() {
            report.ambiguous += group.len();
        } else {
            report.matched[3] += group.len();
        }
        for row in group {
            row.candidate = false;
        }
    }
    Vec::new()
}

// Stage on the bus volume. A hard link publishes the complete envelope
// atomically and fails if another writer has already claimed its path.
pub(crate) fn publish(bus: &Path, envelope: &Envelope) -> Result<bool, String> {
    let target = poller::envelope_path(bus, envelope);
    let parent = target.parent().unwrap();
    if parent.is_symlink() {
        return Err("Destination is a symlink. Check the bus day directory.".into());
    }
    fs::create_dir_all(parent).map_err(|e| {
        format!("Cannot create the bus destination ({e}). Check bus access and available space.")
    })?;
    let stage = tempfile::tempdir_in(bus).map_err(|e| {
        format!(
            "Cannot stage an envelope on the bus ({}). Check bus access and available space.",
            e.kind()
        )
    })?;
    let source = poller::write_envelope(stage.path(), envelope).map_err(|error| {
        // The writer embeds the target path. Keep only the OS code.
        let code = error
            .rsplit_once("(os error ")
            .and_then(|(_, end)| end.strip_suffix(')'))
            .and_then(|n| n.parse::<i32>().ok());
        let reason = code.map_or_else(
            || "staging failed".to_string(),
            |n| std::io::Error::from_raw_os_error(n).to_string(),
        );
        format!("Cannot write staged envelope ({reason}). Check bus write access and free space.")
    })?;
    match fs::hard_link(source, target) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("Cannot publish recovered envelope ({e}). Check bus permissions, free space and same-volume hard link support.")),
    }
}

fn plan_room_at(
    dump: native::ReadDump,
    slug: &str,
    bus: &Path,
    mark: Option<&Timestamp>,
    origin: Option<&str>,
    reference: &jiff::ZonedDateTime,
) -> Result<(Report, Vec<Envelope>), String> {
    let output = native::extract_at(&dump, u32::MAX, reference.date());
    let mut report = Report {
        notices: output.skipped_notices,
        read: output.messages.len(),
        photos: output.messages.iter().filter(|m| m.is_photo_only()).count(),
        ..Report::default()
    };
    let Some(mark) = mark else {
        return Ok((report, vec![]));
    };
    let room = bus.join("messages").join(slug);
    let mut records = history(&room)?;
    crate::import_export::Times::read(&room)
        .map_err(|_| "Cannot read time records. Check times.jsonl before retrying.")?
        .supplement(&mut records);
    let Some(first) = records.iter().find(|r| kakao::is_native_engine(&r.engine)) else {
        return Ok((report, vec![]));
    };
    // A dump has minute precision. A capture partway through the first
    // minute can still have missed other messages from that minute.
    let first_minute = first.captured_at.as_second().div_euclid(60);
    let plan = poller::filing::filing_plan(
        &output.messages,
        crate::config::MAX_READ_LIMIT as usize,
        &dump.chat,
        slug,
        reference,
        kakao::ENGINE_NATIVE,
        &mut poller::DedupeStore::for_recovery(&dump.chat, origin),
    );
    let mut rows = Vec::new();
    for (raw, mut row) in output.messages.iter().zip(plan) {
        // Offline dumps cannot open the expansion dialog. Retain the
        // preview ID and mark the stored text just like a refused expansion.
        row.envelope.message.text_truncated = raw.long_preview_row.is_some();
        let msg = &row.envelope.message;
        let sent = state::parse_rfc3339(&msg.sent_at)
            .ok_or("Invalid timestamp. Check the date and time in the dump.")?;
        let candidate = !msg.sent_at_estimated
            && !raw.is_photo_only()
            && sent.as_second().div_euclid(60) >= first_minute
            && sent < *mark;
        report.candidates += usize::from(candidate);
        rows.push(Row::new(
            row,
            sent,
            raw.long_preview_row.is_some(),
            raw.is_photo_only(),
            candidate,
        ));
    }
    match_messages(&mut rows, &records, &mut report, Mode::Recovery);
    let mut missing = Vec::new();
    for row in rows
        .into_iter()
        .filter(|row| row.candidate && row.matched.is_none())
    {
        let msg = &row.envelope.message;
        if records.iter().any(|r| r.id == msg.id)
            || poller::envelope_path(bus, &row.envelope)
                .try_exists()
                .map_err(|e| format!("Cannot check the existing bus envelope ({e}). Check bus access and available space."))?
        {
            continue;
        }
        let date = msg.sent_at[..10].to_owned();
        if report.first.as_ref().is_none_or(|d| date < *d) {
            report.first = Some(date.clone());
        }
        if report.last.as_ref().is_none_or(|d| date > *d) {
            report.last = Some(date);
        }
        missing.push(row.envelope);
    }
    report.missing = missing.len();
    Ok((report, missing))
}

/// Plan every room before publishing anything. Read only the marks so
/// malformed state cannot cause the daemon's normal recovery log writes.
pub fn run(
    dumps: &Path,
    bus: &Path,
    state: &Path,
    apply: bool,
    reference: &jiff::ZonedDateTime,
) -> Result<Vec<(String, Report)>, String> {
    let marks: Marks = load_json(&state.join("dedupe.json"), "dedupe.json")?;
    let registry: rooms::RoomsFile = load_json(&bus.join("rooms/rooms.json"), "room registry")?;
    if bus.join("messages").is_symlink() {
        return Err("Messages directory is a symlink. Check the bus root.".into());
    }
    let mut seen = HashSet::new();
    let mut plans = Vec::new();
    for entry in entries(dumps, "--dumps directory")? {
        if entry.path().extension().is_none_or(|e| e != "json") {
            continue;
        }
        if !entry
            .file_type()
            .map_err(|e| format!("Cannot inspect a dump ({e}). Check --dumps read access."))?
            .is_file()
        {
            return Err("Non-file dump. Supply regular JSON files under --dumps.".into());
        }
        let dump: native::ReadDump = load_json(&entry.path(), "driver dump")?;
        if apply && (dump.ready == Some(false) || native::is_stale_dump(&dump)) {
            return Err("Incomplete transcript. Supply a complete driver dump.".into());
        }
        if !seen.insert(dump.chat.clone()) {
            if apply {
                return Err("Duplicate room. Keep one dump per room in --dumps.".into());
            }
            continue;
        }
        let mut matching = registry.rooms.iter().filter(|r| r.name == dump.chat);
        let room = matching
            .next()
            .ok_or("Unknown room. Check the dumps against the bus registry.")?;
        if matching.next().is_some()
            || room.ambiguous
            || !rooms::valid_slug(&room.slug)
            || registry
                .rooms
                .iter()
                .filter(|r| r.slug == room.slug)
                .count()
                != 1
        {
            return Err(
                "Ambiguous room or invalid slug. Check the registry for duplicate names or slugs."
                    .into(),
            );
        }
        let mark = marks.high_water.get(&dump.chat).map(|mark| &mark.0);
        let origin = marks.origins.get(&dump.chat).map(String::as_str);
        let (report, missing) = plan_room_at(dump, &room.slug, bus, mark, origin, reference)
            .map_err(|e| format!("Room {}. {e}", room.slug))?;
        plans.push((room.slug.clone(), report, missing));
    }
    publish_plans(bus, plans, apply)
}

type RoomPlan = (String, Report, Vec<Envelope>);

fn publish_plans(
    bus: &Path,
    plans: Vec<RoomPlan>,
    apply: bool,
) -> Result<Vec<(String, Report)>, String> {
    let mut reports: Vec<(String, Report)> = Vec::new();
    for (slug, mut report, missing) in plans {
        if apply {
            for envelope in missing {
                match publish(bus, &envelope) {
                    Ok(written) => report.written += usize::from(written),
                    Err(error) => {
                        let total =
                            report.written + reports.iter().map(|(_, r)| r.written).sum::<usize>();
                        let mut details = format!(
                            "Apply stopped at {slug}. {error} Already published {total}. Rerun the preview without --apply before continuing."
                        );
                        reports.push((slug, report));
                        for (room, r) in reports {
                            details.push_str(&format!(
                                "\n{room} missing={} written={}",
                                r.missing, r.written
                            ));
                        }
                        return Err(details);
                    }
                }
            }
        }
        reports.push((slug, report));
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference() -> jiff::ZonedDateTime {
        stamp("2026-09-13T12:00:00+09:00").to_zoned_datetime(state::kst())
    }

    fn plan_room(
        dump: native::ReadDump,
        slug: &str,
        bus: &Path,
        mark: Option<&Timestamp>,
        origin: Option<&str>,
    ) -> Result<(Report, Vec<Envelope>), String> {
        plan_room_at(dump, slug, bus, mark, origin, &reference())
    }

    fn sample() -> native::ReadDump {
        native::parse_dump(include_str!("../tests/fixtures/button-separator.json")).unwrap()
    }

    fn stamp(s: &str) -> Timestamp {
        state::parse_rfc3339(s).unwrap()
    }

    fn seed(dir: &Path) -> Envelope {
        let dump = sample();
        let mut old = kakao::build_envelope(
            &dump.chat,
            "sample",
            &kakao::RawMessage {
                author: "Seed".into(),
                body: "Seed".into(),
                date: Some("2026-09-09".into()),
                time_raw: "10:00".into(),
                ..Default::default()
            },
            &reference(),
            1,
            kakao::ENGINE_NATIVE,
        );
        old.message.captured_at = "2026-09-10T17:00:00+09:00".into();
        poller::write_envelope(dir, &old).unwrap();
        old
    }

    #[test]
    fn repeated_text_is_indexed_on_both_sides_of_a_large_import() {
        let dir = tempfile::tempdir().unwrap();
        let sample = seed(dir.path());
        let first = stamp("2026-09-01T00:00:00+09:00");
        let mut history = Vec::new();
        let mut rows = Vec::new();
        for n in 0..35_000_i64 {
            let sent = first + jiff::SignedDuration::from_secs(n * 60);
            let mut old: Record =
                serde_json::from_value(serde_json::to_value(&sample.message).unwrap()).unwrap();
            old.id = format!("old-{n}");
            old.sent_at = sent;
            history.push(old);
            let mut envelope = sample.clone();
            envelope.message.id = format!("new-{n}");
            rows.push(Row {
                envelope,
                sent,
                previous: None,
                sender: "Seed".into(),
                text: "Seed".into(),
                first: true,
                photo: false,
                preview: false,
                export_preview: None,
                candidate: true,
                matched: None,
            });
        }
        rows.reverse();
        let mut report = Report::default();
        let unused = match_messages(&mut rows, &history, &mut report, Mode::Import);
        assert_eq!(report.matched[0], history.len());
        assert!(unused.is_empty());
        for (i, row) in rows.iter().rev().enumerate() {
            assert_eq!(row.matched, Some(i));
        }
    }

    #[test]
    fn pipe_recovery_preserves_the_original_and_uses_live_ids() {
        let dir = tempfile::tempdir().unwrap();
        let bus = dir.path();
        seed(bus);
        let mut dump = sample();
        dump.rows[3].items[0].value = Some("A".into());
        dump.rows[3].items[1].value = Some("B|C".into());
        let raw = native::extract_messages(&dump, 30).messages[2].clone();
        let live = kakao::build_envelope(
            &dump.chat,
            "sample",
            &raw,
            &reference(),
            1,
            kakao::ENGINE_NATIVE,
        );
        let mut old = live.clone();
        old.message.sender = "A|B".into();
        old.message.text = "C".into();
        old.message.id =
            "sha256:aa7da0d85e22512805b4f344fb9b8fb42294a7590bce049e8d06271686850ae3".into();
        let path = poller::write_envelope(bus, &old).unwrap();
        let original = fs::read(&path).unwrap();
        let mark = stamp("2026-09-12T00:00:00+09:00");
        let (_, missing) = plan_room(dump.clone(), "sample", bus, Some(&mark), None).unwrap();
        assert_eq!(missing.len(), 2);
        assert_eq!(missing[0].message.id, live.message.id);
        for envelope in &missing {
            assert!(publish(bus, envelope).unwrap());
        }
        assert!(plan_room(dump.clone(), "sample", bus, Some(&mark), None)
            .unwrap()
            .1
            .is_empty());
        dump.rows[3].items[0].value = Some("A|B".into());
        dump.rows[3].items[1].value = Some("C".into());
        assert!(plan_room(dump, "sample", bus, Some(&mark), None)
            .unwrap()
            .1
            .is_empty());
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn matching_consumes_each_envelope_once_in_pass_order() {
        let dir = tempfile::tempdir().unwrap();
        let base = seed(dir.path());
        let mut dump = sample();
        let raw = native::extract_messages(&dump, 30).messages[2].clone();
        let mark = stamp("2026-09-12T00:00:00+09:00");
        // Keep two identical post-separator bubbles at the same minute.
        dump.rows[4].items[1].value = Some(raw.body.clone());
        for n in [1, 2] {
            let saved = kakao::build_envelope(
                &dump.chat,
                "sample",
                &raw,
                &reference(),
                n,
                kakao::ENGINE_NATIVE,
            );
            let path = poller::write_envelope(dir.path(), &saved).unwrap();
            let (r, missing) =
                plan_room(dump.clone(), "sample", dir.path(), Some(&mark), None).unwrap();
            assert_eq!((r.read, r.candidates, r.missing), (4, 2, 1));
            assert_ne!(missing[0].message.id, saved.message.id);
            fs::remove_file(path).unwrap();
        }
        for (wrong_sender, early, pass) in [
            (false, false, Some(1)),
            (true, false, Some(2)),
            (false, true, None),
        ] {
            let mut old = base.clone();
            old.message.id = "sha256:aaaaaaaa".into();
            if !wrong_sender {
                old.message.sender = raw.author.clone();
            }
            old.message.text = raw.body.clone();
            if !early {
                old.message.captured_at = "2026-09-11T10:00:00+09:00".into();
            }
            let path = poller::write_envelope(dir.path(), &old).unwrap();
            let (r, _) = plan_room(dump.clone(), "sample", dir.path(), Some(&mark), None).unwrap();
            assert_eq!(r.missing, if pass.is_some() { 1 } else { 2 });
            if let Some(i) = pass {
                assert_eq!(r.matched[i], 1);
            }
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn incomplete_edit_evidence_protects_the_whole_minute() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = seed(dir.path());
        let mut dump = sample();
        old.message.sender = native::extract_messages(&dump, 30).messages[2]
            .author
            .clone();
        old.message.sent_at = "2026-09-11T09:25:00+09:00".into();
        old.message.captured_at = "2026-09-11T10:00:00+09:00".into();
        old.message.id = "sha256:bbbbbbbb".into();
        poller::write_envelope(dir.path(), &old).unwrap();
        let mark = stamp("2026-09-12T00:00:00+09:00");
        let check = |dump| {
            plan_room(dump, "sample", dir.path(), Some(&mark), None)
                .unwrap()
                .0
        };
        let r = check(dump.clone());
        assert_eq!((r.ambiguous, r.missing, r.matched[3]), (2, 0, 0));
        dump.rows[3].items[1] = native::DumpItem {
            role: "AXImage".into(),
            frame: Some(native::Frame {
                x: 80.,
                y: 440.,
                w: 150.,
                h: 150.,
            }),
            ..Default::default()
        };
        let r = check(dump);
        assert_eq!(
            (r.photos, r.ambiguous, r.missing, r.matched[3]),
            (1, 0, 0, 1)
        );
    }

    #[test]
    fn only_marked_previews_match_expansions_even_after_a_photo() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = seed(dir.path());
        let mut dump = sample();
        dump.rows[3].items[1] = native::DumpItem {
            role: "AXImage".into(),
            frame: Some(native::Frame {
                x: 80.,
                y: 440.,
                w: 150.,
                h: 150.,
            }),
            ..Default::default()
        };
        dump.rows[4].items[1].value = Some("Chapter…".into());
        dump.rows[4].items.push(native::DumpItem {
            role: "AXButton".into(),
            frame: Some(native::Frame {
                x: 83.,
                y: -373.,
                w: 205.,
                h: 35.,
            }),
            ..Default::default()
        });
        let messages = native::extract_messages(&dump, 30).messages;
        assert!(messages[3].long_preview_row.is_some());
        assert_eq!(messages[2].author, messages[3].author);
        old.message.sender = messages[3].author.clone();
        old.message.text = "Chapter one".into();
        old.message.sent_at = "2026-09-11T09:25:00+09:00".into();
        old.message.captured_at = "2026-09-11T10:00:00+09:00".into();
        old.message.id = "sha256:bbbbbbbb".into();
        let mark = stamp("2026-09-12T00:00:00+09:00");
        let check = |dump| {
            plan_room(dump, "sample", dir.path(), Some(&mark), None)
                .unwrap()
                .0
        };
        let (_, missing) =
            plan_room(dump.clone(), "sample", dir.path(), Some(&mark), None).unwrap();
        assert_eq!(missing.len(), 1);
        let preview = &missing[0];
        assert!(publish(dir.path(), preview).unwrap());
        let dest = poller::envelope_path(dir.path(), preview);
        let stored: serde_json::Value = serde_json::from_slice(&fs::read(&dest).unwrap()).unwrap();
        assert_eq!(stored["message"]["text_truncated"], true);
        assert_eq!(stored["message"]["text"], messages[3].body);
        assert_eq!(check(dump.clone()).missing, 0);
        fs::remove_file(dest).unwrap();
        for pass in 0..3 {
            if pass == 1 {
                old.message.sent_at = "2026-09-10T09:25:00+09:00".into();
            }
            if pass == 2 {
                old.message.sender = "Other".into();
            }
            let path = poller::write_envelope(dir.path(), &old).unwrap();
            let r = check(dump.clone());
            assert_eq!((r.photos, r.matched[pass], r.missing), (1, 1, 0));
            if pass != 2 {
                fs::remove_file(path).unwrap();
            }
        }
        let mut repeated = dump.clone();
        repeated.rows.push(dump.rows[4].clone());
        let r = check(repeated);
        assert_eq!((r.ambiguous, r.missing), (1, 0));
        dump.rows[4].items[1].value = Some("Chapter".into());
        assert_eq!(check(dump).missing, 1);
    }

    #[test]
    fn first_capture_minute_is_recovered_once() {
        let dir = tempfile::tempdir().unwrap();
        let bus = dir.path();
        let mut dump = sample();
        // Two earlier bubbles at 09:59, then two at 10:00. Only the first
        // 10:00 bubble was stored when collection began at 10:00:30.
        dump.rows[1].items[0].help = Some("9/11/26".into());
        dump.rows[1].items[0].value = Some("9:59 AM".into());
        dump.rows[4].items[0].value = Some("10:00 AM".into());
        let read = native::extract_messages(&dump, 30);
        let mut stored = kakao::build_envelope(
            &dump.chat,
            "sample",
            &read.messages[2],
            &reference(),
            1,
            kakao::ENGINE_NATIVE,
        );
        stored.message.captured_at = "2026-09-11T10:00:30+09:00".into();
        let path = poller::write_envelope(bus, &stored).unwrap();
        let before = fs::read(&path).unwrap();

        let mark = stamp("2026-09-11T10:00:45+09:00");
        let recover = |apply| {
            let (report, missing) =
                plan_room(dump.clone(), "sample", bus, Some(&mark), None).unwrap();
            publish_plans(bus, vec![("sample".into(), report, missing)], apply)
                .unwrap()
                .remove(0)
                .1
        };
        let preview = recover(false);
        assert_eq!(
            (preview.candidates, preview.missing, preview.written),
            (2, 1, 0)
        );
        assert_eq!(recover(true).written, 1);
        assert_eq!(recover(true).written, 0);
        let records = history(&bus.join("messages/sample")).unwrap();
        assert_eq!(records.len(), 2);
        assert!(records.iter().any(|r| r.text == read.messages[3].body));
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn exclusions_and_non_candidate_matches() {
        let dir = tempfile::tempdir().unwrap();
        let mark = stamp("2026-09-11T09:25:00+09:00");
        let check = |dump, mark| plan_room(dump, "sample", dir.path(), mark, None).unwrap().0;
        assert_eq!(check(sample(), Some(&mark)).missing, 0);
        seed(dir.path());
        assert_eq!(check(sample(), None).missing, 0);
        assert_eq!(check(sample(), Some(&mark)).candidates, 0);
        let later = stamp("2026-09-12T00:00:00+09:00");
        let mut dump = sample();
        dump.rows[4].items[0].help = None;
        assert_eq!(check(dump, Some(&later)).missing, 0);
        let mut dump = sample();
        dump.rows[3].items[1] = native::DumpItem {
            role: "AXImage".into(),
            frame: Some(native::Frame {
                x: 80.,
                y: 440.,
                w: 150.,
                h: 150.,
            }),
            ..Default::default()
        };
        let r = check(dump, Some(&later));
        assert_eq!((r.photos, r.candidates, r.missing), (1, 1, 1));
        let mut dump = sample();
        dump.rows[3].items[1].value = dump.rows[0].items[1].value.clone();
        let first = &native::extract_messages(&dump, 30).messages[0];
        let old = kakao::build_envelope(
            &dump.chat,
            "sample",
            first,
            &reference(),
            1,
            kakao::ENGINE_NATIVE,
        );
        poller::write_envelope(dir.path(), &old).unwrap();
        let r = check(dump, Some(&later));
        assert_eq!((r.matched[0], r.missing), (1, 2));
    }

    #[test]
    fn a_centred_notice_is_counted_but_never_recovered() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path());
        let mut dump = sample();
        let mut notice = dump.rows[3].clone();
        notice.items.remove(0);
        let frame = notice.items[0].frame.as_mut().unwrap();
        frame.x = 303.;
        frame.w = 200.;
        frame.h = 15.;
        dump.rows.insert(4, notice);
        let mark = stamp("2026-09-12T00:00:00+09:00");
        let (r, _) = plan_room(dump, "sample", dir.path(), Some(&mark), None).unwrap();
        assert_eq!((r.notices, r.read, r.missing), (1, 4, 2));
    }

    #[test]
    fn recovery_accepts_ten_digit_fractions_in_records_and_marks() {
        let raw = "2026-09-11T09:25:00.1234567899+09:00";
        let expected = stamp("2026-09-11T09:25:00.123456789+09:00");
        let record: Record = serde_json::from_value(serde_json::json!({
            "id": "sample", "sender": "A", "text": "B",
            "sent_at": raw, "captured_at": raw
        }))
        .unwrap();
        assert_eq!((record.sent_at, record.captured_at), (expected, expected));
        let marks: Marks = serde_json::from_value(serde_json::json!({
            "high_water": { "Orchard": raw }
        }))
        .unwrap();
        assert_eq!(marks.high_water["Orchard"].0, expected);
    }

    #[test]
    fn recovery_input_errors_name_the_source_without_quoting_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dedupe.json");
        fs::write(&path, r#"{"high_water":{"Private":"Sensitive"}}"#).unwrap();
        let error = run(dir.path(), dir.path(), dir.path(), false, &reference())
            .err()
            .unwrap();
        assert!(
            error.contains("dedupe.json") && error.contains("line") && error.contains("column")
        );
        assert!(!error.contains("Private") && !error.contains("Sensitive"));
    }

    #[test]
    fn partial_apply_reports_progress_and_a_safe_next_step() {
        let dir = tempfile::tempdir().unwrap();
        let bus = tempfile::tempdir().unwrap();
        let first = seed(dir.path());
        let mut second = first.clone();
        second.message.room_slug = "blocked".into();
        fs::create_dir_all(bus.path().join("messages")).unwrap();
        fs::write(bus.path().join("messages/blocked"), "").unwrap();
        let plans = vec![
            (
                "sample".into(),
                Report {
                    missing: 1,
                    ..Default::default()
                },
                vec![first],
            ),
            (
                "blocked".into(),
                Report {
                    missing: 1,
                    ..Default::default()
                },
                vec![second],
            ),
        ];
        let error = publish_plans(bus.path(), plans, true).err().unwrap();
        assert!(error.contains("Already published 1") && error.contains("without --apply"));
        assert!(
            error.contains("sample missing=1 written=1")
                && error.contains("blocked missing=1 written=0")
        );
        assert!(error.contains("os error"));
        assert!(!error.contains("Seed") && !error.contains(bus.path().to_str().unwrap()));
    }

    #[test]
    fn publication_never_replaces_an_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = seed(dir.path());
        let path = poller::envelope_path(dir.path(), &e);
        let before = fs::read(&path).unwrap();
        e.message.text.clear();
        assert!(!publish(dir.path(), &e).unwrap());
        assert_eq!(fs::read(path).unwrap(), before);
    }
}
