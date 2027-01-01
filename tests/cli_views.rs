//! Goldens of every view at 80 columns, rendered from invented data.
//! `UPDATE_GOLDEN=1 cargo test --test cli_views` rewrites them.
use agent_kakao_relay::cli_views::*;
use agent_kakao_relay::config::{Config, ConfigError};
use agent_kakao_relay::kakao::{kakao_probe, KakaoProbe};
use agent_kakao_relay::repair::{plan, plan_engines, plan_senders};
use agent_kakao_relay::service::{Launchd, Plist, Service};
use serde_json::{json, Value};
use staix_cli_output::{cell_width, Report};
use std::path::{Path, PathBuf};

fn golden(name: &str, color: bool, fill: impl FnOnce(&mut Report)) -> String {
    let mut report = Report::new(Some(80), false, Default::default());
    report.options.keep_tokens_whole = true;
    fill(&mut report);
    let text = report.render(color).unwrap().join("\n") + "\n";
    if !color {
        assert!(text.lines().all(|line| cell_width(line) <= 80), "{text}");
    }
    let shown = text.replace('\u{1b}', "<ESC>");
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/{name}.txt"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &shown).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(shown, expected, "{name}");
    text
}

#[test]
fn help_views() {
    golden("help", false, help);
    golden("help.color", true, help);
    for topic in topics() {
        golden(&format!("help-{}", topic.name), false, |report| {
            help_topic(report, topic)
        });
    }
}

fn heartbeat() -> Value {
    json!({
        "state": "running",
        "heartbeat_at": "2026-12-01T08:15:00+09:00",
        "last_cycle_started": "2026-12-01T03:00:00+09:00",
        "last_cycle_finished": "2026-12-01T03:12:00+09:00",
        "next_run_at": "2026-12-02T03:00:00+09:00",
        "schedule": {"running": false},
        "rooms": [
            {"slug": "room-a", "read": 20, "new": 2, "truncated": false},
            {"slug": "room-b", "read": 20, "new": 0, "truncated": false}
        ],
        "rooms_failing": [],
        "files_captured_last_cycle": 1,
        "kakao": {"ready": true, "detail": "running, chat UI"},
        "send_enabled": false,
        "sync_root_writable": true,
        "last_error": null
    })
}

#[test]
fn health_freezes_the_wire_shape_clock_boundaries_and_state_precedence() {
    let beat = heartbeat();
    let at = beat["heartbeat_at"]
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .unwrap();
    let check = |data: &Value, age, paused, rename, state: &str, reasons: &[&str]| {
        let now = at + jiff::SignedDuration::from_secs(age);
        assert_eq!(
            health(Ok(data), Some(paused), Some(rename), now),
            json!({"version":1, "state":state, "heartbeat_age_seconds":age, "reasons":reasons})
        );
    };
    for age in [-180, 0, 180] {
        check(&beat, age, false, false, "running", &[]);
    }
    check(
        &beat,
        -181,
        false,
        false,
        "indeterminate",
        &["heartbeat_future"],
    );
    check(&beat, 181, false, false, "stale", &["heartbeat_stale"]);
    check(&beat, 0, false, true, "blocked", &["rename_pending"]);
    let mut storage = beat.clone();
    storage["last_cycle_summary"] = json!({"causes":{"message_storage_failed": 1}});
    check(
        &storage,
        0,
        false,
        false,
        "blocked",
        &["message_storage_failed"],
    );
    check(
        &storage,
        181,
        false,
        false,
        "stale",
        &["heartbeat_stale", "message_storage_failed"],
    );
    storage["last_cycle_summary"]["causes"]["message_storage_failed"] = json!(0);
    check(&storage, 0, false, false, "running", &[]);
    storage["last_cycle_summary"]["causes"]["message_storage_failed"] = json!("fixture-invalid");
    check(
        &storage,
        0,
        false,
        false,
        "indeterminate",
        &["heartbeat_invalid"],
    );
    check(&beat, 0, true, false, "transitioning", &["pause_mismatch"]);
    let mut data = beat.clone();
    data["state"] = json!("paused");
    check(&data, 0, false, false, "transitioning", &["pause_mismatch"]);
    check(&data, 0, true, false, "paused", &["paused"]);
    data["sync_root_writable"] = json!(false);
    check(
        &data,
        0,
        true,
        false,
        "blocked",
        &["storage_unwritable", "paused"],
    );
    check(
        &data,
        181,
        false,
        true,
        "stale",
        &[
            "heartbeat_stale",
            "rename_pending",
            "storage_unwritable",
            "pause_mismatch",
        ],
    );
    check(
        &data,
        -181,
        true,
        true,
        "indeterminate",
        &[
            "heartbeat_future",
            "rename_pending",
            "storage_unwritable",
            "paused",
        ],
    );
    for (field, invalid) in [
        ("state", json!("fixture-invalid")),
        ("sync_root_writable", json!("fixture-invalid")),
        ("last_cycle_summary", json!({"causes": []})),
    ] {
        let mut broken = beat.clone();
        broken[field] = invalid;
        check(
            &broken,
            181,
            false,
            false,
            "indeterminate",
            &["heartbeat_invalid", "heartbeat_stale"],
        );
    }
    for value in [
        json!({}),
        json!([]),
        json!({"state":"running","heartbeat_at":"invalid"}),
        json!({"state":"running","heartbeat_at":12}),
    ] {
        assert_eq!(
            health(Ok(&value), Some(false), Some(false), at),
            json!({"version":1,"state":"indeterminate","heartbeat_age_seconds":null,"reasons":["heartbeat_invalid"]}),
        );
    }
    assert_eq!(
        health(Err(HealthReason::HeartbeatMissing), None, Some(true), at),
        json!({"version":1,"state":"indeterminate","heartbeat_age_seconds":null,
            "reasons":["heartbeat_missing", "flags_unreadable", "rename_pending"]}),
    );
}

