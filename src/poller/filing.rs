//! Decide what to file in transcript order.
use super::{occurrence_counts, read_window, DedupeStore, RawMessage};
use crate::import_export::Times;
use crate::kakao;
use crate::state::time_order;
use jiff::ZonedDateTime;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufReader};
use std::path::Path;

pub(crate) struct FilingRow {
    pub envelope: kakao::Envelope,
    pub(crate) previous: Option<PreviousPipe>,
    pub(crate) first_occurrence: bool,
    preview: bool,
    clockless_day: Option<String>,
    legacy: String,
    // A dated occurrence of this same message can disambiguate a legacy hit.
    legacy_hit: bool,
    in_window: bool,
    anchored: bool,
    key: String,
    mark: Option<String>,
}

// The previous format could give several rows the same ID. A ring hit
// alone therefore cannot say which one was published.
pub(crate) struct PreviousPipe {
    dated: String,
    undated: String,
    sender: String,
    text: String,
    pub(crate) preview: bool,
}

pub(crate) fn expanded_prefix(text: &str, preview: bool) -> Option<&str> {
    if !preview {
        return None;
    }
    text.strip_suffix(crate::native::PREVIEW_ELLIPSIS)
        .map(str::trim_end)
        .filter(|s| !s.is_empty())
}

pub(crate) fn matches_text(text: &str, preview: bool, stored: &str) -> bool {
    text == stored || expanded_prefix(text, preview).is_some_and(|p| stored.starts_with(p))
}

impl PreviousPipe {
    pub(crate) fn ids(&self) -> [&str; 2] {
        [&self.dated, &self.undated]
    }

    pub(crate) fn has_id(&self, id: &str) -> bool {
        self.dated == id || self.undated == id
    }

    pub(crate) fn matches_stored(&self, id: &str, sender: &str, text: &str) -> bool {
        if !self.has_id(id) || self.sender != kakao::normalize_hash_input(sender) {
            return false;
        }
        matches_text(&self.text, self.preview, &kakao::normalize_hash_input(text))
    }
}

// Read the full identity, never just the eight hex digits in the filename.
#[derive(serde::Deserialize)]
struct Capture {
    schema: String,
    message: CapturedMessage,
}

#[derive(serde::Deserialize)]
struct CapturedMessage {
    id: String,
    #[serde(default)]
    room_slug: String,
    sent_at: String,
    #[serde(default)]
    sent_at_estimated: Option<bool>,
    sender: String,
    text: String,
}

pub(super) struct Published {
    pub(super) id: String,
    pub(super) sent_at: String,
}

fn capture(path: &Path) -> io::Result<CapturedMessage> {
    let file = crate::atomic_file::open_regular(path)?;
    // A parser diagnostic can quote private data from a corrupt envelope.
    let saved: Capture = serde_json::from_reader(BufReader::new(file))
        .map_err(|_| io::Error::other("invalid stored message"))?;
    if saved.schema != kakao::ENVELOPE_SCHEMA {
        return Err(io::Error::other("unexpected message schema"));
    }
    if crate::state::parse_rfc3339(&saved.message.sent_at).is_none() {
        return Err(io::Error::other("invalid stored timestamp"));
    }
    Ok(saved.message)
}

/// A separator tells us where to look, but cannot supply an identity.
/// Each known ID can stand in for just one row in this read. The caller
/// must not restore the row's undated key or advance the mark for it.
pub(super) fn published_without_clock(
    root: &Path,
    slug: &str,
    plan: &[FilingRow],
    store: &DedupeStore,
    zone: &jiff::tz::TimeZone,
    times: &io::Result<Times>,
) -> io::Result<HashMap<usize, Published>> {
    let mut wanted: HashMap<(&str, String), Vec<usize>> = HashMap::new();
    for (i, row) in plan.iter().enumerate() {
        if let Some(day) = row.clockless_day.as_deref() {
            let sender = kakao::normalize_hash_input(&row.envelope.message.sender);
            wanted.entry((day, sender)).or_default().push(i);
        }
    }
    // Only an unseen row eligible for filing triggers a lookup. Keep
    // earlier rows in transcript order: a remembered row or one above
    // the window can already account for the only stored copy.
    wanted.retain(|_, rows| rows.iter().any(|&i| plan[i].unseen_estimate(store)));
    let mut found = HashMap::new();
    if wanted.is_empty() {
        return Ok(found);
    }

    // Folders follow the original sent_at. A corrected estimate can be
    // anywhere in the room, so look up only corrections for these days.
    let days: HashSet<_> = wanted.keys().map(|(day, _)| *day).collect();
    let times = times
        .as_ref()
        .map_err(|err| io::Error::other(err.to_string()))?;
    let corrected: HashMap<_, _> = times
        .by_id
        .iter()
        .filter_map(|(id, time)| {
            let sent = crate::state::fmt_time(&time.to_zoned_datetime(zone.clone()));
            days.contains(&sent[..10]).then_some((id.as_str(), sent))
        })
        .collect();
    let mut candidates = Vec::new();
    visit_captures(root, slug, corrected.keys().copied(), &days, |saved| {
        if saved.room_slug != slug || saved.id.is_empty() {
            return false;
        }
        let sent_at = match saved.sent_at_estimated {
            Some(false) => &saved.sent_at,
            Some(true) => match corrected.get(saved.id.as_str()) {
                Some(time) => time,
                None => return false,
            },
            None => return false,
        };
        let key = (&sent_at[..10], kakao::normalize_hash_input(&saved.sender));
        if let Some(rows) = wanted.get(&key) {
            let matches: Vec<_> = rows
                .iter()
                .copied()
                .filter(|&i| {
                    let row = &plan[i];
                    matches_text(&row.envelope.message.text, row.preview, &saved.text)
                })
                .collect();
            if !matches.is_empty()
                && !plan
                    .iter()
                    .any(|row| row.claims_timed_copy(&saved, sent_at))
            {
                candidates.push((sent_at.clone(), saved.id, matches));
            }
        }
        false
    })?;
    // Directory iteration has no stable order. Pair repeated occurrences
    // in time order, even if the same envelope appears twice on disk.
    candidates.sort_unstable();
    let mut used = HashSet::new();
    for (sent_at, id, matches) in candidates {
        if used.insert(id.clone()) {
            if let Some(i) = matches.into_iter().find(|i| !found.contains_key(i)) {
                found.insert(i, Published { id, sent_at });
            }
        }
    }
    Ok(found)
}

