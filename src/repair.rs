//! Repair the on-bus message store after an unstable message id: the same logical message
//! was re-emitted on many capture cycles, each copy with a new id and a
//! `sent_at` dated to its capture day. This module finds those content
//! duplicates and quarantines every copy but the best one per message.
//!
//! Empty-text envelopes with photos are kept outside the groups because
//! matching metadata cannot establish that two images are identical.
//!
//! Dedupe key: (room_slug, normalized sender, normalized text, time-of-day,
//! attachment signature). The id cannot be used — it was the churning
//! value. A key alone cannot
//! tell one message from two legitimately identical messages, so the keeper
//! count per key is the maximum count seen on any single capture date: two
//! identical messages posted the same minute coexisted in the read window
//! and were both written that day (with `#2` occurrence ids), while a
//! re-emitted single message never exceeds one copy per date. Among the
//! candidates, copies with an observed (not estimated) `sent_at` win, then
//! the earliest `captured_at` — the first capture is the closest to the
//! truth the store holds. When the keeper count is 2 or more (two
//! byte-identical messages coexisted in one read window), every copy of the
//! earliest max-count date is kept so the store retains the evidence for the
//! count and the repair is idempotent; the quarantined excess is provably
//! duplicate, but the true count of distinct messages may be higher than the
//! keeper count — byte-identical copies are indistinguishable, and this
//! repair keeps the defensible minimum rather than guessing. If the
//! candidates with an observed (non-estimated) `sent_at` span two or more
//! distinct calendar dates, the key cannot tell a re-emitted single message
//! from genuinely distinct messages that share sender/text/time-of-day (e.g.
//! a recurring bot post at a fixed time), so the whole group is treated as
//! ambiguous and every candidate is kept.
//!
//! "Keeper count" assumes the on-bus store was captured in daily mode (one
//! collection per local date). Under legacy interval mode, or from repeated
//! same-day runs, several captures of one re-emitted message can land in the
//! same date directory and inflate the keeper count above the true number of
//! distinct messages. Review the dry-run per-room counts before `--apply`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::atomic_file::rename_new;
use crate::cli_views::shown;
use crate::kakao::{
    canonical_time_key, comma_unread_time, is_unread_count, is_worded_unread_count,
    normalize_hash_input, strip_unread_prefix,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ContentKey {
    slug: String,
    sender: String,
    text: String,
    /// HH:MM of `sent_at` — the displayed time that survived every cycle.
    time_of_day: String,
    /// Sorted, comma-joined `attachments[].type` values (e.g. "" for none,
    /// "photo", "file,photo"). Two envelopes that differ here are different
    /// logical messages, not re-emitted copies of one another.
    attachments: String,
}

#[derive(Debug, Clone)]
struct Candidate {
    path: PathBuf,
    captured_at: String,
    /// First 10 chars (YYYY-MM-DD) of `captured_at`, i.e. the actual capture
    /// bucket. Falls back to the file's date directory if `captured_at` is
    /// too short to slice. Not the same thing as the message's `sent_at`
    /// date: an OBSERVED message keeps the same `sent_at`-derived directory
    /// across every re-emission, so that directory alone cannot tell
    /// repeated captures of one message apart.
    capture_date: String,
    estimated: bool,
    /// First 10 chars (YYYY-MM-DD) of `message.sent_at`. Only meaningful to
    /// compare across candidates where `estimated == false` — see the
    /// cross-date-observed check in `plan()`.
    sent_date: String,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct RepairStats {
    pub files_scanned: usize,
    pub kept: usize,
    pub quarantined: usize,
    pub skipped_unparseable: usize,
    /// Groups whose keeper count is 2 or more: two byte-identical messages
    /// coexisted in a read window (occurrence `#2`). The excess is provably
    /// duplicate, but the true distinct count may be higher than the keeper
    /// count — see the module header.
    pub ambiguous_groups: usize,
    /// room slug -> (kept, quarantined), for the report.
    pub per_room: HashMap<String, (usize, usize)>,
}

#[derive(Debug)]
pub struct RepairPlan {
    /// Files that stay where they are.
    pub keep: Vec<PathBuf>,
    /// Files to move into the quarantine dir, preserving their relative path.
    pub quarantine: Vec<PathBuf>,
    /// Files that could not be parsed; left in place, listed in the report.
    pub skipped: Vec<(PathBuf, String)>,
    pub stats: RepairStats,
    /// Root the relative paths in `quarantine` are relative to.
    pub messages_root: PathBuf,
    /// Only keepers in groups that will lose at least one copy.
    required_keepers: Vec<PathBuf>,
    digests: Digests,
}

/// Scan `messages_root` (<sync_root>/messages) and build the repair plan.
/// Pure with respect to the filesystem except for reading envelopes.
pub fn plan(messages_root: &Path) -> Result<RepairPlan, Refusal> {
    let mut groups: HashMap<ContentKey, Vec<Candidate>> = HashMap::new();
    let mut skipped = Vec::new();
    let mut files_scanned = 0;
    let mut keep = Vec::new();
    let mut per_room: HashMap<String, (usize, usize)> = HashMap::new();
    let mut digests = Digests::default();

    for (slug_name, date_dir, path) in envelope_files(messages_root)? {
        files_scanned += 1;
        match parse_envelope(&path, &slug_name, &date_dir, &mut digests) {
            // Empty photo envelopes have no content identifier. A matching
            // sender, minute and attachment list cannot establish a duplicate.
            Ok((key, candidate))
                if key.text.is_empty()
                    && key.attachments.split(',').any(|kind| kind == "photo") =>
            {
                per_room.entry(key.slug).or_default().0 += 1;
                keep.push(candidate.path);
            }
            Ok((key, candidate)) => groups.entry(key).or_default().push(candidate),
            Err(err) => skipped.push((path, err)),
        }
    }

    let mut quarantine = Vec::new();
    let mut required_keepers = Vec::new();
    let mut ambiguous_groups = 0;

    for (key, mut candidates) in groups {
        // Two or more distinct observed (exact) sent_at dates in one group
        // means the key can't distinguish a re-emitted message from genuinely
        // distinct messages (e.g. a daily bot post at the same time). Keep
        // everything rather than quarantine a real message.
        let mut observed_dates: Vec<&str> = candidates
            .iter()
            .filter(|c| !c.estimated)
            .map(|c| c.sent_date.as_str())
            .collect();
        observed_dates.sort_unstable();
        observed_dates.dedup();
        if observed_dates.len() >= 2 {
            ambiguous_groups += 1;
            for candidate in candidates {
                let entry = per_room.entry(key.slug.clone()).or_default();
                keep.push(candidate.path);
                entry.0 += 1;
            }
            continue;
        }

        // Keeper count: the most copies of this content ever seen inside one
        // captured_at date — the lower bound of distinct messages with this key.
        let mut per_date: HashMap<&str, usize> = HashMap::new();
        for candidate in &candidates {
            *per_date.entry(candidate.capture_date.as_str()).or_default() += 1;
        }
        let keep_count = per_date.values().copied().max().unwrap_or(1);
        if keep_count >= 2 {
            ambiguous_groups += 1;
        }

        // Observed dates beat estimated ones; then the earliest capture wins.
        candidates.sort_by(|a, b| {
            a.estimated
                .cmp(&b.estimated)
                .then_with(|| a.captured_at.cmp(&b.captured_at))
                .then_with(|| a.path.cmp(&b.path))
        });
        let keep_flags = select_keepers(&candidates, keep_count);
        let affected = keep_flags.contains(&false);
        for (i, candidate) in candidates.into_iter().enumerate() {
            let entry = per_room.entry(key.slug.clone()).or_default();
            if keep_flags[i] {
                if affected {
                    required_keepers.push(candidate.path.clone());
                }
                keep.push(candidate.path);
                entry.0 += 1;
            } else {
                quarantine.push(candidate.path);
                entry.1 += 1;
            }
        }
    }

    let stats = RepairStats {
        files_scanned,
        kept: keep.len(),
        quarantined: quarantine.len(),
        skipped_unparseable: skipped.len(),
        ambiguous_groups,
        per_room,
    };
    Ok(RepairPlan {
        keep,
        quarantine,
        skipped,
        stats,
        messages_root: messages_root.to_path_buf(),
        required_keepers,
        digests,
    })
}

/// Every envelope file under `messages_root` (`<slug>/<date>/<file>`), as
/// (slug dir, date dir, path). Files with an extension other than `.json`
/// are not envelopes.
/// A symbolic link at any level is refused: through one, a file can be
/// seen twice or lie anywhere, and every move would have to allow for it.
fn envelope_files(messages_root: &Path) -> Result<Vec<(String, String, PathBuf)>, Refusal> {
    let mut out = Vec::new();
    no_link(messages_root)?;
    // A media-only bus can have a manifest before the first message.
    if !messages_root
        .try_exists()
        .map_err(|err| unknown_type(messages_root, &err))?
    {
        return Ok(out);
    }
    for slug in entries(messages_root, std::fs::FileType::is_dir)? {
        let slug_name = slug.file_name().to_string_lossy().into_owned();
        for date in entries(&slug.path(), std::fs::FileType::is_dir)? {
            let date_dir = date.file_name().to_string_lossy().into_owned();
            for file in entries(&date.path(), std::fs::FileType::is_file)? {
                let path = file.path();
                if path.extension().is_some_and(|ext| ext != "json") {
                    continue;
                }
                out.push((slug_name.clone(), date_dir.clone(), path));
            }
        }
    }
    Ok(out)
}

/// The entries of a folder, none of them a link. Open and iteration errors
/// are refusals so a repair never accepts an incomplete scan.
fn entries(
    dir: &Path,
    keep: fn(&std::fs::FileType) -> bool,
) -> Result<Vec<std::fs::DirEntry>, Refusal> {
    let read = std::fs::read_dir(dir).map_err(|err| unknown_type(dir, &err))?;
    let mut out = Vec::new();
    for entry in read {
        let entry = entry.map_err(|err| unknown_type(dir, &err))?;
        let kind = entry
            .file_type()
            .map_err(|err| unknown_type(&entry.path(), &err))?;
        if kind.is_symlink() {
            return Err(link(&entry.path()));
        }
        if keep(&kind) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// Refuse a path that is itself a link, also one that leads nowhere. A
/// missing path is not a link.
pub fn no_link(path: &Path) -> Result<(), Refusal> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => Err(link(path)),
        Ok(_) => Ok(()),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(()),
        Err(err) => Err(unknown_type(path, &err)),
    }
}

fn link(path: &Path) -> Refusal {
    // One line: a wrapped step gets the backslash of a command.
    let step = "Put the real folder or file there or take the link out, then dry-run again";
    Refusal {
        why: format!("{} is a symbolic link", shown(path)),
        step: Some(step.into()),
    }
}

fn unknown_type(path: &Path, err: &std::io::Error) -> Refusal {
    Refusal {
        why: format!("cannot check {}: {err}", shown(path)),
        step: Some("Check that this account can read this folder".into()),
    }
}

/// Choose which candidates to keep. The candidate list arrives sorted:
/// observed (not estimated) `sent_at` first, then earliest `captured_at`.
///
/// `keep_count == 1` keeps the single globally best copy. `keep_count >= 2`
/// keeps EVERY copy of the earliest captured_at date that attains the max count,
/// so the store retains the evidence for the keeper count and a re-run on
/// the repaired store reaches the identical plan (idempotent — the naive
/// "best N" selection destroys the per-date evidence it relies on).
fn select_keepers(candidates: &[Candidate], keep_count: usize) -> Vec<bool> {
    let mut keep = vec![false; candidates.len()];
    if keep_count == 0 {
        return keep;
    }
    if keep_count == 1 {
        keep[0] = true;
        return keep;
    }
    let keeper_date = candidates
        .iter()
        .filter(|c| {
            candidates
                .iter()
                .filter(|other| other.capture_date == c.capture_date)
                .count()
                == keep_count
        })
        .map(|c| c.capture_date.as_str())
        .min();
    let Some(keeper_date) = keeper_date else {
        return keep;
    };
    for (i, candidate) in candidates.iter().enumerate() {
        if candidate.capture_date == keeper_date {
            keep[i] = true;
        }
    }
    keep
}

fn parse_envelope(
    path: &Path,
    slug_name: &str,
    date_dir: &str,
    digests: &mut Digests,
) -> Result<(ContentKey, Candidate), String> {
    let raw = digests
        .read(path)
        .map_err(|err| format!("cannot read: {err}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&raw).map_err(|err| format!("cannot parse: {err}"))?;
    let message = &json["message"];
    let sent_at = message["sent_at"]
        .as_str()
        .ok_or_else(|| "message.sent_at missing".to_string())?;
    let time_of_day = sent_at.get(11..16).unwrap_or("").to_string();
    if time_of_day.len() != 5 {
        return Err(format!("message.sent_at has no HH:MM: {sent_at}"));
    }
    let mut attachment_kinds: Vec<String> = message["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|attachment| attachment["type"].as_str().unwrap_or("?").to_string())
        .collect();
    attachment_kinds.sort_unstable();
    let attachments = attachment_kinds.join(",");
    let key = ContentKey {
        slug: slug_name.to_string(),
        sender: normalize_hash_input(message["sender"].as_str().unwrap_or("")),
        text: normalize_hash_input(message["text"].as_str().unwrap_or("")),
        time_of_day,
        attachments,
    };
    // Envelopes written before the field existed are all estimated.
    let estimated = message["sent_at_estimated"].as_bool().unwrap_or(true);
    let sent_date = sent_at.get(..10).unwrap_or("").to_string();
    let captured_at = message["captured_at"].as_str().unwrap_or("").to_string();
    let capture_date = captured_at.get(..10).unwrap_or(date_dir).to_string();
    let candidate = Candidate {
        path: path.to_path_buf(),
        captured_at,
        capture_date,
        estimated,
        sent_date,
    };
    Ok((key, candidate))
}

/// Why an apply stopped, and how many records are in the quarantine folder by
/// then. They stay there.
#[derive(Debug)]
pub struct Failure {
    pub moved: usize,
    pub why: String,
}

/// A failure before anything was moved.
impl From<String> for Failure {
    fn from(why: String) -> Self {
        Self { moved: 0, why }
    }
}

impl Failure {
    fn after(moved: usize, why: String) -> Self {
        Self { moved, why }
    }
}

/// A dry-run id covers both the records to move and the survivor evidence
/// for those moves. A fresh scan must agree before apply can proceed.
pub fn plan_id(moves: &[Vec<u8>]) -> String {
    let mut moves: Vec<&Vec<u8>> = moves.iter().collect();
    moves.sort();
    let mut hash = Sha256::new();
    for item in moves {
        hash.update((item.len() as u64).to_le_bytes());
        hash.update(item);
    }
    let digest = hash.finalize();
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// What `apply` moves, one entry per file: its path relative to the messages
/// folder and the digest of the content the plan was made from, so an
/// envelope edited in place is not the one that was reviewed.
pub fn message_moves(plan: &RepairPlan) -> Vec<Vec<u8>> {
    let entry = plan
        .digests
        .move_entry(&plan.messages_root, &plan.required_keepers);
    plan.quarantine.iter().map(entry).collect()
}

/// What `apply_senders` moves: envelopes, and manifest lines with their text.
pub fn sender_moves(plan: &SenderRepairPlan) -> Vec<Vec<u8>> {
    let lines: Vec<&str> = plan.manifest.split_inclusive('\n').collect();
    let envelopes = plan.envelopes.iter().filter(|record| record.2);
    let manifest = plan.manifest_lines.iter().filter(|line| line.2);
    let entry = plan
        .digests
        .move_entry(&plan.sync_root, &plan.required_keepers);
    envelopes
        .map(|envelope| entry(&envelope.0))
        .chain(
            manifest.map(|line| format!("{MANIFEST}\0{}\0{}", line.0, lines[line.0]).into_bytes()),
        )
        .collect()
}

/// What `apply_engines` moves, each with the native copy it was listed for.
pub fn engine_moves(plan: &EngineRepairPlan) -> Vec<Vec<u8>> {
    let entry = |path: &PathBuf| plan.digests.entry(path, &plan.sync_root);
    let pair = |pair: &(PathBuf, PathBuf, u32)| [entry(&pair.0), entry(&pair.1)].concat();
    plan.pairs.iter().map(pair).collect()
}

/// The content each envelope had when the plan was made, taken from the same
/// bytes the plan parsed.
#[derive(Debug, Default)]
struct Digests(HashMap<PathBuf, String>);

impl Digests {
    fn read(&mut self, path: &Path) -> std::io::Result<String> {
        let raw = std::fs::read_to_string(path)?;
        self.0.insert(path.to_path_buf(), digest(raw.as_bytes()));
        Ok(raw)
    }

    /// The raw bytes of the path, a NUL, and the digest, which has a fixed
    /// length. The display form of a path can be the same for two files.
    fn entry(&self, path: &Path, root: &Path) -> Vec<u8> {
        let content = self.0.get(path).map_or("", String::as_str);
        let path = path.strip_prefix(root).unwrap_or(path);
        [path.as_os_str().as_bytes(), b"\0", content.as_bytes()].concat()
    }

    /// Bind the affected keepers to the dry run without counting them as
    /// moves. Compute their order-independent id once per scan.
    fn move_entry<'a>(
        &'a self,
        root: &'a Path,
        keepers: &[PathBuf],
    ) -> impl Fn(&PathBuf) -> Vec<u8> + 'a {
        let kept = plan_id(
            &keepers
                .iter()
                .map(|p| self.entry(p, root))
                .collect::<Vec<_>>(),
        );
        move |path| {
            let mut entry = self.entry(path, root);
            entry.extend_from_slice(kept.as_bytes());
            entry
        }
    }

    /// Fails unless `file` holds what `listed` held when the plan was made.
    fn check(&self, listed: &Path, file: &Path) -> Result<(), String> {
        let mut now = Vec::new();
        crate::atomic_file::open_regular(file)
            .and_then(|mut f| f.read_to_end(&mut now))
            .map_err(|err| format!("cannot read {}: {err}", shown(file)))?;
        if self.0.get(listed) == Some(&digest(&now)) {
            return Ok(());
        }
        Err(format!(
            "{} changed after it was listed; it was not moved",
            shown(listed)
        ))
    }

    fn check_all<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>) -> Result<(), String> {
        paths
            .into_iter()
            .try_for_each(|path| self.check(path, path))
    }
}

fn digest(raw: &[u8]) -> String {
    format!("{:x}", Sha256::digest(raw))
}

const REPORT: &str = "repair-report.json";

/// Execute a plan: move every quarantined file under `quarantine_dir`,
/// preserving its path relative to the messages root, and write the report.
pub fn apply(plan: &RepairPlan, quarantine_dir: &Path) -> Result<(), Failure> {
    plan.places()
        .check_targets(quarantine_dir)
        .map_err(|refusal| refusal.why)?;
    if plan.quarantine.is_empty() {
        return Ok(());
    }
    let report_path = quarantine_dir.join(REPORT);
    // Older repairs can ignore the store lock. Check every affected group
    // before moving anything, including the copies that must stay put.
    plan.digests
        .check_all(plan.quarantine.iter().chain(&plan.required_keepers))?;
    create_quarantine(quarantine_dir)?;
    move_into_quarantine(
        &plan.messages_root,
        &plan.quarantine,
        &plan.digests,
        quarantine_dir,
    )?;
    let stats = &plan.stats;
    let write_report = || {
        let report = serde_json::to_string_pretty(stats)
            .map_err(|err| format!("cannot serialize report: {err}"))?;
        std::fs::File::create_new(&report_path)
            .and_then(|mut file| file.write_all(report.as_bytes()))
            .map_err(|err| format!("cannot write {}: {err}", shown(&report_path)))
    };
    write_report().map_err(|why| Failure::after(plan.quarantine.len(), why))
}

/// Move every one of `paths` (all under `root`) to the same relative path
/// under `quarantine_dir`. Never overwrites; nothing is deleted. Stops at a
/// file that no longer holds the content it was listed with.
fn move_into_quarantine(
    root: &Path,
    paths: &[PathBuf],
    digests: &Digests,
    quarantine_dir: &Path,
) -> Result<(), Failure> {
    for (moved, path) in paths.iter().enumerate() {
        let target = quarantine_target(root, path, quarantine_dir)
            .map_err(|why| Failure::after(moved, why))?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                Failure::after(moved, format!("cannot create {}: {err}", shown(parent)))
            })?;
        }
        move_listed(path, &target, digests)
            .map_err(|failure| Failure::after(moved + failure.moved, failure.why))?;
    }
    Ok(())
}

