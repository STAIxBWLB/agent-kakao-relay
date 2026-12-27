//! Disposable cutover. Service controls are simulated. Collection, state loading,
//! queue recovery and replay use the real relay against a private fake driver.
use super::{envelope_files, poll_once, rig_with_dump, state, Config, RuntimeInfo, TestRig};
use agent_kakao_relay::config::RoomKind;
use agent_kakao_relay::files::FileRing;
use agent_kakao_relay::kakao::{self, KakaoError};
use agent_kakao_relay::poller::DedupeStore;
use agent_kakao_relay::send_queue::{self, QueueOutcome, Sender};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const ROOM: &str = "Sample Buddy";
const SLUG: &str = "sample-buddy";
const BODIES: [&str; 5] = ["Repeat", "Repeat", "", "A|B", "A|C"];

fn fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/migration.json")).unwrap()
}

fn transcript(count: usize) -> String {
    let mut dump: Value = serde_json::from_str(super::NATIVE_DUMP).unwrap();
    let mut rows = Vec::new();
    for (i, text) in BODIES.iter().take(count).enumerate() {
        let mut row = dump["rows"][0].clone();
        row["index"] = i.into();
        row["items"][3]["value"] = "4:15 PM".into();
        if text.is_empty() {
            row["items"][2] = json!({"role":"AXImage","frame":{"x":80,"y":420,"w":140,"h":100}});
        } else {
            row["items"][2]["value"] = json!(text);
        }
        rows.push(row);
    }
    dump["rows"] = rows.into();
    dump.to_string()
}