/// An estimate's date (and sometimes its clock time) may change on a
/// subsequent read. Search the room once, only for estimates missing from
/// the ring, and decode only files whose short hash could match this read.
pub(super) fn published_estimates(
    root: &Path,
    slug: &str,
    plan: &[FilingRow],
    store: &DedupeStore,
    matched: &HashMap<usize, Published>,
) -> io::Result<HashMap<String, Published>> {
    let mut found = HashMap::new();
    // Index both spellings, but count each requested message only once.
    let mut wanted: HashMap<&str, Vec<&FilingRow>> = HashMap::new();
    let mut requested = 0;
    for (i, row) in plan.iter().enumerate() {
        let msg = &row.envelope.message;
        if !matched.contains_key(&i) && row.unseen_estimate(store) {
            requested += 1;
            wanted.entry(&msg.id).or_default().push(row);
            if let Some(old) = &row.previous {
                wanted.entry(&old.undated).or_default().push(row);
            }
        }
    }
    if !wanted.is_empty() {
        visit_captures(root, slug, wanted.keys().copied(), &HashSet::new(), |msg| {
            if let Some(rows) = wanted.get(msg.id.as_str()) {
                for row in rows {
                    let id = &row.envelope.message.id;
                    if *id == msg.id
                        || row
                            .previous
                            .as_ref()
                            .is_some_and(|old| old.matches_stored(&msg.id, &msg.sender, &msg.text))
                    {
                        found.insert(
                            id.clone(),
                            Published {
                                id: msg.id.clone(),
                                sent_at: msg.sent_at.clone(),
                            },
                        );
                    }
                }
            }
            found.len() == requested
        })?;
    }
    Ok(found)
}

pub(super) fn time_records(root: &Path, slug: &str) -> io::Result<Times> {
    let room = root.join("messages").join(slug);
    if root.join("messages").is_symlink() || room.is_symlink() {
        return Err(io::Error::other("unexpected link to message history"));
    }
    match Times::read(&room) {
        // As in at_path, a non-directory parent cannot contain a time
        // record. Let the writer diagnose the blocked destination.
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(Times::default()),
        result => result,
    }
}

/// Time records and their original envelopes are the durable evidence.
/// A lost ring save can be replayed without another import. A supplement
/// is issued only for a unique occurrence, so it can never cover #2.
pub(super) fn published_times(
    root: &Path,
    slug: &str,
    plan: &[FilingRow],
    times: io::Result<Times>,
) -> io::Result<HashMap<String, Published>> {
    let mut found = HashMap::new();
    let times = times?;
    if times.by_id.is_empty() {
        return Ok(found);
    }
    let mut dated = HashMap::new();
    for row in plan {
        let msg = &row.envelope.message;
        if row.first_occurrence
            && !msg.sent_at_estimated
            && !row.anchored
            && msg.attachments.is_empty()
        {
            if let Some(sent) = crate::state::parse_rfc3339(&msg.sent_at) {
                dated
                    .entry(sent.as_second().div_euclid(60))
                    .or_insert_with(Vec::new)
                    .push((
                        row,
                        kakao::normalize_hash_input(&msg.sender),
                        kakao::normalize_hash_input(&msg.text),
                    ));
            }
        }
    }
    let wanted: HashMap<_, _> = times
        .by_id
        .iter()
        .filter_map(|(id, sent)| {
            dated
                .get(&sent.as_second().div_euclid(60))
                .map(|rows| (id.as_str(), rows))
        })
        .collect();
    if !wanted.is_empty() {
        let mut claimed = HashSet::new();
        let ids = wanted.keys().copied();
        visit_captures(root, slug, ids, &HashSet::new(), |saved| {
            if saved.sent_at_estimated == Some(false) {
                return false;
            }
            if let Some(&rows) = wanted.get(saved.id.as_str()) {
                let sender = kakao::normalize_hash_input(&saved.sender);
                let text = kakao::normalize_hash_input(&saved.text);
                let matching: Vec<_> = rows
                    .iter()
                    .filter(|(row, author, body)| {
                        *author == sender && matches_text(body, row.preview, &text)
                    })
                    .map(|(row, _, _)| &row.envelope.message)
                    .collect();
                // Require a unique match in both directions. Another saved
                // expansion can share the prefix of a previously matched row.
                for msg in &matching {
                    if claimed.insert(&msg.id) && matching.len() == 1 {
                        found.insert(
                            msg.id.clone(),
                            Published {
                                id: saved.id.clone(),
                                sent_at: msg.sent_at.clone(),
                            },
                        );
                    } else {
                        found.remove(&msg.id);
                    }
                }
            }
            false
        })?;
    }
    Ok(found)
}