/// A quarantine folder must be new, so nothing in it can be occupied or lead
/// to another place. A link takes the name too, wherever it leads. The part
/// that is still to be made must stay below the folder whose volume
/// `Places::check` compares, and nothing can be made below a dangling link.
pub fn new_quarantine(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => return Err(taken(dir)),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(format!("cannot check {}: {err}", shown(dir))),
    }
    for missing in dir.ancestors().take_while(|path| device(path).is_none()) {
        if missing.ends_with("..") {
            return Err(format!(
                "{} goes up (..) from a folder that does not exist",
                shown(dir)
            ));
        }
        if missing.is_symlink() {
            return Err(format!(
                "{} is a symbolic link that leads nowhere",
                shown(missing)
            ));
        }
    }
    Ok(())
}

fn taken(dir: &Path) -> String {
    format!(
        "{} exists already; a quarantine folder must be new",
        shown(dir)
    )
}

/// Make the folder before the first write into it. Stops when it exists.
fn create_quarantine(dir: &Path) -> Result<(), String> {
    let make = || {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir(dir)
    };
    make().map_err(|err| match err.kind() {
        ErrorKind::AlreadyExists => taken(dir),
        _ => format!("cannot create {}: {err}", shown(dir)),
    })
}

/// Preflight and the actual move must compute exactly the same path.
fn quarantine_target(root: &Path, path: &Path, quarantine_dir: &Path) -> Result<PathBuf, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| format!("{} is outside {}", shown(path), shown(root)))?;
    Ok(quarantine_dir.join(relative))
}

/// Move one file, checking what was moved rather than what was there before:
/// the rename takes the file away from other writers first. A changed file
/// goes back. Nothing another writer put at either place is replaced.
fn move_listed(path: &Path, target: &Path, digests: &Digests) -> Result<(), Failure> {
    match rename_new(path, target) {
        Ok(()) => digests
            .check(path, target)
            .map_err(|changed| match put_back(target, path) {
                Ok(()) => changed.into(),
                Err(why) => Failure::after(1, why),
            }),
        Err(err) => Err(cannot_move(path, target, &err).into()),
    }
}

/// Undo a rename. When that fails both files stay, and the error names them.
fn put_back(moved: &Path, path: &Path) -> Result<(), String> {
    rename_new(moved, path).map_err(|err| {
        let (path, moved) = (shown(path), shown(moved));
        if err.kind() == ErrorKind::AlreadyExists {
            format!("{path} was replaced while it was moved; the earlier file is {moved}")
        } else {
            format!("the earlier {path} is now {moved}: cannot move it back: {err}")
        }
    })
}

fn cannot_move(path: &Path, target: &Path, err: &std::io::Error) -> String {
    format!("cannot move {} -> {}: {err}", shown(path), shown(target))
}

/// Why a repair is refused before its first write. Without a step of its own
/// the plain dry run is the next one.
#[derive(Debug)]
pub struct Refusal {
    pub why: String,
    pub step: Option<String>,
}

/// All three commands share the sync root, even when invoked via an alias
/// or for a media-only store. Lock its directory without creating a file.
pub fn lock_store(root: &Path) -> Result<std::fs::File, Refusal> {
    let dir = std::fs::File::open(root).map_err(|err| unknown_type(root, &err))?;
    dir.try_lock().map_err(|err| match err {
        std::fs::TryLockError::WouldBlock => Refusal {
            why: format!("another repair is running in {}", shown(root)),
            step: Some("Wait for that repair to finish, then dry-run again".into()),
        },
        std::fs::TryLockError::Error(err) => Refusal {
            why: format!("cannot lock {} for repair: {err}", shown(root)),
            step: Some("Check that the store supports file locking".into()),
        },
    })?;
    Ok(dir)
}

/// Where a plan moves and writes. A volume can be mounted at any folder of the
/// store, so each record's own folder counts, not the root.
#[derive(Default)]
pub struct Places<'a> {
    root: PathBuf,
    moves: Vec<&'a PathBuf>,
    report: bool,
    /// The folder of the manifest, when lines leave it.
    manifest: Option<PathBuf>,
}

impl RepairPlan {
    pub fn places(&self) -> Places<'_> {
        Places {
            root: self.messages_root.clone(),
            moves: self.quarantine.iter().collect(),
            report: !self.quarantine.is_empty(),
            manifest: None,
        }
    }
}

impl SenderRepairPlan {
    pub fn places(&self) -> Places<'_> {
        let moves = self.envelopes.iter().filter(|envelope| envelope.2);
        let lines = self.manifest_lines.iter().any(|line| line.2);
        Places {
            root: self.sync_root.clone(),
            moves: moves.map(|envelope| &envelope.0).collect(),
            report: false,
            manifest: lines.then(|| self.sync_root.join("media")),
        }
    }
}

impl EngineRepairPlan {
    pub fn places(&self) -> Places<'_> {
        Places {
            root: self.sync_root.clone(),
            moves: self.pairs.iter().map(|pair| &pair.0).collect(),
            ..Places::default()
        }
    }
}

