//! Offline attachment requests. No path here starts a download. A completed
//! eligible room pass settles the requests against the existing manifest.
use super::{lock_manifest, read_captures, MessageIndex};
use crate::{atomic_file, import_export::Times, kakao, recover, repair::MANIFEST, state};
use jiff::{tz::TimeZone, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{ErrorKind, Read, Write},
    path::Path,
};
use unicode_normalization::UnicodeNormalization;

const LIST: &str = "attachments.jsonl";
const READ_ERROR: &str = "Cannot read attachment history. Check the room and media folders.";
const WRITE_ERROR: &str =
    "Cannot save attachment history. Check permissions and free space, then preview again.";

#[derive(Default, Debug)]
pub struct Counts {
    pub files: usize,
    pub photos: usize,
    pub ambiguous: usize,
    pub links: usize,
    pub unlinked: usize,
    pub expired: usize,
    pub unavailable: usize,
    pub(crate) pending_writes: bool,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Status {
    Pending,
    Linked,
    Unlinked,
    Expired,
    Unavailable,
}

#[derive(Serialize, Deserialize)]
struct Item {
    message_id: String,
    sent_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    count: u32,
    status: Status,
}

impl Item {
    // A capture can happen days later. The dated native ID establishes
    // the earliest possible minute, even for a file with no visible clock.
    fn sent_minute(&self) -> i64 {
        minute(state::parse_rfc3339(&self.sent_at).expect("validated attachment time"))
    }
}

type Items = BTreeMap<String, Item>;

fn read(path: &Path) -> Result<Vec<u8>, String> {
    if path.parent().is_some_and(Path::is_symlink) {
        return Err(READ_ERROR.into());
    }
    let mut file = match atomic_file::open_regular(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(READ_ERROR.into()),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|_| READ_ERROR)?;
    Ok(bytes)
}

fn load(room: &Path) -> Result<(Vec<u8>, Items), String> {
    let bytes = read(&room.join(LIST))?;
    let mut items = Items::new();
    for line in std::str::from_utf8(&bytes).map_err(|_| READ_ERROR)?.lines() {
        let item: Item = serde_json::from_str(line).map_err(|_| READ_ERROR)?;
        if state::parse_rfc3339(&item.sent_at).is_none()
            || item.message_id.is_empty()
            || item.count == 0
            || item
                .name
                .as_ref()
                .is_some_and(|name| name.is_empty() || item.count != 1)
            || items.insert(item.message_id.clone(), item).is_some()
        {
            return Err(READ_ERROR.into());
        }
    }
    Ok((bytes, items))
}

fn minute(sent: Timestamp) -> i64 {
    sent.as_second().div_euclid(60)
}

fn names(old: &recover::Record) -> impl Iterator<Item = &str> {
    old.attachments
        .iter()
        .filter(|a| a["type"] == "file")
        .filter_map(|a| a["name"].as_str())
}

fn clock(sent: Timestamp, zone: &TimeZone) -> String {
    sent.to_zoned_datetime(zone.clone())
        .strftime("%H:%M")
        .to_string()
}

// Include every stored candidate, even one outside this export. An
// unfiled request can prevent a false positive but cannot be linked.
fn add_candidates(
    index: &mut MessageIndex,
    history: &[recover::Record],
    plan: &mut Plan,
    zone: &TimeZone,
) {
    let relevant: HashSet<_> = plan
        .items
        .iter()
        .filter_map(|(id, item)| {
            let name = item.name.as_deref()?;
            (plan.active.contains(id) || index.0.contains_key(name)).then_some(name)
        })
        .collect();
    let mut seen: HashSet<_> = index
        .0
        .iter()
        .filter(|(name, _)| relevant.contains(name.as_str()))
        .flat_map(|(name, rows)| {
            rows.values()
                .flatten()
                .map(|(id, _)| (name.clone(), id.clone()))
        })
        .collect();
    for old in history {
        for name in names(old) {
            let name: String = name.nfc().collect();
            if !relevant.contains(name.as_str()) {
                continue;
            }
            if old.sent_at_estimated {
                // The read clock cannot rule out any send clock.
                plan.uncertain_names.insert(name.clone());
            } else {
                plan.sent_minutes
                    .insert(old.id.clone(), minute(old.sent_at));
            }
            if seen.insert((name.clone(), old.id.clone())) {
                index.add(
                    &name,
                    &old.id,
                    &clock(old.sent_at, zone),
                    !old.sent_at_estimated,
                );
            }
        }
    }
    for (id, item) in &plan.items {
        // A row outside the visible range can still own a later save.
        // Only confirmed expiry rules out an unfiled request.
        if item.status == Status::Expired {
            continue;
        }
        if let Some(name) = &item.name {
            if relevant.contains(name.as_str()) && seen.insert((name.clone(), id.clone())) {
                let sent = state::parse_rfc3339(&item.sent_at).expect("validated attachment time");
                plan.sent_minutes.insert(id.clone(), minute(sent));
                index.add(name, id, &clock(sent, zone), false);
            }
        }
    }
}

pub(crate) struct Plan {
    before: Vec<u8>,
    items: Items,
    manifest: Vec<u8>,
    links: HashMap<usize, String>,
    active: HashSet<String>,
    sent_minutes: HashMap<String, i64>,
    uncertain_names: HashSet<String>,
}

impl Plan {
    fn open(root: &Path, slug: &str) -> Result<Self, String> {
        if root.join("messages").is_symlink() {
            return Err(READ_ERROR.into());
        }
        let (before, items) = load(&root.join("messages").join(slug))?;
        Ok(Self {
            before,
            items,
            manifest: Vec::new(),
            links: HashMap::new(),
            active: HashSet::new(),
            sent_minutes: HashMap::new(),
            uncertain_names: HashSet::new(),
        })
    }