const PLIST: &str = "/Users/me/Library/LaunchAgents/test.agent-kakao-relay.plist";

fn service(launchd: Launchd, plist: Plist) -> Service {
    Service {
        label: "test.agent-kakao-relay",
        launchd,
        plist,
        plist_path: PLIST.into(),
        uid: "501".into(),
    }
}

fn show_status(name: &str, color: bool, data: Option<&Value>, now: &str, paused: bool) -> String {
    let view = StatusView {
        paused,
        heartbeat: data,
        sync_root: "/Users/me/bus",
        awaiting: if name.starts_with("status-problems") {
            2
        } else {
            0
        },
        unknown_presses: usize::from(name.starts_with("status-problems")),
        service: &match name {
            "status-missing" => service(Launchd::NotLoaded, Plist::Absent),
            "status-unloaded" => service(Launchd::NotLoaded, Plist::Present),
            "status-no-access" => service(Launchd::NotLoaded, Plist::Unknown),
            "status-service-unknown" => service(Launchd::Unknown, Plist::Present),
            _ => service(Launchd::Loaded, Plist::Present),
        },
        now: now.parse().unwrap(),
    };
    golden(name, color, |report| status(report, &view))
}

#[test]
fn status_views() {
    let good = heartbeat();
    let fresh = "2026-12-01T08:15:12+09:00";
    let text = show_status("status", false, Some(&good), fresh, false);
    assert!(!text.contains("Attention"));
    show_status("status-paused", false, Some(&good), fresh, true);
    let stale = show_status(
        "status-stale",
        false,
        Some(&good),
        "2026-12-01T12:20:00+09:00",
        false,
    );
    assert!(stale.contains("launchctl kickstart -k gui/501/test.agent-kakao-relay"));
    // A clock a little ahead is fine; a heartbeat hours ahead proves nothing.
    let skewed = "2026-12-01T08:14:00+09:00";
    let text = show_status("status-skewed", false, Some(&good), skewed, false);
    assert!(!text.contains("Attention"), "{text}");
    let behind = "2026-12-01T05:15:00+09:00";
    let text = show_status("status-future", false, Some(&good), behind, false);
    assert!(text.contains("daemon state unknown") && !text.contains("launchctl"));
    let mut undated = heartbeat();
    undated["heartbeat_at"] = json!("soon");
    let text = show_status("status-undated", false, Some(&undated), fresh, false);
    assert!(!text.contains("launchctl"), "{text}");
    // `kickstart` cannot start a service launchd has not loaded.
    let text = show_status("status-unloaded", false, None, fresh, false);
    assert!(text.contains("launchctl bootstrap gui/501"), "{text}");
    // Without an answer from launchd no command that changes it is printed.
    let late = "2026-12-01T12:20:00+09:00";
    for (name, data) in [
        ("status-service-unknown", Some(&good)),
        ("status-no-access", None),
    ] {
        let text = show_status(name, false, data, late, false);
        for verb in ["kickstart", "bootstrap", "bootout", "relay install"] {
            assert!(!text.contains(verb), "{text}");
        }
    }
    let text = show_status("status-missing", false, None, fresh, false);
    let install = text.find("agent-kakao-relay install").unwrap();
    assert!(
        install < text.find("launchctl bootstrap").unwrap(),
        "{text}"
    );

    // Not ready, but the relay still collects: a warning, as in doctor.
    let mut soft = heartbeat();
    let status =
        r#"{"granted":true,"running":true,"launched":false,"main_window":true,"chat_ui":false}"#;
    let probe = kakao_probe(Some(Ok(serde_json::from_str(status).unwrap())));
    assert_eq!((probe.ready, &probe.block), (Some(false), &None));
    soft["kakao"] = json!({"ready": probe.ready, "detail": probe.detail});
    let text = show_status("status-not-ready", false, Some(&soft), fresh, false);
    assert!(text.contains("⚠  KakaoTalk is not ready") && !text.contains("✗"));

    let mut bad = heartbeat();
    bad["kakao"] = json!({"ready": false, "detail": "KakaoTalk shows its login form"});
    bad["sync_root_writable"] = json!(false);
    bad["rooms"][0]["error"] = json!("read failed in Room A");
    bad["rooms"][1]["error"] = json!("window did not open");
    bad["rooms"][1]["truncated"] = json!(true);
    bad["rooms_failing"] = json!([{"slug": "room-a", "count": 3}]);
    bad["last_error"] = json!("2026-12-01T03:05:00+09:00 the driver timed out");
    let text = show_status("status-problems", false, Some(&bad), fresh, false);
    assert!(!text.contains("Room A"), "rooms are named by slug");
    show_status("status-problems.color", true, Some(&bad), fresh, false);
}