// PATH_MAX includes the trailing NUL. macOS and Linux count bytes.
const PATH_MAX: usize = if cfg!(target_os = "macos") {
    1024
} else {
    4096
};

impl Places<'_> {
    // The CLI previews these paths, but library callers can also apply
    // a plan directly. Neither path may write before checking all targets.
    fn check_targets(&self, dir: &Path) -> Result<(), Refusal> {
        let mut longest = if self.report {
            dir.join(REPORT)
        } else if self.manifest.is_some() {
            dir.join(MANIFEST)
        } else {
            PathBuf::new()
        };
        for path in &self.moves {
            let target = quarantine_target(&self.root, path, dir)
                .map_err(|why| Refusal { why, step: None })?;
            if target.as_os_str().len() > longest.as_os_str().len() {
                longest = target;
            }
        }
        if longest.as_os_str().is_empty() {
            return Ok(());
        }
        // Every destination shares the same new directory prefix. Resolve
        // its existing ancestor once, including links and a relative cwd.
        let spelled = longest.as_os_str().len();
        let mut bytes = spelled;
        if spelled < PATH_MAX {
            for ancestor in dir.ancestors() {
                let base = if ancestor.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    ancestor
                };
                match base.canonicalize() {
                    Ok(existing) => {
                        let tail = longest
                            .strip_prefix(ancestor)
                            .expect("quarantine target below directory");
                        bytes = spelled.max(existing.join(tail).as_os_str().len());
                        break;
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(Refusal {
                            why: format!("cannot resolve quarantine folder {}: {err}", shown(base)),
                            step: Some("Check folder access and dry-run again".into()),
                        })
                    }
                }
            }
        }
        if bytes >= PATH_MAX {
            return Err(Refusal {
                why: format!(
                    "quarantine path is too long ({bytes} bytes, maximum {}): {}",
                    PATH_MAX - 1,
                    shown(&longest)
                ),
                step: Some("Choose a shorter --quarantine folder and dry-run again".into()),
            });
        }
        Ok(())
    }

    /// Everything that is known to fail, before the first write. `dir` is the
    /// new quarantine folder and `named` whether the user chose it. A move to
    /// another volume would be a copy and a removal, and a file written in
    /// between would be lost.
    pub fn check(
        &self,
        dir: &Path,
        named: bool,
        device: impl Fn(&Path) -> Option<u64>,
    ) -> Result<(), Refusal> {
        self.check_targets(dir)?;
        new_quarantine(dir).map_err(|why| Refusal {
            why,
            step: (!named).then(|| "Give --quarantine a new folder".into()),
        })?;
        let folders: BTreeSet<&Path> = self.moves.iter().filter_map(|path| path.parent()).collect();
        if let Some(first) = folders.first() {
            let volume = device(first);
            if let Some(other) = folders.iter().find(|folder| device(folder) != volume) {
                return Err(Refusal {
                    why: format!(
                        "the records to move are on more than one volume: {} and {}",
                        shown(first),
                        shown(other)
                    ),
                    step: Some("Bring these two folders onto one volume".into()),
                });
            }
            if dir.ancestors().find_map(&device) != volume {
                let (dir, first) = (shown(dir), shown(first));
                return Err(Refusal {
                    why: format!("{dir} is on another volume than {first}"),
                    step: (!named).then(|| {
                        format!("Give --quarantine a new folder on the volume of {first}")
                    }),
                });
            }
        }
        let writes = !folders.is_empty() || self.manifest.is_some();
        for folder in folders.iter().copied().chain(self.manifest.as_deref()) {
            if let Err(err) = writable(folder) {
                return Err(Refusal {
                    why: format!("cannot write in {}: {err}", shown(folder)),
                    step: Some("Make this folder writable for this account".into()),
                });
            }
        }
        // The quarantine folder is made in the nearest folder that exists.
        let above = dir.ancestors().find(|path| device(path).is_some());
        if let Some(above) = above.filter(|_| writes) {
            if let Err(err) = writable(above) {
                return Err(Refusal {
                    why: format!("cannot write in {}: {err}", shown(above)),
                    // The dry run would take the same default place again.
                    step: (!named).then(|| "Give --quarantine a new folder".into()),
                });
            }
        }
        Ok(())
    }
}

/// Whether this account can make and rename entries in `folder`.
fn writable(folder: &Path) -> rustix::io::Result<()> {
    use rustix::fs::{access, Access};
    access(folder, Access::WRITE_OK | Access::EXEC_OK)
}

/// The volume of an existing path.
pub fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|meta| meta.dev())
}

// ---------------------------------------------------------------------------
// Unread labels stored as senders
//
// Older readers could store an unread label as the sender and borrow a
// neighbouring clock. Only a confirmed copy justifies quarantine.

/// The manifest, relative to the sync root.
pub(crate) const MANIFEST: &str = "media/captured.jsonl";

#[derive(Debug)]
pub struct SenderRepairPlan {
    pub sync_root: PathBuf,
    /// Bad envelopes: (path, sender, a corrected copy exists).
    pub envelopes: Vec<(PathBuf, String, bool)>,
    /// Bad manifest lines: (0-based line index, sender, a corrected copy exists).
    pub manifest_lines: Vec<(usize, String, bool)>,
    /// Envelopes and manifest lines that could not be read or parsed. Kept
    /// as they are, never quarantined.
    pub unreadable: usize,
    /// The manifest exactly as read. `apply_senders` rewrites it only while
    /// it still reads the same (the relay appends to it concurrently).
    manifest: String,
    /// Corrected envelopes that justify removing bad copies.
    required_keepers: Vec<PathBuf>,
    digests: Digests,
}

/// The canonical time key of either joined unread label.
fn unread_label(sender: &str) -> Option<String> {
    let time = strip_unread_prefix(sender);
    (time.len() != sender.len()).then(|| canonical_time_key(time))
}

/// The native reader also accepts a clock with no space before AM/PM.
/// Expand it only for comparison with a stored HH:MM, never for hashing.
fn envelope_clock(clock: &str) -> String {
    for suffix in ["AM", "PM"] {
        if let Some(time) = clock.strip_suffix(suffix) {
            return canonical_time_key(&format!("{time} {suffix}"));
        }
    }
    canonical_time_key(clock)
}

struct SenderCopy {
    path: PathBuf,
    date: String,
    observed: Option<jiff::Timestamp>,
}

enum SenderRule {
    SameDate(String),
    UniqueByCapture(Option<jiff::Timestamp>),
}

/// List wrong message and manifest senders without changing the store.
/// Joined labels match clean copies by room, normalized text and clock.
/// Two-line labels and dated comma records also require the same date.
/// An estimated comma record needs exactly one observed copy sent by
/// capture time, regardless of date. Messages labelled only "Unread N"
/// stay in place. Manifest matches use room, NFC name and size, plus the
/// label clock for joined labels only.
pub fn plan_senders(sync_root: &Path) -> Result<SenderRepairPlan, Refusal> {
    let mut clean = HashMap::<_, Vec<SenderCopy>>::new();
    let mut envelopes = Vec::new();
    let mut bad = Vec::new();
    let mut unreadable = 0;
    let mut digests = Digests::default();
    for (slug_dir, _, path) in envelope_files(&sync_root.join("messages"))? {
        let Some(json) = digests
            .read(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        else {
            unreadable += 1;
            continue;
        };
        let message = &json["message"];
        let slug = message["room_slug"]
            .as_str()
            .unwrap_or(&slug_dir)
            .to_string();
        let text = normalize_hash_input(message["text"].as_str().unwrap_or(""));
        let sender = message["sender"].as_str().unwrap_or("");
        let sent = message["sent_at"].as_str().unwrap_or("");
        let date = sent.get(..10).unwrap_or("").to_string();
        // Envelopes written before this field existed are estimates.
        let estimated = message["sent_at_estimated"].as_bool().unwrap_or(true);
        if is_worded_unread_count(sender.trim()) {
            envelopes.push((path, sender.to_string(), false));
        } else if let Some(clock) = comma_unread_time(sender) {
            let rule = if estimated {
                SenderRule::UniqueByCapture(
                    message["captured_at"]
                        .as_str()
                        .and_then(crate::state::parse_rfc3339),
                )
            } else {
                SenderRule::SameDate(date)
            };
            bad.push((
                path,
                sender.to_string(),
                (slug, text, envelope_clock(clock)),
                rule,
            ));
        } else if let Some(label) = unread_label(sender) {
            bad.push((
                path,
                sender.to_string(),
                (slug, text, label),
                SenderRule::SameDate(date),
            ));
        } else if let Some(hhmm) = sent.get(11..16) {
            let observed = if estimated || sender.trim().is_empty() || is_unread_count(sender) {
                None
            } else {
                crate::state::parse_rfc3339(sent)
            };
            clean
                .entry((slug, text, hhmm.to_string()))
                .or_default()
                .push(SenderCopy {
                    path,
                    date,
                    observed,
                });
        }
    }

    let mut keepers = BTreeSet::new();
    for (path, sender, key, rule) in bad {
        let copies = clean.get(&key).into_iter().flatten();
        let corrected = match rule {
            SenderRule::SameDate(date) => {
                let mut same_day = copies.filter(|copy| copy.date == date).peekable();
                let found = same_day.peek().is_some();
                keepers.extend(same_day.map(|copy| &copy.path));
                found
            }
            SenderRule::UniqueByCapture(Some(limit)) => {
                let mut eligible =
                    copies.filter(|copy| copy.observed.is_some_and(|at| at <= limit));
                if let (Some(copy), None) = (eligible.next(), eligible.next()) {
                    keepers.insert(&copy.path);
                    true
                } else {
                    false
                }
            }
            SenderRule::UniqueByCapture(None) => false,
        };
        envelopes.push((path, sender, corrected));
    }
    let required_keepers = keepers.into_iter().cloned().collect();
    envelopes.sort();

    let manifest_path = sync_root.join(MANIFEST);
    let manifest = match std::fs::read_to_string(&manifest_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(Refusal {
                why: format!("cannot read {}: {err}", shown(&manifest_path)),
                step: Some("Check that this account can read this file".into()),
            })
        }
    };
    let mut clean = HashSet::new();
    let mut clean_untimed = HashSet::new();
    let mut bad = Vec::new();
    // Keep physical line numbers here. Quarantining only the newest link
    // would expose the earlier copy of the same bad sender again.
    for (index, line) in manifest.split_inclusive('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line.trim_end()) else {
            unreadable += 1;
            continue;
        };
        let key = |time: Option<String>| {
            (
                entry["room_slug"].as_str().unwrap_or("").to_string(),
                entry["name"]
                    .as_str()
                    .unwrap_or("")
                    .nfc()
                    .collect::<String>(),
                entry["size_bytes"].as_u64(),
                time,
            )
        };
        let sender = entry["sender"].as_str().unwrap_or("");
        let own_time = entry["time_raw"].as_str().map(canonical_time_key);
        match unread_label(sender) {
            Some(label) => bad.push((index, sender.to_string(), key(Some(label)))),
            None if is_unread_count(sender) => {
                bad.push((index, sender.to_string(), key(None)));
            }
            None => {
                clean_untimed.insert(key(None));
                if own_time.is_some() {
                    clean.insert(key(own_time));
                }
            }
        }
    }
    let manifest_lines = bad
        .into_iter()
        .map(|(index, sender, key)| {
            let corrected = if key.3.is_none() {
                clean_untimed.contains(&key)
            } else {
                clean.contains(&key)
            };
            (index, sender, corrected)
        })
        .collect();

    Ok(SenderRepairPlan {
        sync_root: sync_root.to_path_buf(),
        envelopes,
        manifest_lines,
        unreadable,
        manifest,
        required_keepers,
        digests,
    })
}

