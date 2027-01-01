//! End-to-end "poll once" against a fake `agent-kakao-driver` shell script
//! placed in a temp dir. The stub prints fixture AX dumps; the relay must
//! normalize them into kakao-msg/v1 envelopes in a temp sync_root, dedupe
//! across cycles, and write a heartbeat. A real driver is never executed.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use agent_kakao_relay::config::Config;
use agent_kakao_relay::kakao::KakaoClient;
use agent_kakao_relay::poller::{poll_once, run_manual_cycle, select_rooms};
use agent_kakao_relay::state::{self, RuntimeInfo};

const NATIVE_DUMP: &str = include_str!("../fixtures/native/one-to-one-en.json");

struct TestRig {
    _tmp: tempfile::TempDir,
    sync_root: PathBuf,
    state_dir: PathBuf,
    config: Config,
    client: KakaoClient,
    driver: PathBuf,
}

/// A `agent-kakao-driver` stand-in: it reports the normal chat UI for
/// `status`, answers `open`, serves the chat list for `chats`, prints the
/// dump for `read`, and records its argv so the cycle's calls can be
/// asserted.
fn write_fake_driver(dir: &Path, dump: &str) -> PathBuf {
    let dump_path = dir.join("native-dump.json");
    fs::write(&dump_path, dump).unwrap();
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  export-check) echo '{{"clear":true}}' ;;
  status)
    [ "$#" -eq 3 ] && [ "$2" = "--snapshot-dir" ] || {{ echo 'unexpected status args' >&2; exit 3; }}
    printf '{{"ok":true,"granted":true,"running":true,"launched":false,"main_window":true,"chat_ui":true,"logged_in":true,"locked":false,"snapshot":null}}\n'
    ;;
  open)
    [ "$#" -eq 2 ] || {{ echo 'unexpected open args' >&2; exit 3; }}
    printf '{{"ok":true,"title":"%s","opened":true}}\n' "$2"
    ;;
  chats)
    printf '{{"rows":[{{"index":0,"items":[{{"role":"AXStaticText","value":"Sample Buddy"}},{{"role":"AXStaticText","value":"Sep 15"}}]}}]}}\n'
    ;;
  read)
    [ "$3" = "--limit" ] && [ "$4" = "30" ] || {{ echo 'unexpected read args' >&2; exit 3; }}
    cat "{dump}"
    ;;
  *)
    echo 'unknown driver command' >&2
    exit 2
    ;;
esac
"#,
        dump = dump_path.display()
    );
    let path = dir.join("agent-kakao-driver");
    fs::write(&path, script).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

fn rig() -> TestRig {
    rig_with_dump(NATIVE_DUMP)
}

fn rig_with_dump(dump: &str) -> TestRig {
    let tmp = tempfile::tempdir().unwrap();
    let driver = write_fake_driver(tmp.path(), dump);
    let sync_root = tmp.path().join("bus");
    let state_dir = tmp.path().join("state");
    state::ensure_bus_dirs(&sync_root).unwrap();
    fs::create_dir_all(&state_dir).unwrap();

    let config = Config {
        timezone: Some(jiff::tz::TimeZone::get("Asia/Seoul").unwrap()),
        sync_root: sync_root.display().to_string(),
        chats: vec![
            agent_kakao_relay::config::ChatConfig {
                name: "Sample Buddy".to_string(),
                enabled: true,
                priority: agent_kakao_relay::config::Priority::High,
                send_allowed: false,
                files_allowed: false,
                photos_allowed: false,
                export_allowed: false,
                kind: None,
            },
            agent_kakao_relay::config::ChatConfig {
                name: "Disabled Room".to_string(),
                enabled: false, // disabled rooms are never read
                priority: agent_kakao_relay::config::Priority::Medium,
                send_allowed: false,
                files_allowed: false,
                photos_allowed: false,
                export_allowed: false,
                kind: None,
            },
        ],
        ..Config::default()
    };
    let client = KakaoClient::new(driver.clone());
    TestRig {
        _tmp: tmp,
        sync_root,
        state_dir,
        config,
        client,
        driver,
    }
}