/// Every value the source of a status finding can take, with the marker and
/// the step it needs. KakaoTalk blocks must read as in doctor.
#[test]
fn every_status_finding_fits_its_source() {
    let show = |data: &Value, awaiting: usize, unknown_presses: usize| {
        let view = StatusView {
            paused: false,
            heartbeat: Some(data),
            sync_root: "/Users/me/bus",
            awaiting,
            unknown_presses,
            service: &service(Launchd::Loaded, Plist::Present),
            now: "2026-12-01T08:15:12+09:00".parse().unwrap(),
        };
        let mut report = Report::new(None, false, Default::default());
        status(&mut report, &view);
        report.render(false).unwrap().join("\n")
    };
    let one = |text: &str, marker: &str, step: &str| {
        assert!(text.contains("Attention (1)"), "{text}");
        assert!(text.contains(&format!("\n  {marker}  ")), "{text}");
        let (_, shown) = text.split_once("    →  ").expect(text);
        assert!(shown.starts_with(step), "{text}");
        assert_eq!(text.matches("    →  ").count(), 1, "{text}");
    };

    // kakao.ready with each detail the probe, the guard and the reads give.
    let doctor_step = "agent-kakao-relay doctor";
    for (why, step, probed) in [
        (
            "agent-kakao-driver not installed",
            "From the checkout, run helpers/",
            false,
        ),
        (
            "agent-kakao-driver is not granted Accessibility",
            "System Settings",
            true,
        ),
        (
            "KakaoTalk is not running after launch",
            "Open KakaoTalk on this Mac",
            true,
        ),
        ("KakaoTalk is locked", "Unlock KakaoTalk", true),
        (
            "KakaoTalk shows its login form",
            "Log in to KakaoTalk",
            true,
        ),
        ("agent-kakao-driver status timed out", doctor_step, false),
        ("chats-tab guard: not authorized", doctor_step, false),
        (
            "missing main KakaoTalk window",
            "Open the KakaoTalk chat list",
            false,
        ),
        (
            "chats-tab guard: main KakaoTalk window is missing after reopen",
            "Open the KakaoTalk chat list",
            false,
        ),
        (
            "Cannot read the KakaoTalk tab. Check the driver and its Accessibility permission, then retry.",
            "Check the driver and its Accessibility permission",
            false,
        ),
        (
            "Unrecognized tab reply. Check the driver version and update the relay and driver together.",
            "Check the driver version",
            false,
        ),
        (
            "KakaoTalk is still not on the Chats tab after pressing it. Select Chats in KakaoTalk and retry.",
            "Select Chats in KakaoTalk",
            false,
        ),
        (
            "OpenChat is selected. Select Chats in KakaoTalk and retry.",
            "Select Chats in KakaoTalk",
            false,
        ),
        (
            "Cannot identify the regular chat list. Select Chats in KakaoTalk. This version may not be supported yet.",
            "Select Chats in KakaoTalk",
            false,
        ),
        (
            agent_kakao_relay::kakao_window::DIALOG_OPEN,
            "Close the open dialog",
            false,
        ),
        (
            "expand: [DIALOG_LEFT_OPEN] close it",
            "Close the open dialog",
            false,
        ),
        (
            "agent-kakao-driver expand timed out: close any KakaoTalk window titled 'Window'",
            "Close the open dialog",
            false,
        ),
        // The room name does not decide the step.
        (
            "[NOT_FRONTMOST] KakaoTalk is not frontmost (on KakaoTalk is locked)",
            "Quit or dismiss",
            false,
        ),
    ] {
        let mut data = heartbeat();
        data["kakao"] = json!({"ready": false, "detail": why});
        one(&show(&data, 0, 0), "✗", step);
        if probed {
            let mut bad = facts();
            bad.kakao = blocked(why);
            let mut report = Report::new(None, false, Default::default());
            assert!(!doctor(&mut report, &bad));
            let text = report.render(false).unwrap().join("\n");
            one(&text, "✗", step);
        }
    }
    // Unknown is not a problem in either command, and neither is a field
    // that has no value before the first cycle.
    for detail in [json!(null), json!("running unknown, no main window")] {
        let mut data = heartbeat();
        data["kakao"] = json!({"ready": null, "detail": detail});
        data["sync_root_writable"] = json!(null);
        assert!(!show(&data, 0, 0).contains("Attention"));
    }

    let mut data = heartbeat();
    data["sync_root_writable"] = json!(false);
    one(
        &show(&data, 0, 0),
        "✗",
        "Check that this account can write to the sync root",
    );
    let json_step = "agent-kakao-relay status --json";
    for (count, text) in [
        (1, "not read for 1 cycle\n"),
        (2, "for 2 cycles in a row\n"),
    ] {
        let mut data = heartbeat();
        data["rooms_failing"] = json!([{"slug": "room-a", "count": count}]);
        let shown = show(&data, 0, 0);
        assert!(shown.contains(text), "{shown}");
        one(
            &shown,
            "✗",
            "See the detail in ~/.agent-kakao-relay/state/rooms-failing",
        );
    }
    let mut data = heartbeat();
    data["rooms"][0]["error"] = json!("read failed");
    one(&show(&data, 0, 0), "⚠", json_step);
    let mut data = heartbeat();
    data["rooms"][0]["truncated"] = json!(true);
    one(&show(&data, 0, 0), "⚠", "Read them in KakaoTalk");
    one(
        &show(&heartbeat(), 1, 0),
        "⚠",
        "Answer the save dialog in KakaoTalk",
    );
    one(&show(&heartbeat(), 0, 1), "⚠", "Answer the save dialog if");
}