/// Quarantine every bad record that has a corrected copy: the manifest is
/// rewritten atomically under the manifest lock without those lines (saved first to
/// `<quarantine_dir>/media/captured.jsonl`), then the envelopes move to
/// `<quarantine_dir>/messages/...`. A manifest or envelope that changed
/// since `plan_senders` read it aborts the whole run before anything is written.
/// With nothing to quarantine, nothing is touched.
pub fn apply_senders(plan: &SenderRepairPlan, quarantine_dir: &Path) -> Result<(), Failure> {
    plan.places()
        .check_targets(quarantine_dir)
        .map_err(|refusal| refusal.why)?;
    let moves: Vec<PathBuf> = plan
        .envelopes
        .iter()
        .filter(|envelope| envelope.2)
        .map(|envelope| envelope.0.clone())
        .collect();
    let drop: HashSet<usize> = plan
        .manifest_lines
        .iter()
        .filter(|line| line.2)
        .map(|line| line.0)
        .collect();
    // Held from the checks through the rewrite, so no append can land on the
    // old inode. The envelopes are checked after the wait for it.
    let lock = if drop.is_empty() {
        None
    } else {
        Some(crate::files::lock_manifest(&plan.sync_root)?)
    };
    let listed = plan.envelopes.iter().map(|envelope| &envelope.0);
    plan.digests
        .check_all(listed.chain(&plan.required_keepers))?;
    if !drop.is_empty() {
        let (mut kept, mut removed) = (String::new(), String::new());
        for (index, line) in plan.manifest.split_inclusive('\n').enumerate() {
            if drop.contains(&index) {
                removed.push_str(line);
            } else {
                kept.push_str(line);
            }
        }
        if !removed.ends_with('\n') {
            removed.push('\n');
        }
        let manifest_path = plan.sync_root.join(MANIFEST);
        let now = std::fs::read(&manifest_path)
            .map_err(|err| format!("cannot read {}: {err}", shown(&manifest_path)))?;
        if now != plan.manifest.as_bytes() {
            return Err(Failure::from(format!(
                "{} changed while repairing (concurrent append?); nothing written, re-run",
                shown(&manifest_path)
            )));
        }
        create_quarantine(quarantine_dir)?;
        let saved = quarantine_dir.join(MANIFEST);
        if let Some(parent) = saved.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create {}: {err}", shown(parent)))?;
        }
        let mut file = std::fs::File::create_new(&saved)
            .map_err(|err| format!("cannot create {}: {err}", shown(&saved)))?;
        file.write_all(removed.as_bytes())
            .map_err(|err| format!("cannot write {}: {err}", shown(&saved)))?;
        crate::atomic_file::write_atomic(&manifest_path, kept.as_bytes()).map_err(|err| {
            format!(
                "{err}; the manifest still has the lines copied to {}",
                shown(&saved)
            )
        })?;
    } else if !moves.is_empty() {
        create_quarantine(quarantine_dir)?;
    }
    std::mem::drop(lock);
    // The manifest lines are moved by now.
    move_into_quarantine(&plan.sync_root, &moves, &plan.digests, quarantine_dir)
        .map_err(|failure| Failure::after(drop.len() + failure.moved, failure.why))
}

// ---------------------------------------------------------------------------
// kmsg fallback copies of native messages
//
// While kmsg existed, a failed native read fell back to it, and kmsg
// re-filed messages native had already filed under different ids: kmsg
// dropped the meridiem on the English UI (`3:05` vs native `3:05 PM`, so an
// afternoon copy sits exactly 12 hours off) and estimated every `sent_at`
// from the read time. kmsg is gone; this repairs the
// copies already on the bus. The native copy stays, the kmsg copy is
// quarantined, nothing is deleted.
//
// A pair needs evidence a coincidence cannot produce: same `room_slug`, same
// normalized text, the kmsg envelope's `sent_at_estimated` true, and its
// time of day equal to the native copy's or exactly 12 hours off it, with
// the native copy dated within one day of the kmsg estimate. The sender is
// NOT compared: a parser fix can have changed it on one side. Same room and text without
// the time condition do not pair (short texts like `네` repeat legitimately).
// One native copy anchors at most one kmsg copy.

#[derive(Debug)]
struct EngineEnvelope {
    path: PathBuf,
    /// YYYY-MM-DD of `sent_at`.
    date: jiff::civil::Date,
    /// Hour*60+minute of `sent_at`'s time of day.
    minutes: u32,
    estimated: bool,
    is_kmsg: bool,
}

#[derive(Debug)]
pub struct EngineRepairPlan {
    pub sync_root: PathBuf,
    /// (kmsg copy to quarantine, native copy it duplicates, 0 or 12 hour
    /// offset between their times of day).
    pub pairs: Vec<(PathBuf, PathBuf, u32)>,
    pub kmsg_scanned: usize,
    pub native_scanned: usize,
    /// Envelopes that could not be read or parsed. Kept, never paired.
    pub unreadable: usize,
    digests: Digests,
}