// Derive the expected bytes only from the frozen fixture. Never let the
// current relay serialize its own inputs for the compatibility check.
fn snapshot(rig: &TestRig) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for (name, value) in fixture()["state"].as_object().unwrap() {
        files.insert(
            name.clone(),
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned),
        );
    }
    files.insert("config.yaml".into(), format!(r#"sync_root: {}
schedule: {{time: "03:00"}}
send: {{enabled: false}}
files: {{enabled: false}}
chats:
  - {{name: Sample Buddy, enabled: true, priority: high, send_allowed: false, files_allowed: false}}
  - {{name: Disabled Room, enabled: false, priority: medium, send_allowed: false, files_allowed: false}}
"#, json!(rig.sync_root)));
    files
}

fn verify(dir: &Path, expected: &BTreeMap<String, String>) -> Result<(), String> {
    for (name, bytes) in expected {
        if fs::read(dir.join(name)).ok().as_deref() != Some(bytes.as_bytes()) {
            return Err(name.clone());
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum Owner {
    Previous,
    Candidate,
}

struct Services {
    owner: Option<Owner>,
    helpers: bool,
    granted: bool,
}

impl Services {
    fn stopped(&self, rig: &TestRig) -> Result<(), &'static str> {
        if self.owner.is_some() || self.helpers {
            return Err("writer active");
        }
        let previous = rig._tmp.path().join("previous");
        for dir in [
            previous.join("send-inflight"),
            rig.state_dir.join("send-inflight"),
            rig.sync_root.join("outbox/pending"),
        ] {
            if dir.exists() && fs::read_dir(dir).unwrap().next().is_some() {
                return Err("unsettled operation");
            }
        }
        for entry in fs::read_dir(rig.sync_root.join("outbox/done")).unwrap() {
            let receipt: Value =
                serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap();
            // The only expected completed operation in this rehearsal succeeded.
            if receipt["result"]["ok"] != true {
                return Err("review outcome");
            }
        }
        Ok(())
    }

    fn start(&mut self, owner: Owner, rig: &TestRig) -> Result<(), &'static str> {
        self.stopped(rig)?;
        if owner == Owner::Candidate && !self.granted {
            return Err("renew grant");
        }
        self.owner = Some(owner);
        self.helpers = owner == Owner::Previous;
        Ok(())
    }
}

fn seed_envelopes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut old: Value =
        serde_json::from_str(include_str!("../fixtures/legacy-native.json")).unwrap();
    let dir = root.join("messages/sample-buddy/2026-09-10");
    fs::create_dir_all(&dir).unwrap();
    let mut originals = BTreeMap::new();
    for (digest, text) in fixture()["state"]["dedupe.json"]["rings"][ROOM]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .zip(BODIES)
    {
        let digest = digest.as_str().unwrap();
        old["message"]["id"] = format!("sha256:{digest}").into();
        old["message"]["text"] = text.into();
        old["message"]["sender"] = ROOM.into();
        old["message"]["attachments"] = if text.is_empty() {
            json!([{"type":"photo","name":null,"path":null}])
        } else {
            json!([])
        };
        let path = dir.join(format!("161500-{}.json", &digest[..8]));
        let bytes = serde_json::to_vec(&old).unwrap();
        fs::write(&path, &bytes).unwrap();
        originals.insert(path, bytes);
    }
    assert_eq!(originals.len(), 4);
    originals
}

fn verify_loaded(rig: &TestRig, dir: &Path) -> Config {
    let config = Config::load(&dir.join("config.yaml")).unwrap();
    assert_eq!(config.sync_root(), rig.sync_root);
    assert!(!config.send.enabled && !config.files.enabled);
    assert_eq!(config.schedule.as_ref().unwrap().time, "03:00");
    assert_eq!(json!(config.chats), json!(rig.config.chats));
    assert!(FileRing::load(dir).contains(ROOM, "known-file"));
    let store = DedupeStore::load(dir).unwrap();
    for id in fixture()["state"]["dedupe.json"]["rings"][ROOM]
        .as_array()
        .unwrap()
    {
        assert!(store.seen(ROOM, id.as_str().unwrap()));
    }
    for day in ["2026-09-09", "2026-09-10"] {
        assert!(state::is_daily_claimed(dir, day.parse().unwrap()));
    }
    config
}

#[test]
fn migration_detects_missing_or_damaged_files_before_collection() {
    let rig = rig_with_dump(&transcript(4));
    let files = snapshot(&rig);
    for (name, bytes) in &files {
        fs::write(rig.state_dir.join(name), bytes).unwrap();
    }
    for (name, bytes) in &files {
        let path = rig.state_dir.join(name);
        fs::remove_file(&path).unwrap();
        assert_eq!(verify(&rig.state_dir, &files).unwrap_err(), *name);
        fs::write(&path, "{broken").unwrap();
        assert_eq!(verify(&rig.state_dir, &files).unwrap_err(), *name);
        fs::write(&path, bytes).unwrap();
    }
    assert!(!rig.driver.with_extension("args").exists());
}

struct NoDelivery;

impl Sender for NoDelivery {
    fn send_text(&self, _: &str, _: Option<RoomKind>, _: &str) -> Result<(), KakaoError> {
        panic!("an existing operation reached the sender");
    }
}

fn replay(rig: &TestRig, request: &Value) -> QueueOutcome {
    // Enable the send rails on this local copy only so a missing idempotency
    // check would reach the panicking fake. The config on disk stays off.
    let mut config = rig.config.clone();
    config.send.enabled = true;
    config.chats[0].send_allowed = true;
    let pending = rig
        .sync_root
        .join("outbox/pending")
        .join(format!("{}.json", request["id"].as_str().unwrap()));
    fs::write(&pending, request.to_string()).unwrap();
    send_queue::process_one(
        &config,
        &rig.sync_root,
        &pending,
        &Ok(vec![(ROOM.into(), false)]),
        &NoDelivery,
        &rig.state_dir,
        SystemTime::now() + Duration::from_secs(15),
    )
}

#[test]
fn migration_two_nights_restart_rollback_and_replay() {
    use Owner::{Candidate, Previous};
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig_with_dump(&transcript(4));
    let previous = rig._tmp.path().join("previous");
    let backup = rig._tmp.path().join("backup");
    fs::create_dir(&previous).unwrap();
    fs::create_dir(&backup).unwrap();
    let files = snapshot(&rig);
    for (name, bytes) in &files {
        fs::write(previous.join(name), bytes).unwrap();
    }
    let originals = seed_envelopes(&rig.sync_root);
    let done = rig.sync_root.join("outbox/done");
    let settled = done.join("settled.json");
    fs::write(&settled, fixture()["settled"].to_string()).unwrap();
    let mut services = Services {
        owner: Some(Previous),
        helpers: true,
        granted: false,
    };
    assert_eq!(services.start(Candidate, &rig), Err("writer active"));
    assert_eq!(services.owner, Some(Previous));
    services.owner = None;
    assert_eq!(services.stopped(&rig), Err("writer active"));
    services.helpers = false;
    services.stopped(&rig).unwrap();
    for name in files.keys() {
        fs::copy(previous.join(name), backup.join(name)).unwrap();
        fs::copy(backup.join(name), rig.state_dir.join(name)).unwrap();
    }
    fs::copy(&settled, backup.join("settled.json")).unwrap();
    verify(&rig.state_dir, &files).unwrap();
    verify_loaded(&rig, &rig.state_dir);
    assert_eq!(
        state::LastRead::load(&rig.state_dir)
            .date_of(SLUG, ROOM)
            .unwrap()
            .to_string(),
        "2026-09-10"
    );
    assert_eq!(
        state::RoomsFailing::load(&rig.state_dir).rooms[SLUG].count,
        1
    );
    assert_eq!(services.start(Candidate, &rig), Err("renew grant"));
    services.granted = true;
    let inflight = rig.state_dir.join("send-inflight");
    fs::create_dir_all(&inflight).unwrap();
    for pending in [
        rig.sync_root.join("outbox/pending/held.json"),
        inflight.join("held.json"),
    ] {
        fs::write(&pending, "{}").unwrap();
        assert_eq!(services.start(Candidate, &rig), Err("unsettled operation"));
        fs::remove_file(pending).unwrap();
    }

    for (night, added) in [("2026-09-11", 0), ("2026-09-12", 1)] {
        services.start(Candidate, &rig).unwrap();
        assert_eq!(services.start(Previous, &rig), Err("writer active"));
        assert_eq!(services.owner, Some(Candidate));
        let config = verify_loaded(&rig, &rig.state_dir);
        fs::write(
            rig.driver.with_file_name("native-dump.json"),
            transcript(4 + added),
        )
        .unwrap();
        let date = night.parse().unwrap();
        assert!(state::claim_daily_run(&rig.state_dir, date).unwrap());
        let report = poll_once(
            &config,
            &rig.client,
            &rig.state_dir,
            &mut RuntimeInfo::default(),
        );
        assert!(!report.collection_blocked && !report.paused);
        assert_eq!(report.rooms.len(), 1);
        assert_eq!(report.rooms[0].chat, ROOM);
        assert_eq!(report.rooms[0].error, None);
        assert_eq!(report.rooms[0].read, 4 + added);
        assert_eq!(report.new_messages, added);
        assert!(!state::claim_daily_run(&rig.state_dir, date).unwrap());
        assert_eq!(envelope_files(&rig.sync_root).len(), 4 + added);
        for (path, bytes) in &originals {
            assert_eq!(fs::read(path).unwrap(), *bytes);
        }
        assert_eq!(
            fs::read(&settled).unwrap(),
            fs::read(backup.join("settled.json")).unwrap()
        );
        services.owner = None;
    }

    // Simulate a restart that lost its grant. The previous profile and saved
    // helper schedule can resume, with all candidate records still in place.
    services.granted = false;
    assert_eq!(services.start(Candidate, &rig), Err("renew grant"));
    verify(&previous, &files).unwrap();
    verify_loaded(&rig, &previous);
    services.start(Previous, &rig).unwrap();
    assert_eq!(services.owner, Some(Previous));
    assert!(services.helpers);
    assert_eq!(services.start(Candidate, &rig), Err("writer active"));
    assert_eq!(services.owner, Some(Previous));
    services.owner = None;
    services.helpers = false;

    // Inject an interrupted send from a later generation after the two clean
    // nights. Stop and preserve its marker before any ownership change.
    let unknown = fixture()["interrupted"].clone();
    let marker = inflight.join("interrupted.json");
    fs::write(&marker, unknown.to_string()).unwrap();
    assert_eq!(services.start(Previous, &rig), Err("unsettled operation"));
    send_queue::settle_interrupted_sends(&rig.sync_root, &rig.state_dir);
    assert_eq!(services.start(Previous, &rig), Err("review outcome"));
    assert_eq!(services.owner, None);
    let uncertain = done.join("interrupted.json");
    let receipt = fs::read(&uncertain).unwrap();
    let record: Value = serde_json::from_slice(&receipt).unwrap();
    assert_eq!(record["result"]["ok"], false);
    assert!(record["result"]["error"]
        .as_str()
        .unwrap()
        .contains("may or may not have been sent"));

    // Restore the old private state twice. Replay only through queue recovery,
    // never by replacing the shared directory with the older copy.
    for _ in 0..2 {
        for name in files.keys() {
            fs::copy(backup.join(name), previous.join(name)).unwrap();
        }
        verify(&previous, &files).unwrap();
        let mut request: Value =
            serde_json::from_slice(&fs::read(backup.join("settled.json")).unwrap()).unwrap();
        request.as_object_mut().unwrap().remove("result");
        assert_eq!(replay(&rig, &request), QueueOutcome::AlreadyDone);
        assert_eq!(replay(&rig, &unknown), QueueOutcome::AlreadyDone);
        assert_eq!(
            fs::read(&settled).unwrap(),
            fs::read(backup.join("settled.json")).unwrap()
        );
        assert_eq!(fs::read(&uncertain).unwrap(), receipt);
        assert_eq!(fs::read_dir(&done).unwrap().count(), 2);
        assert_eq!(services.start(Previous, &rig), Err("review outcome"));
    }
    let mut conflict = unknown;
    conflict["text"] = "Changed request".into();
    assert!(
        matches!(replay(&rig, &conflict), QueueOutcome::Deferred(reason) if reason.contains("ID conflict"))
    );
    assert_eq!(services.owner, None);
    assert_eq!(fs::read(&uncertain).unwrap(), receipt);
    assert_eq!(
        fs::read_to_string(rig.sync_root.join("outbox/pending/interrupted.json")).unwrap(),
        conflict.to_string()
    );
    let newer = rig
        .sync_root
        .join("messages/sample-buddy/2026-09-10/161500-ab3456b0.json");
    let envelope: Value = serde_json::from_slice(&fs::read(newer).unwrap()).unwrap();
    assert_eq!(envelope["message"]["id"], fixture()["new_message_id"]);
    assert_eq!(envelope["message"]["engine"], kakao::ENGINE_NATIVE);
    assert_eq!(envelope_files(&rig.sync_root).len(), 5);
    verify_loaded(&rig, &rig.state_dir);
}