fn facts() -> DoctorFacts {
    DoctorFacts {
        config_path: "/Users/me/.agent-kakao-relay/config.yaml".into(),
        config: Ok(()),
        sync_root: "/Users/me/bus".into(),
        sync: Ok(()),
        managed_rooms: 12,
        automation: Ok(85),
        files_enabled: true,
        files: Ok(()),
        driver: Some("/Users/me/.agent-kakao-relay/bin/agent-kakao-driver".into()),
        trusted: Some(Ok(true)),
        kakao: KakaoProbe {
            ready: Some(true),
            block: None,
            detail: "running, chat UI".into(),
        },
    }
}

fn blocked(why: &str) -> KakaoProbe {
    KakaoProbe {
        ready: Some(false),
        block: Some(why.into()),
        detail: why.into(),
    }
}

#[test]
fn doctor_views() {
    let check = |name: &str, color: bool, facts: &DoctorFacts| {
        let mut healthy = false;
        let text = golden(name, color, |report| healthy = doctor(report, facts));
        assert_eq!(healthy, !text.contains(" failed"), "{text}");
        let last = text.lines().last().unwrap();
        assert!(last.contains(" ok"), "the summary is last: {text}");
        text
    };
    let good = facts();
    assert!(!check("doctor", false, &good).contains("Attention"));

    let mut bad = facts();
    bad.config = Err(ConfigError::Invalid(format!(
        "cannot parse {}: bad indentation",
        bad.config_path
    )));
    let text = check("doctor-config", false, &bad);
    assert_eq!(text.matches(&bad.config_path).count(), 1);

    let mut bad = facts();
    bad.config = Err(ConfigError::NotFound(format!(
        "cannot read {}: not found",
        bad.config_path
    )));
    check("doctor-no-config", false, &bad);

    let mut bad = facts();
    bad.sync = Err("cannot create /Users/me/bus/status: Permission denied".into());
    bad.automation = Err("osascript exceeded 60s (TCC prompt not answered in time?)".into());
    bad.trusted = Some(Ok(false));
    bad.kakao = blocked("agent-kakao-driver is not granted Accessibility");
    let text = check("doctor-grants", false, &bad);
    assert_eq!(text.matches("    →").count(), 3, "{text}");
    check("doctor-grants.color", true, &bad);

    let mut bad = facts();
    bad.driver = None;
    bad.trusted = None;
    bad.files = Err("files: no agent-kakao-driver binary found".into());
    bad.kakao = blocked("agent-kakao-driver not installed");
    let missing = check("doctor-no-driver", false, &bad);
    assert!(missing.contains("helpers/agent-kakao-driver/build.sh --no-install"));
    assert!(missing.contains("helpers/agent-kakao-driver/target/agent-kakao-driver"));

    let mut bad = facts();
    bad.files = Err("files.helper \"other\" is not supported".into());
    bad.kakao = blocked("KakaoTalk shows its login form");
    check("doctor-files-login", false, &bad);

    for (name, why) in [
        ("doctor-locked", "KakaoTalk is locked"),
        ("doctor-stopped", "KakaoTalk is not running after launch"),
        // Any other error of the driver's status command.
        ("doctor-status-error", "agent-kakao-driver status timed out"),
    ] {
        let mut bad = facts();
        bad.kakao = blocked(why);
        let text = check(name, false, &bad);
        assert!(text.contains("    →"), "every failure has a step: {text}");
    }

    // `check` and `status` are separate calls: a failed check does not hide
    // what the status call read.
    let mut bad = facts();
    bad.trusted = Some(Err("agent-kakao-driver check timed out".into()));
    bad.kakao = blocked("KakaoTalk shows its login form");
    let text = check("doctor-check-login", false, &bad);
    assert!(text.contains("Log in to KakaoTalk"), "{text}");
    assert!(!text.contains("not granted"), "{text}");

    // Building the driver would not fix the helper setting. The long value
    // has no space to wrap at.
    let mut bad = facts();
    bad.driver = None;
    bad.trusted = None;
    bad.files = Err(format!(
        "files.helper {:?} is not supported",
        "x".repeat(120)
    ));
    bad.kakao = blocked("agent-kakao-driver not installed");
    let text = check("doctor-files-helper", false, &bad);
    assert!(text.contains("Set files.helper to auto"), "{text}");

    // Neither a warning nor an unknown fails the command.
    let mut soft = facts();
    soft.managed_rooms = 0;
    soft.files_enabled = false;
    soft.kakao = KakaoProbe {
        ready: None,
        block: None,
        detail: "running unknown, main window".into(),
    };
    check("doctor-warnings", false, &soft);
}

