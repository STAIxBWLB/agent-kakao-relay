//! Merge a fresh native chats scan (`agent-kakao-driver chats`: one pass over
//! the sidebar, extracted by `native::extract_chats`) with persisted per-room
//! flags and publish `rooms/rooms.json` on the sync bus.
//!
//! Room slugs are stable ASCII identifiers — Korean names must never become
//! directory names. Non-ASCII runs collapse to `-`; a name with no ASCII
//! content gets a deterministic `room-<hash8>` slug; collisions get a hash
//! suffix.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{Datelike, NaiveDate, Weekday};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::config::{Config, RoomKind};
use crate::state::now_kst_string;

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// Every rejection says this so the operator knows nothing was overwritten.
const PRESERVED: &str = "existing room configuration was preserved";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomEntry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    pub slug: String,
    pub managed: bool,
    pub send_allowed: bool,
    pub priority: String,
    /// `YYYY-MM-DD` of the room's last sidebar activity, when a Dates pass
    /// supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
    /// Sidebar row index (0 = most recent), when the room came from a scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_row: Option<u32>,
    /// More than one chat room carries this title and the configured kind
    /// does not pick one out: never read or sent to,
    /// so `send_allowed` is false. Written only when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ambiguous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RoomKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_kinds: Vec<RoomKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomsFile {
    pub updated_at: String,
    pub rooms: Vec<RoomEntry>,
    /// Sidebar rows the scan could not name, i.e. rooms not listed here.
    #[serde(default)]
    pub unnamed_rows: u32,
    #[serde(default)]
    pub scan_passes: u32,
}

pub fn name_hash8(name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    hex[..8].to_string()
}