fn visit_captures<'a>(
    root: &Path,
    slug: &str,
    ids: impl Iterator<Item = &'a str>,
    whole_days: &HashSet<&str>,
    mut done: impl FnMut(CapturedMessage) -> bool,
) -> io::Result<()> {
    let prefixes: HashSet<_> = ids.map(kakao::id_prefix).collect();
    let room = root.join("messages").join(slug);
    if room.is_symlink() || root.join("messages").is_symlink() {
        return Err(io::Error::other("unexpected link to message history"));
    }
    let days = match fs::read_dir(room) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    for day in days {
        let day = day?;
        let kind = day.file_type()?;
        if kind.is_symlink() {
            return Err(io::Error::other("unexpected link in message history"));
        }
        let whole_day = day
            .file_name()
            .to_str()
            .is_some_and(|name| whole_days.contains(name));
        if !kind.is_dir() || (!whole_day && prefixes.is_empty()) {
            continue;
        }
        for file in fs::read_dir(day.path())? {
            let file = file?;
            let name = file.file_name();
            let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            if !whole_day
                && !stem
                    .rsplit_once('-')
                    .is_some_and(|(_, short)| prefixes.contains(short))
            {
                continue;
            }
            if done(capture(&file.path())?) {
                return Ok(());
            }
        }
    }
    Ok(())
}

impl FilingRow {
    // A dated row in this read has first claim, including a row that the
    // ring already anchored. A correction keeps the original estimate's ID.
    fn claims_timed_copy(&self, saved: &CapturedMessage, sent_at: &str) -> bool {
        let msg = &self.envelope.message;
        if msg.sent_at_estimated {
            return false;
        }
        if msg.id == saved.id
            || self.previous.as_ref().is_some_and(|old| {
                old.dated == saved.id && old.matches_stored(&saved.id, &saved.sender, &saved.text)
            })
        {
            return true;
        }
        saved.sent_at_estimated == Some(true)
            && self.first_occurrence
            && msg.sent_at[..16] == sent_at[..16]
            && msg.sent_at[19..] == sent_at[19..]
            && kakao::normalize_hash_input(&msg.sender)
                == kakao::normalize_hash_input(&saved.sender)
            && matches_text(
                &kakao::normalize_hash_input(&msg.text),
                self.preview,
                &kakao::normalize_hash_input(&saved.text),
            )
    }

    fn unseen_estimate(&self, store: &DedupeStore) -> bool {
        let msg = &self.envelope.message;
        msg.sent_at_estimated
            && self.in_window
            && !self.anchored
            && !store.seen(&msg.chat, &self.legacy)
    }

    pub(super) fn published_at(
        &mut self,
        root: &Path,
        history: &io::Result<HashMap<String, Published>>,
    ) -> io::Result<Option<String>> {
        let msg = &self.envelope.message;
        let found = history
            .as_ref()
            .map_err(|err| io::Error::other(err.to_string()))?;
        if let Some(saved) = found.get(&msg.id) {
            self.envelope.message.id.clone_from(&saved.id);
            return Ok(Some(saved.sent_at.clone()));
        }
        match self.at_path(root, &msg.id)? {
            Some(saved) if saved.id == msg.id => Ok(Some(saved.sent_at)),
            Some(_) => Err(io::Error::other("another message occupies the same path")),
            None => self.previous_at(root),
        }
    }