fn envelope_files(sync_root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let messages = sync_root.join("messages");
    if !messages.exists() {
        return out;
    }
    for room in fs::read_dir(&messages).unwrap() {
        for date in fs::read_dir(room.unwrap().path()).unwrap() {
            let date = date.unwrap();
            if !date.file_type().unwrap().is_dir() {
                continue;
            }
            for file in fs::read_dir(date.path()).unwrap() {
                out.push(file.unwrap().path());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn export_hold_survives_restart_without_stopping_ordinary_reads() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig();
    assert!(!rig.config.export.enabled);
    assert!(!rig.config.chats[0].export_allowed);
    let dir = rig.state_dir.join("exports");
    fs::create_dir(&dir).unwrap();
    let marker = dir.join("sample-buddy.pending");
    fs::write(&marker, "Sample Buddy").unwrap();
    for expected in [3, 0] {
        let mut runtime = RuntimeInfo::default();
        let cycle = poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime);
        assert!(!cycle.collection_blocked && cycle.rooms[0].read > 0);
        assert_eq!(cycle.new_messages, expected);
        assert!(marker.exists());
        assert!(runtime.block_logged.is_none());
    }
    let calls = fs::read_to_string(rig.driver.with_extension("args")).unwrap();
    assert_eq!(calls.lines().filter(|s| *s == "export-check").count(), 2);
    assert!(!calls.contains("export-text"));
}

#[test]
fn unreadable_dedupe_keeps_prior_marks_after_read_access_returns() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig();
    let dedupe = rig.state_dir.join("dedupe.json");
    // Only the 19:01 message is above the mark. Starting over files all three.
    let original = br#"{"rings":{},"high_water":{"Sample Buddy":"2026-09-10T19:00:00+09:00"}}"#;
    fs::write(&dedupe, original).unwrap();
    fs::set_permissions(&dedupe, fs::Permissions::from_mode(0o000)).unwrap();
    let mut runtime = RuntimeInfo::default();
    let cycle = |rt: &mut RuntimeInfo| poll_once(&rig.config, &rig.client, &rig.state_dir, rt);
    let blocked = cycle(&mut runtime);
    fs::set_permissions(&dedupe, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(blocked.collection_blocked && blocked.new_messages == 0);
    let error = runtime.last_error.as_deref().unwrap();
    assert!(error.contains("dedupe.json") && error.contains("restore read access"));
    assert!(fs::read_to_string(rig.state_dir.join("relay.log"))
        .unwrap()
        .contains("restore read access"));
    assert!(!rig.driver.with_extension("args").exists());
    assert!(envelope_files(&rig.sync_root).is_empty());
    assert_eq!(fs::read(&dedupe).unwrap(), original);
    assert_eq!(cycle(&mut runtime).new_messages, 1);
    assert_eq!(cycle(&mut runtime).new_messages, 0);
}

#[test]
fn malformed_dedupe_is_backed_up_byte_for_byte_and_named_in_log() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig();
    let malformed = b"{ malformed synthetic dedupe bytes\n";
    let dedupe = rig.state_dir.join("dedupe.json");
    fs::write(&dedupe, malformed).unwrap();
    let report = poll_once(
        &rig.config,
        &rig.client,
        &rig.state_dir,
        &mut RuntimeInfo::default(),
    );
    assert_eq!(report.new_messages, 3);
    let _: serde_json::Value = serde_json::from_slice(&fs::read(&dedupe).unwrap()).unwrap();
    let backups: Vec<_> = fs::read_dir(&rig.state_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| fs::read(p).is_ok_and(|bytes| bytes == malformed))
        .collect();
    assert_eq!(backups.len(), 1);
    let name = backups[0].file_name().unwrap().to_str().unwrap();
    let log = fs::read_to_string(rig.state_dir.join("relay.log")).unwrap();
    assert!(log.contains(name) && !log.contains("malformed synthetic"));
}

#[test]
fn collectors_sharing_state_refuse_overlap_across_processes() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let mut r = rig();
    const CHILD: &str = "AGENT_KAKAO_RELAY_TEST_SECOND_COLLECTOR";
    if std::env::var_os(CHILD).is_some() {
        let root = std::env::current_dir().unwrap();
        assert!(root.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        assert!(root.join("agent-kakao-driver.entered").is_file());
        r.config.ui.bind = "127.0.0.1:8892".into();
        let mut runtime = RuntimeInfo::default();
        let blocked = poll_once(&r.config, &r.client, &root.join("state"), &mut runtime);
        assert!(blocked.collection_blocked);
        let error = runtime.last_error.as_deref().unwrap();
        assert!(error.contains("another collector") && error.contains("stop the extra relay"));
        assert!(!r.driver.with_extension("args").exists());
        return;
    }

    // Keep the first read in progress until the second process has exited.
    // A blocking lock would let the fake read time out and fail the test.
    r.config.ui.bind = "127.0.0.1:8891".into();
    let script = fs::read_to_string(&r.driver).unwrap().replace(
        "  read)\n",
        r#"  read)
    : > "$0.entered"
    n=0
    while [ ! -f "$0.release" ]; do
      [ "$n" -lt 120 ] || exit 4
      sleep 0.05
      n=$((n + 1))
    done
"#,
    );
    fs::write(&r.driver, script).unwrap();
    let entered = r.driver.with_extension("entered");
    let release = r.driver.with_extension("release");
    let root = r._tmp.path().to_owned();
    let first = thread::spawn(move || {
        let _keep = r._tmp;
        run_manual_cycle(
            &r.config,
            &r.config.managed_chats(),
            &r.client,
            &r.state_dir,
            &Default::default(),
        )
    });
    let limit = Instant::now() + Duration::from_secs(5);
    while !entered.exists() && Instant::now() < limit {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(entered.exists());
    let second = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "collectors_sharing_state_refuse_overlap_across_processes",
        ])
        .current_dir(&root)
        .env("HOME", &root)
        .env(CHILD, "1")
        .output()
        .unwrap();
    fs::write(release, "").unwrap();
    let result = first.join().unwrap();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(result.new_messages, 3);
}