/// Every answer of the driver's `check` with every block of its `status`: the
/// block shows unless it repeats the driver's own failure, and every failure
/// has a step.
#[test]
fn doctor_shows_every_failure_once_with_a_step() {
    let no_answer = "agent-kakao-driver check timed out";
    for trusted in [
        None,
        Some(Ok(true)),
        Some(Ok(false)),
        Some(Err(no_answer.to_string())),
    ] {
        for (why, own) in [
            ("KakaoTalk is not running after launch", true),
            ("KakaoTalk is locked", true),
            ("KakaoTalk shows its login form", true),
            ("agent-kakao-driver status timed out", true),
            ("agent-kakao-driver is not granted Accessibility", false),
            ("agent-kakao-driver not installed", false),
        ] {
            let mut bad = facts();
            bad.trusted = trusted.clone();
            if trusted.is_none() {
                bad.driver = None;
            }
            bad.kakao = blocked(why);
            let driver_ok = trusted == Some(Ok(true));
            let mut report = Report::new(None, false, Default::default());
            assert!(!doctor(&mut report, &bad));
            let text = report.render(false).unwrap().join("\n");
            let shown = own || driver_ok;
            assert_eq!(text.contains(&format!("blocks collection: {why}")), shown);
            assert_eq!(text.contains("KakaoTalk: not read"), !shown, "{text}");
            let failures = usize::from(!driver_ok) + usize::from(shown);
            assert!(text.contains(&format!("Attention ({failures})")), "{text}");
            assert_eq!(text.matches("    →").count(), failures, "{text}");
        }
    }
}

/// `doctor` with the errors real files give. The command itself is not
/// run here, because it starts KakaoTalk.
#[test]
fn doctor_names_the_step_for_each_config_failure() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path, bits| {
        std::fs::set_permissions(path, PermissionsExt::from_mode(bits)).unwrap()
    };
    let show = |loaded: Result<Config, ConfigError>| {
        let mut bad = facts();
        bad.config = loaded.map(|_| ());
        let mut report = Report::new(None, false, Default::default());
        assert!(!doctor(&mut report, &bad));
        report.render(false).unwrap().join("\n")
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("relay");
    let path = dir.join("config.yaml");
    let start = "→  Start the relay once";
    let access = "→  Check that ~/.agent-kakao-relay/config.yaml is a file";
    assert!(show(Config::load(&path)).contains(start), "no folder");
    std::fs::create_dir(&dir).unwrap();
    assert!(show(Config::load(&path)).contains(start), "no file");

    mode(&dir, 0o500);
    let failed = Config::load_or_create(&path);
    assert!(!path.exists());
    let text = show(failed);
    assert!(text.contains("→  Check that this account can write to ~/.agent-kakao-relay"));
    mode(&dir, 0o700);

    std::fs::write(&path, "chats: [").unwrap();
    assert!(show(Config::load(&path)).contains("→  Fix ~/.agent-kakao-relay/config.yaml"));
    std::fs::write(&path, [0xff, 0xfe]).unwrap();
    assert!(show(Config::load(&path)).contains("→  Fix ~/.agent-kakao-relay/config.yaml"));
    mode(&path, 0o000);
    assert!(show(Config::load(&path)).contains(access), "file");
    mode(&path, 0o600);
    mode(&dir, 0o000);
    let (loaded, created) = (Config::load(&path), Config::load_or_create(&path));
    mode(&dir, 0o700);
    assert!(show(loaded).contains(access), "folder");
    assert!(show(created).contains(access), "nothing is written over it");
    assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xfe]);
    std::fs::remove_file(&path).unwrap();
    assert!(Config::load_or_create(&path).is_ok(), "the first run");
}