/// Scan `<sync_root>/messages` and pair every estimated kmsg envelope with
/// the native envelope it re-filed. Reads only.
pub fn plan_engines(sync_root: &Path) -> Result<EngineRepairPlan, Refusal> {
    let mut groups: HashMap<(String, String), Vec<EngineEnvelope>> = HashMap::new();
    let mut kmsg_scanned = 0;
    let mut native_scanned = 0;
    let mut unreadable = 0;
    let mut digests = Digests::default();
    for (slug_dir, _, path) in envelope_files(&sync_root.join("messages"))? {
        let Some(json) = digests
            .read(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        else {
            unreadable += 1;
            continue;
        };
        let message = &json["message"];
        let is_kmsg = message["engine"].as_str() == Some(crate::kakao::ENGINE_KMSG);
        if is_kmsg {
            kmsg_scanned += 1;
        } else {
            native_scanned += 1;
        }
        let Some((date, minutes)) = message["sent_at"].as_str().and_then(sent_at_parts) else {
            unreadable += 1;
            continue;
        };
        let slug = message["room_slug"]
            .as_str()
            .unwrap_or(&slug_dir)
            .to_string();
        let text = normalize_hash_input(message["text"].as_str().unwrap_or(""));
        // Envelopes written before the field existed are all estimated.
        let estimated = message["sent_at_estimated"].as_bool().unwrap_or(true);
        groups
            .entry((slug, text))
            .or_default()
            .push(EngineEnvelope {
                path,
                date,
                minutes,
                estimated,
                is_kmsg,
            });
    }

    let mut pairs = Vec::new();
    for mut group in groups.into_values() {
        group.sort_by(|a, b| a.path.cmp(&b.path));
        let natives: Vec<&EngineEnvelope> = group.iter().filter(|e| !e.is_kmsg).collect();
        let mut anchored = vec![false; natives.len()];
        for kmsg in group.iter().filter(|e| e.is_kmsg && e.estimated) {
            for (i, native) in natives.iter().enumerate() {
                if anchored[i] {
                    continue;
                }
                let day_apart = kmsg.date.duration_since(native.date).as_secs().abs() <= 86_400;
                if !day_apart {
                    continue;
                }
                let offset = (kmsg.minutes as i64 - native.minutes as i64).rem_euclid(24 * 60);
                let hours = match offset {
                    0 => 0,
                    720 => 12,
                    _ => continue,
                };
                anchored[i] = true;
                pairs.push((kmsg.path.clone(), native.path.clone(), hours));
                break;
            }
        }
    }
    pairs.sort();

    Ok(EngineRepairPlan {
        sync_root: sync_root.to_path_buf(),
        pairs,
        kmsg_scanned,
        native_scanned,
        unreadable,
        digests,
    })
}

/// (date, minutes of day) of an RFC-3339 `sent_at`, or `None` when it has no
/// YYYY-MM-DD and HH:MM to take.
fn sent_at_parts(sent_at: &str) -> Option<(jiff::civil::Date, u32)> {
    let date = jiff::civil::Date::strptime("%Y-%m-%d", sent_at.get(..10)?).ok()?;
    let hhmm = sent_at.get(11..16)?;
    let hour: u32 = hhmm.get(..2)?.parse().ok()?;
    let minute: u32 = hhmm.get(3..5)?.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((date, hour * 60 + minute))
}

/// Quarantine every paired kmsg copy under `quarantine_dir`, preserving its
/// path relative to the sync root. The native copies stay; nothing is
/// deleted. With no pairs, nothing is touched.
pub fn apply_engines(plan: &EngineRepairPlan, quarantine_dir: &Path) -> Result<(), Failure> {
    plan.places()
        .check_targets(quarantine_dir)
        .map_err(|refusal| refusal.why)?;
    let listed = plan.pairs.iter().flat_map(|pair| [&pair.0, &pair.1]);
    plan.digests.check_all(listed)?;
    let moves: Vec<PathBuf> = plan.pairs.iter().map(|pair| pair.0.clone()).collect();
    if !moves.is_empty() {
        create_quarantine(quarantine_dir)?;
    }
    move_into_quarantine(&plan.sync_root, &moves, &plan.digests, quarantine_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A view without a terminal width, so every row is one line.
    fn shown(fill: impl Fn(&mut staix_cli_output::Report)) -> String {
        let mut report = staix_cli_output::Report::default();
        fill(&mut report);
        report.render(false).unwrap().join("\n")
    }

    #[allow(clippy::too_many_arguments)]
    fn write_envelope(
        root: &Path,
        slug: &str,
        date: &str,
        sender: &str,
        text: &str,
        hhmmss: &str,
        captured_at: &str,
        estimated: Option<bool>,
    ) -> PathBuf {
        let dir = root.join(slug).join(date);
        std::fs::create_dir_all(&dir).unwrap();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(captured_at, &mut hasher);
        let hash = format!("{:016x}", std::hash::Hasher::finish(&hasher));
        let path = dir.join(format!("{}-{}.json", hhmmss, hash));
        let estimated_field = match estimated {
            Some(value) => format!(", \"sent_at_estimated\": {value}"),
            None => String::new(),
        };
        std::fs::write(
            &path,
            format!(
                r#"{{"schema":"kakao-msg/v1","message":{{"id":"sha256:{hash}","chat":"{slug}","room_slug":"{slug}","sender":"{sender}","is_me":false,"text":"{text}","sent_at":"{date}T{hhmmss}+09:00"{estimated_field},"captured_at":"{captured_at}","engine":"kmsg","attachments":[]}}}}"#
            ),
        )
        .unwrap();
        path
    }

    #[test]
    fn reemitted_message_keeps_earliest_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "정나루",
            "deleted msg",
            "015900",
            "2026-08-16T17:56:20+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-23",
            "정나루",
            "deleted msg",
            "015900",
            "2026-08-23T15:53:01+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-31",
            "정나루",
            "deleted msg",
            "015900",
            "2026-08-31T03:01:13+09:00",
            None,
        );

        let plan = plan(&root).unwrap();
        assert_eq!(plan.stats.files_scanned, 3);
        assert_eq!(plan.stats.kept, 1);
        assert_eq!(plan.stats.quarantined, 2);
        // The earliest capture survives.
        assert!(plan.keep[0].to_string_lossy().contains("2026-08-16"));
    }

    #[test]
    fn observed_reemitted_copies_in_one_sent_date_dir_dedupe() {
        // Three OBSERVED copies of the same message, all with sent_at on
        // 2026-09-01 (so all land in the same date_dir), but captured on
        // three different later dates. Bucketing the keeper count by
        // date_dir (the bug) would count 3 copies in one bucket and keep
        // all of them; bucketing by capture_date must see 3 separate
        // buckets of 1 and keep only the earliest capture.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        write_envelope(
            &root,
            "room-a",
            "2026-09-01",
            "bot",
            "same text",
            "090000",
            "2026-09-02T03:00:00+09:00",
            Some(false),
        );
        write_envelope(
            &root,
            "room-a",
            "2026-09-01",
            "bot",
            "same text",
            "090000",
            "2026-09-03T03:00:00+09:00",
            Some(false),
        );
        write_envelope(
            &root,
            "room-a",
            "2026-09-01",
            "bot",
            "same text",
            "090000",
            "2026-09-04T03:00:00+09:00",
            Some(false),
        );

        let plan = plan(&root).unwrap();
        assert_eq!(plan.keep.len(), 1);
        assert_eq!(plan.quarantine.len(), 2);
        assert_eq!(plan.stats.ambiguous_groups, 0);
        // The earliest capture (2026-09-02) survives.
        let captured_at = std::fs::read_to_string(&plan.keep[0]).unwrap();
        assert!(captured_at.contains("2026-09-02T03:00:00+09:00"));
    }

    #[test]
    fn identical_same_minute_messages_keep_max_daily_count() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        // One copy on day 1, two copies on day 2 (the #2 occurrence arrived):
        // at least two distinct messages exist, so both survive the repair.
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "bot",
            "same text",
            "090000",
            "2026-08-16T03:00:00+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-17",
            "bot",
            "same text",
            "090000",
            "2026-08-17T03:00:00+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-17",
            "bot",
            "same text",
            "090000",
            "2026-08-17T03:00:01+09:00",
            None,
        );

        let plan = plan(&root).unwrap();
        assert_eq!(plan.stats.kept, 2);
        assert_eq!(plan.stats.quarantined, 1);
    }

    #[test]
    fn observed_date_beats_earlier_estimated_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "Alice",
            "hello",
            "101500",
            "2026-08-16T03:00:00+09:00",
            Some(false),
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-20",
            "Alice",
            "hello",
            "101500",
            "2026-08-20T03:00:00+09:00",
            None,
        );

        let plan = plan(&root).unwrap();
        assert_eq!(plan.stats.kept, 1);
        assert!(plan.keep[0].to_string_lossy().contains("2026-08-16"));
        // The observed copy is the one from 2026-08-16 anyway; force the
        // interesting case: observed copy captured later.
        let tmp2 = tempfile::tempdir().unwrap();
        let root2 = tmp2.path().join("messages");
        write_envelope(
            &root2,
            "room-a",
            "2026-08-16",
            "Alice",
            "hello",
            "101500",
            "2026-08-16T03:00:00+09:00",
            None,
        );
        write_envelope(
            &root2,
            "room-a",
            "2026-08-20",
            "Alice",
            "hello",
            "101500",
            "2026-08-20T03:00:00+09:00",
            Some(false),
        );
        let plan2 = super::plan(&root2).unwrap();
        assert_eq!(plan2.stats.kept, 1);
        assert!(plan2.keep[0].to_string_lossy().contains("2026-08-20"));
    }

    #[test]
    fn unparseable_files_are_left_in_place_and_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        let dir = root.join("room-a").join("2026-08-16");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bad.json"), "not json").unwrap();
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "Alice",
            "hello",
            "101500",
            "2026-08-16T03:00:00+09:00",
            None,
        );

        let plan = plan(&root).unwrap();
        assert_eq!(plan.stats.skipped_unparseable, 1);
        assert_eq!(plan.stats.kept, 1);
        assert!(plan.quarantine.is_empty());
    }

    #[test]
    fn repair_refuses_a_messages_root_that_cannot_be_opened_as_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        std::fs::write(&root, "placeholder").unwrap();

        let refusal = plan(&root).err().unwrap();
        assert!(refusal.why.contains("cannot check"));
        assert!(refusal.why.contains("messages"));
        assert!(refusal.step.is_some());
    }

    #[test]
    fn repair_ignores_expected_non_directory_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        let date = root.join("room-a").join("2026-08-16");
        std::fs::create_dir_all(&date).unwrap();
        std::fs::write(root.join("note.txt"), "ignored").unwrap();
        std::fs::write(root.join("room-a").join("note.txt"), "ignored").unwrap();
        std::fs::write(date.join("note.txt"), "ignored").unwrap();
        std::fs::create_dir(date.join("not-an-envelope.json")).unwrap();

        let plan = plan(&root).unwrap();
        assert_eq!(plan.stats.files_scanned, 0);
        assert_eq!(plan.stats.skipped_unparseable, 0);
    }

    #[test]
    fn ambiguous_group_keeps_the_max_count_date_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        // m = 2: two copies on day 1 (a genuine #2 occurrence), then one
        // re-emitted copy per later day. Both day-1 copies survive — that
        // date carries the evidence for the keeper count — and the plan is
        // idempotent: re-planning the repaired store must quarantine nothing.
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "bot",
            "same text",
            "090000",
            "2026-08-16T03:00:00+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "bot",
            "same text",
            "090000",
            "2026-08-16T03:00:01+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-17",
            "bot",
            "same text",
            "090000",
            "2026-08-17T03:00:00+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-18",
            "bot",
            "same text",
            "090000",
            "2026-08-18T03:00:00+09:00",
            None,
        );

        let plan = plan(&root).unwrap();
        assert_eq!(plan.stats.kept, 2);
        assert_eq!(plan.stats.quarantined, 2);
        assert_eq!(plan.stats.ambiguous_groups, 1);
        for path in &plan.keep {
            assert!(path.to_string_lossy().contains("2026-08-16"));
        }

        let quarantine = tmp.path().join("quarantine");
        apply(&plan, &quarantine).unwrap();
        let second = super::plan(&root).unwrap();
        assert_eq!(second.stats.quarantined, 0, "repair must be idempotent");
        assert_eq!(second.stats.kept, 2);
    }

    #[test]
    fn observed_same_time_on_different_days_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        // Two OBSERVED (not estimated) messages, same sender/text/time-of-day,
        // on different dates: a recurring bot post, not a re-emitted copy.
        write_envelope(
            &root,
            "room-a",
            "2026-09-01",
            "bot",
            "same text",
            "090000",
            "2026-09-01T09:00:05+09:00",
            Some(false),
        );
        write_envelope(
            &root,
            "room-a",
            "2026-09-02",
            "bot",
            "same text",
            "090000",
            "2026-09-02T09:00:05+09:00",
            Some(false),
        );

        let plan = plan(&root).unwrap();
        assert!(plan.quarantine.is_empty());
        assert_eq!(plan.keep.len(), 2);
        assert!(plan
            .keep
            .iter()
            .any(|p| p.to_string_lossy().contains("2026-09-01")));
        assert!(plan
            .keep
            .iter()
            .any(|p| p.to_string_lossy().contains("2026-09-02")));
        assert_eq!(plan.stats.ambiguous_groups, 1);
    }

    #[test]
    fn distinct_estimated_photos_at_the_same_minute_are_never_quarantined() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        for date in ["2026-09-01", "2026-09-02"] {
            let stamp = format!("{date}T09:00:00+09:00");
            let path = write_envelope(
                &root,
                "room-a",
                date,
                "bot",
                "",
                "090000",
                &stamp,
                Some(true),
            );
            let mut envelope: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            envelope["message"]["sent_at"] = stamp.into();
            envelope["message"]["attachments"] = serde_json::json!([{"type": "photo"}]);
            std::fs::write(path, envelope.to_string()).unwrap();
        }
        let plan = plan(&root).unwrap();
        assert!(plan.quarantine.is_empty());
        assert!(plan.skipped.is_empty());
        assert_eq!(plan.stats.kept, 2);
        assert_eq!(plan.stats.per_room["room-a"], (2, 0));
        let dir = tmp.path().join("quarantine");
        apply(&plan, &dir).unwrap();
        assert!(!dir.exists());
        assert!(plan.keep.iter().all(|path| path.is_file()));
    }

    #[test]
    fn different_attachments_are_not_grouped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        // Same room/sender/text/time-of-day, on different capture dates, but
        // one carries a photo attachment and the other none: the attachment
        // signature must keep them out of the same dedupe group, so neither
        // is quarantined as a re-emitted copy of the other.
        write_envelope(
            &root,
            "room-a",
            "2026-09-01",
            "bot",
            "same text",
            "090000",
            "2026-09-01T09:00:05+09:00",
            Some(true),
        );
        let dir = root.join("room-a").join("2026-09-02");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("090000-with-photo.json"),
            r#"{"schema":"kakao-msg/v1","message":{"id":"sha256:deadbeef","chat":"room-a","room_slug":"room-a","sender":"bot","is_me":false,"text":"same text","sent_at":"2026-09-02T09:00:05+09:00","sent_at_estimated":true,"captured_at":"2026-09-02T09:00:05+09:00","engine":"kmsg","attachments":[{"type":"photo","name":null,"path":null}]}}"#,
        )
        .unwrap();

        let plan = plan(&root).unwrap();
        assert!(plan.quarantine.is_empty());
        assert_eq!(plan.keep.len(), 2);
    }

    #[test]
    fn message_repair_checks_all_affected_keepers_before_the_first_move() {
        for change in ["moved", "edited", "link"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("messages");
            let dir = tmp.path().join("quarantine");
            for room in ["garden", "paper"] {
                for day in ["2026-08-16", "2026-08-17"] {
                    write_envelope(
                        &root,
                        room,
                        day,
                        "Robin",
                        "Green",
                        "101500",
                        &format!("{day}T03:00:00+09:00"),
                        Some(true),
                    );
                }
            }
            let plan = plan(&root).unwrap();
            assert_eq!((plan.keep.len(), plan.quarantine.len()), (2, 2));
            let keeper = &plan.keep[1];
            if change == "edited" {
                std::fs::write(keeper, "changed").unwrap();
            } else {
                let moved = tmp.path().join("moved.json");
                std::fs::rename(keeper, &moved).unwrap();
                if change == "link" {
                    std::os::unix::fs::symlink(moved, keeper).unwrap();
                }
            }
            let err = apply(&plan, &dir).unwrap_err();
            assert_eq!(err.moved, 0);
            assert!(err
                .why
                .contains(keeper.file_name().unwrap().to_str().unwrap()));
            assert!(!dir.exists() && plan.quarantine.iter().all(|p| p.exists()));
        }
    }

    #[test]
    fn message_repair_does_not_depend_on_unrelated_keepers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        let add = |room, day| {
            write_envelope(
                &root,
                room,
                day,
                "Robin",
                "Green",
                "101500",
                &format!("{day}T03:00:00+09:00"),
                Some(true),
            )
        };
        let kept = add("garden", "2026-08-16");
        let extra = add("garden", "2026-08-17");
        let unrelated = add("paper", "2026-08-16");
        let plan = plan(&root).unwrap();
        std::fs::remove_file(unrelated).unwrap();
        apply(&plan, &tmp.path().join("quarantine")).unwrap();
        assert!(kept.exists() && !extra.exists());
    }

    #[test]
    fn sender_repair_needs_the_corrected_envelope_before_writing() {
        let (tmp, bad, _) = senders_fixture();
        let plan = plan_senders(tmp.path()).unwrap();
        let dir = tmp.path().join("quarantine");
        let manifest = std::fs::read(tmp.path().join(MANIFEST)).unwrap();
        let corrected = std::fs::read_dir(bad.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("15:53:00-")
            })
            .unwrap();
        std::fs::remove_file(corrected).unwrap();
        let err = apply_senders(&plan, &dir).unwrap_err();
        assert_eq!(err.moved, 0);
        assert!(bad.exists() && !dir.exists());
        assert_eq!(std::fs::read(tmp.path().join(MANIFEST)).unwrap(), manifest);
    }

    #[test]
    fn apply_moves_duplicates_and_writes_report() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "Alice",
            "hello",
            "101500",
            "2026-08-16T03:00:00+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-23",
            "Alice",
            "hello",
            "101500",
            "2026-08-23T03:00:00+09:00",
            None,
        );

        let plan = plan(&root).unwrap();
        let quarantine = tmp.path().join("quarantine");
        apply(&plan, &quarantine).unwrap();

        assert!(root.join("room-a/2026-08-16").read_dir().unwrap().count() > 0);
        assert!(quarantine.join("room-a/2026-08-23").exists());
        assert!(root.join("room-a/2026-08-23").read_dir().unwrap().count() == 0);
        let report: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(quarantine.join("repair-report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(report["quarantined"], 1);
    }

    #[test]
    fn apply_refuses_a_quarantine_folder_that_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        write_envelope(
            &root,
            "room-a",
            "2026-08-16",
            "Alice",
            "hello",
            "101500",
            "2026-08-16T03:00:00+09:00",
            None,
        );
        write_envelope(
            &root,
            "room-a",
            "2026-08-23",
            "Alice",
            "hello",
            "101500",
            "2026-08-23T03:00:00+09:00",
            None,
        );

        let quarantine = tmp.path().join("quarantine");
        apply(&plan(&root).unwrap(), &quarantine).unwrap();

        // Re-create the same duplicate (same content -> same relative path)
        // and try to quarantine it into the already-populated directory.
        let duplicate = write_envelope(
            &root,
            "room-a",
            "2026-08-23",
            "Alice",
            "hello",
            "101500",
            "2026-08-23T03:00:00+09:00",
            None,
        );
        assert!(duplicate.exists());

        let err = apply(&plan(&root).unwrap(), &quarantine).unwrap_err().why;
        assert!(err.contains("must be new"), "unexpected error: {err}");
        assert!(
            duplicate.exists(),
            "source file must be left in place when the folder already exists"
        );
    }

    /// A sync root holding the unread-prefix shapes: per kind, one bad record with a
    /// corrected copy and one without. Returns (sync_root dir guard, the bad
    /// envelope that has a copy, the bad envelope that has none).
    fn senders_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let messages = tmp.path().join("messages");
        let date = "2026-10-03";
        // Bad: inherited 10:39, label 3:53 PM. Its corrected copy is 15:53.
        let fixed = write_envelope(
            &messages,
            "room-a",
            date,
            "1\\n3:53\u{202f}PM",
            "hello",
            "10:39:00",
            "2026-10-03T10:40:00+09:00",
            Some(false),
        );
        write_envelope(
            &messages,
            "room-a",
            date,
            "Nari Cho",
            "hello",
            "15:53:00",
            "2026-10-03T16:00:00+09:00",
            Some(false),
        );
        // Bad without a copy: same text at another minute, and the right
        // minute in another room, are not copies.
        let kept = write_envelope(
            &messages,
            "room-a",
            date,
            "2\\n2:43 PM",
            "no copy",
            "09:00:00",
            "2026-10-03T09:01:00+09:00",
            Some(false),
        );
        write_envelope(
            &messages,
            "room-a",
            date,
            "(me)",
            "no copy",
            "14:44:00",
            "2026-10-03T15:00:00+09:00",
            Some(false),
        );
        write_envelope(
            &messages,
            "room-b",
            date,
            "(me)",
            "no copy",
            "14:43:00",
            "2026-10-03T15:01:00+09:00",
            Some(false),
        );
        // Same room, text and HH:MM on another date is not the copy either.
        write_envelope(
            &messages,
            "room-a",
            "2026-10-02",
            "(me)",
            "no copy",
            "14:43:00",
            "2026-10-02T15:02:00+09:00",
            Some(false),
        );

        let name = "보고서.hwp";
        let nfd: String = name.nfd().collect();
        let lines = [
            serde_json::json!({"room_slug": "room-a", "sender": "Nari Cho", "name": "plan.pdf",
                "size_bytes": 1024, "time_raw": "11:44 AM"}),
            // Bad: borrowed 11:44 AM, label 3:55 PM.
            serde_json::json!({"room_slug": "room-a", "sender": "1\n3:55\u{202f}PM", "name": name,
                "size_bytes": 2048, "time_raw": "11:44 AM"}),
            // Its corrected copy: NFD name on disk, carried-forward (null) sender.
            serde_json::json!({"room_slug": "room-a", "sender": null, "name": nfd,
                "size_bytes": 2048, "time_raw": "3:55 PM"}),
            // Bad without a copy (the only clean line differs in size).
            serde_json::json!({"room_slug": "room-a", "sender": "2\n4:38 PM", "name": "notes.hwp",
                "size_bytes": 3072, "time_raw": "11:44 AM"}),
            serde_json::json!({"room_slug": "room-a", "sender": "Nari Cho", "name": "notes.hwp",
                "size_bytes": 9999, "time_raw": "4:38 PM"}),
            // Bad: a bare unread count as sender; its time was borrowed.
            serde_json::json!({"room_slug": "room-a", "sender": "1", "name": "budget.xlsx",
                "size_bytes": 4096, "time_raw": "3:55 PM"}),
            // Its corrected copy: a different time, since the bad line's was borrowed.
            serde_json::json!({"room_slug": "room-a", "sender": "Nari Cho", "name": "budget.xlsx",
                "size_bytes": 4096, "time_raw": "5:10 PM"}),
            // Bare count without a copy: the only clean line differs in size.
            serde_json::json!({"room_slug": "room-a", "sender": "12", "name": "memo.txt",
                "size_bytes": 512, "time_raw": "4:00 PM"}),
            serde_json::json!({"room_slug": "room-a", "sender": "Nari Cho", "name": "memo.txt",
                "size_bytes": 513, "time_raw": "4:00 PM"}),
        ];
        let manifest: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::create_dir_all(tmp.path().join("media")).unwrap();
        std::fs::write(tmp.path().join(MANIFEST), manifest).unwrap();
        (tmp, fixed, kept)
    }

    /// Every file under `root` with its bytes: the "changed nothing" check.
    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn estimated_comma_sender_needs_one_observed_copy_by_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        let bad = write_envelope(
            &root,
            "sample",
            "2026-10-04",
            "3:55 PM, Unread 7",
            "sample  text",
            "10:15:00",
            "2026-10-04T06:55:00Z",
            Some(true),
        );
        let add = |slug: &str, day: &str, sender: &str, time: &str, estimated| {
            write_envelope(
                &root,
                slug,
                day,
                sender,
                "sample text",
                time,
                &format!("{day}T{time}+09:00"),
                estimated,
            )
        };
        let planned = || {
            let before = snapshot(tmp.path());
            let plan = plan_senders(tmp.path()).unwrap();
            assert_eq!(snapshot(tmp.path()), before);
            plan
        };
        assert!(sender_moves(&planned()).is_empty());
        let other_day = "2026-10-03";
        add("sample", other_day, "Sample B", "15:55:00", Some(true));
        add("sample", other_day, "Sample B", "15:55:01", None);
        add("sample", other_day, "Unread 7", "15:55:02", Some(false));
        add("other", other_day, "Sample B", "15:55:03", Some(false));
        add("sample", other_day, "Sample B", "15:56:00", Some(false));
        // One second past capture, even though both clocks say 15:55.
        add("sample", "2026-10-04", "Sample B", "15:55:01", Some(false));
        assert!(sender_moves(&planned()).is_empty());

        let copy = add("sample", other_day, "Sample A", "15:55:04", Some(false));
        let plan = planned();
        assert_eq!(plan.required_keepers, std::slice::from_ref(&copy));
        assert_eq!(sender_moves(&plan).len(), 1);
        assert!(plan
            .envelopes
            .contains(&(bad.clone(), "3:55 PM, Unread 7".into(), true)));
        // Equality with capture is eligible, making this a two-copy case.
        let equal = add("sample", "2026-10-04", "Sample C", "15:55:00", Some(false));
        assert!(sender_moves(&planned()).is_empty());
        std::fs::remove_file(equal).unwrap();
        std::fs::write(&copy, b"{}").unwrap();
        let before = snapshot(tmp.path());
        assert!(apply_senders(&plan, &tmp.path().join("quarantine")).is_err());
        assert_eq!(snapshot(tmp.path()), before);
        assert!(bad.exists());
    }

    #[test]
    fn dated_comma_and_two_line_senders_keep_the_date_but_bare_messages_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("messages");
        let date = "2026-10-04";
        for (sender, time, estimated) in [
            ("3:55PM, Unread 6", "12:01:00", false),
            ("1\\n3:55 PM", "12:02:00", true),
            ("Unread 7", "12:03:00", true),
            ("Unread 84", "12:04:00", false),
            ("3:55 PM, Unread 8", "12:05:00", true),
        ] {
            write_envelope(
                &root,
                "sample",
                date,
                sender,
                "sample",
                time,
                "invalid",
                Some(estimated),
            );
        }
        let add_copy = |day: &str| {
            write_envelope(
                &root,
                "sample",
                day,
                "Sample A",
                "sample",
                "15:55:00",
                "2026-10-04T16:00:00+09:00",
                Some(false),
            )
        };
        add_copy("2026-10-03");
        let first = plan_senders(tmp.path()).unwrap();
        assert_eq!(first.envelopes.len(), 5);
        assert!(sender_moves(&first).is_empty());

        let keeper = add_copy(date);
        let plan = plan_senders(tmp.path()).unwrap();
        assert_eq!(sender_moves(&plan).len(), 2);
        assert_eq!(plan.required_keepers, [keeper]);
        let report = shown(|report| crate::cli_views::repair_senders(report, &plan, false));
        assert!(report.contains("3:55PM, Unread 6"));
        assert!(report.contains("Unread 84"));
        assert!(report
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("repeated text"));
        let quarantine = tmp.path().join("quarantine");
        apply_senders(&plan, &quarantine).unwrap();
        for (path, sender, moved) in plan.envelopes {
            assert_eq!(
                moved,
                matches!(sender.as_str(), "3:55PM, Unread 6" | "1\n3:55 PM")
            );
            assert_ne!(path.exists(), moved);
        }
    }

    #[test]
    fn manifest_unread_word_uses_the_clock_only_when_joined() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("messages")).unwrap();
        std::fs::create_dir(tmp.path().join("media")).unwrap();
        let line = |sender: &str, clock: &str| {
            let item = serde_json::json!({"room_slug":"sample", "sender":sender, "name":"sample.pdf",
                "size_bytes": 128, "time_raw":clock});
            format!("{item}\n")
        };
        let joined = line("3:55 PM, Unread 7", "11:10");
        let wrong = line("3:56 PM, Unread 7", "15:55");
        let bare = line("Unread 7", "11:12");
        let good = line("Sample A", "15:55");
        let manifest = tmp.path().join(MANIFEST);
        std::fs::write(&manifest, format!("{joined}{wrong}{bare}")).unwrap();
        assert!(sender_moves(&plan_senders(tmp.path()).unwrap()).is_empty());
        std::fs::write(&manifest, format!("{joined}{wrong}{bare}{good}")).unwrap();
        let before = snapshot(tmp.path());
        let plan = plan_senders(tmp.path()).unwrap();
        assert_eq!(snapshot(tmp.path()), before);
        assert_eq!(
            plan.manifest_lines,
            [
                (0, "3:55 PM, Unread 7".into(), true),
                (1, "3:56 PM, Unread 7".into(), false),
                (2, "Unread 7".into(), true),
            ]
        );
        let quarantine = tmp.path().join("quarantine");
        apply_senders(&plan, &quarantine).unwrap();
        assert_eq!(
            std::fs::read_to_string(&manifest).unwrap(),
            format!("{wrong}{good}")
        );
        assert_eq!(
            std::fs::read_to_string(quarantine.join(MANIFEST)).unwrap(),
            format!("{joined}{bare}")
        );
    }

    /// Dry run: every bad envelope and manifest line is listed
    /// with whether a corrected copy exists, and nothing is touched.
    #[test]
    fn sender_repair_lists_every_bad_record_and_its_copy() {
        let (tmp, fixed, kept) = senders_fixture();
        let before = snapshot(tmp.path());
        let plan = plan_senders(tmp.path()).unwrap();

        assert_eq!(plan.envelopes.len(), 2);
        assert!(plan
            .envelopes
            .contains(&(fixed.clone(), "1\n3:53\u{202f}PM".into(), true)));
        assert!(plan
            .envelopes
            .contains(&(kept.clone(), "2\n2:43 PM".into(), false)));
        assert_eq!(
            plan.manifest_lines,
            vec![
                (1, "1\n3:55\u{202f}PM".to_string(), true),
                (3, "2\n4:38 PM".to_string(), false),
                (5, "1".to_string(), true),
                (7, "12".to_string(), false),
            ]
        );
        let report = shown(|report| crate::cli_views::repair_senders(report, &plan, false));
        assert!(report.contains("Envelopes:          2 bad, 1 with a corrected copy, 1 without"));
        assert!(report.contains("Manifest lines:     4 bad, 2 with a corrected copy, 2 without"));
        for path in [&fixed, &kept] {
            let relative = path.strip_prefix(tmp.path()).unwrap();
            assert!(report.contains(&relative.display().to_string()), "{report}");
        }
        assert!(report.contains("move  media/captured.jsonl:2"), "{report}");
        assert!(report.contains("keep  media/captured.jsonl:4"), "{report}");
        assert!(report.contains("move  media/captured.jsonl:6"), "{report}");
        assert!(report.contains("keep  media/captured.jsonl:8"), "{report}");
        for apply in [false, true] {
            let report = shown(|report| crate::cli_views::repair_senders(report, &plan, apply));
            let last_move = report.rfind("  move  ").unwrap();
            assert!(last_move < report.find("  keep  ").unwrap(), "{report}");
        }
        assert_eq!(snapshot(tmp.path()), before, "a dry run writes nothing");
    }

    /// Apply: bad records with a copy are quarantined (the
    /// manifest rewritten without them, the removed lines saved), the rest
    /// stay, and a second apply changes nothing.
    #[test]
    fn sender_repair_apply_quarantines_only_corrected_records_once() {
        let (tmp, fixed, kept) = senders_fixture();
        let quarantine = tmp.path().join("quarantine/senders-1");
        let manifest_before = std::fs::read_to_string(tmp.path().join(MANIFEST)).unwrap();

        apply_senders(&plan_senders(tmp.path()).unwrap(), &quarantine).unwrap();

        assert!(!fixed.exists());
        assert!(quarantine
            .join(fixed.strip_prefix(tmp.path()).unwrap())
            .exists());
        assert!(kept.exists());
        let lines: Vec<&str> = manifest_before.lines().collect();
        let manifest = std::fs::read_to_string(tmp.path().join(MANIFEST)).unwrap();
        let keep = [0, 2, 3, 4, 6, 7, 8].map(|i| format!("{}\n", lines[i]));
        assert_eq!(manifest, keep.concat());
        assert_eq!(
            std::fs::read_to_string(quarantine.join(MANIFEST)).unwrap(),
            format!("{}\n{}\n", lines[1], lines[5])
        );

        let after_first = snapshot(tmp.path());
        let second = plan_senders(tmp.path()).unwrap();
        assert!(second.envelopes.iter().all(|envelope| !envelope.2));
        assert!(second.manifest_lines.iter().all(|line| !line.2));
        apply_senders(&second, &tmp.path().join("quarantine/senders-2")).unwrap();
        assert_eq!(
            snapshot(tmp.path()),
            after_first,
            "second apply changes nothing"
        );
    }

    /// A bare-count line pairs without a time (even a missing `time_raw`),
    /// and records that cannot be read are counted, not quarantined.
    #[test]
    fn sender_repair_pairs_bare_count_without_time_and_counts_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let messages = tmp.path().join("messages/room-a/2026-10-03");
        std::fs::create_dir_all(&messages).unwrap();
        std::fs::write(messages.join("broken.json"), "{not json").unwrap();
        let lines = [
            r#"{"room_slug":"room-a","sender":"3","name":"a.txt","size_bytes":1}"#,
            r#"{"room_slug":"room-a","sender":"Nari Cho","name":"a.txt","size_bytes":1}"#,
            "not json",
            "",
        ];
        std::fs::create_dir_all(tmp.path().join("media")).unwrap();
        std::fs::write(tmp.path().join(MANIFEST), lines.join("\n") + "\n").unwrap();
        let plan = plan_senders(tmp.path()).unwrap();
        assert_eq!(plan.manifest_lines, vec![(0, "3".to_string(), true)]);
        assert_eq!(plan.unreadable, 2);
        let report = shown(|report| crate::cli_views::repair_senders(report, &plan, false));
        assert!(report.contains("Unreadable (kept):  2"), "{report}");
    }

    #[test]
    fn sender_repair_quarantines_both_the_bad_capture_and_its_later_link() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join(MANIFEST);
        let mut first = crate::files::tests::manifest_sample();
        first.sender = Some("3".into());
        let mut corrected = crate::files::tests::manifest_sample();
        corrected.captured_at = "2026-09-02T12:02:00+09:00".into();
        let mut link = first.clone();
        link.message_id = Some("linked".into());
        let room = tmp.path().join("messages/room-z");
        std::fs::create_dir_all(&room).unwrap();
        std::fs::write(room.join("attachments.jsonl"), "{}\n{}\n").unwrap();
        for entry in [&first, &link] {
            crate::files::append_manifest(tmp.path(), entry).unwrap();
        }
        let linked = plan_senders(tmp.path()).unwrap();
        assert_eq!(linked.unreadable, 0);
        assert_eq!(
            linked.manifest_lines,
            [(0, "3".to_string(), false), (1, "3".to_string(), false)]
        );
        crate::files::append_manifest(tmp.path(), &corrected).unwrap();
        let plan = plan_senders(tmp.path()).unwrap();
        assert_eq!(
            plan.manifest_lines,
            [(0, "3".to_string(), true), (1, "3".to_string(), true)]
        );
        let quarantine = tmp.path().join("moved");
        apply_senders(&plan, &quarantine).unwrap();
        let line = |entry: &crate::files::Captured| serde_json::to_string(entry).unwrap() + "\n";
        assert_eq!(std::fs::read_to_string(manifest).unwrap(), line(&corrected));
        assert_eq!(
            std::fs::read_to_string(quarantine.join(MANIFEST)).unwrap(),
            line(&first) + &line(&link)
        );
        assert!(plan_senders(tmp.path()).unwrap().manifest_lines.is_empty());
    }

    /// A relay append between the read and the rename aborts the
    /// run before anything is written or moved.
    #[test]
    fn sender_repair_aborts_when_the_manifest_grew() {
        let (tmp, fixed, _) = senders_fixture();
        let plan = plan_senders(tmp.path()).unwrap();
        let path = tmp.path().join(MANIFEST);
        let mut grown = std::fs::read_to_string(&path).unwrap();
        grown.push_str("{\"room_slug\":\"room-a\",\"name\":\"late.pdf\"}\n");
        std::fs::write(&path, &grown).unwrap();

        let quarantine = tmp.path().join("quarantine/senders-1");
        let err = apply_senders(&plan, &quarantine).unwrap_err().why;
        assert!(err.contains("changed while repairing"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), grown);
        assert!(fixed.exists());
        assert!(!quarantine.join(MANIFEST).exists());
    }

    /// A record edited between the scan and the move is not moved, and
    /// nothing else of the plan is either.
    #[test]
    fn apply_refuses_what_changed_after_the_scan() {
        let (tmp, fixed, _) = senders_fixture();
        let plan = plan_senders(tmp.path()).unwrap();
        let manifest = std::fs::read_to_string(tmp.path().join(MANIFEST)).unwrap();
        let listed = std::fs::read_to_string(&fixed).unwrap();
        let quarantine = tmp.path().join("quarantine/senders-1");
        std::fs::write(&fixed, format!("{listed} ")).unwrap();
        let err = apply_senders(&plan, &quarantine).unwrap_err().why;
        assert!(err.contains("changed after it was listed"), "{err}");
        let path = tmp.path().join(MANIFEST);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), manifest);
        assert!(!quarantine.exists());

        // The same length is not the same manifest.
        std::fs::write(&fixed, &listed).unwrap();
        let edited = manifest.replacen("room-a", "room-b", 1);
        assert_ne!(edited, manifest);
        std::fs::write(&path, &edited).unwrap();
        let err = apply_senders(&plan, &quarantine).unwrap_err().why;
        assert!(err.contains("changed while repairing"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        assert!(fixed.exists() && !quarantine.exists());
    }

    /// An edit that lands after the first check: the moved file is checked
    /// again and goes back.
    #[test]
    fn a_file_changed_right_before_its_move_goes_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.json");
        let mut digests = Digests::default();
        std::fs::write(&path, "listed").unwrap();
        digests.read(&path).unwrap();
        std::fs::write(&path, "edited").unwrap();
        let quarantine = tmp.path().join("q");
        let run = || {
            let paths = std::slice::from_ref(&path);
            move_into_quarantine(tmp.path(), paths, &digests, &quarantine)
        };
        let err = run().unwrap_err();
        assert_eq!(err.moved, 0);
        let err = err.why;
        assert!(err.contains("changed after it was listed"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
        assert!(!quarantine.join("a.json").exists());

        std::fs::write(&path, "listed").unwrap();
        run().unwrap();
        assert!(!path.exists() && quarantine.join("a.json").exists());
    }

    /// A changed file goes back only to a free name. When a writer has taken
    /// it by then, both files stay and the error names them.
    #[test]
    fn going_back_never_replaces_a_new_file() {
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        // The terminal output shows a tab as a space, so the message escapes it.
        for (name, listed) in [("a b.json", "a b.json"), ("a\tb.json", r"a\tb.json")] {
            let tmp = tempfile::tempdir().unwrap();
            let (path, moved) = (tmp.path().join(name), tmp.path().join("q").join(name));
            std::fs::create_dir(tmp.path().join("q")).unwrap();
            std::fs::write(&moved, "earlier").unwrap();
            std::fs::write(&path, "new").unwrap();
            let why = put_back(&moved, &path).unwrap_err();
            assert_eq!(staix_cli_output::terminal_text(&why, true), why);
            assert_eq!(why.matches(listed).count(), 2, "{why}");
            for file in [&path, &moved] {
                assert!(why.contains(&crate::cli_views::shown(file)), "{why}");
            }
            assert_eq!(read(&path), "new");
            assert_eq!(read(&moved), "earlier");

            std::fs::remove_file(&path).unwrap();
            put_back(&moved, &path).unwrap();
            assert_eq!(read(&path), "earlier");
            assert!(!moved.exists());
        }
    }

    /// The folder cannot be made where a link that leads nowhere is in the
    /// way. A link to a folder is as good as the folder.
    #[test]
    fn a_new_quarantine_is_not_below_a_link_that_leads_nowhere() {
        let tmp = tempfile::tempdir().unwrap();
        let (link, real) = (tmp.path().join("link"), tmp.path().join("real"));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        for below in ["q", "q/r"] {
            let why = new_quarantine(&link.join(below)).unwrap_err();
            assert!(why.contains("link that leads nowhere"), "{why}");
        }
        std::fs::create_dir(&real).unwrap();
        new_quarantine(&link.join("q/r")).unwrap();
    }

    /// The place is taken after the check for it: the rename itself refuses.
    #[test]
    fn a_move_never_replaces_a_quarantined_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, target) = (tmp.path().join("a.json"), tmp.path().join("q.json"));
        std::fs::write(&path, "listed").unwrap();
        let mut digests = Digests::default();
        digests.read(&path).unwrap();
        std::fs::write(&target, "other").unwrap();
        assert_eq!(move_listed(&path, &target, &digests).unwrap_err().moved, 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "listed");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "other");
    }

    /// A volume can be mounted at each level. The second one is made up:
    /// everything under the mounted folder and under `other` is on device 2.
    #[test]
    fn the_volume_is_checked_for_each_record_to_move() {
        let day = "2026-08-16";
        for mounted in ["messages", "messages/room-b", "messages/room-b/2026-08-16"] {
            let tmp = tempfile::tempdir().unwrap();
            let (bus, other) = (tmp.path().join("bus"), tmp.path().join("other"));
            let mounted = bus.join(mounted);
            std::fs::create_dir_all(&other).unwrap();
            std::fs::create_dir_all(bus.join("messages/room-b").join(day)).unwrap();
            std::fs::create_dir_all(bus.join("media")).unwrap();
            for (name, sender) in [("a.json", "Nari Cho"), ("b.json", "3\n10:15 AM")] {
                let data = serde_json::json!({"message": {
                    "room_slug": "room-b", "sender": sender, "text": "hello",
                    "attachments": [], "sent_at": "2026-08-16T10:15:00+09:00",
                    "captured_at": "2026-08-16T10:15:00+09:00", "engine": "native",
                }});
                let path = bus.join("messages/room-b").join(day).join(name);
                std::fs::write(path, data.to_string()).unwrap();
            }
            let line = |sender: &str| {
                format!(
                    r#"{{"room_slug":"room-b","sender":"{sender}","name":"a.txt","size_bytes":1}}"#
                )
            };
            let manifest = format!("{}\n{}\n", line("3"), line("Nari Cho"));
            std::fs::write(bus.join(MANIFEST), &manifest).unwrap();
            let plan = plan_senders(&bus).unwrap();
            assert!(plan.manifest_lines.iter().any(|line| line.2));
            let places = plan.places();
            assert_eq!(places.moves.len(), 1, "{mounted:?}");
            let volume = |path: &Path| {
                let second = path.starts_with(&mounted) || path.starts_with(&other);
                path.exists().then_some(if second { 2 } else { 1 })
            };
            let default = bus.join("quarantine/senders-1");
            let refusal = places.check(&default, false, volume).unwrap_err();
            assert!(refusal.why.contains("another volume"), "{refusal:?}");
            assert!(refusal.step.unwrap().contains("--quarantine"));
            // A folder the user chose: the plain dry run is the next step.
            assert!(places
                .check(&default, true, volume)
                .unwrap_err()
                .step
                .is_none());
            assert_eq!(
                std::fs::read_to_string(bus.join(MANIFEST)).unwrap(),
                manifest
            );
            assert!(plan.envelopes.iter().all(|envelope| envelope.0.exists()));
            // A new folder on the volume of the records is accepted.
            let there = other.join("q/r");
            assert!(places.check(&there, true, volume).is_ok(), "{mounted:?}");
            apply_senders(&plan, &there).unwrap();
            assert!(!plan.envelopes[0].0.exists());
            assert!(there.join(MANIFEST).exists());
        }
    }

    #[test]
    fn longest_quarantine_target_is_checked_in_bytes_before_any_write() {
        let (tmp, fixed, _) = senders_fixture();
        let long = fixed.with_file_name(format!("{}.json", "가".repeat(28)));
        std::fs::rename(fixed, &long).unwrap();
        let before = snapshot(tmp.path());
        let plan = plan_senders(tmp.path()).unwrap();
        let listed = plan.envelopes.iter().find(|row| row.2).unwrap();
        let relative = listed.0.strip_prefix(tmp.path()).unwrap();
        let dir = padded_dir(tmp.path(), PATH_MAX - 1 - relative.as_os_str().len());
        let target = dir.join(relative);
        assert_eq!(target.as_os_str().len(), PATH_MAX);
        assert!(target.to_str().unwrap().chars().count() < PATH_MAX);
        for named in [false, true] {
            let refused = plan.places().check(&dir, named, device).unwrap_err();
            assert!(refused.why.contains(target.to_str().unwrap()));
            assert!(refused.step.unwrap().contains("shorter --quarantine"));
        }
        let failure = apply_senders(&plan, &dir).unwrap_err();
        assert_eq!(failure.moved, 0);
        assert!(failure.why.contains(target.to_str().unwrap()));
        assert_eq!(snapshot(tmp.path()), before);
        assert!(!dir.exists());
        let short = tmp.path().join("q");
        plan.places().check(&short, true, device).unwrap();
        apply_senders(&plan, &short).unwrap();
        assert!(short.join(relative).exists() && short.join(MANIFEST).exists());
    }

    #[test]
    fn quarantine_below_a_link_measures_the_resolved_ancestor_before_writing() {
        let (tmp, fixed, _) = senders_fixture();
        let outside = tempfile::tempdir().unwrap();
        let real = outside.path().join("a".repeat(100));
        std::fs::create_dir(&real).unwrap();
        let link = outside.path().join("q");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let plan = plan_senders(tmp.path()).unwrap();
        let relative = fixed.strip_prefix(tmp.path()).unwrap();
        let resolved = real.canonicalize().unwrap();
        let full = padded_dir(&resolved, PATH_MAX - 1 - relative.as_os_str().len());
        let dir = link.join(full.strip_prefix(&resolved).unwrap());
        assert!(dir.join(relative).as_os_str().len() < PATH_MAX);
        assert_eq!(full.join(relative).as_os_str().len(), PATH_MAX);

        let before = snapshot(tmp.path());
        let refused = plan.places().check(&dir, true, device).unwrap_err();
        assert!(refused.step.unwrap().contains("shorter --quarantine"));
        let failure = apply_senders(&plan, &dir).unwrap_err();
        assert_eq!(failure.moved, 0);
        assert!(failure.why.contains("quarantine path is too long"));
        assert_eq!(snapshot(tmp.path()), before);
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);

        let short = link.join("short");
        plan.places().check(&short, true, device).unwrap();
        apply_senders(&plan, &short).unwrap();
        assert!(short.join(relative).exists() && short.join(MANIFEST).exists());
    }

    // Pad with short components so only the full path reaches the limit.
    fn padded_dir(root: &Path, bytes: usize) -> PathBuf {
        let mut dir = root.to_owned();
        while bytes - dir.as_os_str().len() > 200 {
            dir.push("x".repeat(179));
        }
        dir.push("x".repeat(bytes - dir.as_os_str().len() - 1));
        dir
    }

    #[test]
    fn saved_manifest_and_report_also_need_room_for_the_terminator() {
        let tmp = tempfile::tempdir().unwrap();
        for name in [MANIFEST, REPORT] {
            let places = Places {
                manifest: (name == MANIFEST).then(|| tmp.path().to_owned()),
                report: name == REPORT,
                ..Places::default()
            };
            let dir =
                |length| padded_dir(&tmp.path().canonicalize().unwrap(), length - 1 - name.len());
            places.check(&dir(PATH_MAX - 1), true, device).unwrap();
            let refused = places.check(&dir(PATH_MAX), true, device).unwrap_err();
            assert!(refused.why.contains(name));
        }
    }

    #[test]
    fn records_on_two_volumes_fit_no_folder() {
        let (one, two) = (PathBuf::from("/a/x.json"), PathBuf::from("/b/x.json"));
        let volume = |path: &Path| Some(if path.starts_with("/b") { 2 } else { 1 });
        let places = Places {
            root: PathBuf::from("/"),
            moves: vec![&one, &two],
            ..Places::default()
        };
        for dir in ["/a/q", "/b/q"] {
            let refusal = places.check(Path::new(dir), true, volume).unwrap_err();
            assert!(refusal.why.contains("/a and /b"), "{refusal:?}");
            assert!(refusal.step.is_some());
        }
        // Manifest lines are copied, so they fit any volume.
        let none = Places::default();
        assert!(none.check(Path::new("/b/q"), true, volume).is_ok());
    }

    /// What is known to fail is refused before the first write.
    #[test]
    fn a_folder_that_cannot_be_written_in_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let day = tmp.path().join("day");
        std::fs::create_dir(&day).unwrap();
        let file = day.join("a.json");
        let check = |moves, manifest| {
            let places = Places {
                root: tmp.path().to_path_buf(),
                moves,
                manifest,
                report: false,
            };
            places.check(&tmp.path().join("q"), false, device)
        };
        assert!(check(vec![&file], None).is_ok());
        let mode = |bits| std::fs::set_permissions(&day, PermissionsExt::from_mode(bits)).unwrap();
        mode(0o555);
        let record = check(vec![&file], None);
        let manifest = check(vec![], Some(day.clone()));
        mode(0o755);
        for refused in [record, manifest] {
            assert!(refused.unwrap_err().why.contains("cannot write in"));
        }
    }

    /// A listed envelope, to move or to keep, that changes while the repair
    /// waits for the manifest lock stops all of it: the manifest line stays too.
    #[test]
    fn a_change_during_the_wait_for_the_lock_stops_the_whole_repair() {
        for kept in [false, true] {
            let (tmp, fixed, without_copy) = senders_fixture();
            let changed = if kept { &without_copy } else { &fixed };
            let plan = plan_senders(tmp.path()).unwrap();
            let quarantine = tmp.path().join("quarantine/senders-1");
            let lock = crate::files::lock_manifest(tmp.path()).unwrap();
            let failure = std::thread::scope(|scope| {
                let repair = scope.spawn(|| apply_senders(&plan, &quarantine));
                std::thread::sleep(std::time::Duration::from_millis(300));
                assert!(!repair.is_finished(), "it waits for the lock");
                let listed = std::fs::read_to_string(changed).unwrap();
                std::fs::write(changed, format!("{listed} ")).unwrap();
                std::mem::drop(lock);
                repair.join().unwrap().unwrap_err()
            });
            assert_eq!(failure.moved, 0);
            assert!(failure.why.contains("changed after it was listed"));
            let manifest = std::fs::read_to_string(tmp.path().join(MANIFEST)).unwrap();
            assert_eq!(manifest, plan.manifest);
            assert!(fixed.exists() && without_copy.exists() && !quarantine.exists());
        }
    }

    /// The display form of both names is the same.
    #[test]
    fn names_that_differ_in_invalid_bytes_have_their_own_plan_id() {
        let id = |byte: u8| {
            let name = [b"/m/room-a/", &[byte][..], b".json"].concat();
            let path = PathBuf::from(std::ffi::OsStr::from_bytes(&name));
            let digests = Digests(HashMap::from([(path.clone(), digest(b"same"))]));
            let entry = digests.entry(&path, Path::new("/m"));
            (path.display().to_string(), plan_id(&[entry]))
        };
        let (one, two) = (id(0xfe), id(0xff));
        assert_eq!(one.0, two.0);
        assert_ne!(one.1, two.1);
    }

    /// An envelope like `write_envelope`, but with a caller-chosen engine and
    /// an explicit `sent_at` (the date dir is derived from it), and an
    /// optional sender override: a parser fix can have changed the sender on
    /// one side, so a pair must not need it to match.
    fn write_engine_envelope(
        root: &Path,
        slug: &str,
        sender: &str,
        text: &str,
        sent_at: &str,
        estimated: bool,
        engine: &str,
    ) -> PathBuf {
        let date = &sent_at[..10];
        let hhmmss = &sent_at[11..19];
        let dir = root.join(slug).join(date);
        std::fs::create_dir_all(&dir).unwrap();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(slug, &mut hasher);
        std::hash::Hash::hash(sent_at, &mut hasher);
        std::hash::Hash::hash(text, &mut hasher);
        std::hash::Hash::hash(engine, &mut hasher);
        let hash = format!("{:016x}", std::hash::Hasher::finish(&hasher));
        let path = dir.join(format!("{hhmmss}-{hash}.json"));
        std::fs::write(
            &path,
            format!(
                r#"{{"schema":"kakao-msg/v1","message":{{"id":"sha256:{hash}","chat":"{slug}","room_slug":"{slug}","sender":"{sender}","is_me":false,"text":"{text}","sent_at":"{sent_at}","sent_at_estimated":{estimated},"captured_at":"{sent_at}","engine":"{engine}","attachments":[]}}}}"#
            ),
        )
        .unwrap();
        path
    }

    /// The duplicate-pairing fixture bus: a paired 12-hour-off copy, a paired same-time
    /// copy (with a different sender), and the shapes that must not pair.
    /// Returns (sync_root guard, the two paired kmsg paths, the paths that
    /// must stay).
    fn engines_fixture() -> (tempfile::TempDir, Vec<PathBuf>, Vec<PathBuf>) {
        let tmp = tempfile::tempdir().unwrap();
        let messages = tmp.path().join("messages");
        let native = crate::kakao::ENGINE_NATIVE;
        let kmsg = crate::kakao::ENGINE_KMSG;

        // Native original, afternoon: kmsg dropped the meridiem, so its
        // estimated copy sits exactly 12 hours off.
        // Pair both generations with kmsg, without changing the native files.
        let keep_native_12h = write_engine_envelope(
            &messages,
            "room-a",
            "Nari Cho",
            "씨앗 목록 올립니다",
            "2026-09-30T15:05:00+09:00",
            false,
            "maru-kakao-driver",
        );
        let paired_12h = write_engine_envelope(
            &messages,
            "room-a",
            "Nari Cho",
            "씨앗 목록 올립니다",
            "2026-09-30T03:05:00+09:00",
            true,
            kmsg,
        );
        // Same time of day, native dated one day after the kmsg estimate
        // (kmsg's date came from the read time), and the sender differs
        // — still a pair.
        let keep_native_same = write_engine_envelope(
            &messages,
            "room-a",
            "(me)",
            "잘 읽었습니다",
            "2026-10-01T09:20:00+09:00",
            false,
            native,
        );
        let paired_same = write_engine_envelope(
            &messages,
            "room-a",
            "Garam Kim",
            "잘 읽었습니다",
            "2026-09-30T09:20:00+09:00",
            true,
            kmsg,
        );

        // Same text at another time: no pair (the default).
        let stray_native = write_engine_envelope(
            &messages,
            "room-a",
            "Nari Cho",
            "네",
            "2026-09-30T11:00:00+09:00",
            false,
            native,
        );
        let stray_kmsg = write_engine_envelope(
            &messages,
            "room-a",
            "Nari Cho",
            "네",
            "2026-09-30T14:30:00+09:00",
            true,
            kmsg,
        );
        // A native-only and a kmsg-only message: nothing to pair with.
        let native_only = write_engine_envelope(
            &messages,
            "room-b",
            "Alice",
            "native only",
            "2026-09-30T10:00:00+09:00",
            false,
            native,
        );
        let kmsg_only = write_engine_envelope(
            &messages,
            "room-b",
            "Alice",
            "kmsg only",
            "2026-09-30T10:00:00+09:00",
            true,
            kmsg,
        );
        // A kmsg copy whose sent_at is not estimated is not evidence.
        let observed_kmsg = write_engine_envelope(
            &messages,
            "room-b",
            "Alice",
            "observed kmsg",
            "2026-09-30T10:00:00+09:00",
            false,
            kmsg,
        );
        let observed_native = write_engine_envelope(
            &messages,
            "room-b",
            "Alice",
            "observed kmsg",
            "2026-09-30T10:00:00+09:00",
            false,
            native,
        );
        (
            tmp,
            vec![paired_12h, paired_same],
            vec![
                keep_native_12h,
                keep_native_same,
                stray_native,
                stray_kmsg,
                native_only,
                kmsg_only,
                observed_kmsg,
                observed_native,
            ],
        )
    }

    /// The 12-hour-off and same-time kmsg copies pair with their
    /// native twins (senders may differ); another time, native-only and
    /// kmsg-only messages do not.
    #[test]
    fn engine_repair_pairs_only_on_room_text_estimation_and_time() {
        let (tmp, paired, kept) = engines_fixture();
        let plan = plan_engines(tmp.path()).unwrap();

        assert_eq!(plan.kmsg_scanned, 5);
        assert_eq!(plan.native_scanned, 5);
        assert_eq!(plan.unreadable, 0);
        assert_eq!(plan.pairs.len(), 2, "{:?}", plan.pairs);
        let by_kmsg: HashMap<&Path, (&Path, u32)> = plan
            .pairs
            .iter()
            .map(|(k, n, off)| (k.as_path(), (n.as_path(), *off)))
            .collect();
        assert_eq!(
            by_kmsg[paired[0].as_path()],
            (kept[0].as_path(), 12),
            "the meridiem-dropped copy pairs 12 hours off"
        );
        assert_eq!(
            by_kmsg[paired[1].as_path()],
            (kept[1].as_path(), 0),
            "the same-time copy pairs despite a different sender"
        );
        let report = shown(|report| crate::cli_views::repair_engines(report, &plan, false));
        assert!(report.contains("Copies to move:     2"), "{report}");
        for kmsg in &paired {
            let relative = kmsg.strip_prefix(tmp.path()).unwrap();
            assert!(report.contains(&relative.display().to_string()), "{report}");
        }
        assert!(report.contains("12 hours apart"), "{report}");
        assert!(report.contains("same time"), "{report}");
    }

    /// Apply moves only the paired kmsg envelopes, and a second
    /// run finds nothing.
    #[test]
    fn engine_repair_apply_quarantines_paired_kmsg_copies_once() {
        let (tmp, paired, kept) = engines_fixture();
        let quarantine = tmp.path().join("quarantine/engines-1");

        let originals: Vec<_> = kept.iter().map(|p| std::fs::read(p).unwrap()).collect();
        apply_engines(&plan_engines(tmp.path()).unwrap(), &quarantine).unwrap();
        for (path, bytes) in kept.iter().zip(originals) {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }

        for kmsg in &paired {
            assert!(!kmsg.exists(), "{kmsg:?} must be quarantined");
            assert!(quarantine
                .join(kmsg.strip_prefix(tmp.path()).unwrap())
                .exists());
        }
        for path in &kept {
            assert!(path.exists(), "{path:?} must stay");
        }

        let second = plan_engines(tmp.path()).unwrap();
        assert_eq!(second.pairs.len(), 0, "a second run reports 0 pairs");
        apply_engines(&second, &tmp.path().join("quarantine/engines-2")).unwrap();
    }
}