#[test]
fn an_empty_first_run_never_touches_the_driver_or_pending_queue() {
    let rig = rig();
    let mut config = Config::load_or_create(&rig.state_dir.join("config.yaml")).unwrap();
    config.sync_root = rig.sync_root.display().to_string();
    let pending = rig.sync_root.join("outbox/pending/new.json");
    fs::write(&pending, "invented").unwrap();
    let report = poll_once(
        &config,
        &rig.client,
        &rig.state_dir,
        &mut RuntimeInfo::default(),
    );
    agent_kakao_relay::send_queue::process_queue(
        &config,
        &rig.client,
        &rig.state_dir,
        &rig.state_dir.join("config.yaml"),
    );
    assert!(report.rooms.is_empty() && report.new_messages == 0);
    assert!(!rig.driver.with_extension("args").exists());
    assert!(envelope_files(&rig.sync_root).is_empty());
    assert_eq!(fs::read_to_string(pending).unwrap(), "invented");
    assert!(!rig.sync_root.join("media/captured.jsonl").exists());
}

#[test]
fn poll_once_writes_envelopes_and_dedupes() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig();
    let mut runtime = RuntimeInfo::default();

    let report = poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime);
    assert_eq!(report.rooms.len(), 1, "only the enabled room is read");
    assert_eq!(report.rooms[0].chat, "Sample Buddy");
    assert_eq!(report.rooms[0].read, 3);
    assert_eq!(report.new_messages, 3);
    assert!(report.rooms[0].error.is_none());

    // Envelopes land under messages/<slug>/<date>/ with ASCII-only paths.
    let files = envelope_files(&rig.sync_root);
    assert_eq!(files.len(), 3);
    for path in &files {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for dir in path
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(&rig.sync_root))
        {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let rel = path
            .strip_prefix(&rig.sync_root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(rel.is_ascii(), "bus paths must be ASCII: {rel}");
        assert!(rel.starts_with("messages/sample-buddy/"));
        let envelope: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(envelope["schema"], "kakao-msg/v1");
        assert_eq!(envelope["provider"], "kakao");
        assert_eq!(envelope["kind"], "message");
        assert_eq!(envelope["message"]["engine"], "agent-kakao-driver");
        assert_eq!(envelope["message"]["room_slug"], "sample-buddy");
        assert!(envelope["message"]["id"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
        // The dump's AXHelp date is exact, so nothing is estimated.
        assert_eq!(envelope["message"]["sent_at_estimated"], false);
    }
    let mut senders: Vec<String> = files
        .iter()
        .map(|path| {
            let envelope: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
            envelope["message"]["sender"].as_str().unwrap().to_string()
        })
        .collect();
    senders.sort();
    assert_eq!(senders, vec!["(me)", "Sample Buddy", "Sample Buddy"]);

    // The driver did the reading after the cycle-start `status` and
    // chats pass, one open plus one read for the room.
    let driver_args = fs::read_to_string(rig.driver.with_extension("args")).unwrap();
    let status = format!(
        "status --snapshot-dir {}",
        rig.state_dir.join("snapshots").display()
    );
    assert_eq!(
        driver_args.lines().collect::<Vec<_>>(),
        vec![
            status.as_str(),
            "chats --limit 500",
            "open Sample Buddy",
            "read Sample Buddy --limit 30"
        ]
    );
    assert_eq!(runtime.kakao_ready, Some(true));

    // Second cycle: the same three messages must not be re-emitted.
    let mut runtime2 = RuntimeInfo::default();
    let report2 = poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime2);
    assert_eq!(report2.new_messages, 0);
    assert_eq!(envelope_files(&rig.sync_root).len(), 3);

    // Heartbeat reflects the cycle.
    state::write_heartbeat(&rig.config, &rig.state_dir, &runtime2).unwrap();
    let heartbeat: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(rig.sync_root.join("status/relay.json")).unwrap())
            .unwrap();
    assert_eq!(heartbeat["state"], "running");
    assert_eq!(heartbeat["kakao"]["ready"], true);
}