/// Base ASCII slug: lowercase alnum runs, everything else collapses to `-`.
/// Returns an empty string when the name has no ASCII alphanumerics at all.
pub fn slugify_base(name: &str) -> String {
    let mut slug = String::new();
    let mut last_was_dash = true; // trim leading dashes
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug.truncate(60);
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

/// Deterministic slug for one room name, given the set of already-taken
/// slugs. Pure Korean names get `room-<hash8>` so they are stable regardless
/// of scan order.
pub fn slug_for(name: &str, taken: &HashSet<String>) -> String {
    let base = slugify_base(name);
    let base = if base.is_empty() {
        format!("room-{}", name_hash8(name))
    } else {
        base
    };
    if !taken.contains(&base) {
        return base;
    }
    let with_hash = format!("{}-{}", base, name_hash8(name));
    if !taken.contains(&with_hash) {
        return with_hash;
    }
    // Pathological: same base and same hash8 (near-identical names). Add a
    // counter suffix.
    for i in 2.. {
        let candidate = format!("{with_hash}-{i}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

// ---------------------------------------------------------------------------
// The native chats scan

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRow {
    pub title: String,
    pub chat_id: String,
    pub last_message: Option<String>,
    pub last_activity: Option<NaiveDate>,
    /// Sidebar index, 0 = most recent.
    pub row: u32,
    /// 1:1 or group, read from the row's labels.
    pub kind: Option<RoomKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinedScan {
    /// The named prefix only, in sidebar order.
    pub rooms: Vec<ScanRow>,
    /// Sidebar rows the scan could not name.
    pub unnamed_rows: u32,
    pub passes: u32,
}

/// Today's date in KST, the reference point for relative sidebar labels.
pub fn today_kst() -> NaiveDate {
    crate::state::now_kst().date_naive()
}

/// Parse a KakaoTalk sidebar date label relative to `today` (KST). Clock
/// labels mean today; weekday names mean the most recent such weekday before
/// today; a month/day without a year means this year, or last year when that
/// would be in the future. Anything unrecognized is `None`.
pub fn parse_sidebar_date(label: &str, today: NaiveDate) -> Option<NaiveDate> {
    let trimmed = label.trim();
    let value = trimmed.to_ascii_lowercase();
    match value.as_str() {
        "today" | "오늘" => return Some(today),
        "yesterday" | "어제" => return today.pred_opt(),
        _ => {}
    }
    if let Some(weekday) = sidebar_weekday(&value) {
        return most_recent_weekday(today, weekday);
    }
    // "11:51 AM" (macOS uses U+202F before AM/PM, which split_whitespace
    // treats as whitespace), "14:05", "오후 3:24".
    if value.split_whitespace().any(is_clock_token) {
        return Some(today);
    }
    // "8월 14일"
    if let Some((month, rest)) = value.split_once('월') {
        if let (Ok(month), Some(Ok(day))) = (
            month.trim().parse::<u32>(),
            rest.split_once('일')
                .map(|(day, _)| day.trim().parse::<u32>()),
        ) {
            return this_or_last_year(today, month, day);
        }
    }
    // "Aug 31"
    let mut words = value.split_whitespace();
    if let (Some(word), Some(day)) = (words.next(), words.next()) {
        if let Some(month) = MONTHS.iter().position(|month| word.starts_with(month)) {
            if let Ok(day) = day
                .trim_matches(|c: char| !c.is_ascii_digit())
                .parse::<u32>()
            {
                return this_or_last_year(today, month as u32 + 1, day);
            }
        }
    }
    // "2026-08-14", "2026.08.14" (year first) and "11/4/25" (M/D/YY).
    for separator in ['-', '.', '/'] {
        let parts: Vec<&str> = trimmed.split(separator).collect();
        if parts.len() != 3 {
            continue;
        }
        let Some(numbers) = parts
            .iter()
            .map(|part| part.trim().parse::<u32>().ok())
            .collect::<Option<Vec<u32>>>()
        else {
            continue;
        };
        let (year, month, day) = if parts[0].trim().len() == 4 {
            (numbers[0] as i32, numbers[1], numbers[2])
        } else {
            (normalize_year(numbers[2]), numbers[0], numbers[1])
        };
        return NaiveDate::from_ymd_opt(year, month, day);
    }
    None
}

fn normalize_year(year: u32) -> i32 {
    if year < 100 {
        2000 + year as i32
    } else {
        year as i32
    }
}

fn this_or_last_year(today: NaiveDate, month: u32, day: u32) -> Option<NaiveDate> {
    let candidate = NaiveDate::from_ymd_opt(today.year(), month, day)?;
    if candidate > today {
        return NaiveDate::from_ymd_opt(today.year() - 1, month, day);
    }
    Some(candidate)
}

fn sidebar_weekday(value: &str) -> Option<Weekday> {
    Some(match value {
        "월요일" | "monday" => Weekday::Mon,
        "화요일" | "tuesday" => Weekday::Tue,
        "수요일" | "wednesday" => Weekday::Wed,
        "목요일" | "thursday" => Weekday::Thu,
        "금요일" | "friday" => Weekday::Fri,
        "토요일" | "saturday" => Weekday::Sat,
        "일요일" | "sunday" => Weekday::Sun,
        _ => return None,
    })
}

fn most_recent_weekday(today: NaiveDate, weekday: Weekday) -> Option<NaiveDate> {
    let mut date = today.pred_opt()?;
    while date.weekday() != weekday {
        date = date.pred_opt()?;
    }
    Some(date)
}

fn is_clock_token(token: &str) -> bool {
    let Some((hour, minute)) = token.split_once(':') else {
        return false;
    };
    hour.trim_matches(|c: char| !c.is_ascii_digit())
        .parse::<u32>()
        .is_ok_and(|hour| hour <= 23)
        && minute
            .trim_matches(|c: char| !c.is_ascii_digit())
            .parse::<u32>()
            .is_ok_and(|minute| minute <= 59)
}

// ---------------------------------------------------------------------------
// Merge and publish

/// One row per title, in sidebar order: a title
/// that more than one scanned row carries (NFC) is ambiguous (`true`) and
/// stands at its first row, unless the configured kind picks out exactly
/// one of them (`open`'s rule: a row whose kind is unknown could be the
/// one), which then stands for the title.
pub fn by_title<'a>(scan: &'a JoinedScan, config: &Config) -> Vec<(&'a ScanRow, bool)> {
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<Vec<&ScanRow>> = Vec::new();
    for row in &scan.rooms {
        let index = *at.entry(nfc(&row.title)).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(row);
    }
    groups
        .into_iter()
        .map(|rows| {
            if let [only] = rows[..] {
                return (only, false);
            }
            let kind = config_chat(config, &rows[0].title).and_then(|chat| chat.kind);
            let candidates: Vec<&ScanRow> = rows
                .iter()
                .copied()
                .filter(|row| row.kind.is_none() || row.kind == kind)
                .collect();
            match candidates[..] {
                [only] if kind.is_some() && only.kind == kind => (only, false),
                _ => (rows[0], true),
            }
        })
        .collect()
}

/// The NFC titles `by_title` marks ambiguous: the marks the Rooms scan
/// publishes from `scan`.
pub fn ambiguous_titles(scan: &JoinedScan, config: &Config) -> HashSet<String> {
    by_title(scan, config)
        .into_iter()
        .filter(|(_, ambiguous)| *ambiguous)
        .map(|(row, _)| nfc(&row.title))
        .collect()
}

/// A title in the form titles are compared in: NFC.
pub fn nfc(title: &str) -> String {
    title.nfc().collect()
}

/// The configured room a scanned title names, compared in NFC like the
/// grouping.
pub(crate) fn config_chat<'a>(
    config: &'a Config,
    title: &str,
) -> Option<&'a crate::config::ChatConfig> {
    let wanted = nfc(title);
    config.chats.iter().find(|chat| nfc(&chat.name) == wanted)
}

/// Merge a joined scan with the persisted flags from the config.
///
/// Every configured room the scan did not name is preserved in the output —
/// with its config flags, `chat_id: None`, and no activity fields — so a
/// short or degenerate scan can never make a managed room disappear from
/// `rooms.json`. Scanned rooms come first, in today's sidebar order;
/// preserved rooms follow, in config order. A preserved room's slug is
/// carried over from `previous` when that file already names the room
/// (keeping links/downloads stable across scans); otherwise it gets a fresh
/// slug from the same taken-slug set as the scanned rooms.
pub fn merge(scan: &JoinedScan, config: &Config, previous: Option<&RoomsFile>) -> Vec<RoomEntry> {
    let mut taken: HashSet<_> = config.renamed_slugs.values().cloned().collect();
    // Reserve existing storage before the sidebar assigns any new slugs.
    // The old title may be absent precisely because the person just renamed it.
    let mut reserved = config.renamed_slugs.clone();
    if let Some(previous) = previous {
        for entry in &previous.rooms {
            let Some(chat) = config_chat(config, &entry.name) else {
                continue;
            };
            if !reserved.contains_key(&chat.name)
                && valid_slug(&entry.slug)
                && taken.insert(entry.slug.clone())
            {
                reserved.insert(chat.name.clone(), entry.slug.clone());
            }
        }
    }
    let mut entries: Vec<RoomEntry> = by_title(scan, config)
        .into_iter()
        .map(|(room, ambiguous)| {
            let flags = config_chat(config, &room.title);
            // A configured room keeps its configured name, which the poller
            // and readers look it up by, whatever form KakaoTalk shows.
            let name = flags.map_or(&room.title, |chat| &chat.name).clone();
            let slug = flags
                .and_then(|chat| reserved.get(&chat.name))
                .cloned()
                .unwrap_or_else(|| slug_for(&name, &taken));
            taken.insert(slug.clone());
            // An ambiguous title's preview and date belong to one of its
            // rooms, which one is unknown: neither is published.
            let own = |value: Option<String>| value.filter(|_| !ambiguous);
            RoomEntry {
                name,
                chat_id: Some(room.chat_id.clone()),
                last_message: own(room.last_message.clone()),
                slug,
                managed: flags.is_some_and(|c| c.enabled),
                send_allowed: !ambiguous && flags.is_some_and(|c| c.send_allowed),
                priority: flags.map_or("medium", |c| c.priority.as_str()).to_string(),
                last_activity: own(room
                    .last_activity
                    .map(|date| date.format("%Y-%m-%d").to_string())),
                scan_row: Some(room.row),
                ambiguous,
                kind: flags
                    .and_then(|chat| chat.kind)
                    .or(room.kind.filter(|_| !ambiguous)),
                candidate_kinds: observed_kinds(scan, &room.title),
            }
        })
        .collect();

    let scanned_names: HashSet<String> = scan.rooms.iter().map(|room| nfc(&room.title)).collect();
    for chat in &config.chats {
        if scanned_names.contains(&nfc(&chat.name)) {
            continue;
        }
        let slug = reserved
            .get(&chat.name)
            .cloned()
            .unwrap_or_else(|| slug_for(&chat.name, &taken));
        taken.insert(slug.clone());
        entries.push(RoomEntry {
            name: chat.name.clone(),
            chat_id: None,
            last_message: None,
            slug,
            managed: chat.enabled,
            send_allowed: chat.send_allowed,
            priority: chat.priority.as_str().to_string(),
            last_activity: None,
            scan_row: None,
            ambiguous: false,
            kind: chat.kind,
            candidate_kinds: Vec::new(),
        });
    }
    entries
}

pub(crate) fn observed_kinds(scan: &JoinedScan, title: &str) -> Vec<RoomKind> {
    let mut kinds = Vec::new();
    for row in &scan.rooms {
        if nfc(&row.title) == nfc(title) {
            if let Some(kind) = row.kind {
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
        }
    }
    kinds.sort_by_key(|kind| kind.as_str());
    kinds
}

pub(crate) fn looks_like_timestamp_or_date(title: &str) -> bool {
    let value = title.trim().to_ascii_lowercase();
    if value.is_empty()
        || matches!(
            value.as_str(),
            "today"
                | "yesterday"
                | "오늘"
                | "어제"
                | "월요일"
                | "화요일"
                | "수요일"
                | "목요일"
                | "금요일"
                | "토요일"
                | "일요일"
                | "monday"
                | "tuesday"
                | "wednesday"
                | "thursday"
                | "friday"
                | "saturday"
                | "sunday"
        )
    {
        return true;
    }

    let has_time_marker = value.contains("am")
        || value.contains("pm")
        || value.contains("오전")
        || value.contains("오후");
    let numeric_clock = value.split_whitespace().any(is_clock_token);
    if numeric_clock && (has_time_marker || value.split_whitespace().count() <= 2) {
        return true;
    }

    let mut words = value.split_whitespace();
    if words
        .next()
        .is_some_and(|word| MONTHS.iter().any(|month| word.starts_with(month)))
        && words.next().is_some_and(|word| {
            word.trim_matches(|c: char| !c.is_ascii_digit())
                .parse::<u32>()
                .is_ok()
        })
    {
        return true;
    }
    let numeric_date = ['-', '.', '/'].iter().any(|separator| {
        let parts: Vec<&str> = value.split(*separator).collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.parse::<u32>().is_ok())
    });
    if numeric_date {
        return true;
    }
    value.contains('월')
        && value.contains('일')
        && value.chars().any(|character| character.is_ascii_digit())
}

/// Merge a native chats scan with the persisted config flags and publish
/// `rooms/rooms.json` on the sync bus.
///
/// Rejects an implausibly small scan before writing anything: when the scan
/// names fewer rooms than roughly half the managed rooms (floor of 3), the
/// likely cause is a KakaoTalk search filter or a stray chat window
/// narrowing the chat list to a handful of rows, not a real room
/// list. The previous `rooms.json` is left untouched.
pub fn publish_joined(
    sync_root: &Path,
    scan: &JoinedScan,
    config: &Config,
) -> Result<RoomsFile, String> {
    let enabled_config_rooms = config.managed_chats().len();
    let minimum_named = 3.max(enabled_config_rooms / 2);
    if scan.rooms.len() < minimum_named {
        return Err(format!(
            "the scan named only {} rooms while {enabled_config_rooms} are managed; KakaoTalk may be showing a search filter or an open chat window, close search mode with the Search button in the main window and retry ({PRESERVED})",
            scan.rooms.len()
        ));
    }
    let previous = read_rooms_file(sync_root)?;
    let file = rooms_file(
        merge(scan, config, previous.as_ref()),
        scan.unnamed_rows,
        scan.passes,
    );
    write_rooms_file(sync_root, &file)?;
    Ok(file)
}

/// A bounded nightly scan supplies dates only. Never drop unobserved rooms.
pub(crate) fn refresh_activity(
    root: &Path,
    config: &Config,
    scan: &JoinedScan,
    mut file: RoomsFile,
) -> Result<(), String> {
    let mut changed = false;
    for (row, ambiguous) in by_title(scan, config) {
        if ambiguous {
            continue;
        }
        let Some(date) = row.last_activity else {
            continue;
        };
        if let Some(entry) = file
            .rooms
            .iter_mut()
            .find(|r| !r.ambiguous && nfc(&r.name) == nfc(&row.title))
        {
            let date = date.to_string();
            if entry.last_activity.as_ref().is_none_or(|old| old < &date) {
                entry.last_activity = Some(date);
                changed = true;
            }
        }
    }
    if changed {
        write_rooms_file(root, &file)?;
    }
    Ok(())
}

pub fn rooms_file(rooms: Vec<RoomEntry>, unnamed_rows: u32, scan_passes: u32) -> RoomsFile {
    RoomsFile {
        updated_at: now_kst_string(),
        rooms,
        unnamed_rows,
        scan_passes,
    }
}

/// Atomically publish `rooms/rooms.json` on the bus.
pub fn write_rooms_file(sync_root: &Path, file: &RoomsFile) -> Result<(), String> {
    let json = serde_json::to_string_pretty(file)
        .map_err(|err| format!("cannot serialize rooms.json: {err}"))?;
    crate::atomic_file::write_atomic(&sync_root.join("rooms/rooms.json"), json.as_bytes())
}

/// The path-component contract for every room slug, including synced input.
pub(crate) fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Only an absent file is a fresh registry. Rename needs the original
/// assignments so it can refuse unsafe slugs instead of deriving new ones.
pub(crate) fn read_registry(sync_root: &Path) -> Result<Option<RoomsFile>, String> {
    let input = match crate::atomic_file::open_regular(&sync_root.join("rooms/rooms.json")) {
        Ok(input) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Cannot read rooms/rooms.json ({error}). Check access and restore the registry before retrying."
            ))
        }
    };
    serde_json::from_reader(std::io::BufReader::new(input)).map(Some).map_err(|error| {
        format!(
            "Cannot load rooms/rooms.json at line {}, column {}. Check access and restore a valid registry before retrying.",
            error.line(), error.column()
        )
    })
}