    fn at_path(&self, root: &Path, id: &str) -> io::Result<Option<CapturedMessage>> {
        let path = super::envelope_path_for_id(root, &self.envelope, id);
        if path
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != root)
            .any(Path::is_symlink)
        {
            return Err(io::Error::other("unexpected link to message history"));
        }
        match capture(&path) {
            // A non-directory parent cannot contain the destination either.
            // Let the write report that failure and set the normal retry point.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
            Ok(saved) => Ok(Some(saved)),
        }
    }

    fn previous_at(&mut self, root: &Path) -> io::Result<Option<String>> {
        let Some(old) = &self.previous else {
            return Ok(None);
        };
        for id in [&old.dated, &old.undated] {
            let Some(saved) = self.at_path(root, id)? else {
                continue;
            };
            if saved.id == *id && old.matches_stored(&saved.id, &saved.sender, &saved.text) {
                // Attachments must point at the ID actually on disk.
                let sent_at = saved.sent_at;
                self.envelope.message.id = saved.id;
                return Ok(Some(sent_at));
            }
        }
        Ok(None)
    }

    pub fn find_existing(&mut self, root: &Path) -> bool {
        for id in [
            self.envelope.message.id.clone(),
            format!("sha256:{}", self.legacy),
        ] {
            if self
                .at_path(root, &id)
                .is_ok_and(|saved| saved.is_some_and(|m| m.id == id))
            {
                self.envelope.message.id = id;
                return true;
            }
        }
        self.previous_at(root).ok().flatten().is_some()
    }

    pub fn failed(&self, store: &mut DedupeStore, room: &str) {
        let msg = &self.envelope.message;
        if !msg.sent_at_estimated {
            store.resume.insert(
                room.to_owned(),
                super::Resume {
                    key: self.key.clone(),
                    sent_at: msg.sent_at.clone(),
                    mark: self.mark.clone().unwrap_or_default(),
                },
            );
        }
    }

    // The caller updates high_water only after the batch, even if a write fails.
    pub fn should_write(&self, store: &mut DedupeStore, room: &str) -> bool {
        if self.anchored {
            return false;
        }
        let msg = &self.envelope.message;
        if let Some(mark) = self.mark.as_ref().filter(|_| !msg.sent_at_estimated) {
            let order = time_order(&msg.sent_at, mark);
            return order.is_gt()
                || (order.is_eq() && !store.seen(room, &self.key) && !self.legacy_hit);
        }
        if !self.in_window || store.seen(room, &self.legacy) {
            return false;
        }
        if self
            .mark
            .as_ref()
            .is_some_and(|mark| time_order(&msg.sent_at, mark).is_lt())
        {
            store.record(room, &self.legacy);
            return false;
        }
        true
    }

    pub fn record(&self, store: &mut DedupeStore, room: &str) {
        store.record(room, &self.legacy);
        if !self.envelope.message.sent_at_estimated {
            store.record(room, &self.key);
        }
    }
}

pub(crate) fn filing_plan(
    messages: &[RawMessage],
    limit: usize,
    room: &str,
    slug: &str,
    reference: &ZonedDateTime,
    engine: &str,
    store: &mut DedupeStore,
) -> Vec<FilingRow> {
    // No usable transcript means no attempt to resume.
    if messages.is_empty() {
        return Vec::new();
    }
    let origin = store.origins.get(room).map_or(room, String::as_str);
    let window = read_window(messages, limit);
    let first = messages.len() - window.len();
    let mut counts = HashMap::new();
    let mut rows = Vec::with_capacity(messages.len());
    let mut previous = None;
    let legacy_counts = std::iter::repeat_n(1, first).chain(occurrence_counts(window));
    for (raw, occurrence) in messages.iter().zip(legacy_counts) {
        let mut envelope = kakao::build_envelope(room, slug, raw, reference, occurrence, engine);
        let msg = &mut envelope.message;
        // Use the first occurrence unless transcript order shows that the
        // clock rolled back. The offset never enters a message's identity.
        if let Some(mut sent) = crate::state::parse_rfc3339(&msg.sent_at) {
            if let Some(before) = previous.filter(|before| *before > sent) {
                let zone = reference.time_zone();
                let wall = sent.to_zoned_datetime(zone.clone()).datetime();
                if let Ok(later) = zone.to_ambiguous_timestamp(wall).later() {
                    if before <= later && later <= reference.timestamp() {
                        sent = later;
                        msg.sent_at =
                            crate::state::fmt_time(&later.to_zoned_datetime(zone.clone()));
                    }
                }
            }
            previous = Some(sent);
        }
        let minute = kakao::identity_time_key(raw, Some(&msg.sent_at));
        let sender = kakao::normalize_hash_input(&raw.author);
        let text = kakao::normalize_hash_input(&raw.body);
        let (n, seen_twin) = counts
            .entry((minute.clone(), sender.clone(), text.clone()))
            .or_insert((0u32, false));
        *n += 1;
        // Even an estimated row participates in numbering the whole read
        // and can match the resume point, but never becomes an anchor.
        let dated = kakao::numbered_time(minute, *n);
        let key = kakao::message_hash(origin, &dated, &sender, &text);
        // The short window may give the next twin legacy occurrence 1
        // again. Only a previously filed twin in this read proves that.
        // An unrelated anchor cannot disambiguate a shifted window.
        let known_twin_before = *seen_twin;
        *seen_twin |= !msg.sent_at_estimated && store.seen(room, &key);
        let undated = kakao::numbered_time(kakao::identity_time_key(raw, None), occurrence);
        let legacy = kakao::message_hash(origin, &undated, &sender, &text);
        let previous = kakao::needs_framing(&sender, &text).then(|| {
            let id = |time| {
                format!(
                    "sha256:{}",
                    kakao::legacy_message_hash(origin, time, &sender, &text)
                )
            };
            PreviousPipe {
                dated: id(&dated),
                undated: id(&undated),
                sender,
                text,
                preview: raw.long_preview_row.is_some(),
            }
        });
        let identity = if msg.sent_at_estimated { &legacy } else { &key };
        msg.id = format!("sha256:{identity}");
        rows.push(FilingRow {
            envelope,
            first_occurrence: *n == 1,
            preview: raw.long_preview_row.is_some(),
            clockless_day: if raw.separator_date
                && !raw.body.is_empty()
                && kakao::parse_time_raw(&raw.time_raw).is_none()
            {
                raw.date.clone()
            } else {
                None
            },
            previous,
            key,
            legacy_hit: !known_twin_before && store.seen(room, &legacy),
            legacy,
            in_window: rows.len() >= first,
            anchored: false,
            mark: store.high_water.get(room).cloned(),
        });
    }
    let after_anchor = rows
        .iter()
        .rposition(|r| {
            r.mark.is_some() && !r.envelope.message.sent_at_estimated && store.seen(room, &r.key)
        })
        .map_or(0, |i| i + 1);
    for row in &mut rows[..after_anchor] {
        row.anchored = true;
    }
    // Consume the old point once. Only another dated failure sets a new one.
    if let Some(point) = store.resume.remove(room) {
        let tail = &mut rows[after_anchor..];
        let start = tail
            .iter()
            .position(|r| {
                r.key == point.key
                    || r.previous.as_ref().is_some_and(|old| {
                        old.dated.strip_prefix("sha256:") == Some(point.key.as_str())
                    })
            })
            .or_else(|| {
                let first = &tail.first()?.envelope.message;
                (after_anchor == 0
                    && !first.sent_at_estimated
                    && !time_order(&first.sent_at, &point.sent_at).is_lt())
                .then_some(0)
            });
        if let Some(start) = start {
            for row in &mut tail[start..] {
                row.mark = Some(point.mark.clone());
            }
        }
    }
    rows
}