// A quiet room whose time labels carry Korean 오전/오후 markers
// must emit zero envelopes on a second cycle — the id has to stay stable, and
// the per-room high-water mark backs the ring up. Also covers the
// sent_at_estimated flag: date-less messages are flagged, dated ones are not.
#[test]
fn korean_time_messages_are_not_reemitted_across_cycles() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    const DUMP: &str = r#"{"chat":"Sample Buddy","fetched_at":"2026-09-05T03:00:00.000Z",
      "transcript":{"x":24,"y":391,"w":760,"h":692},
      "rows":[
        {"index":0,"frame":{"x":24,"y":400,"w":760,"h":64},"items":[
          {"role":"AXStaticText","value":"정나루","frame":{"x":80,"y":400,"w":100,"h":16}},
          {"role":"AXTextArea","value":"The message has been deleted.","frame":{"x":80,"y":420,"w":240,"h":40}},
          {"role":"AXStaticText","value":"오후 1:59","frame":{"x":330,"y":450,"w":60,"h":14}}]},
        {"index":1,"frame":{"x":24,"y":470,"w":760,"h":28},"items":[
          {"role":"AXTextArea","value":"2026-09-04","frame":{"x":330,"y":470,"w":120,"h":16}}]},
        {"index":2,"frame":{"x":24,"y":500,"w":760,"h":64},"items":[
          {"role":"AXStaticText","value":"정나루","frame":{"x":80,"y":500,"w":100,"h":16}},
          {"role":"AXTextArea","value":"안녕하세요","frame":{"x":80,"y":520,"w":240,"h":40}},
          {"role":"AXStaticText","value":"오전 9:05","frame":{"x":330,"y":550,"w":60,"h":14}}]},
        {"index":3,"frame":{"x":24,"y":570,"w":760,"h":28},"items":[
          {"role":"AXTextArea","value":"2026-09-05","frame":{"x":330,"y":570,"w":120,"h":16}}]}
      ]}"#;
    let rig = rig_with_dump(DUMP);
    let mut runtime = RuntimeInfo::default();

    let report = poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime);
    assert_eq!(report.rooms[0].read, 2);
    assert_eq!(report.new_messages, 2);

    let files = envelope_files(&rig.sync_root);
    assert_eq!(files.len(), 2);
    let envelopes: Vec<serde_json::Value> = files
        .iter()
        .map(|p| serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap())
        .collect();
    let estimated = envelopes
        .iter()
        .find(|e| e["message"]["sent_at_estimated"].as_bool() == Some(true))
        .expect("the date-less Korean-time message must be flagged estimated");
    assert_eq!(
        estimated["message"]["text"],
        "The message has been deleted."
    );
    let observed = envelopes
        .iter()
        .find(|e| e["message"]["sent_at_estimated"].as_bool() == Some(false))
        .expect("the message with a date separator must be marked observed");
    assert!(observed["message"]["sent_at"]
        .as_str()
        .unwrap()
        .starts_with("2026-09-04T09:05:00"));

    // The dedupe store persists a per-room high-water mark.
    let store: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(rig.state_dir.join("dedupe.json")).unwrap())
            .unwrap();
    assert!(store["high_water"]["Sample Buddy"].is_string());

    // Second cycle with identical rendered content: nothing new.
    let mut runtime2 = RuntimeInfo::default();
    let report2 = poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime2);
    assert_eq!(report2.new_messages, 0);
    assert_eq!(envelope_files(&rig.sync_root).len(), 2);
}