#[test]
fn service_views() {
    for (name, replaced, launchd, color) in [
        ("install", false, Launchd::NotLoaded, false),
        ("install.color", false, Launchd::NotLoaded, true),
        // Written again before the first bootstrap: nothing to boot out.
        ("install-replaced", true, Launchd::NotLoaded, false),
        ("install-loaded", true, Launchd::Loaded, false),
        ("install-unknown", true, Launchd::Unknown, false),
    ] {
        let service = service(launchd, Plist::Present);
        let text = golden(name, color, |report| installed(report, replaced, &service));
        assert_eq!(text.contains("bootout"), launchd == Launchd::Loaded);
        assert_eq!(text.contains("bootstrap"), launchd != Launchd::Unknown);
        assert_eq!(text.contains("replaced"), replaced);
    }
    for (name, on, changed) in [
        ("pause", true, true),
        ("pause-again", true, false),
        ("resume", false, true),
        ("resume-again", false, false),
    ] {
        golden(name, false, |report| paused(report, on, changed));
    }
}

#[test]
fn shell_words_are_quoted_only_when_needed() {
    assert_eq!(shell_quote("/a/메모-1.json"), "/a/메모-1.json");
    assert_eq!(shell_quote("/a b/c's"), r"'/a b/c'\''s'");
    assert_eq!(shell_quote("~x"), "'~x'");
}

/// The plan's paths under a fixed root, so a golden does not depend on the
/// temporary folder.
fn fixed(path: &mut PathBuf, from: &Path) {
    *path = Path::new("/Users/me/bus").join(path.strip_prefix(from).unwrap());
}

#[test]
fn repair_views() {
    let tmp = tempfile::tempdir().unwrap();
    let bus = tmp.path();
    let write = |name: &str, sender: &str, text: &str, captured: &str, engine: &str| {
        let path = bus.join("messages/room-a").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data = json!({"message": {
            "room_slug": "room-a", "sender": sender, "text": text, "attachments": [],
            "sent_at": "2026-08-16T10:15:00+09:00", "sent_at_estimated": engine == "kmsg",
            "captured_at": captured, "engine": engine,
        }});
        std::fs::write(path, data.to_string()).unwrap();
    };
    let (one, two) = ("2026-08-16T03:00:00+09:00", "2026-08-17T03:00:00+09:00");
    write("2026-08-16/a.json", "Alice", "hello", one, "native");
    write("2026-08-17/b.json", "Alice", "hello", two, "kmsg");
    write("2026-08-17/c.json", "1\n10:15 AM", "hello", two, "native");
    write("2026-08-17/d.json", "1\n11:20 AM", "other", two, "native");
    std::fs::write(bus.join("messages/room-a/2026-08-17/e.json"), "broken").unwrap();

    let end = |report: &mut Report, command: &str, root: &str, apply: bool| {
        let dir = format!("/Users/me/bus/quarantine/{command}-2026-08-18T090000+0900");
        let dir = Path::new(&dir);
        if apply {
            repair_moved(report, 1, dir);
        } else {
            let next = repair_apply(command, Path::new(root), dir, "0123456789ab");
            repair_next(report, 1, &next);
        }
    };
    let mut messages = plan(&bus.join("messages")).unwrap();
    fixed(&mut messages.messages_root, bus);
    messages.quarantine.iter_mut().for_each(|p| fixed(p, bus));
    messages.keep.iter_mut().for_each(|p| fixed(p, bus));
    messages
        .skipped
        .iter_mut()
        .for_each(|p| fixed(&mut p.0, bus));
    let mut senders = plan_senders(bus).unwrap();
    fixed(&mut senders.sync_root, bus);
    senders
        .envelopes
        .iter_mut()
        .for_each(|p| fixed(&mut p.0, bus));
    let mut engines = plan_engines(bus).unwrap();
    fixed(&mut engines.sync_root, bus);
    for pair in &mut engines.pairs {
        fixed(&mut pair.0, bus);
        fixed(&mut pair.1, bus);
    }
    for (suffix, apply, color) in [
        ("", false, false),
        ("-apply", true, false),
        (".color", false, true),
    ] {
        let text = golden(&format!("repair-messages{suffix}"), color, |report| {
            repair_messages(report, &messages, apply);
            end(report, "repair-messages", "/Users/me/bus/messages", apply);
        });
        // Every scanned file has its row, the kept ones included.
        assert!(text.contains("keep  room-a/2026-08-16/a.json"), "{text}");
        assert_eq!(text.matches("  room-a/").count(), 5, "{text}");
        golden(&format!("repair-senders{suffix}"), color, |report| {
            repair_senders(report, &senders, apply);
            end(report, "repair-senders", "/Users/me/bus", apply);
        });
        golden(&format!("repair-engines{suffix}"), color, |report| {
            repair_engines(report, &engines, apply);
            end(report, "repair-engines", "/Users/me/bus", apply);
        });
    }
    // A long slug stays inside the table.
    let slug = "a-room-with-a-very-long-name-".repeat(4);
    let mut long = messages;
    let counts = long.stats.per_room.remove("room-a").unwrap();
    long.stats.per_room.insert(slug, counts);
    golden("repair-messages-long-room", false, |report| {
        repair_messages(report, &long, false);
        end(report, "repair-messages", "/Users/me/bus/messages", false);
    });
}