pub fn read_rooms_file(sync_root: &Path) -> Result<Option<RoomsFile>, String> {
    let Some(mut file) = read_registry(sync_root)? else {
        return Ok(None);
    };
    // Reserve all valid published slugs before deriving replacements, so a
    // corrupted earlier entry cannot take a later room's established path.
    let mut taken: HashSet<String> = file
        .rooms
        .iter()
        .filter(|room| valid_slug(&room.slug))
        .map(|room| room.slug.clone())
        .collect();
    for room in &mut file.rooms {
        if !valid_slug(&room.slug) {
            warn_invalid_slug_once(&room.name, &room.slug);
            room.slug = slug_for(&room.name, &taken);
            taken.insert(room.slug.clone());
        }
    }
    Ok(Some(file))
}

fn warn_invalid_slug_once(name: &str, slug: &str) {
    static WARNED: std::sync::OnceLock<std::sync::Mutex<HashSet<(String, String)>>> =
        std::sync::OnceLock::new();
    let mut warned = WARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if warned.insert((name.to_string(), slug.to_string())) {
        crate::cli_output::warning(&format!(
            "rooms.json: ignoring invalid slug {slug:?}; deriving a safe room slug"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Wednesday, so the weekday cases have a known answer.
    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 9, 2).unwrap()
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn scan_row(title: &str, row: u32, kind: Option<RoomKind>) -> ScanRow {
        ScanRow {
            title: title.to_string(),
            chat_id: crate::native::chat_id_for(title),
            last_message: Some(format!("preview {row}")),
            last_activity: Some(date(2026, 9, 1)),
            row,
            kind,
        }
    }

    fn joined(rows: Vec<ScanRow>) -> JoinedScan {
        JoinedScan {
            rooms: rows,
            unnamed_rows: 0,
            passes: 1,
        }
    }

    fn joined_fixture() -> JoinedScan {
        joined(vec![
            scan_row("가람모임", 0, None),
            scan_row("AB Sample", 1, None),
        ])
    }

    #[test]
    fn slugifies_ascii_names() {
        assert_eq!(slugify_base("Notes to Self"), "notes-to-self");
        assert_eq!(
            slugify_base("GBRC(Garden & Bird Reading Club) Summer TFT"),
            "gbrc-garden-bird-reading-club-summer-tft"
        );
        assert_eq!(slugify_base("AB Sample"), "ab-sample");
    }

    #[test]
    fn korean_only_names_have_no_ascii_base() {
        assert_eq!(slugify_base("가람모임"), "");
        assert_eq!(slugify_base("다온여행준비위원회"), "");
    }

    #[test]
    fn korean_slugs_are_stable_and_ascii() {
        let slug1 = slug_for("가람모임", &HashSet::new());
        assert!(slug1.starts_with("room-"));
        assert!(slug1.is_ascii());
        // Stable: same input, same slug, independent of order.
        let slug2 = slug_for("가람모임", &HashSet::new());
        assert_eq!(slug1, slug2);
        // Two different Korean rooms get different slugs.
        let slug3 = slug_for("다온여행준비위원회", &HashSet::new());
        assert_ne!(slug1, slug3);
    }

    #[test]
    fn collisions_get_a_hash_suffix() {
        let mut taken = HashSet::new();
        let first = slug_for("Friends", &taken);
        taken.insert(first.clone());
        // A different name that slugifies to the same base.
        let second = slug_for("Friends!", &taken);
        assert_eq!(first, "friends");
        assert!(second.starts_with("friends-"));
        assert_ne!(first, second);
    }

    #[test]
    fn nightly_dates_preserve_registry_and_a_rescan_keeps_renamed_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg: Config = serde_yaml::from_str("chats: [{name: Beta, enabled: true}]").unwrap();
        cfg.renamed_slugs.insert("Beta".into(), "alpha".into());
        let scan = joined(vec![scan_row("Alpha", 0, None), scan_row("Beta", 1, None)]);
        let entries = merge(&scan, &cfg, None);
        assert_eq!(entries[1].slug, "alpha");
        assert_ne!(entries[0].slug, "alpha");
        let file = rooms_file(entries, 0, 1);
        write_rooms_file(tmp.path(), &file).unwrap();
        let mut recent = scan_row("Beta", 0, None);
        recent.last_activity = Some(date(2026, 9, 4));
        refresh_activity(tmp.path(), &cfg, &joined(vec![recent]), file).unwrap();
        let saved = read_rooms_file(tmp.path()).unwrap().unwrap();
        assert_eq!(saved.rooms.len(), 2);
        assert_eq!(saved.rooms[1].last_activity.as_deref(), Some("2026-09-04"));
        assert_eq!(saved.rooms[1].scan_row, Some(1));
    }

    #[test]
    fn merge_applies_persisted_flags() {
        let scan = joined_fixture();
        let config: crate::config::Config = serde_yaml::from_str(
            r#"
chats:
  - {name: "가람모임", enabled: true, priority: high, send_allowed: true}
"#,
        )
        .unwrap();
        let rooms = merge(&scan, &config, None);
        let ops = rooms.iter().find(|r| r.name == "가람모임").unwrap();
        assert!(ops.managed && ops.send_allowed);
        assert_eq!(ops.priority, "high");
        assert!(ops.slug.starts_with("room-"));
        // Unmanaged rooms default to medium/not managed.
        let other = rooms.iter().find(|r| r.name == "AB Sample").unwrap();
        assert!(!other.managed && !other.send_allowed);
        assert_eq!(other.slug, "ab-sample");
        // All slugs unique.
        let slugs: HashSet<&str> = rooms.iter().map(|r| r.slug.as_str()).collect();
        assert_eq!(slugs.len(), rooms.len());
    }

    #[test]
    fn slug_stability_across_scans() {
        let scan = joined_fixture();
        let config = crate::config::Config::default();
        let first: Vec<String> = merge(&scan, &config, None)
            .iter()
            .map(|r| r.slug.clone())
            .collect();
        let second: Vec<String> = merge(&scan, &config, None)
            .iter()
            .map(|r| r.slug.clone())
            .collect();
        assert_eq!(first, second);
    }

    #[test]
    fn merge_preserves_config_only_rooms_with_previous_slugs() {
        let scan = joined(vec![scan_row("Room A", 0, None)]);

        let config: Config = serde_yaml::from_str(
            r#"
chats:
  - {name: "Room A", enabled: true, priority: medium, send_allowed: false}
  - {name: "Archived Room", enabled: false, priority: low, send_allowed: false}
  - {name: "가람모임", enabled: true, priority: high, send_allowed: true}
"#,
        )
        .unwrap();

        let previous = RoomsFile {
            updated_at: "earlier".to_string(),
            rooms: vec![
                RoomEntry {
                    name: "Archived Room".to_string(),
                    chat_id: None,
                    last_message: None,
                    slug: "archived-room-legacy".to_string(),
                    managed: false,
                    send_allowed: false,
                    priority: "low".to_string(),
                    last_activity: None,
                    scan_row: None,
                    ambiguous: false,
                    kind: None,
                    candidate_kinds: Vec::new(),
                },
                RoomEntry {
                    name: "가람모임".to_string(),
                    chat_id: None,
                    last_message: None,
                    slug: "room-abc12345".to_string(),
                    managed: true,
                    send_allowed: true,
                    priority: "high".to_string(),
                    last_activity: None,
                    scan_row: None,
                    ambiguous: false,
                    kind: None,
                    candidate_kinds: Vec::new(),
                },
            ],
            unnamed_rows: 0,
            scan_passes: 1,
        };

        let rooms = merge(&scan, &config, Some(&previous));

        assert_eq!(rooms.len(), 3);
        // Scanned rooms first, preserved config-only rooms follow in config order.
        let names_in_order: Vec<&str> = rooms.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names_in_order, vec!["Room A", "Archived Room", "가람모임"]);
        assert!(rooms[0].scan_row.is_some());

        let archived = rooms.iter().find(|r| r.name == "Archived Room").unwrap();
        assert_eq!(archived.slug, "archived-room-legacy");
        assert!(!archived.managed && !archived.send_allowed);
        assert_eq!(archived.priority, "low");
        assert_eq!(archived.chat_id, None);
        assert_eq!(archived.last_message, None);
        assert_eq!(archived.last_activity, None);
        assert_eq!(archived.scan_row, None);

        let ops = rooms.iter().find(|r| r.name == "가람모임").unwrap();
        assert_eq!(ops.slug, "room-abc12345");
        assert!(ops.managed && ops.send_allowed);
        assert_eq!(ops.priority, "high");
        assert_eq!(ops.chat_id, None);
    }

    #[test]
    fn preserved_room_gets_a_fresh_non_colliding_slug_without_a_previous_file() {
        let scan = joined(vec![scan_row("Friends", 0, None)]);

        // "Friends!" slugifies to the same base as the scanned "Friends"
        // room, so its preserved slug must fall back to a hash suffix.
        let config: Config = serde_yaml::from_str(
            r#"
chats:
  - {name: "Friends", enabled: true, priority: medium, send_allowed: false}
  - {name: "Friends!", enabled: true, priority: medium, send_allowed: false}
"#,
        )
        .unwrap();

        let rooms = merge(&scan, &config, None);

        assert_eq!(rooms.len(), 2);
        let scanned = rooms.iter().find(|r| r.name == "Friends").unwrap();
        assert_eq!(scanned.slug, "friends");
        let preserved = rooms.iter().find(|r| r.name == "Friends!").unwrap();
        assert!(preserved.slug.starts_with("friends-"), "{}", preserved.slug);
        assert_ne!(preserved.slug, scanned.slug);
        assert_eq!(preserved.chat_id, None);
        assert_eq!(preserved.scan_row, None);
    }

    #[test]
    fn a_newly_scanned_room_cannot_claim_a_configured_rooms_existing_slug() {
        // The previous owner is outside the scan. Even another configured
        // room without prior storage must use a different slug.
        let scan = joined(vec![scan_row("Friends", 0, None)]);

        let config: Config = serde_yaml::from_str(
            r#"
chats:
  - {name: "Friends", enabled: true, priority: medium, send_allowed: false}
  - {name: "Friends!", enabled: true, priority: medium, send_allowed: false}
"#,
        )
        .unwrap();

        let previous = RoomsFile {
            updated_at: "earlier".to_string(),
            rooms: vec![RoomEntry {
                name: "Friends!".to_string(),
                chat_id: None,
                last_message: None,
                slug: "friends".to_string(),
                managed: true,
                send_allowed: false,
                priority: "medium".to_string(),
                last_activity: None,
                scan_row: None,
                ambiguous: false,
                kind: None,
                candidate_kinds: Vec::new(),
            }],
            unnamed_rows: 0,
            scan_passes: 1,
        };

        let rooms = merge(&scan, &config, Some(&previous));

        assert_eq!(rooms.len(), 2);
        let scanned = rooms.iter().find(|r| r.name == "Friends").unwrap();
        assert!(scanned.slug.starts_with("friends-"));
        let preserved = rooms.iter().find(|r| r.name == "Friends!").unwrap();
        assert_eq!(preserved.slug, "friends");
        assert_ne!(preserved.slug, scanned.slug);

        let slugs: HashSet<&str> = rooms.iter().map(|r| r.slug.as_str()).collect();
        assert_eq!(
            slugs.len(),
            rooms.len(),
            "rooms.json must not contain duplicate slugs"
        );
    }

    #[test]
    fn parses_sidebar_date_labels() {
        let cases = [
            ("11:51\u{202f}AM", Some(today())),
            ("11:51 AM", Some(today())),
            ("14:05", Some(today())),
            ("오후 3:24", Some(today())),
            ("오전 9:00", Some(today())),
            ("Today", Some(today())),
            ("오늘", Some(today())),
            ("Yesterday", Some(date(2026, 9, 1))),
            ("어제", Some(date(2026, 9, 1))),
            ("월요일", Some(date(2026, 8, 31))),
            ("일요일", Some(date(2026, 8, 30))),
            ("Monday", Some(date(2026, 8, 31))),
            ("wednesday", Some(date(2026, 8, 26))),
            ("Aug 31", Some(date(2026, 8, 31))),
            ("11/4/25", Some(date(2025, 11, 4))),
            ("2026-08-14", Some(date(2026, 8, 14))),
            ("2026.08.14", Some(date(2026, 8, 14))),
            ("8월 14일", Some(date(2026, 8, 14))),
            ("Room A", None),
            ("", None),
        ];
        for (label, expected) in cases {
            assert_eq!(parse_sidebar_date(label, today()), expected, "{label:?}");
        }
        // A month/day that would be in the future belongs to last year.
        assert_eq!(
            parse_sidebar_date("Dec 30", date(2027, 1, 2)),
            Some(date(2026, 12, 30))
        );
    }

    #[test]
    fn classifies_dates_without_rejecting_semester_room_names() {
        for value in [
            "2026-08-14",
            "2026.08.14",
            "Aug 14",
            "10:31 AM",
            "오늘",
            "월요일",
            "Monday",
        ] {
            assert!(
                looks_like_timestamp_or_date(value),
                "expected date: {value}"
            );
        }
        assert!(!looks_like_timestamp_or_date("2031-2학기 그림책 읽기모임"));
    }

    #[test]
    fn plausibility_guard_rejects_an_implausibly_small_scan() {
        let temp = tempfile::tempdir().unwrap();
        let existing = b"{\"updated_at\":\"keep\",\"rooms\":[]}\n";
        crate::atomic_file::write_atomic(&temp.path().join("rooms/rooms.json"), existing).unwrap();

        let mut config = Config::default();
        for i in 0..40 {
            config.chats.push(crate::config::ChatConfig {
                name: format!("Room {i}"),
                enabled: true,
                ..Default::default()
            });
        }

        let scan = joined(vec![scan_row("Room A", 0, None)]);

        let error = publish_joined(temp.path(), &scan, &config).unwrap_err();
        assert!(
            error.contains("the scan named only 1 rooms while 40 are managed"),
            "{error}"
        );
        assert!(error.contains("search filter"), "{error}");
        assert!(error.contains("Search button"), "{error}");
        assert!(error.contains("preserved"), "{error}");
        assert_eq!(
            std::fs::read(temp.path().join("rooms/rooms.json")).unwrap(),
            existing
        );
    }

    #[test]
    fn plausibility_guard_allows_a_normal_scan() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config::default();
        let scan = joined(vec![
            scan_row("Room A", 0, None),
            scan_row("Room B", 1, None),
            scan_row("Room C", 2, None),
        ]);

        let file = publish_joined(temp.path(), &scan, &config).unwrap();
        assert_eq!(file.rooms.len(), 3);
    }

    #[test]
    fn synced_invalid_slugs_are_derived_before_any_consumer_sees_them() {
        let temp = tempfile::tempdir().unwrap();
        let invalid = [
            "../../outside",
            "/absolute",
            "..",
            "Upper",
            "a_b",
            "",
            "자료",
        ];
        let mut entries: Vec<_> = invalid
            .iter()
            .enumerate()
            .map(|(index, slug)| {
                serde_json::json!({
                    "name": format!("Room {index}"), "slug": slug,
                    "managed": true, "send_allowed": false, "priority": "medium"
                })
            })
            .collect();
        // A valid later room already owns the first invalid room's natural slug.
        entries.push(serde_json::json!({
            "name": "Existing", "slug": "room-0",
            "managed": true, "send_allowed": false, "priority": "medium"
        }));
        let raw =
            serde_json::to_vec(&serde_json::json!({"updated_at": "x", "rooms": entries})).unwrap();
        crate::atomic_file::write_atomic(&temp.path().join("rooms/rooms.json"), &raw).unwrap();
        let file = read_rooms_file(temp.path()).unwrap().unwrap();
        assert_eq!(file.rooms.last().unwrap().slug, "room-0");
        let mut taken = HashSet::from(["room-0".to_string()]);
        for room in &file.rooms[..invalid.len()] {
            assert_eq!(room.slug, slug_for(&room.name, &taken));
            assert!(valid_slug(&room.slug));
            let path = temp
                .path()
                .join("messages")
                .join(&room.slug)
                .join("envelope.json");
            assert!(path.starts_with(temp.path().join("messages")));
            taken.insert(room.slug.clone());
        }
        let reread = read_rooms_file(temp.path()).unwrap().unwrap();
        assert_eq!(
            file.rooms.iter().map(|r| &r.slug).collect::<Vec<_>>(),
            reread.rooms.iter().map(|r| &r.slug).collect::<Vec<_>>()
        );
    }

    #[test]
    fn reads_rooms_file_written_before_last_activity_existed() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = br#"{"updated_at": "2026-08-01T00:00:00+09:00", "rooms": [{"name":"x","slug":"x","managed":true,"send_allowed":false,"priority":"medium"}]}"#;
        crate::atomic_file::write_atomic(&temp.path().join("rooms/rooms.json"), legacy).unwrap();

        let file = read_rooms_file(temp.path()).unwrap().unwrap();
        assert_eq!(file.rooms.len(), 1);
        assert_eq!(file.rooms[0].last_activity, None);
        assert_eq!(file.rooms[0].scan_row, None);
        assert_eq!((file.unnamed_rows, file.scan_passes), (0, 0));
    }

    // -----------------------------------------------------------------
    // Same-titled rooms: exactly one row carries the title, or nothing is done

    fn twins() -> JoinedScan {
        joined(vec![
            scan_row("Garden Club", 0, Some(RoomKind::Group)),
            scan_row("Chess Circle", 1, Some(RoomKind::Direct)),
            scan_row("Garden Club", 2, Some(RoomKind::Direct)),
            scan_row("Book Swap", 3, Some(RoomKind::Group)),
        ])
    }

    fn config_with(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn a_title_on_two_rows_is_published_once_as_ambiguous() {
        let config = config_with(
            "chats:\n  - {name: Garden Club, enabled: true, priority: high, send_allowed: true}\n",
        );
        let rooms = merge(&twins(), &config, None);
        let names: Vec<&str> = rooms.iter().map(|room| room.name.as_str()).collect();
        assert_eq!(names, ["Garden Club", "Chess Circle", "Book Swap"]);
        let garden = &rooms[0];
        assert!(garden.ambiguous);
        // Managed as configured, never sendable, and no preview or date
        // that belongs to one of the two rooms.
        assert!(garden.managed && !garden.send_allowed);
        assert_eq!(garden.priority, "high");
        assert_eq!(garden.scan_row, Some(0));
        assert_eq!(
            (
                garden.last_message.as_deref(),
                garden.last_activity.as_deref()
            ),
            (None, None)
        );
        assert!(rooms[1..].iter().all(|room| !room.ambiguous));
        // NFC: the same title in either normalization form is one title.
        let decomposed: String = "가든 모임".nfd().collect();
        let scan = joined(vec![
            scan_row("가든 모임", 0, Some(RoomKind::Group)),
            scan_row(&decomposed, 1, Some(RoomKind::Group)),
        ]);
        let found = by_title(&scan, &Config::default());
        assert_eq!(found.len(), 1);
        assert!(found[0].1);
    }

    /// The config and the preserved rooms are matched by
    /// the NFC title the grouping uses, not by the scanned bytes.
    #[test]
    fn config_lookups_compare_titles_in_nfc() {
        let decomposed: String = "가든 모임".nfd().collect();
        let config = config_with(
            "chats:\n  - {name: 가든 모임, enabled: true, priority: high, send_allowed: true, kind: direct}\n",
        );
        // The configured kind pins one of two rows whose titles KakaoTalk
        // reports decomposed.
        let scan = joined(vec![
            scan_row(&decomposed, 0, Some(RoomKind::Group)),
            scan_row(&decomposed, 1, Some(RoomKind::Direct)),
        ]);
        let rooms = merge(&scan, &config, None);
        assert_eq!(rooms.len(), 1, "no preserved copy of the configured room");
        let room = &rooms[0];
        assert_eq!(room.name, "가든 모임", "the configured name is published");
        assert!(!room.ambiguous && room.managed && room.send_allowed);
        assert_eq!((room.priority.as_str(), room.scan_row), ("high", Some(1)));
    }

    #[test]
    fn a_configured_kind_that_picks_out_one_row_publishes_that_row() {
        for (kind, row) in [("direct", 2), ("group", 0)] {
            let config = config_with(&format!(
                "chats:\n  - {{name: Garden Club, enabled: true, priority: medium, send_allowed: true, kind: {kind}}}\n"
            ));
            let rooms = merge(&twins(), &config, None);
            let garden = rooms
                .iter()
                .find(|room| room.name == "Garden Club")
                .unwrap();
            assert!(!garden.ambiguous, "{kind}");
            assert!(garden.send_allowed, "{kind}");
            assert_eq!(garden.scan_row, Some(row), "{kind}");
            assert_eq!(garden.last_message, Some(format!("preview {row}")));
            assert_eq!(
                rooms
                    .iter()
                    .filter(|room| room.name == "Garden Club")
                    .count(),
                1
            );
        }
        // Two rows of the configured kind, or a row whose kind is unknown,
        // or no row of that kind: still ambiguous.
        let config = config_with(
            "chats:\n  - {name: Garden Club, enabled: true, priority: medium, send_allowed: true, kind: direct}\n",
        );
        for rows in [
            vec![
                scan_row("Garden Club", 0, Some(RoomKind::Direct)),
                scan_row("Garden Club", 1, Some(RoomKind::Direct)),
            ],
            vec![
                scan_row("Garden Club", 0, None),
                scan_row("Garden Club", 1, Some(RoomKind::Direct)),
            ],
            vec![
                scan_row("Garden Club", 0, Some(RoomKind::Group)),
                scan_row("Garden Club", 1, Some(RoomKind::Group)),
            ],
        ] {
            let scan = joined(rows.clone());
            let found = by_title(&scan, &config);
            assert_eq!(found.len(), 1);
            assert!(found[0].1, "{rows:?}");
        }
        // A title on one row needs no kind.
        let scan = joined(vec![scan_row("Chess Circle", 0, None)]);
        let found = by_title(&scan, &Config::default());
        assert!(!found[0].1);
    }

    #[test]
    fn the_ambiguous_mark_is_written_only_when_true_and_old_files_still_read() {
        let config = config_with(
            "chats:\n  - {name: Garden Club, enabled: true, priority: medium, send_allowed: false}\n",
        );
        let temp = tempfile::tempdir().unwrap();
        let file = publish_joined(temp.path(), &twins(), &config).unwrap();
        assert!(file.rooms[0].ambiguous);
        let raw: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("rooms/rooms.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["rooms"][0]["ambiguous"], true);
        assert_eq!(raw["rooms"][0]["managed"], true);
        assert_eq!(raw["rooms"][0]["send_allowed"], false);
        assert!(raw["rooms"][1].get("ambiguous").is_none());
        // A file from before the field existed has no mark: nothing is ambiguous.
        let legacy = br#"{"updated_at": "x", "rooms": [{"name":"x","slug":"x","managed":true,"send_allowed":true,"priority":"medium"}]}"#;
        crate::atomic_file::write_atomic(&temp.path().join("rooms/rooms.json"), legacy).unwrap();
        assert!(!read_rooms_file(temp.path()).unwrap().unwrap().rooms[0].ambiguous);
    }

    /// The native scan of a chat list with same-titled rooms publishes,
    /// where it used to abort.
    #[test]
    fn a_native_scan_with_duplicate_titles_publishes() {
        let row = |index: usize, labels: &[&str]| {
            let items: Vec<String> = labels
                .iter()
                .map(|label| format!(r#"{{"role":"AXStaticText","value":"{label}"}}"#))
                .collect();
            format!(r#"{{"index":{index},"items":[{}]}}"#, items.join(","))
        };
        let dump = format!(
            r#"{{"rows":[{},{},{},{}]}}"#,
            row(0, &["Garden Club", "12", "Sep 16"]),
            row(1, &["Chess Circle", "Sep 15"]),
            row(2, &["Garden Club", "Sep 14"]),
            row(3, &["Book Swap", "Sep 13"])
        );
        let scan =
            crate::native::extract_chats(&crate::native::parse_chats_dump(&dump).unwrap(), today())
                .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let file = publish_joined(temp.path(), &scan, &Config::default()).unwrap();
        let marks: Vec<(&str, bool)> = file
            .rooms
            .iter()
            .map(|room| (room.name.as_str(), room.ambiguous))
            .collect();
        assert_eq!(
            marks,
            [
                ("Garden Club", true),
                ("Chess Circle", false),
                ("Book Swap", false)
            ]
        );
    }
}