#[test]
fn paused_relay_skips_reads_but_still_heartbeats() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig();
    state::set_paused(&rig.state_dir, true).unwrap();
    let mut runtime = RuntimeInfo::default();

    let report = poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime);
    assert_eq!(report.new_messages, 0);
    assert!(envelope_files(&rig.sync_root).is_empty());

    state::write_heartbeat(&rig.config, &rig.state_dir, &runtime).unwrap();
    let heartbeat: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(rig.sync_root.join("status/relay.json")).unwrap())
            .unwrap();
    assert_eq!(heartbeat["state"], "paused");
    assert!(heartbeat["heartbeat_at"].is_string());
}

// A manual run is the operator saying "now": it ignores the pause flag, never
// claims the daily run, and reports exactly the rooms it was given.
#[test]
fn manual_cycle_ignores_pause_never_claims_and_reports_selected_rooms() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig();
    state::set_paused(&rig.state_dir, true).unwrap();

    // Baseline: the scheduled path still stops at the pause check.
    let mut paused_runtime = RuntimeInfo::default();
    let paused = poll_once(
        &rig.config,
        &rig.client,
        &rig.state_dir,
        &mut paused_runtime,
    );
    assert!(paused.rooms.is_empty(), "pause wiring must stay intact");

    let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
    let rooms = select_rooms(&rig.config, &[]).unwrap();
    let report = run_manual_cycle(&rig.config, &rooms, &rig.client, &rig.state_dir, &runtime);
    assert_eq!(report.rooms.len(), 1, "only the enabled room is read");
    assert_eq!(report.new_messages, 3);

    let shared = runtime.read().unwrap();
    assert!(!shared.cycle_in_progress);
    assert_eq!(shared.cycle_kind, Some("manual"));
    assert_eq!(shared.room_counts.len(), 1);
    assert_eq!(shared.room_counts[0].chat, "Sample Buddy");
    assert!(shared.pending_manual.is_none());
    drop(shared);

    // The daily schedule is untouched, and the relay is still paused.
    assert!(!state::is_daily_claimed(
        &rig.state_dir,
        rig.config.now().date()
    ));
    assert!(state::is_paused(&rig.state_dir));
}

// A cycle publishes its record only once it has ended, with counts that
// match the bus and nothing that names a room or quotes a message.
#[test]
fn a_manual_cycle_publishes_its_record_after_its_envelopes() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let rig = rig();
    let record_path = rig.sync_root.join("status/last-cycle.json");
    // The driver notes a record that is already there while it reads.
    let script = fs::read_to_string(&rig.driver).unwrap().replacen(
        "#!/bin/sh\n",
        &format!(
            "#!/bin/sh\n[ -e '{}' ] && : > \"$0.early\"\n",
            record_path.display()
        ),
        1,
    );
    fs::write(&rig.driver, script).unwrap();
    let runtime = std::sync::Arc::new(std::sync::RwLock::new(RuntimeInfo::default()));
    let rooms = select_rooms(&rig.config, &[]).unwrap();

    run_manual_cycle(&rig.config, &rooms, &rig.client, &rig.state_dir, &runtime);

    assert!(!rig.driver.with_extension("early").exists());
    let raw = fs::read_to_string(&record_path).unwrap();
    let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(record["schema"], "kakao-cycle/v1");
    let ended = &record["last_ended"];
    assert_eq!(ended["kind"], "manual");
    assert_eq!(ended["outcome"], "completed");
    assert_eq!(ended["rooms_read"], 1);
    assert_eq!(
        ended["new_messages"],
        envelope_files(&rig.sync_root).len() as u64
    );
    assert_eq!(&record["last_with_news"], ended);
    let shared = runtime.read().unwrap();
    assert_eq!(
        ended["finished_at"].as_str(),
        shared.last_cycle_finished.as_deref()
    );
    drop(shared);
    assert!(!raw.contains("Sample Buddy") && !raw.contains("sample-buddy"));
    for path in envelope_files(&rig.sync_root) {
        let envelope: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert!(!raw.contains(envelope["message"]["text"].as_str().unwrap()));
    }

    // Nothing new: the news stays with the first cycle.
    run_manual_cycle(&rig.config, &rooms, &rig.client, &rig.state_dir, &runtime);
    let next: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(next["last_with_news"], record["last_with_news"]);
    assert_ne!(next["last_ended"]["cycle_id"], ended["cycle_id"]);
}