mod export_command {
    use super::*;
    use std::{fs, process::Command};

    const SLUG: &str = "private-room-z";
    const FILE: &str = "private-input-z.csv";
    const CSV: &str = "﻿Date,User,Message\n,\"\",\"The message has been deleted.\"\n2026-09-11 00:00:07,\"self-z\",\"private-message-z\"\n";

    fn run(home: &Path, args: &[&str], code: i32) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_agent-kakao-relay"))
            .env_clear()
            .env("HOME", home)
            .env("AGENT_KAKAO_RELAY_NO_UI", "1")
            .current_dir(home)
            .arg("import-export")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8([out.stdout.clone(), out.stderr.clone()].concat()).unwrap();
        for private in [
            SLUG,
            FILE,
            "private-message-z",
            "self-z",
            "Private Room Z",
            "invalid-z",
        ] {
            assert!(!text.contains(private));
        }
        assert_eq!(out.status.code(), Some(code), "{text}");
        assert!(if code == 0 {
            out.stderr.is_empty()
        } else {
            out.stdout.is_empty()
        });
        text
    }

    fn setup() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let base = home.path();
        fs::create_dir(base.join(".agent-kakao-relay")).unwrap();
        fs::write(
            base.join(".agent-kakao-relay/config.yaml"),
            "sync_root: ~/bus\ntimezone: Asia/Seoul\nkakao:\n  own_name: self-z\n",
        )
        .unwrap();
        fs::create_dir_all(base.join("bus/rooms")).unwrap();
        fs::write(
            base.join("bus/rooms/rooms.json"),
            json!({
                "updated_at": "2026-09-11", "rooms": [{
                    "name":"Private Room Z", "slug":SLUG, "managed":true,
                    "send_allowed":false, "priority":"medium"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let folder = base.join("bus/messages").join(SLUG).join("2026-09-12");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("anchor.json"),
            json!({"message":{
                "id":"anchor", "chat":"Private Room Z", "sender":"sender-z", "text":"anchor",
                "sent_at_estimated":false, "sent_at":"2026-09-12T12:00:00+09:00",
                "captured_at":"2026-09-12T12:00:00+09:00"
            }})
            .to_string(),
        )
        .unwrap();
        fs::write(base.join(FILE), CSV).unwrap();
        home
    }

    fn value<'a>(report: &'a str, label: &str) -> &'a str {
        report
            .lines()
            .find_map(|line| line.trim().strip_prefix(label)?.strip_prefix(':'))
            .unwrap()
            .trim()
    }

    #[test]
    fn dry_run_then_apply_requires_the_same_whole_export_and_never_echoes_values() {
        let temp = setup();
        let home = temp.path();
        let base = ["--room", SLUG, "--file", FILE];
        let mut args = base.to_vec();
        let day = home.join("bus/messages").join(SLUG).join("2026-09-11");
        assert_eq!(value(&run(home, &args, 0), "Out of range"), "1");
        args.extend(["--since", "2026-09-11"]);
        let dry = run(home, &args, 0);
        assert!(dry.contains("dry run"));
        assert_eq!(value(&dry, "Export language"), "English (undated deletion)");
        assert_eq!(value(&dry, "2026-09"), "1");
        assert_eq!(value(&dry, "Missing messages"), "1");
        assert_eq!(value(&dry, "Incomplete"), "1");
        assert!(!home.join(".agent-kakao-relay/state").exists());
        assert!(!day.exists());
        assert_eq!(fs::read_to_string(home.join(FILE)).unwrap(), CSV);

        let mut write = args.clone();
        write.extend(["--apply", "--plan", value(&dry, "Plan ID")]);
        fs::write(home.join(FILE), format!("{CSV}invalid-z\n")).unwrap();
        assert!(run(home, &write, 1).contains("line 4"));
        assert!(!home.join(".agent-kakao-relay/state").exists());
        fs::write(home.join(FILE), CSV.replace("00:00:07", "00:00:08")).unwrap();
        assert!(run(home, &write, 1).contains("plan has changed"));
        assert!(!day.exists());

        fs::write(home.join(FILE), CSV).unwrap();
        let applied = run(home, &write, 0);
        assert_eq!(value(&applied, "Messages written"), "1");
        let saved = fs::read_dir(&day).unwrap().next().unwrap().unwrap().path();
        let envelope: Value = serde_json::from_slice(&fs::read(saved).unwrap()).unwrap();
        assert_eq!(envelope["message"]["sender"], "(me)");
        assert_eq!(envelope["message"]["text"], "private-message-z");
        assert_eq!(value(&run(home, &args, 0), "Matched"), "1");
        assert!(run(home, &write, 1).contains("plan has changed"));
        assert_eq!(fs::read_dir(&day).unwrap().count(), 1);
        assert_eq!(fs::read_to_string(home.join(FILE)).unwrap(), CSV);
    }

    #[test]
    fn only_an_unnamed_undated_deletion_can_replace_language_confirmation() {
        let temp = setup();
        let home = temp.path();
        let file = home.join(FILE);
        let base = ["--file", FILE, "--room", SLUG, "--since", "2026-09-11"];
        let marker = ",\"\",\"The message has been deleted.\"\n";
        let short = CSV.replace(marker, "");
        let text = format!("{short}2026-09-11 00:00:08,\"self-z\",\"Photo\"\n2026-09-11 00:00:09,\"self-z\",\"The message has been deleted.\"\n2026-09-11 00:00:10,\"\",\"Unknown left this chatroom.\"\n");
        fs::write(&file, &text).unwrap();
        assert!(run(home, &base, 1).contains("--english"));
        let mut args = base.to_vec();
        args.push("--english");
        let dry = run(home, &args, 0);
        assert_eq!(value(&dry, "Export language"), "English (--english)");
        assert_eq!(value(&dry, "Missing messages"), "1");
        let mut apply = base.to_vec();
        apply.extend(["--apply", "--plan", value(&dry, "Plan ID")]);
        assert!(run(home, &apply, 1).contains("--english"));
        assert!(!home.join(".agent-kakao-relay/state").exists());
        apply.push("--english");
        let result = run(home, &apply, 0);
        assert_eq!(value(&result, "Export language"), "English (--english)");
        assert_eq!(value(&result, "Messages written"), "1");
        assert_eq!(fs::read_to_string(&file).unwrap(), text);

        fs::write(&file, format!("{CSV},\"\",\"invalid-z\"\n")).unwrap();
        for options in [&base[..], &args, &apply] {
            assert!(run(home, options, 1).contains("line 4"));
        }
    }

    #[test]
    fn import_flags_are_strict_and_file_values_are_literal() {
        let temp = setup();
        let home = temp.path();
        let base = ["--file", FILE, "--room", SLUG];
        for extra in [
            &["--apply"][..],
            &["--plan", "invalid-z"],
            &["--room", "invalid-z"],
            &["--file", "invalid-z"],
            &["--since", "2026-2-10"],
            &["--since", "2026-02-30"],
            &["--since"],
            &["--apply", "--apply", "--plan", "invalid-z"],
            &["--english", "--english"],
            &["invalid-z"],
        ] {
            assert!(run(home, &[&base[..], extra].concat(), 2).contains("Usage"));
        }
        for opt in ["--file", "--room"] {
            assert!(run(home, &[opt, "invalid-z"], 2).contains("Usage"));
        }
        for name in ["--help", "--ascii", "--color=invalid"] {
            fs::write(home.join(name), CSV).unwrap();
            assert!(run(home, &["--room", SLUG, "--file", name], 0).contains("dry run"));
        }
        assert!(run(home, &["--help"], 0).contains("--apply --plan"));
        assert!(!home.join(".agent-kakao-relay/state").exists());
    }
}