    pub(crate) fn includes(&self, id: &str) -> bool {
        self.active.contains(id)
    }

    fn check_captures(
        &mut self,
        root: &Path,
        slug: &str,
        index: &MessageIndex,
        counts: &mut Counts,
        complete_pass: bool,
    ) -> Result<(), String> {
        self.manifest = read(&root.join(MANIFEST))?;
        let entries = read_captures(self.manifest.as_slice(), |entry, line| (entry, line))
            .map_err(|_| READ_ERROR)?;
        let mut captures: Vec<_> = entries
            .into_iter()
            .filter(|(c, _)| c.room_slug == slug && !c.saved_path.is_empty())
            .filter_map(|(entry, line)| {
                let captured = minute(state::parse_rfc3339(&entry.captured_at)?);
                Some((captured, entry, line))
            })
            .collect();
        captures.sort_unstable_by_key(|c| c.0);

        // Replay dated candidates once, in capture order. A later message
        // cannot compete for an earlier save. The live Save index itself
        // is unchanged because its rows have no capture date.
        let mut eligible = MessageIndex::default();
        let mut dated = Vec::new();
        for (name, clocks) in &index.0 {
            for (time, rows) in clocks {
                for (id, filed) in rows {
                    if let Some(&sent) = self.sent_minutes.get(id) {
                        dated.push((sent, name, id, time, *filed));
                    } else if kakao::parse_time_raw(time).is_some() {
                        // An undated live row can only block a late link.
                        eligible.add(name, id, time, false);
                    } else {
                        self.uncertain_names.insert(name.clone());
                    }
                }
            }
        }
        dated.sort_unstable_by_key(|row| std::cmp::Reverse(row.0));
        let mut saved = HashMap::<String, HashMap<Option<String>, i64>>::new();
        for (captured, entry, line) in captures {
            while dated.last().is_some_and(|row| row.0 <= captured) {
                let (_, name, id, time, filed) = dated.pop().unwrap();
                eligible.add(name, id, time, filed);
            }
            if let Some(id) = &entry.message_id {
                if let Some(item) = self.items.get_mut(id).filter(|_| self.active.contains(id)) {
                    item.status = Status::Linked;
                }
                continue;
            }
            let name: String = entry.name.nfc().collect();
            if let Some(id) = eligible
                .link(&name, entry.time_raw.as_deref())
                .filter(|_| !self.uncertain_names.contains(&name))
            {
                if let Some(item) = self.items.get_mut(&id).filter(|item| {
                    self.active.contains(&id)
                        && item.name.as_ref() == Some(&name)
                        && item.sent_minute() <= captured
                }) {
                    item.status = Status::Linked;
                    self.links.insert(line, id);
                    counts.links += 1;
                    continue;
                }
            }
            counts.unlinked += 1;
            if complete_pass {
                saved
                    .entry(name)
                    .or_default()
                    .entry(MessageIndex::clock(entry.time_raw.as_deref()))
                    .and_modify(|latest| *latest = (*latest).max(captured))
                    .or_insert(captured);
            }
        }
        // A saved but ambiguous file is not evidence of absence or expiry.
        for (name, clocks) in saved {
            let Some(by_time) = index.0.get(&name) else {
                continue;
            };
            for (time, rows) in by_time {
                let latest = clocks.get(&None).max(clocks.get(&Some(time.clone())));
                if let Some(&captured) = latest {
                    for (id, _) in rows {
                        if let Some(item) = self.items.get_mut(id).filter(|i| {
                            i.status == Status::Pending
                                && i.name.as_ref() == Some(&name)
                                && i.sent_minute() <= captured
                        }) {
                            item.status = Status::Unlinked;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        for item in self.items.values() {
            serde_json::to_writer(&mut bytes, item).map_err(|_| WRITE_ERROR)?;
            bytes.push(b'\n');
        }
        Ok(bytes)
    }

    fn has_pending_writes(&self, next: &[u8]) -> bool {
        !self.links.is_empty() || self.before != next
    }

    pub(crate) fn apply(self, root: &Path, slug: &str) -> Result<(), String> {
        let next = self.bytes()?;
        if !self.has_pending_writes(&next) {
            return Ok(());
        }
        // Lock order is collection then manifest. Verify the same prefix
        // after locking, append links first, then commit the room list.
        // A crash between writes leaves the link visible on the next scan.
        let _lock = lock_manifest(root).map_err(|_| WRITE_ERROR)?;
        let path = root.join(MANIFEST);
        let list = root.join("messages").join(slug).join(LIST);
        if read(&path)? != self.manifest || read(&list)? != self.before {
            return Err("Attachment history changed. Preview again.".into());
        }
        if !self.links.is_empty() {
            use rustix::fs::{open, Mode, OFlags};
            let mut out = std::fs::File::from(
                open(
                    &path,
                    OFlags::WRONLY
                        | OFlags::APPEND
                        | OFlags::CLOEXEC
                        | OFlags::NONBLOCK
                        | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|_| WRITE_ERROR)?,
            );
            if !out.metadata().is_ok_and(|m| m.is_file()) {
                return Err(WRITE_ERROR.into());
            }
            // A torn tail must never swallow the next complete link.
            if !self.manifest.ends_with(b"\n") {
                out.write_all(b"\n").map_err(|_| WRITE_ERROR)?;
            }
            // Preserve explicit nulls, false flags and fields introduced
            // by other versions. Only the link changes in the new record.
            for (number, bytes) in self.manifest.split(|&b| b == b'\n').enumerate() {
                let Some(id) = self.links.get(&number) else {
                    continue;
                };
                let mut entry: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_slice(bytes).map_err(|_| READ_ERROR)?;
                entry.insert("message_id".into(), id.as_str().into());
                let mut line = serde_json::to_vec(&entry).map_err(|_| WRITE_ERROR)?;
                line.push(b'\n');
                out.write_all(&line).map_err(|_| WRITE_ERROR)?;
            }
            out.sync_data().map_err(|_| WRITE_ERROR)?;
        }
        if self.before != next {
            atomic_file::write_atomic_private(&list, &next).map_err(|_| WRITE_ERROR)?;
        }
        Ok(())
    }
}

pub(crate) struct Request {
    pub message: kakao::MessageBody,
    pub sent: Timestamp,
    pub count: u32,
}

pub(crate) fn plan(
    root: &Path,
    slug: &str,
    zone: &TimeZone,
    history: &[recover::Record],
    other: &[recover::Record],
    requests: Vec<Request>,
    counts: &mut Counts,
) -> Result<(Plan, Vec<u8>), String> {
    let mut plan = Plan::open(root, slug)?;
    let mut minutes = HashSet::new();
    let mut occurrences = HashMap::new();
    for request in &requests {
        if request.count == 0 {
            let message = &request.message;
            let key = (
                kakao::normalize_hash_input(&message.sender),
                minute(request.sent),
                message.text.nfc().collect::<String>(),
            );
            *occurrences.entry(key).or_insert(0usize) += 1;
        }
    }
    let mut stored = HashMap::<_, HashSet<&str>>::new();
    let mut estimates = HashMap::<_, Timestamp>::new();
    let mut estimated_photos = HashMap::<&str, Timestamp>::new();
    for (i, old) in history.iter().chain(other).enumerate() {
        let key = (old.sender.as_str(), minute(old.sent_at));
        minutes.insert(key);
        if old.sent_at_estimated && old.attachments.iter().any(|a| a["type"] == "photo") {
            estimated_photos
                .entry(key.0)
                .and_modify(|latest| *latest = (*latest).max(old.captured_at))
                .or_insert(old.captured_at);
        }
        for name in names(old) {
            let name: String = name.nfc().collect();
            if old.sent_at_estimated {
                // Its read minute need not be the send minute. Only the
                // latest capture matters for ruling out every estimate.
                estimates
                    .entry((key.0, name))
                    .and_modify(|latest| *latest = (*latest).max(old.captured_at))
                    .or_insert(old.captured_at);
                continue;
            }
            let local = stored.entry((key, name)).or_default();
            if i < history.len() {
                local.insert(&old.id);
            }
        }
    }
    for Request {
        message,
        sent,
        count,
    } in requests
    {
        let sender = kakao::normalize_hash_input(&message.sender);
        let key = (sender.as_str(), minute(sent));
        let mut id = message.id;
        let name = if count == 0 {
            let name = message.text.nfc().collect::<String>();
            if estimates
                .get(&(key.0, name.clone()))
                .is_some_and(|&latest| latest >= sent)
            {
                counts.ambiguous += 1;
                continue;
            }
            if let Some(ids) = stored.get(&(key, name.clone())) {
                // Reserve native occurrences first. An additional occurrence
                // still competes with the one on disk, but cannot claim it.
                if ids.is_empty() {
                    counts.ambiguous += 1;
                    continue;
                }
                if ids.len() == 1 && occurrences[&(sender.clone(), key.1, name.clone())] == 1 {
                    id = (*ids.iter().next().unwrap()).to_owned();
                }
            }
            Some(name)
        } else {
            if minutes.contains(&key)
                || estimated_photos
                    .get(key.0)
                    .is_some_and(|&latest| latest >= sent)
            {
                counts.ambiguous += 1;
                continue;
            }
            None
        };
        if plan
            .items
            .get(&id)
            .is_some_and(|old| old.name != name || old.count != count.max(1))
            || !plan.active.insert(id.clone())
        {
            counts.ambiguous += 1;
            continue;
        }
        plan.items.entry(id.clone()).or_insert(Item {
            message_id: id,
            sent_at: message.sent_at,
            name,
            count: count.max(1),
            status: Status::Pending,
        });
    }
    let mut index = MessageIndex::default();
    add_candidates(&mut index, history, &mut plan, zone);
    plan.check_captures(root, slug, &index, counts, false)?;
    for id in &plan.active {
        let item = &plan.items[id];
        match item.status {
            Status::Pending if item.name.is_some() => counts.files += 1,
            Status::Pending => counts.photos += item.count as usize,
            Status::Expired => counts.expired += 1,
            Status::Unavailable => counts.unavailable += item.count as usize,
            Status::Linked | Status::Unlinked => {}
        }
    }
    // After a crash the link may already be durable while the room list
    // still needs publication. Use the same comparison as apply.
    let next = plan.bytes()?;
    counts.pending_writes = plan.has_pending_writes(&next);
    let mut digest = Sha256::new();
    for bytes in [&plan.before, &plan.manifest, &next] {
        digest.update(Sha256::digest(bytes));
    }
    Ok((plan, digest.finalize().to_vec()))
}

/// Add outstanding file messages to the existing pass without requesting
/// another read, scroll or Save. An interrupted pass never proves absence.
pub(crate) fn prepare(
    root: &Path,
    slug: &str,
    zone: &TimeZone,
    index: &mut MessageIndex,
    photos_allowed: bool,
) -> Result<Option<Plan>, String> {
    let mut plan = Plan::open(root, slug)?;
    for (id, item) in &plan.items {
        if item.status == Status::Pending && (item.name.is_some() || photos_allowed) {
            plan.active.insert(id.clone());
        }
    }
    if plan.active.iter().all(|id| plan.items[id].name.is_none()) {
        // Even after settlement a visible file can have an unavailable
        // namesake. Carry that veto into Save without scheduling a retry.
        if !index.0.is_empty() && !plan.items.is_empty() {
            add_candidates(index, &[], &mut plan, zone);
        }
        return Ok((!plan.active.is_empty()).then_some(plan));
    }
    let room = root.join("messages").join(slug);
    let mut history = recover::history(&room)?;
    Times::read(&room)
        .map_err(|_| READ_ERROR)?
        .supplement(&mut history);
    add_candidates(index, &history, &mut plan, zone);
    Ok(Some(plan))
}

impl Plan {
    pub(crate) fn finish(
        mut self,
        root: &Path,
        slug: &str,
        index: &MessageIndex,
        expired: &[(String, Option<String>)],
    ) -> Result<String, String> {
        let mut counts = Counts::default();
        self.check_captures(root, slug, index, &mut counts, true)?;
        for (name, time) in expired {
            if let Some((id, _)) = index.candidate(name, time.as_deref()) {
                if let Some(item) = self
                    .items
                    .get_mut(id)
                    .filter(|i| i.status == Status::Pending)
                {
                    item.status = Status::Expired;
                    counts.expired += 1;
                }
            }
        }
        for id in &self.active {
            let item = self.items.get_mut(id).unwrap();
            if item.status == Status::Pending {
                item.status = Status::Unavailable;
                counts.unavailable += item.count as usize;
            }
        }
        self.apply(root, slug)?;
        Ok(format!(
            "attachments linked={} unlinked={} expired={} unavailable={}",
            counts.links, counts.unlinked, counts.expired, counts.unavailable
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_complete_pass_cannot_settle_a_newer_request_with_an_older_capture() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let room = root.join("messages/room-z");
        fs::create_dir_all(&room).unwrap();
        let item = serde_json::json!({"message_id":"new", "sent_at":"2026-09-11T12:00:00+09:00",
            "name":"sample-z.png","count":1,"status":"pending"});
        fs::write(room.join(LIST), format!("{item}\n")).unwrap();
        let entry = crate::files::tests::manifest_sample();
        crate::files::append_manifest(root, &entry).unwrap();
        let before = fs::read(root.join(MANIFEST)).unwrap();
        let mut index = MessageIndex::default();
        index.add(&entry.name, "new", "12:00", true);
        let pass = prepare(root, "room-z", &state::kst(), &mut index, false)
            .unwrap()
            .unwrap();
        let note = pass.finish(root, "room-z", &index, &[]).unwrap();
        assert_eq!(
            note,
            "attachments linked=0 unlinked=1 expired=0 unavailable=1"
        );
        assert!(load(&room).unwrap().1["new"].status == Status::Unavailable);
        assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), before);
    }

    #[test]
    fn an_undated_live_row_can_block_but_cannot_receive_a_historical_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let room = root.join("messages/room-z");
        fs::create_dir_all(&room).unwrap();
        let entry = crate::files::tests::manifest_sample();
        let item = serde_json::json!({"message_id":"live", "sent_at":"2026-09-01T12:00:00+09:00",
            "name":entry.name,"count":1,"status":"pending"});
        fs::write(room.join(LIST), format!("{item}\n")).unwrap();
        crate::files::append_manifest(root, &entry).unwrap();
        let before = fs::read(root.join(MANIFEST)).unwrap();
        let mut index = MessageIndex::default();
        index.add(&entry.name, "live", "12:00", true);
        let plan = prepare(root, "room-z", &state::kst(), &mut index, false)
            .unwrap()
            .unwrap();
        let note = plan.finish(root, "room-z", &index, &[]).unwrap();
        assert!(note.contains("linked=0 unlinked=1"));
        assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), before);
        // Save continues to use the live list, even after reconciliation.
        assert_eq!(
            index.link(&entry.name, Some("12:00")).as_deref(),
            Some("live")
        );
    }

    #[test]
    fn linked_requests_still_compete_with_live_saves_on_another_day() {
        let temp = tempfile::tempdir().unwrap();
        let room = temp.path().join("messages/room-z");
        fs::create_dir_all(&room).unwrap();
        let item = serde_json::json!({"message_id":"prior", "sent_at":"2026-09-01T12:00:00Z",
            "name":"recurring-z.pdf","count":1,"status":"linked"});
        fs::write(room.join(LIST), format!("{item}\n")).unwrap();
        let mut live = MessageIndex::default();
        live.add("recurring-z.pdf", "today", "12:00", true);
        assert!(
            prepare(temp.path(), "room-z", &TimeZone::UTC, &mut live, false)
                .unwrap()
                .is_none()
        );
        assert_eq!(live.link("recurring-z.pdf", Some("12:00")), None);
    }

    #[test]
    fn interrupted_pass_retries_and_terminal_items_do_not_run_again() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let room = root.join("messages/room-z");
        fs::create_dir_all(&room).unwrap();
        let list = room.join(LIST);
        let data = [
            ("a", Some("old-z.pdf"), 1),
            ("b", Some("absent-z.pdf"), 1),
            ("c", None, 3),
            ("d", Some("sample-z.png"), 1),
        ]
        .into_iter()
        .map(|(id, name, count)| {
            let item = serde_json::json!({"message_id":id, "sent_at":"2026-09-02T12:00:00Z",
                "name":name,"count":count,"status":"pending"});
            format!("{item}\n")
        })
        .collect::<String>();
        fs::write(&list, &data).unwrap();
        let mut entry = crate::files::tests::manifest_sample();
        entry.captured_at = "2026-09-02T12:01:00Z".into();
        crate::files::append_manifest(root, &entry).unwrap();
        let pass = |photos| {
            let mut index = MessageIndex::default();
            prepare(root, "room-z", &TimeZone::UTC, &mut index, photos)
                .unwrap()
                .map(|plan| (plan, index))
        };
        let (interrupted, index) = pass(false).unwrap();
        // A competing writer changes the list before the manifest lock.
        fs::write(&list, data.trim_end()).unwrap();
        assert!(interrupted.finish(root, "room-z", &index, &[]).is_err());
        assert_eq!(fs::read_to_string(&list).unwrap(), data.trim_end());
        let (retry, index) = pass(false).unwrap();
        let expired = [("old-z.pdf".into(), Some("12:00 PM".into()))];
        let note = retry.finish(root, "room-z", &index, &expired).unwrap();
        assert!(
            note.contains("unlinked=1 expired=1 unavailable=1"),
            "{note}"
        );
        let (_, items) = load(&room).unwrap();
        assert!(items["a"].status == Status::Expired);
        assert!(items["b"].status == Status::Unavailable);
        assert!(items["c"].status == Status::Pending);
        assert!(items["d"].status == Status::Unlinked);
        assert!(pass(false).is_none());
        let (photos, index) = pass(true).unwrap();
        let note = photos.finish(root, "room-z", &index, &[]).unwrap();
        assert!(note.contains("unavailable=3"));
        assert!(pass(true).is_none());
        // A later ordinary Save must see the same competing requests as
        // import does, without reopening the list or repeating an action.
        let mut live = MessageIndex::default();
        live.add("old-z.pdf", "new-a", "12:00", true);
        live.add("absent-z.pdf", "new-b", "12:00", true);
        assert!(prepare(root, "room-z", &TimeZone::UTC, &mut live, true)
            .unwrap()
            .is_none());
        assert_eq!(
            live.link("old-z.pdf", Some("12:00")).as_deref(),
            Some("new-a")
        );
        assert_eq!(live.link("absent-z.pdf", Some("12:00")), None);
        assert_eq!(
            fs::read_to_string(root.join(MANIFEST))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