// A read whose opened room title differs from the configured name must be
// skipped, not filed under the wrong room.
#[test]
fn read_opening_the_wrong_room_is_skipped_and_reported() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let wrong_room_dump = NATIVE_DUMP.replacen("Sample Buddy", "Other Room", 1);
    let rig = rig_with_dump(&wrong_room_dump);
    let mut runtime = RuntimeInfo::default();

    let report = poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime);
    assert_eq!(report.rooms.len(), 1);
    assert_eq!(report.rooms[0].chat, "Sample Buddy");
    assert_eq!(report.rooms[0].read, 0);
    assert_eq!(report.new_messages, 0);
    let error = report.rooms[0].error.as_deref().unwrap_or_default();
    assert!(error.contains("instead of"), "unexpected error: {error}");
    assert!(envelope_files(&rig.sync_root).is_empty());
}

// Even with global and room file permission, no UI means no file pass.
#[test]
fn poll_once_skips_files_when_the_ui_is_disabled() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    const TEST_ROOM: &str = "zzz-e2e-file-capture-test-room-never-real";
    let dump = NATIVE_DUMP.replace("Sample Buddy", TEST_ROOM);

    let tmp = tempfile::tempdir().unwrap();
    let driver = write_fake_driver(tmp.path(), &dump);
    let sync_root = tmp.path().join("bus");
    let state_dir = tmp.path().join("state");
    let downloads = tmp.path().join("downloads");
    state::ensure_bus_dirs(&sync_root).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&downloads).unwrap();

    let config = Config {
        sync_root: sync_root.display().to_string(),
        chats: vec![agent_kakao_relay::config::ChatConfig {
            name: TEST_ROOM.to_string(),
            enabled: true,
            priority: agent_kakao_relay::config::Priority::High,
            send_allowed: false,
            files_allowed: true,
            photos_allowed: false,
            export_allowed: false,
            kind: None,
        }],
        files: agent_kakao_relay::config::FilesConfig {
            enabled: true,
            download_dir: Some(downloads.display().to_string()),
            ..Default::default()
        },
        ..Config::default()
    };
    let client = KakaoClient::new(driver);
    let mut runtime = RuntimeInfo::default();

    let room = sync_root
        .join("messages")
        .join(agent_kakao_relay::rooms::slugify_base(TEST_ROOM));
    fs::create_dir_all(&room).unwrap();
    let list = room.join("attachments.jsonl");
    let pending = r#"{"message_id":"sample","name":"test-z.pdf","sent_at":"2026-09-11T09:11:00Z","count":1,"status":"pending"}"#;
    fs::write(&list, pending).unwrap();

    let report = poll_once(&config, &client, &state_dir, &mut runtime);

    assert_eq!(report.rooms.len(), 1);
    assert_eq!(report.rooms[0].chat, TEST_ROOM);
    assert_eq!(report.rooms[0].read, 3, "message reads are unaffected");
    assert_eq!(report.rooms[0].files, 0, "no real window to capture from");
    assert_eq!(fs::read_to_string(list).unwrap(), pending);
    assert!(!sync_root.join("media/captured.jsonl").exists());
    // AGENT_KAKAO_RELAY_NO_UI skips the file pass entirely, so no ring is
    // written; the cycle itself must still complete with files == 0.
    assert!(
        !state_dir.join("files.json").exists(),
        "no file pass runs when the UI is disabled"
    );
}