#[cfg(test)]
mod phase_two_model {
    use super::*;

    #[test]
    fn published_capture_accepts_ten_digit_fractions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.json");
        let mut data = serde_json::json!({
            "schema": kakao::ENVELOPE_SCHEMA,
            "message": {"id": "sample", "sender": "A", "text": "B",
                        "sent_at": "2026-09-11T09:25:00.1234567899+09:00"}
        });
        fs::write(&path, data.to_string()).unwrap();
        assert_eq!(
            capture(&path).unwrap().sent_at,
            "2026-09-11T09:25:00.1234567899+09:00"
        );
        data["message"]["sent_at"] = "2026-09-11T09:25:00.1234567899".into();
        fs::write(&path, data.to_string()).unwrap();
        assert!(capture(&path).is_err());
    }

    fn cycle_with_limit(
        dir: &std::path::Path,
        view: &[RawMessage],
        limit: usize,
        fail: Option<usize>,
    ) -> Vec<usize> {
        let mut store = DedupeStore::load(dir).unwrap();
        let now = "2026-12-02T03:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let plan = filing_plan(view, limit, "0", "0", &now, "native", &mut store);
        let mut written = Vec::new();
        for (i, row) in plan.iter().enumerate() {
            if !row.should_write(&mut store, "0") {
                continue;
            }
            if Some(i) == fail {
                row.failed(&mut store, "0");
                break;
            }
            row.record(&mut store, "0");
            store.rings.get_mut("0").unwrap().truncate(24);
            written.push(i);
        }
        for &i in &written {
            store.observe_high_water("0", &plan[i].envelope.message.sent_at);
        }
        store.save(dir).unwrap();
        written
    }

    fn cycle(dir: &std::path::Path, view: &[RawMessage], fail: Option<usize>) -> Vec<usize> {
        cycle_with_limit(dir, view, 3, fail)
    }

    fn row(minute: u8) -> RawMessage {
        RawMessage {
            date: Some("2026-12-02".into()),
            time_raw: format!("00:{minute:02}"),
            author: "0".into(),
            body: "0".into(),
            ..Default::default()
        }
    }

    #[test]
    fn rename_across_restarts_preserves_retry_and_both_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let now = "2026-12-02T03:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let mut view: Vec<_> = (0..100)
            .map(|i| RawMessage {
                body: i.to_string(),
                ..row(1)
            })
            .collect();
        view[99].date = None;
        let mut written = std::collections::HashSet::new();
        let mut previous = "A";
        for (step, room) in ["A", "B", "B", "C", "C"].into_iter().enumerate() {
            if room != previous {
                let json = crate::poller::renamed_dedupe(dir, previous, room).unwrap();
                std::fs::write(dir.join("dedupe.json"), json).unwrap();
                previous = room;
            }
            if step == 1 || step == 3 {
                view.remove(0);
                view.push(RawMessage {
                    body: format!("extra{step}"),
                    ..row(1)
                });
            }
            let mut store = DedupeStore::load(dir).unwrap();
            if step == 2 {
                assert!(store.resume.contains_key(room));
            }
            let plan = filing_plan(&view, 100, room, "stable", &now, "native", &mut store);
            let mut added = 0;
            for item in &plan {
                if !item.should_write(&mut store, room) {
                    continue;
                }
                if step == 1 {
                    item.failed(&mut store, room);
                    break;
                }
                assert_eq!(item.envelope.message.chat, room);
                assert!(written.insert(item.envelope.message.text.clone()));
                item.record(&mut store, room);
                added += 1;
            }
            assert_eq!(added, [100, 0, 1, 1, 0][step]);
            store.observe_high_water(room, "2026-12-02T00:01:00+09:00");
            store.save(dir).unwrap();
        }
        assert_eq!(written.len(), 102);
    }

    #[test]
    fn equal_new_rows_at_the_mark_above_the_window_are_both_filed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let anchor = RawMessage {
            body: "1".into(),
            ..row(1)
        };
        assert_eq!(cycle(dir, std::slice::from_ref(&anchor), None), [0]);
        let view = [anchor, row(1), row(1), row(2), row(3), row(4)];
        assert_eq!(cycle(dir, &view, None), [1, 2, 3, 4, 5]);
        assert!(cycle(dir, &view, None).is_empty());
    }

    #[test]
    fn retry_at_window_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(cycle(dir, &[row(0)], None), [0]);
        let view = [row(0), row(1), row(1), row(2), row(3)];
        assert_eq!(cycle(dir, &view, Some(2)), [1]);
        assert_eq!(cycle(dir, &view, None), [2, 3, 4]);
        assert!(cycle(dir, &view, None).is_empty());
    }

    #[test]
    fn dated_repeat_at_window_boundary_retries_and_stays_deduped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let first = row(1);
        let repeated = row(1);
        assert_eq!(
            cycle_with_limit(dir, std::slice::from_ref(&first), 1, None),
            [0]
        );
        let view = [first, repeated];
        assert!(cycle_with_limit(dir, &view, 1, Some(1)).is_empty());
        assert_eq!(cycle_with_limit(dir, &view, 1, None), [1]);
        assert!(cycle_with_limit(dir, &view, 1, None).is_empty());
    }

    #[test]
    fn scrolling_past_an_unfiled_twin_does_not_refile_the_other_one() {
        let tmp = tempfile::tempdir().unwrap();
        let first = row(1);
        let middle = RawMessage {
            body: "middle".into(),
            ..row(1)
        };
        let view = [first.clone(), middle.clone(), middle, first];
        // The first twin was above the initial three-row window. After a
        // scroll, the filed twin now has dated occurrence 1 instead of 2.
        assert_eq!(cycle(tmp.path(), &view, None), [1, 2, 3]);
        assert!(cycle(tmp.path(), &view[2..], None).is_empty());
    }

    #[test]
    fn retry_distinct_minutes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(cycle(dir, &[row(0)], None), [0]);
        let view = [row(0), row(1), row(2), row(3), row(4)];
        assert_eq!(cycle(dir, &view, Some(2)), [1]);
        assert_eq!(cycle(dir, &view, None), [2, 3, 4]);
        assert!(cycle(dir, &view, None).is_empty());
    }
    #[test]
    fn lost_night_files_all_45_in_order_and_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(cycle(dir, &[row(0)], None), [0]);
        let view: Vec<_> = (1..=45).map(row).collect();
        assert_eq!(cycle(dir, &view, None), (0..45).collect::<Vec<_>>());
        assert!(cycle(dir, &view, None).is_empty());
    }

    #[test]
    fn same_minute_resume_survives_another_failure_or_scroll() {
        for prior in [false, true] {
            for scroll in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path();
                let view: Vec<_> = (0..3)
                    .map(|i| RawMessage {
                        body: i.to_string(),
                        ..row(1)
                    })
                    .collect();
                if prior {
                    let old: Vec<_> = view[1..]
                        .iter()
                        .cloned()
                        .map(|mut r| {
                            r.date = Some("2026-12-01".into());
                            r
                        })
                        .collect();
                    assert_eq!(cycle(dir, &old, None), [0, 1]);
                }
                assert_eq!(cycle(dir, &view, Some(1)), [0]);
                let tail = if scroll { &view[2..] } else { &view[..] };
                let last = tail.len() - 1;
                let expected = if scroll { vec![] } else { vec![1] };
                assert_eq!(cycle(dir, tail, Some(last)), expected);
                assert_eq!(cycle(dir, tail, None), [last]);
                assert!(cycle(dir, tail, None).is_empty());
                assert!(DedupeStore::load(dir).unwrap().resume.is_empty());
            }
        }
    }

    #[test]
    fn rereading_a_comma_unread_label_files_the_correction_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let dump = crate::native::parse_dump(include_str!(
            "../../fixtures/native/unread-english-labels.json"
        ))
        .unwrap();
        let now = jiff::civil::date(2026, 10, 3)
            .at(16, 0, 0, 0)
            .to_zoned_datetime(crate::state::kst())
            .unwrap();
        let read = crate::native::extract_at(&dump, 30, now.date());
        // End the read at this bubble so there is no later dated anchor.
        let old = RawMessage {
            author: "3:55 PM, Unread 7".into(),
            body: "sample-b".into(),
            time_raw: read.messages[0].time_raw.clone(),
            ..Default::default()
        };
        let file = |raw: &RawMessage| {
            let mut store = DedupeStore::load(dir).unwrap();
            let plan = filing_plan(
                std::slice::from_ref(raw),
                1,
                &read.chat,
                "sample-group",
                &now,
                &read.engine,
                &mut store,
            );
            let row = &plan[0];
            if !row.should_write(&mut store, &read.chat) {
                return None;
            }
            let path = crate::poller::write_envelope(dir, &row.envelope).unwrap();
            row.record(&mut store, &read.chat);
            store.observe_high_water(&read.chat, &row.envelope.message.sent_at);
            store.save(dir).unwrap();
            Some(path)
        };
        let original = file(&old).unwrap();
        let before = fs::read(&original).unwrap();
        let prior = capture(&original).unwrap();
        assert_eq!(prior.sent_at, "2026-10-03T15:50:00+09:00");
        assert_eq!(prior.sent_at_estimated, Some(true));
        let fixed = capture(&file(&read.messages[1]).unwrap()).unwrap();
        assert_ne!(fixed.id, prior.id);
        assert_eq!(fixed.sender, "Sample A");
        assert_eq!(fixed.text, "sample-b");
        assert_eq!(fixed.sent_at, "2026-10-03T15:55:00+09:00");
        assert_eq!(fixed.sent_at_estimated, Some(false));
        assert!(file(&read.messages[1]).is_none());
        assert_eq!(fs::read(original).unwrap(), before);
    }

    #[test]
    fn upgrade_preserves_the_legacy_window_then_files_only_the_new_day() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut view = vec![row(0), row(1), row(1), row(1), row(1)];
        let ring: Vec<_> = ["00:01#3", "00:01#2", "00:01"]
            .into_iter()
            .map(|time| kakao::message_hash("0", time, "0", "0"))
            .collect();
        let prior = serde_json::json!({"rings":{"0":ring},"high_water":{"0":"2026-12-02T00:01:00+09:00"},"retry":{}});
        std::fs::write(dir.join("dedupe.json"), prior.to_string()).unwrap();
        assert!(cycle(dir, &view, None).is_empty());
        view.push(RawMessage {
            date: Some("2026-12-03".into()),
            ..row(1)
        });
        assert_eq!(cycle(dir, &view, None), [5]);
        assert!(cycle(dir, &view, None).is_empty());
    }

    #[test]
    fn failed_estimate_replaces_a_dated_resume_with_no_point() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(cycle(dir, &[row(1)], Some(0)).is_empty());
        assert!(DedupeStore::load(dir).unwrap().resume.contains_key("0"));
        let view = [RawMessage {
            date: None,
            ..row(1)
        }];
        assert!(cycle(dir, &view, Some(0)).is_empty());
        assert!(DedupeStore::load(dir).unwrap().resume.is_empty());
        assert_eq!(cycle(dir, &view, None), [0]);
    }

    #[test]
    fn pipe_previous_preview_matches_only_the_same_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        let now = "2026-12-02T03:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let raw = RawMessage {
            author: "A|B".into(),
            body: "a preview…".into(),
            long_preview_row: Some(1),
            ..row(1)
        };
        let mut old = kakao::build_envelope("0", "0", &raw, &now, 1, "native");
        old.message.id = format!(
            "sha256:{}",
            kakao::legacy_message_hash("0", "2026-12-02T00:01", "A|B", "a preview…")
        );
        old.message.sender = " A|B ".into();
        for (body, matched) in [("another message", false), ("a  preview continued", true)] {
            old.message.text = body.into();
            super::super::write_envelope(tmp.path(), &old).unwrap();
            let mut plan = filing_plan(
                std::slice::from_ref(&raw),
                3,
                "0",
                "0",
                &now,
                "native",
                &mut DedupeStore::default(),
            );
            let saved = plan[0]
                .published_at(tmp.path(), &Ok(HashMap::new()))
                .unwrap();
            assert_eq!(saved.is_some(), matched);
            assert_eq!(plan[0].envelope.message.id == old.message.id, matched);
        }
    }

    #[test]
    fn pipe_file_links_require_the_old_sender_and_text() {
        let tmp = tempfile::tempdir().unwrap();
        let now = "2026-12-02T03:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let first = RawMessage {
            author: "A|B".into(),
            body: "C".into(),
            has_attachment: true,
            ..row(1)
        };
        let other = RawMessage {
            author: "A".into(),
            body: "B|C".into(),
            ..first.clone()
        };
        let mut old = kakao::build_envelope("0", "0", &first, &now, 1, "native");
        old.message.id =
            "sha256:99ba1baa7fd0db186b8ef94378473fe73ccf693a6048e19d63fad89b79828ce1".into();
        super::super::write_envelope(tmp.path(), &old).unwrap();
        let mut plan = filing_plan(
            &[first, other],
            3,
            "0",
            "0",
            &now,
            "native",
            &mut DedupeStore::default(),
        );
        assert!(plan[0].find_existing(tmp.path()));
        assert_eq!(plan[0].envelope.message.id, old.message.id);
        assert!(!plan[1].find_existing(tmp.path()));
    }

    #[test]
    fn legacy_ring_skips_existing_envelopes_and_files_link_to_the_original() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let now = "2026-12-02T03:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        let raw = RawMessage {
            has_attachment: true,
            ..row(1)
        };
        let mut old = kakao::build_envelope("0", "0", &raw, &now, 1, "native");
        let hash = kakao::message_hash("0", "00:01", "0", "0");
        old.message.id = format!("sha256:{hash}");
        super::super::write_envelope(dir, &old).unwrap();
        let json = serde_json::json!({"rings":{"0":[hash]},"high_water":{"0":old.message.sent_at},"retry":{}});
        std::fs::write(dir.join("dedupe.json"), json.to_string()).unwrap();
        let mut store = DedupeStore::load(dir).unwrap();
        let mut plan = filing_plan(&[raw], 3, "0", "0", &now, "native", &mut store);
        let row = &mut plan[0];
        assert!(!row.should_write(&mut store, "0"));
        assert_ne!(row.envelope.message.id, old.message.id);
        assert!(row.find_existing(dir));
        assert_eq!(row.envelope.message.id, old.message.id);
    }

    #[test]
    fn consecutive_days_have_distinct_ids_for_text_and_photos() {
        let tmp = tempfile::tempdir().unwrap();
        for day in 1..=2 {
            let text = RawMessage {
                date: Some(format!("2025-12-0{day}")),
                ..row(1)
            };
            let photo = RawMessage {
                has_image: true,
                image_count: 2,
                body: String::new(),
                ..text.clone()
            };
            let view = [text, photo];
            assert_eq!(cycle(tmp.path(), &view, None), [0, 1]);
            assert!(cycle(tmp.path(), &view, None).is_empty());
            let store = DedupeStore::load(tmp.path()).unwrap();
            for d in 1..=day {
                let time = format!("2025-12-0{d}T00:01");
                assert!(store.seen("0", &kakao::message_hash("0", &time, "0", "0")));
                assert!(store.seen(
                    "0",
                    &kakao::message_hash("0", &format!("photo:2:{time}"), "0", "")
                ));
            }
        }
    }

    /// Uses Python only for its exact random streams, so the 4,000-seed totals
    /// pinned below are reproducible. All decisions, writes
    /// to the ring, and save/load boundaries use the Rust implementation.
    #[test]
    #[ignore = "160,000 atomic saves; run explicitly with python3 installed"]
    fn four_thousand_seeds() {
        use std::collections::HashSet;
        // Consume the draws for undated and moved rows even at probability 0.
        const INPUT: &str = r#"
import json, random, sys
for seed in range(4000):
    r, f = random.Random(seed), random.Random(seed+1000000)
    days, n = [], 0
    for day in range(10):
        minutes = sorted(r.randrange(4) for _ in range(r.choice([0,1,2,3,5,8])))
        arrivals = [(m, r.randrange(2), r.randrange(int(sys.argv[1]))) for m in minutes]
        n += len(arrivals)
        reads = r.choice([0,1,1,2])
        for _ in range(reads * (1 + min(7,n))):
            r.random()
        days.append((arrivals,reads))
    print(json.dumps((days,[f.random()<.2 for _ in range(140)])))
"#;
        type Day = (Vec<(u8, u8, u8)>, usize);
        let now = "2025-12-11T03:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(crate::state::kst());
        // Same-minute twins split by the short window now recover 17 of
        // the 151 previously skipped rows in the two-text failure stream.
        for (texts, expected_skips) in [(2, 134), (40, 7)] {
            let data = std::process::Command::new("python3")
                .args(["-c", INPUT, &texts.to_string()])
                .output()
                .unwrap();
            assert!(data.status.success());
            let data = String::from_utf8(data.stdout).unwrap();
            assert_eq!(data.lines().count(), 4000);
            for failures in [false, true] {
                let mut lost = 0;
                let mut skipped = 0;
                for (seed, line) in data.lines().enumerate() {
                    let (days, errors): (Vec<Day>, Vec<bool>) = serde_json::from_str(line).unwrap();
                    let mut errors = errors.into_iter();
                    let dir = tempfile::tempdir().unwrap();
                    let mut log = Vec::new();
                    let mut filed = HashSet::new();
                    let mut ids = HashSet::new();
                    let mut seen_new = HashSet::new();
                    let mut again = HashSet::new();
                    for (day, (arrivals, reads)) in days.into_iter().enumerate() {
                        for (m, a, t) in arrivals {
                            log.push(RawMessage {
                                date: Some(format!("2025-12-{:02}", day + 1)),
                                author: a.to_string(),
                                body: t.to_string(),
                                ..row(m)
                            });
                        }
                        for _ in 0..reads {
                            let mut store = DedupeStore::load(dir.path()).unwrap();
                            let first = log.len().saturating_sub(7);
                            let plan =
                                filing_plan(&log[first..], 3, "0", "0", &now, "native", &mut store);
                            if let Some(mark) = store.high_water.get("0") {
                                for (i, r) in plan.iter().enumerate() {
                                    if r.envelope.message.sent_at > *mark {
                                        seen_new.insert(first + i);
                                    }
                                }
                            }
                            let mut newest = None;
                            for (i, r) in plan.iter().enumerate() {
                                if !r.should_write(&mut store, "0") {
                                    continue;
                                }
                                if failures && errors.next().unwrap() {
                                    r.failed(&mut store, "0");
                                    break;
                                }
                                assert!(filed.insert(first + i), "twice at seed {seed}");
                                assert!(
                                    ids.insert(r.envelope.message.id.clone()),
                                    "shared id at seed {seed}"
                                );
                                r.record(&mut store, "0");
                                store.rings.get_mut("0").unwrap().truncate(24);
                                newest = Some(&r.envelope.message.sent_at);
                            }
                            if let Some(sent) = newest {
                                store.observe_high_water("0", sent);
                            }
                            if store.resume.is_empty() {
                                again.extend((first..log.len()).filter(|n| seen_new.contains(n)));
                            }
                            store.save(dir.path()).unwrap();
                        }
                    }
                    lost += seen_new.difference(&filed).count();
                    skipped += again.difference(&filed).count();
                }
                eprintln!("{texts} texts, failures {failures}: lost {lost}, skipped {skipped}");
                assert_eq!(skipped, if failures { expected_skips } else { 0 });
                if !failures {
                    assert_eq!(lost, 0);
                } else if texts == 40 {
                    assert_eq!(lost, 21643);
                }
            }
        }
    }
}