// The old last label precedes the mark. Carrying it across the button
// would suppress the first message of the new day permanently.
#[test]
fn first_run_after_a_button_is_filed_once_on_its_own_day() {
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let full = include_str!("fixtures/button-separator.json");
    let mut prior: serde_json::Value = serde_json::from_str(full).unwrap();
    prior["rows"].as_array_mut().unwrap().truncate(2);
    prior["rows"][1]["items"][0]["value"] = "6:00 PM".into();
    prior["rows"][1]["items"][1]["value"] = "Earlier checkpoint".into();
    let rig = rig_with_dump(&prior.to_string());
    let mut runtime = RuntimeInfo::default();
    let mut cycle = || poll_once(&rig.config, &rig.client, &rig.state_dir, &mut runtime);
    assert_eq!(cycle().new_messages, 2);
    fs::write(rig.driver.with_file_name("native-dump.json"), full).unwrap();
    assert_eq!(cycle().new_messages, 2);
    assert_eq!(cycle().new_messages, 0);
    let envelopes: Vec<serde_json::Value> = envelope_files(&rig.sync_root)
        .iter()
        .map(|p| serde_json::from_slice(&fs::read(p).unwrap()).unwrap())
        .collect();
    let first: Vec<_> = envelopes
        .iter()
        .filter(|e| e["message"]["text"] == "A new draft")
        .collect();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["message"]["sent_at"], "2026-09-11T09:25:00+09:00");
    assert_eq!(first[0]["message"]["sent_at_estimated"], false);
}

#[test]
fn mixed_native_history_survives_a_write_failure_and_restart() {
    use agent_kakao_relay::{kakao, native, poller};
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let input = include_str!("fixtures/button-separator.json");
    let rig = rig_with_dump(input);
    let dump = native::parse_dump(input).unwrap();
    let read = native::extract_messages(&dump, 30);
    let room = rig.sync_root.join("messages/sample-buddy");
    let earlier = room.join("2026-09-10");
    fs::create_dir_all(&earlier).unwrap();
    let fixtures = [
        include_str!("fixtures/legacy-native.json"),
        include_str!("fixtures/current-native.json"),
    ];
    let mut originals = Vec::new();
    for (raw, bytes) in read.messages.iter().zip(fixtures) {
        let saved: serde_json::Value = serde_json::from_str(bytes).unwrap();
        let envelope = kakao::build_envelope(
            &dump.chat,
            "sample-buddy",
            raw,
            &rig.config.now(),
            1,
            kakao::ENGINE_NATIVE,
        );
        assert_eq!(saved["message"]["id"], envelope.message.id);
        let path = poller::envelope_path(&rig.sync_root, &envelope);
        fs::write(&path, bytes).unwrap();
        originals.push((path, bytes));
    }
    // Block the first new day's directory, then reopen all state on each poll.
    let blocked = room.join("2026-09-11");
    fs::write(&blocked, "").unwrap();
    let restart = || {
        poll_once(
            &rig.config,
            &rig.client,
            &rig.state_dir,
            &mut RuntimeInfo::default(),
        )
    };
    assert_eq!(restart().new_messages, 0);
    let dedupe: serde_json::Value =
        serde_json::from_slice(&fs::read(rig.state_dir.join("dedupe.json")).unwrap()).unwrap();
    assert!(dedupe["resume"][&dump.chat].is_object());
    fs::remove_file(blocked).unwrap();
    assert_eq!(restart().new_messages, 2);
    assert_eq!(restart().new_messages, 0);
    for (path, bytes) in originals {
        assert_eq!(fs::read_to_string(path).unwrap(), bytes);
    }
    let files = envelope_files(&rig.sync_root);
    assert_eq!(files.len(), 4);
    for raw in &read.messages {
        let expected = kakao::build_envelope(
            &dump.chat,
            "sample-buddy",
            raw,
            &rig.config.now(),
            1,
            kakao::ENGINE_NATIVE,
        );
        let path = poller::envelope_path(&rig.sync_root, &expected);
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["message"]["id"], expected.message.id);
        if !path.starts_with(&earlier) {
            assert_eq!(saved["message"]["engine"], kakao::ENGINE_NATIVE);
        }
    }
}

#[test]
fn offline_recovery_is_idempotent_and_the_poller_does_not_refile() {
    check_offline_recovery(None, "maru-kakao-driver");
}

#[test]
fn offline_recovery_accepts_export_history() {
    check_offline_recovery(None, agent_kakao_relay::kakao::ENGINE_EXPORT);
}

#[test]
fn offline_recovery_uses_the_original_title_after_a_rename() {
    check_offline_recovery(Some("Earlier title"), "agent-kakao-driver");
}

fn check_offline_recovery(origin: Option<&str>, engine: &str) {
    use agent_kakao_relay::{kakao, native, poller, recover};
    std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1");
    let input = include_str!("fixtures/button-separator.json");
    let rig = rig_with_dump(input);
    let dumps = tempfile::tempdir().unwrap();
    fs::write(dumps.path().join("0.json"), input).unwrap();
    let dump = native::parse_dump(input).unwrap();
    let chat = &dump.chat;
    let registry = serde_json::json!({"updated_at":"2026-09-12","rooms":[{
        "name":chat,"slug":"sample-buddy","managed":true,"send_allowed":false,"priority":"high"
    }]});
    fs::create_dir_all(rig.sync_root.join("rooms")).unwrap();
    fs::write(rig.sync_root.join("rooms/rooms.json"), registry.to_string()).unwrap();
    let read = native::extract_messages(&dump, 30);
    let envelope = |i: usize| {
        kakao::build_envelope(
            origin.unwrap_or(chat),
            "sample-buddy",
            &read.messages[i],
            &rig.config.now(),
            1,
            kakao::ENGINE_NATIVE,
        )
    };
    let mut first = envelope(0);
    first.message.engine = engine.into();
    first.message.captured_at = "2026-09-10T17:00:00+09:00".into();
    let first_path = poller::write_envelope(&rig.sync_root, &first).unwrap();
    let mut saved = envelope(3);
    saved.message.captured_at = "2026-09-11T10:00:00+09:00".into();
    let saved_path = poller::write_envelope(&rig.sync_root, &saved).unwrap();
    let mut store = poller::DedupeStore::default();
    store.observe_high_water(chat, "2026-09-12T00:00:00+09:00");
    store.save(&rig.state_dir).unwrap();
    let paths = [
        rig.state_dir.join("dedupe.json"),
        rig.state_dir.join("files.json"),
        rig.sync_root.join("media/captured.jsonl"),
    ];
    fs::create_dir_all(rig.sync_root.join("media")).unwrap();
    fs::write(&paths[1], "{}").unwrap();
    fs::write(&paths[2], "").unwrap();
    if let Some(old) = origin {
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&paths[0]).unwrap()).unwrap();
        state["origins"] = serde_json::json!({(chat):old});
        fs::write(&paths[0], state.to_string()).unwrap();
    }
    let paths = [&paths[0], &paths[1], &paths[2], &first_path, &saved_path];
    let snapshot = || paths.each_ref().map(|p| fs::read(p).unwrap());
    let before = snapshot();
    let run = |apply| {
        recover::run(
            dumps.path(),
            &rig.sync_root,
            &rig.state_dir,
            apply,
            &rig.config.now(),
        )
        .unwrap()
        .remove(0)
        .1
    };
    assert_eq!(run(false).missing, 1);
    assert_eq!(envelope_files(&rig.sync_root).len(), 2);
    assert_eq!(run(true).written, 1);
    assert_eq!(run(false).missing, 0);
    assert_eq!(run(true).written, 0);
    assert_eq!(snapshot(), before);
    let path = poller::envelope_path(&rig.sync_root, &envelope(2));
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["message"]["engine"], kakao::ENGINE_NATIVE);
    assert_eq!(saved["message"]["chat"], chat.as_str());
    assert_eq!(saved["message"]["id"], envelope(2).message.id);
    let report = poll_once(
        &rig.config,
        &rig.client,
        &rig.state_dir,
        &mut RuntimeInfo::default(),
    );
    assert_eq!(report.rooms[0].read, 4);
    assert_eq!(report.new_messages, 0);
    assert_eq!(envelope_files(&rig.sync_root).len(), 3);
}

#[path = "e2e_poll/migration.rs"]
mod migration;
