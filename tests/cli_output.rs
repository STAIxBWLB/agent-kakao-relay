//! Exercise the actual terminal boundary with isolated configuration and state.
use staix_cli_output::cell_width;
use std::{fs, path::Path, process::Command};

fn cli(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-kakao-relay"));
    cmd.env_clear()
        .env("HOME", home)
        .env("AGENT_KAKAO_RELAY_NO_LAUNCHD", "1")
        .env("LANG", "ko_KR.UTF-8")
        .env("COLUMNS", "80")
        .current_dir(home)
        .args(args);
    cmd
}

const HEARTBEAT: &str = r#"{"state":"running","heartbeat_at":"2026-12-01T08:15:00+09:00","last_cycle_finished":null,"next_run_at":"2026-12-02T03:00:00+09:00","rooms":[{"slug":"first","engine":"maru-kakao-driver"},{"slug":"second","engine":"agent-kakao-driver"}],"extra":{"count":7}}"#;

fn setup() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    fs::create_dir(root.join(".agent-kakao-relay")).unwrap();
    fs::write(
        root.join(".agent-kakao-relay/config.yaml"),
        "sync_root: ~/bus\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("bus/status")).unwrap();
    fs::write(root.join("bus/status/relay.json"), HEARTBEAT).unwrap();
    home
}

fn run(cmd: &mut Command) -> String {
    let result = cmd.output().unwrap();
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{result:?}"
    );
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn text_export_review_names_each_room_without_changing_machine_status() {
    let home = setup();
    let dir = home.path().join(".agent-kakao-relay/state/exports");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("sample-a.pending"), "Test room A").unwrap();
    fs::write(dir.join("sample-b.pending"), "Test room B").unwrap();
    fs::write(dir.join("sample-c.completed"), "2026-09-01T00:00:00Z").unwrap();
    let beat =
        serde_json::json!({"state":"running","heartbeat_at":jiff::Timestamp::now()}).to_string();
    fs::write(home.path().join("bus/status/relay.json"), &beat).unwrap();
    for args in [
        &["status"][..],
        &["status", "--lang", "en"],
        &["status", "--lang", "ko"],
    ] {
        let out = cli(home.path(), args)
            .env("COLUMNS", "220")
            .output()
            .unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(
            text.contains("Test room A") && text.contains("Test room B"),
            "{text}"
        );
        assert!(text.contains("state/exports/sample-b.pending"));
        assert!(!text.contains("sample-c"));
    }
    assert_eq!(
        run(&mut cli(home.path(), &["status", "--json"])).trim(),
        beat
    );
    fs::rename(dir.join("sample-a.pending"), dir.join("sample-a.reviewed")).unwrap();
    let result = cli(home.path(), &["status"]).output().unwrap();
    let text = String::from_utf8([result.stdout, result.stderr].concat()).unwrap();
    assert!(!text.contains("Test room A") && text.contains("Test room B"));
}

#[test]
fn export_state_errors_are_not_reported_as_rooms_in_either_language() {
    for linked in [false, true] {
        let home = setup();
        let state = home.path().join(".agent-kakao-relay/state");
        fs::create_dir_all(&state).unwrap();
        let exports = state.join("exports");
        if linked {
            std::os::unix::fs::symlink(home.path(), exports).unwrap();
        } else {
            // ENOTDIR is deterministic even if the test user can bypass mode bits.
            fs::write(exports, "unreadable as a directory").unwrap();
        }
        let beat = serde_json::json!({"state":"running","heartbeat_at":jiff::Timestamp::now()})
            .to_string();
        fs::write(home.path().join("bus/status/relay.json"), &beat).unwrap();
        for (args, message, code) in [
            (&["status"][..], "Cannot verify the export history", 0),
            (
                &["status", "--lang", "en"],
                "Cannot verify the export history",
                1,
            ),
            (
                &["status", "--lang", "ko"],
                "내보내기 기록을 확인할 수 없습니다",
                1,
            ),
        ] {
            let out = cli(home.path(), args)
                .env("COLUMNS", "240")
                .output()
                .unwrap();
            let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
            assert_eq!(out.status.code(), Some(code), "{text}");
            assert!(
                text.contains(message) && text.contains("state/exports"),
                "{text}"
            );
            for wrong in [
                "Export review needed for",
                "moving the marker",
                "대화 내보내기 확인 필요",
            ] {
                assert!(!text.contains(wrong), "{text}");
            }
        }
        assert_eq!(
            run(&mut cli(home.path(), &["status", "--json"])).trim(),
            beat
        );
    }
}

#[test]
fn photo_review_is_visible_before_a_fresh_heartbeat_changes() {
    let home = setup();
    let dir = home.path().join(".agent-kakao-relay/state");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("photo-pending.json"), "fixture-private").unwrap();
    let beat =
        serde_json::json!({"state":"running", "heartbeat_at":jiff::Timestamp::now()}).to_string();
    fs::write(home.path().join("bus/status/relay.json"), &beat).unwrap();
    for (args, expected, code) in [
        (&["status"][..], "queued sends", 0),
        (&["status", "--lang", "en"], "queued sends", 1),
        (&["status", "--lang", "ko"], "전송", 1),
    ] {
        let out = cli(home.path(), args)
            .env("COLUMNS", "200")
            .output()
            .unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert_eq!(out.status.code(), Some(code), "{text}");
        assert!(
            text.contains("state/photo-pending.json") && text.contains(expected),
            "{text}"
        );
        assert!(!text.contains("fixture-private"));
    }
    assert_eq!(
        run(&mut cli(home.path(), &["status", "--json"])).trim(),
        beat
    );
    let health = run(&mut cli(home.path(), &["status", "--health"]));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&health).unwrap()["state"],
        "running"
    );
}

#[test]
fn flags_environment_locale_and_json() {
    let home = setup();
    let auto = || cli(home.path(), &["status", "--color=auto"]);
    let esc = char::from(27);
    assert!(run(auto().env("FORCE_COLOR", "1")).contains(esc));
    assert!(!run(auto().env("NO_COLOR", "1").env("FORCE_COLOR", "1")).contains(esc));
    let ascii = run(auto().env("LANG", "C"));
    assert!(ascii.is_ascii() && ascii.contains("> Collection") && ascii.contains("->"));
    assert_eq!(ascii, run(&mut cli(home.path(), &["status", "--ascii"])));
    let json =
        run(cli(home.path(), &["status", "--json", "--color=always"]).env("FORCE_COLOR", "1"));
    assert_eq!(json.trim_end(), HEARTBEAT);
    // Help is not JSON, so it keeps the color that was asked for.
    let help = ["status", "--json", "--help", "--color=always"];
    assert!(run(&mut cli(home.path(), &help)).contains(esc));
    assert_eq!(
        fs::read_to_string(home.path().join("bus/status/relay.json")).unwrap(),
        HEARTBEAT
    );
}

#[test]
fn reports_fit_eighty_cells_and_sanitize_untrusted_content() {
    let home = setup();
    let mut data: serde_json::Value = serde_json::from_str(HEARTBEAT).unwrap();
    data["last_error"] = format!("{}[31m{}", char::from(27), "오류 ".repeat(55)).into();
    fs::write(home.path().join("bus/status/relay.json"), data.to_string()).unwrap();
    for command in ["status", "help"] {
        let text = run(&mut cli(home.path(), &[command]));
        assert!(!text.contains(char::from(27)));
        // A path stays whole to be copied, alone on its line.
        let fits = |s: &str| cell_width(s) <= 80 || s.trim_start().starts_with('/');
        assert!(text.lines().all(fits), "{text}");
        if command == "status" {
            assert!(text.contains("State:       daemon not running"), "{text}");
            assert!(text.contains("오류"));
        }
    }
}

#[test]
fn repair_paths_can_look_like_presentation_flags() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join("--ascii")).unwrap();
    let text = run(&mut cli(
        home.path(),
        &[
            "--color=never",
            "repair-messages",
            "--root",
            "--ascii",
            "--quarantine",
            "--color=invalid",
        ],
    ));
    assert!(text.contains("dry run") && text.contains("Nothing to move"));
}

#[test]
fn failures_and_usage_use_stderr() {
    let home = tempfile::tempdir().unwrap();
    for (args, code) in [
        (&["status"][..], 1),
        (&["unknown"], 2),
        (&["repair-messages", "--root"], 2),
        (&["pause", "--color=invalid"], 2),
        (&["--color=invalid", "pause"], 2),
        (&["pause", "--color"], 2),
        (&["--root", "x", "pause"], 2),
        // Here `--help` is the folder, not a request for help.
        (
            &["repair-messages", "--color=invalid", "--root", "--help"],
            2,
        ),
        (&["pause", "--root", "--color=invalid"], 2),
        (&["resume", "--quarantine", "--ascii"], 2),
        (&["--root", "--help"], 2),
        (&["--ascii", "--quarantine", "--help"], 2),
    ] {
        let out = cli(home.path(), args).output().unwrap();
        assert_eq!(out.status.code(), Some(code));
        assert!(out.stdout.is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.starts_with("agent-kakao-relay: "), "{err}");
        assert!(
            err.contains(if code == 2 { "Usage:" } else { "→" }),
            "{err}"
        );
    }
    assert!(!home.path().join(".agent-kakao-relay/state/paused").exists());
}

#[test]
fn missing_heartbeat_keeps_the_relative_path_copyable_under_a_long_sync_root() {
    let home = setup();
    fs::write(
        home.path().join(".agent-kakao-relay/config.yaml"),
        format!("sync_root: ~/{}\n", "long-directory/".repeat(10)),
    )
    .unwrap();
    let out = cli(home.path(), &["status", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let error = String::from_utf8(out.stderr).unwrap();
    assert!(error.contains("status/relay.json"), "{error}");
    assert!(error.contains("sync root"), "{error}");
    assert!(error.lines().all(|line| cell_width(line) <= 80));
}

#[test]
fn missing_or_malformed_heartbeat_never_leaks_into_json() {
    let home = setup();
    let file = home.path().join("bus/status/relay.json");
    fs::remove_file(&file).unwrap();
    assert!(run(&mut cli(home.path(), &["status"])).contains("No heartbeat yet"));
    for (content, cause) in [
        (None, "read heartbeat"),
        (Some("broken"), "expected value at line 1 column 1"),
        (
            Some("{\n  \"state\":"),
            "EOF while parsing a value at line 2 column 10",
        ),
        (Some("[]"), "expected a JSON object"),
    ] {
        if let Some(data) = content {
            fs::write(&file, data).unwrap();
        }
        let out = cli(home.path(), &["status", "--json", "--color=always"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.contains(&27));
        let error = String::from_utf8(out.stderr).unwrap();
        let error = error.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(error.contains(cause), "{error}");
    }
}

// Make a desktop probe visible in the home snapshot, even if it fails.
fn trap_desktop_probes(home: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for name in ["osascript", "open", "agent-kakao-driver"] {
        let trap = home.join(name);
        fs::write(&trap, "#!/bin/sh\n: > \"$HOME/probe-called\"\nexit 1\n").unwrap();
        fs::set_permissions(&trap, PermissionsExt::from_mode(0o700)).unwrap();
    }
}

#[test]
fn doctor_stops_before_desktop_probes_during_photo_review() {
    let home = setup();
    let root = home.path();
    trap_desktop_probes(root);
    let dir = root.join(".agent-kakao-relay/state");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("photo-pending.json"), "fixture-private").unwrap();
    let before = contents(root);
    let output = cli(root, &["doctor"])
        .env("PATH", root)
        .env("COLUMNS", "200")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(!root.join("probe-called").exists());
    assert_eq!(contents(root), before);
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    for hint in ["menu", "download folder", "state/photo-pending.json"] {
        assert!(diagnostic.contains(hint), "{diagnostic}");
    }
    assert!(!diagnostic.contains("fixture-private"));
}

#[test]
fn health_is_offline_read_only_and_private_even_on_operational_errors() {
    use serde_json::{json, Value};
    let home = tempfile::tempdir().unwrap();
    trap_desktop_probes(home.path());
    let profile = home.path().join(".agent-kakao-relay");
    let config = profile.join("config.yaml");
    let file = home.path().join("fixture-bus/status/relay.json");
    let state = profile.join("state");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let check = |state: &str, reasons: &[&str], dated| {
        let before = contents(home.path());
        let out = cli(home.path(), &["status", "--health", "--color=always"])
            .env("FORCE_COLOR", "1")
            .env("PATH", home.path())
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(i32::from(state != "running")),
            "{out:?}"
        );
        assert_eq!(contents(home.path()), before);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(out.stderr.is_empty(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(
            !text.contains("fixture-") && !text.contains('/') && !text.contains(char::from(27))
        );
        let report: Value = serde_json::from_str(&text).unwrap();
        let age = &report["heartbeat_age_seconds"];
        assert!(if dated { age.is_i64() } else { age.is_null() });
        assert_eq!(
            report,
            json!({"version":1,"state":state,"heartbeat_age_seconds":age,"reasons":reasons})
        );
    };
    check("indeterminate", &["config_missing"], false);
    assert!(!profile.exists());
    fs::create_dir_all(&config).unwrap();
    check("indeterminate", &["config_unreadable"], false);
    fs::remove_dir(&config).unwrap();
    fs::write(&config, "read_limit: fixture-invalid").unwrap();
    check("indeterminate", &["config_invalid"], false);
    fs::write(
        &config,
        format!(
            "sync_root: ~/fixture-bus\nui: {{bind: '{}', token: fixture-token}}\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    check("indeterminate", &["heartbeat_missing"], false);
    assert!(!home.path().join("fixture-bus").exists() && !state.exists());
    fs::create_dir_all(&file).unwrap();
    check("indeterminate", &["heartbeat_unreadable"], false);
    fs::remove_dir(&file).unwrap();
    for bad in [
        "fixture-private error",
        "[]",
        "{}",
        r#"{"state":"fixture-private"}"#,
    ] {
        fs::write(&file, bad).unwrap();
        check("indeterminate", &["heartbeat_invalid"], false);
    }
    let mut beat = json!({
        "state":"running", "heartbeat_at":jiff::Timestamp::now().to_string(),
        "rooms":[{"name":"fixture-title","message":"fixture-message"}],
        "last_error":"fixture-error", "kakao":{"ready":false, "detail":"fixture-detail"}
    });
    fs::write(&file, beat.to_string()).unwrap();
    check("running", &[], true);
    // A fresh relay can have no summary yet. Older summaries may omit causes.
    for summary in [Value::Null, json!({}), json!({"causes": null})] {
        beat["last_cycle_summary"] = summary;
        fs::write(&file, beat.to_string()).unwrap();
        check("running", &[], true);
    }
    for invalid in [json!("fixture-damaged"), json!(["fixture-private"])] {
        for summary in [invalid.clone(), json!({"causes": invalid})] {
            beat["last_cycle_summary"] = summary;
            fs::write(&file, beat.to_string()).unwrap();
            check("indeterminate", &["heartbeat_invalid"], true);
        }
    }
    beat["last_cycle_summary"] =
        json!({"causes":{"message_storage_failed": 1, "fixture-secret": 2}});
    fs::write(&file, beat.to_string()).unwrap();
    check("blocked", &["message_storage_failed"], true);
    beat["last_cycle_summary"] = json!({"causes":{}});
    fs::write(&file, beat.to_string()).unwrap();
    check("running", &[], true);
    fs::create_dir(&state).unwrap();
    fs::create_dir(state.join("paused")).unwrap();
    check("indeterminate", &["flags_unreadable"], true);
    fs::remove_dir(state.join("paused")).unwrap();
    fs::write(state.join("paused"), "fixture-local").unwrap();
    check("transitioning", &["pause_mismatch"], true);
    beat["state"] = json!("paused");
    fs::write(&file, beat.to_string()).unwrap();
    check("paused", &["paused"], true);
    fs::write(state.join("room-rename.json"), "fixture-journal").unwrap();
    beat["sync_root_writable"] = json!(false);
    fs::write(&file, beat.to_string()).unwrap();
    check(
        "blocked",
        &["rename_pending", "storage_unwritable", "paused"],
        true,
    );
    beat["heartbeat_at"] = json!("2000-01-01T00:00:00Z");
    fs::write(&file, beat.to_string()).unwrap();
    check(
        "stale",
        &[
            "heartbeat_stale",
            "rename_pending",
            "storage_unwritable",
            "paused",
        ],
        true,
    );
}

#[test]
fn health_rejects_mode_conflicts_without_echoing_arguments() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["status", "--health", "--json"][..],
        &["status", "--json", "--health"],
        &["status", "--health", "--health"],
        &["status", "--health", "/fixture-secret"],
        &["status", "--health=fixture-secret"],
        &["status", "--health", "--color=fixture-secret"],
    ] {
        let out = cli(home.path(), args)
            .env("FORCE_COLOR", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            stderr.contains("Usage:")
                && !stderr.contains("fixture-")
                && !stderr.contains(char::from(27))
        );
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn relocated_relay_resolves_the_installed_driver_without_a_checkout() {
    use std::os::unix::fs::PermissionsExt;
    let home = setup();
    let bin = home.path().join(".agent-kakao-relay/bin");
    fs::create_dir(&bin).unwrap();
    let relay = bin.join("agent-kakao-relay");
    fs::copy(env!("CARGO_BIN_EXE_agent-kakao-relay"), &relay).unwrap();
    let executable = |file: &Path, script: &str| {
        fs::write(file, script).unwrap();
        fs::set_permissions(file, PermissionsExt::from_mode(0o700)).unwrap();
    };
    executable(&home.path().join("osascript"), "#!/bin/sh\necho Finder\n");
    executable(
        &bin.join("agent-kakao-driver"),
        r#"#!/bin/sh
echo "$1" >> "$HOME/calls"
case "$1" in
  check) echo '{"trusted":true}' ;;
  status) echo '{"granted":true,"running":true,"main_window":true,"chat_ui":true,"logged_in":true,"locked":false}' ;;
  *) exit 2 ;;
esac
"#,
    );
    let result = Command::new(&relay)
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", home.path())
        .current_dir(home.path())
        .arg("doctor")
        .output()
        .unwrap();
    assert_eq!(
        fs::read_to_string(home.path().join("calls")).unwrap(),
        "check\nstatus\n",
        "{result:?}"
    );
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("agent-kakao-driver"),
        "{result:?}"
    );
}

#[test]
fn offline_doctor_checks_the_saved_config_without_probes_or_writes() {
    let home = tempfile::tempdir().unwrap();
    trap_desktop_probes(home.path());
    let dir = home.path().join(".agent-kakao-relay");
    let file = dir.join("config.yaml");
    let check = |code, expected: &str| {
        let before = contents(home.path());
        let out = cli(home.path(), &["doctor", "--config-only"])
            .env("PATH", home.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert_eq!(contents(home.path()), before);
        let (message, other) = if code == 0 {
            (out.stdout, out.stderr)
        } else {
            (out.stderr, out.stdout)
        };
        assert!(other.is_empty());
        let text = unwrapped(&String::from_utf8(message).unwrap());
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains("fixture-") && !text.contains('/'), "{text}");
        text
    };
    check(1, "missing");
    assert!(!dir.exists());
    fs::create_dir_all(&file).unwrap();
    check(1, "read");
    fs::remove_dir(&file).unwrap();
    fs::write(&file, "schedule: {time: fixture-invalid}").unwrap();
    check(1, "schedule.time");
    fs::write(&file, "read_limit: fixture-value").unwrap();
    check(1, "YAML");
    fs::write(&file, [0xff]).unwrap();
    check(1, "UTF-8");
    fs::write(&file, "renamed_slugs: {fixture-room: '../fixture-folder'}").unwrap();
    check(1, "renamed_slugs");
    fs::write(&file, "chats: []").unwrap();
    check(0, "legacy_interval");
    fs::write(
        &file,
        "sync_root: ~/fixture-store
ui: {token: fixture-token}
chats:
  - {name: fixture-first, enabled: true}
  - {name: fixture-second}
read_limit: 999
schedule: {time: '06:00'}
",
    )
    .unwrap();
    let normal = check(0, "Read-enabled rooms: 1 of 2");
    assert!(normal.contains("daily") && normal.contains("Read limit: 100"));
    assert!(!dir.join("state").exists() && !home.path().join("fixture-store").exists());
    // Checking the saved file must not run or install a pending rename.
    fs::create_dir(dir.join("state")).unwrap();
    fs::write(dir.join("state/room-rename.json"), "fixture-pending").unwrap();
    assert_eq!(check(0, "Read-enabled rooms"), normal);
    let help = run(&mut cli(
        home.path(),
        &["doctor", "--config-only", "--help"],
    ));
    assert!(help.contains("--config-only") && help.contains("KakaoTalk"));
    let before = contents(home.path());
    for args in [
        &["doctor", "--config-only", "--config-only"][..],
        &["doctor", "--config-only", "/fixture-file"],
        &["doctor", "--config-only=fixture-token"],
    ] {
        let bad = cli(home.path(), args)
            .env("PATH", home.path())
            .output()
            .unwrap();
        assert_eq!(bad.status.code(), Some(2));
        assert!(bad.stdout.is_empty());
        let message = String::from_utf8(bad.stderr).unwrap();
        assert!(message.contains("Usage:") && !message.contains("fixture-"));
    }
    assert_eq!(contents(home.path()), before);
}

#[test]
fn non_loopback_bind_never_starts_a_listener_or_workers() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".agent-kakao-relay");
    fs::create_dir(&dir).unwrap();
    for bind in ["0.0.0.0:0", "[::]:0", "elsewhere.invalid:8787"] {
        fs::write(dir.join("config.yaml"), format!("ui: {{bind: '{bind}'}}\n")).unwrap();
        let before = contents(home.path());
        for args in [&[][..], &["doctor", "--config-only"]] {
            let out = cli(home.path(), args).output().unwrap();
            assert_eq!(out.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&out.stderr).contains("loopback"));
            assert_eq!(contents(home.path()), before);
        }
    }
}

#[test]
fn an_occupied_ui_port_stops_startup_before_storage_or_workers() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".agent-kakao-relay");
    trap_desktop_probes(home.path());
    fs::create_dir(&dir).unwrap();
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        dir.join("config.yaml"),
        format!(
            "sync_root: ~/bus\nui:\n  bind: '{}'\n",
            held.local_addr().unwrap()
        ),
    )
    .unwrap();
    for paused in [false, true] {
        let state = dir.join("state");
        if paused {
            agent_kakao_relay::state::set_paused(&state, true).unwrap();
        }
        let before = contents(home.path());
        let out = cli(home.path(), &[])
            .env("PATH", home.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let error = unwrapped(&String::from_utf8(out.stderr).unwrap());
        assert!(
            error.contains("bind UI") && error.contains("change ui.bind"),
            "{error}"
        );
        assert_eq!(state.exists(), paused);
        assert!(!home.path().join("bus").exists());
        assert_eq!(contents(home.path()), before);
    }
}

#[test]
fn help_after_any_command_has_no_side_effect() {
    let home = tempfile::tempdir().unwrap();
    for command in [
        "install",
        "pause",
        "resume",
        "status",
        "doctor",
        "repair-messages",
        "repair-senders",
        "repair-engines",
    ] {
        let topic = run(&mut cli(home.path(), &["help", command]));
        for flag in ["-h", "--help"] {
            assert_eq!(run(&mut cli(home.path(), &[command, flag])), topic);
            assert_eq!(run(&mut cli(home.path(), &[command, "x", flag])), topic);
        }
        for option in ["--root", "--quarantine", "--plan"] {
            let args = [command, option, "x", "--help"];
            assert_eq!(run(&mut cli(home.path(), &args)), topic);
        }
        for color in ["--color=invalid", "--color"] {
            for args in [[command, color, "--help"], [color, command, "--help"]] {
                assert_eq!(run(&mut cli(home.path(), &args)), topic);
            }
        }
        let args = ["--root", "x", command, "--help"];
        assert_eq!(run(&mut cli(home.path(), &args)), topic);
        assert!(topic.contains(&format!("agent-kakao-relay {command}")));
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn extra_arguments_are_refused_before_anything_runs() {
    let home = tempfile::tempdir().unwrap();
    for command in [
        "install",
        "pause",
        "resume",
        "status",
        "doctor",
        "repair-senders",
    ] {
        let out = cli(home.path(), &[command, "extra"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        let first = format!("agent-kakao-relay: {command}: unexpected argument: extra\n");
        assert!(err.starts_with(&first), "{err}");
        assert!(err.contains(&format!("Usage: agent-kakao-relay {command}")));
        assert!(err.ends_with(&format!(
            "Run 'agent-kakao-relay help {command}' for details.\n"
        )));
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn install_and_pause_say_whether_anything_changed() {
    let home = tempfile::tempdir().unwrap();
    let go = |command: &str| run(&mut cli(home.path(), &[command]));
    let legacy = home
        .path()
        .join("Library/LaunchAgents/com.maru.kakao-relay.plist");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(&legacy, "original").unwrap();
    let label = "com.staix.agent-kakao-relay";
    assert_eq!(agent_kakao_relay::cli_views::service_id(), label);
    let plist = legacy.with_file_name(format!("{label}.plist"));
    let first = go("install");
    assert!(
        first.contains("Wrote") && !first.contains("replaced"),
        "{first}"
    );
    assert!(
        first.contains("launchctl print") && first.contains(label),
        "{first}"
    );
    let original = fs::read_to_string(&plist).unwrap();
    assert!(original.contains(&format!("<key>Label</key>\n    <string>{label}</string>")));
    assert!(original.contains("<key>Umask</key>\n    <integer>63</integer>"));
    assert_eq!(fs::read(&legacy).unwrap(), b"original");
    fs::write(&plist, "old definition").unwrap();
    assert!(go("install").contains("replaced the existing one"));
    assert_eq!(fs::read_to_string(&plist).unwrap(), original);
    assert_eq!(fs::read(&legacy).unwrap(), b"original");
    let legacy_flag = home.path().join(".maru-kakao-relay/state/paused");
    fs::create_dir_all(legacy_flag.parent().unwrap()).unwrap();
    fs::write(&legacy_flag, "original").unwrap();
    assert!(go("resume").contains("Nothing changed"));
    assert!(go("pause").starts_with("  ✓  Paused."));
    let flag = home.path().join(".agent-kakao-relay/state/paused");
    let stamp = fs::read_to_string(&flag).unwrap();
    assert!(go("pause").contains("Nothing changed"));
    assert_eq!(fs::read_to_string(&flag).unwrap(), stamp);
    assert!(go("resume").starts_with("  ✓  Resumed."));
    assert!(!flag.exists());
    assert_eq!(fs::read_to_string(legacy_flag).unwrap(), "original");
}

fn envelope(root: &Path, name: &str, sender: &str, at: &str, captured: &str, engine: &str) {
    let path = root.join("messages/room-a").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let data = serde_json::json!({"message": {
        "room_slug": "room-a", "sender": sender, "text": "hello", "attachments": [],
        "sent_at": at, "sent_at_estimated": engine == "kmsg", "captured_at": captured,
        "engine": engine,
    }});
    fs::write(path, data.to_string()).unwrap();
}

/// Every file under `root`, relative, sorted.
fn tree(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

/// The printed command, run by a shell from another folder, moves the
/// listed files into the folder it names. The sync root needs quoting.
#[test]
fn the_printed_repair_command_moves_exactly_the_listed_files() {
    let (one, two) = ("2026-08-16T03:00:00+09:00", "2026-08-17T03:00:00+09:00");
    let ten = "2026-08-16T10:15:00+09:00";
    for (kind, moved, report) in [
        ("messages", "room-a/2026-08-17/b.json", true),
        ("senders", "messages/room-a/2026-08-17/b.json", false),
        ("engines", "messages/room-a/2026-08-17/b.json", false),
    ] {
        let home = tempfile::tempdir().unwrap();
        let bus = home.path().join("my bus's");
        envelope(&bus, "2026-08-16/a.json", "Alice", ten, one, "native");
        let (sender, engine) = match kind {
            "messages" => ("Alice", "native"),
            "senders" => ("1\n10:15 AM", "native"),
            _ => ("Alice", "kmsg"),
        };
        envelope(&bus, "2026-08-17/b.json", sender, ten, two, engine);
        fs::write(bus.join("messages/room-a/2026-08-17/c.json"), "broken").unwrap();
        let root = if kind == "messages" {
            "my bus's/messages"
        } else {
            "my bus's"
        };
        let command = format!("repair-{kind}");
        let before = tree(&bus);
        let text = run(&mut cli(home.path(), &[&command, "--root", root]));
        assert_eq!(tree(&bus), before, "a dry run moves nothing");
        assert!(text.contains(&format!("move  {moved}")), "{text}");
        assert!(!text.contains("(s)"), "{text}");
        assert_eq!(text.matches("c.json").count(), usize::from(report));

        let (_, next) = text.split_once("→").unwrap();
        let bin = Path::new(env!("CARGO_BIN_EXE_agent-kakao-relay"));
        let done = run(Command::new("/bin/sh")
            .args(["-c", next.trim()])
            .env_clear()
            .env("HOME", home.path())
            .env("LANG", "ko_KR.UTF-8")
            .env("PATH", bin.parent().unwrap())
            .current_dir("/"));
        assert!(done.contains("Moved 1 record to "), "{done}");
        let (_, dir) = done.split_once("Moved 1 record to ").unwrap();
        assert!(next.contains(&dir.trim().replace('\'', r"'\''")), "{next}");
        let mut expected = vec![moved.to_string()];
        if report {
            expected.push("repair-report.json".into());
            expected.sort();
        }
        let mut found = tree(Path::new(dir.trim()));
        found.sort();
        assert_eq!(found, expected);
        let again = run(&mut cli(home.path(), &[&command, "--root", root]));
        assert!(again.contains("Nothing to move") && !again.contains("→"));
    }
}

/// A failure after the first of two moves: the manifest line is moved, then
/// the envelope turns out to be locked. The printed steps finish the repair.
#[test]
fn a_repair_that_stops_halfway_is_finished_by_its_printed_steps() {
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    let at = "2026-08-16T10:15:00+09:00";
    envelope(&bus, "2026-08-16/a.json", "Alice", at, at, "native");
    envelope(&bus, "2026-08-16/b.json", "1\n10:15 AM", at, at, "native");
    let manifest = bus.join("media/captured.jsonl");
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    let bad = r#"{"room_slug":"room-a","sender":"3","name":"a.txt","size_bytes":1}"#;
    let good = bad.replace("\"3\"", "\"Alice\"");
    fs::write(&manifest, format!("{bad}\n{good}\n")).unwrap();
    // A locked file, as in Finder's Get Info: its folder is writable.
    let locked = bus.join("messages/room-a/2026-08-16/b.json");
    let flag = |flag: &str| {
        let status = Command::new("/usr/bin/chflags")
            .arg(flag)
            .arg(&locked)
            .status();
        assert!(status.unwrap().success());
    };
    flag("uchg");

    let args = ["repair-senders", "--apply", "--root", "bus"];
    let out = cli(home.path(), &args)
        .args(["--quarantine", "q"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    let flat = unwrapped(&err);
    assert!(flat.contains("; 1 record was already moved to /"), "{err}");
    let (_, next) = flat.split_once("→").unwrap();
    assert!(next.contains("agent-kakao-relay repair-senders --root"));
    for flag in ["--apply", "--plan", "--quarantine", "→"] {
        assert!(!next.contains(flag), "{next}");
    }
    assert_eq!(fs::read_to_string(&manifest).unwrap(), format!("{good}\n"));

    flag("nouchg");
    let left = String::from_utf8(run_next(home.path(), &err).stdout).unwrap();
    assert!(left.contains("(1 to move, 0 to keep)"), "{left}");
    assert!(
        left.contains("move  messages/room-a/2026-08-16/b.json"),
        "{left}"
    );
    let done = String::from_utf8(run_next(home.path(), &left).stdout).unwrap();
    assert!(done.contains("Moved 1 record to"), "{done}");
    assert!(!bus.join("messages/room-a/2026-08-16/b.json").exists());
}

/// The printed command would name another folder, so nothing is scanned. A
/// root need not exist: its path is refused before anything looks at it.
#[test]
fn a_repair_refuses_a_path_its_command_cannot_carry() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join("bus/messages")).unwrap();
    for command in ["repair-messages", "repair-senders", "repair-engines"] {
        let refused = |args: &[&str]| {
            let out = cli(home.path(), &[command]).args(args).output().unwrap();
            assert_eq!(out.status.code(), Some(2), "{command} {args:?}");
            assert!(out.stdout.is_empty());
        };
        for dir in ["a\rb", "a\nb", "a\tb", "a\u{1b}[31mb", ""] {
            refused(&["--root", dir]);
            refused(&["--root", dir, "--quarantine", "q"]);
            refused(&["--root", "bus", "--quarantine", dir]);
            // There is no config either: the path is refused before it is read.
            refused(&["--quarantine", dir]);
        }
    }
}

/// `/dev` is a volume of its own. The refusal comes before the manifest is
/// written, although its line would move first.
#[test]
fn a_repair_refuses_a_quarantine_folder_on_another_volume() {
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    let manifest = bus.join("media/captured.jsonl");
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    let bad = r#"{"room_slug":"room-a","sender":"3","name":"a.txt","size_bytes":1}"#;
    let lines = format!("{bad}\n{}\n", bad.replace("\"3\"", "\"Alice\""));
    fs::write(&manifest, &lines).unwrap();
    let at = "2026-08-16T10:15:00+09:00";
    let late = "2026-08-17T03:00:00+09:00";
    envelope(&bus, "2026-08-16/a.json", "Alice", at, at, "native");
    envelope(&bus, "2026-08-16/b.json", "1\n10:15 AM", at, at, "native");
    envelope(&bus, "2026-08-17/c.json", "Alice", at, late, "kmsg");
    let before = tree(home.path());
    for (command, root) in [
        ("repair-messages", "bus/messages"),
        ("repair-senders", "bus"),
        ("repair-engines", "bus"),
    ] {
        for apply in [None, Some("--apply")] {
            let args = [command, "--root", root, "--quarantine", "/dev/q/r"];
            let out = cli(home.path(), &args).args(apply).output().unwrap();
            assert_eq!(out.status.code(), Some(1));
            assert!(out.stdout.is_empty());
            let err = String::from_utf8(out.stderr).unwrap();
            assert!(unwrapped(&err).contains("nothing was moved"), "{err}");
            // The next step is the plain dry run of the same store.
            assert!(!err.contains("--quarantine"), "{err}");
            assert!(run_next(home.path(), &err).status.success());
            assert_eq!(fs::read_to_string(&manifest).unwrap(), lines);
            assert_eq!(tree(home.path()), before);
        }
    }
}

/// Two names that a terminal shows alike are listed apart, and the printed
/// command moves the one that is listed to move.
#[test]
fn names_that_differ_in_a_tab_are_listed_apart() {
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    let at = "2026-08-16T10:15:00+09:00";
    let late = "2026-08-17T03:00:00+09:00";
    envelope(&bus, "2026-08-16/a b.json", "Alice", at, at, "native");
    envelope(&bus, "2026-08-16/a\tb.json", "Alice", at, late, "native");
    let args = ["repair-messages", "--root", "bus/messages"];
    let text = run(&mut cli(home.path(), &args));
    assert!(text.contains("(1 to move, 1 to keep)"), "{text}");
    assert!(
        text.contains(r#"move  "room-a/2026-08-16/a\tb.json""#),
        "{text}"
    );
    assert!(text.contains("keep  room-a/2026-08-16/a b.json"), "{text}");
    let done = String::from_utf8(run_next(home.path(), &text).stdout).unwrap();
    assert!(done.contains("Moved 1 record to"), "{done}");
    let day = bus.join("messages/room-a/2026-08-16");
    assert!(day.join("a b.json").exists() && !day.join("a\tb.json").exists());
}

/// A store with work for all three commands: a plain copy, a bad sender with
/// a corrected copy, a manifest line, and an old copy of the kmsg reader.
fn store(bus: &Path) {
    let at = "2026-08-16T10:15:00+09:00";
    let late = "2026-08-17T03:00:00+09:00";
    envelope(bus, "2026-08-16/a.json", "Alice", at, at, "native");
    envelope(bus, "2026-08-16/b.json", "1\n10:15 AM", at, at, "native");
    envelope(bus, "2026-08-17/c.json", "Alice", at, late, "kmsg");
    let bad = r#"{"room_slug":"room-a","sender":"3","name":"a.txt","size_bytes":1}"#;
    let good = bad.replace("\"3\"", "\"Alice\"");
    fs::create_dir_all(bus.join("media")).unwrap();
    fs::write(bus.join("media/captured.jsonl"), format!("{bad}\n{good}\n")).unwrap();
}

/// Every file under `root` with its content.
fn contents(root: &Path) -> Vec<(String, Vec<u8>)> {
    let read = |name: String| {
        let data = fs::read(root.join(&name)).unwrap_or_default();
        (name, data)
    };
    tree(root).into_iter().map(read).collect()
}

/// A link in the store is refused at every level, wherever it leads.
#[test]
fn a_repair_refuses_a_symbolic_link_in_the_store() {
    use std::os::unix::fs::symlink;
    // The place of the link, and whether the real entry moves to where it
    // leads. A link beside the real entries leads nowhere or to a folder.
    for (place, moved) in [
        ("messages", true),
        ("messages", false),
        ("messages/room-a", true),
        ("messages/room-a/2026-08-17", true),
        ("messages/room-a/2026-08-17/c.json", true),
        ("messages/room-b", false),
        ("messages/room-a/2026-08-18", false),
        ("messages/room-a/2026-08-16/note.txt", false),
    ] {
        let home = tempfile::tempdir().unwrap();
        let bus = home.path().join("bus");
        store(&bus);
        let (link, real) = (bus.join(place), home.path().join("real"));
        if moved {
            fs::rename(&link, &real).unwrap();
        } else if link.exists() {
            fs::remove_dir_all(&link).unwrap();
        }
        symlink(&real, &link).unwrap();
        let before = contents(home.path());
        for (command, root) in [
            ("repair-messages", "bus/messages"),
            ("repair-messages", "bus/messages/"),
            ("repair-senders", "bus"),
            ("repair-engines", "bus"),
        ] {
            for apply in [None, Some("--apply")] {
                let args = [command, "--root", root];
                let out = cli(home.path(), &args).args(apply).output().unwrap();
                let err = String::from_utf8(out.stderr).unwrap();
                assert_eq!(out.status.code(), Some(1), "{place} {command}: {err}");
                assert!(out.stdout.is_empty());
                // A long path is cut anywhere, so compare without spaces.
                let flat = err.split_whitespace().collect::<String>();
                let name = format!("{place}isasymboliclink;nothingwasmoved");
                assert!(flat.contains(&name), "{command}: {err}");
                assert!(err.contains("then dry-run again\n"), "{err}");
                assert_eq!(contents(home.path()), before);
                assert!(!bus.join("quarantine").exists());
                assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
            }
        }
    }
}

/// Only the store itself must be free of links.
#[test]
fn a_sync_root_reached_through_a_link_works() {
    for (command, below) in [
        ("repair-messages", "/messages"),
        ("repair-senders", "/"),
        ("repair-engines", ""),
    ] {
        let home = tempfile::tempdir().unwrap();
        let bus = home.path().join("bus");
        store(&bus);
        std::os::unix::fs::symlink(&bus, home.path().join("alias")).unwrap();
        let root = format!("alias{below}");
        let text = run(&mut cli(home.path(), &[command, "--root", &root]));
        let done = String::from_utf8(run_next(home.path(), &text).stdout).unwrap();
        assert!(done.contains("Moved "), "{command}: {done}");
        assert!(bus.join("quarantine").is_dir());
    }
}

/// A folder that is used again could hold a taken name or a link elsewhere.
#[test]
fn a_repair_refuses_a_quarantine_folder_that_exists() {
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    let at = "2026-08-16T10:15:00+09:00";
    envelope(&bus, "2026-08-16/a.json", "Alice", at, at, "native");
    envelope(&bus, "2026-08-16/b.json", "1\n10:15 AM", at, at, "native");
    let late = "2026-08-17T03:00:00+09:00";
    envelope(&bus, "2026-08-17/c.json", "Alice", at, late, "kmsg");
    fs::create_dir(home.path().join("folder")).unwrap();
    fs::write(home.path().join("file"), "").unwrap();
    std::os::unix::fs::symlink("/nonexistent", home.path().join("link")).unwrap();
    let before = tree(home.path());
    for (command, root) in [
        ("repair-messages", "bus/messages"),
        ("repair-senders", "bus"),
        ("repair-engines", "bus"),
    ] {
        for name in ["folder", "file", "link", "link/"] {
            for apply in [None, Some("--apply")] {
                let args = [command, "--root", root, "--quarantine", name];
                let out = cli(home.path(), &args).args(apply).output().unwrap();
                assert_eq!(out.status.code(), Some(1));
                assert!(out.stdout.is_empty());
                let err = String::from_utf8(out.stderr).unwrap();
                assert!(unwrapped(&err).contains("nothing was moved"), "{err}");
                assert!(!err.contains("--quarantine"), "{err}");
                assert_eq!(tree(home.path()), before);
                let text = String::from_utf8(run_next(home.path(), &err).stdout).unwrap();
                assert!(text.contains("(1 to move"), "{command}: {text}");
            }
        }
    }
}

/// The default place cannot be used, and the plain dry run would take it
/// again, so the next step asks for another one.
#[test]
fn a_repair_asks_for_a_folder_when_the_default_place_leads_nowhere() {
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    store(&bus);
    std::os::unix::fs::symlink("/nonexistent", bus.join("quarantine")).unwrap();
    let before = contents(home.path());
    for apply in [None, Some("--apply")] {
        let args = ["repair-senders", "--root", "bus"];
        let out = cli(home.path(), &args).args(apply).output().unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(
            unwrapped(&err).contains("nowhere; nothing was moved"),
            "{err}"
        );
        assert!(err.contains("Give --quarantine a new folder"), "{err}");
        assert_eq!(contents(home.path()), before);
    }
}

/// The folder is refused before the first write, not when it cannot be made.
#[test]
fn a_repair_refuses_a_quarantine_folder_it_cannot_make() {
    use std::os::unix::fs::PermissionsExt;
    for (command, root) in [
        ("repair-messages", "bus/messages"),
        ("repair-senders", "bus"),
        ("repair-engines", "bus"),
    ] {
        let home = tempfile::tempdir().unwrap();
        store(&home.path().join("bus"));
        let locked = home.path().join("bus/quarantine");
        fs::create_dir(&locked).unwrap();
        let before = contents(home.path());
        fs::set_permissions(&locked, PermissionsExt::from_mode(0o555)).unwrap();
        for quarantine in [None, Some("bus/quarantine/new/q")] {
            for apply in [None, Some("--apply")] {
                let mut args = vec![command, "--root", root];
                args.extend(quarantine.iter().flat_map(|dir| ["--quarantine", dir]));
                let out = cli(home.path(), &args).args(apply).output().unwrap();
                let err = String::from_utf8(out.stderr).unwrap();
                assert_eq!(out.status.code(), Some(1), "{command}: {err}");
                assert!(out.stdout.is_empty());
                assert!(unwrapped(&err).contains("cannot write in"), "{err}");
                assert!(unwrapped(&err).contains("nothing was moved"), "{err}");
                let asks = err.contains("Give --quarantine a new folder");
                assert_eq!(asks, quarantine.is_none(), "{err}");
                assert_eq!(contents(home.path()), before);
            }
        }
        // A folder elsewhere, as the refusal asks, is accepted.
        let args = [command, "--root", root, "--quarantine", "q"];
        let text = run(&mut cli(home.path(), &args));
        let done = String::from_utf8(run_next(home.path(), &text).stdout).unwrap();
        assert!(done.contains("Moved "), "{command}: {done}");
        fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).unwrap();
    }
}

/// Making `new` would let `new/..` lead somewhere that the volume check did
/// not look at.
#[test]
fn a_repair_refuses_a_quarantine_folder_above_a_missing_one() {
    let home = tempfile::tempdir().unwrap();
    store(&home.path().join("bus"));
    fs::create_dir(home.path().join("folder")).unwrap();
    let before = contents(home.path());
    for (command, root) in [
        ("repair-messages", "bus/messages"),
        ("repair-senders", "bus"),
        ("repair-engines", "bus"),
    ] {
        for name in ["new/../q", "new/..", "folder/new/../q"] {
            for apply in [None, Some("--apply")] {
                let args = [command, "--root", root, "--quarantine", name];
                let out = cli(home.path(), &args).args(apply).output().unwrap();
                let err = String::from_utf8(out.stderr).unwrap();
                assert_eq!(out.status.code(), Some(1), "{command} {name}: {err}");
                assert!(out.stdout.is_empty());
                let why = "goes up (..) from a folder that does not exist; nothing was moved";
                assert!(unwrapped(&err).contains(why), "{err}");
                assert!(!err.contains("--quarantine"), "{err}");
                assert_eq!(contents(home.path()), before);
                for made in ["new", "folder/new", "q"] {
                    assert!(!home.path().join(made).exists(), "{command} {name}");
                }
                assert!(run_next(home.path(), &err).status.success());
            }
        }
    }
    // The folder before `..` exists, so the path leads where it says.
    for (command, root) in [
        ("repair-messages", "bus/messages"),
        ("repair-senders", "bus"),
        ("repair-engines", "bus"),
    ] {
        let home = tempfile::tempdir().unwrap();
        store(&home.path().join("bus"));
        fs::create_dir(home.path().join("folder")).unwrap();
        let args = [command, "--root", root, "--quarantine", "folder/../q2"];
        let text = run(&mut cli(home.path(), &args));
        let done = String::from_utf8(run_next(home.path(), &text).stdout).unwrap();
        assert!(done.contains("Moved "), "{command}: {done}");
        assert!(home.path().join("q2").is_dir());
    }
}

/// A folder that cannot be read is not an empty one.
#[test]
fn a_repair_needs_a_folder_it_can_read() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let messages = home.path().join("bus/messages");
    fs::create_dir_all(&messages).unwrap();
    let fails = |args: &[&str], step: &str| {
        let out = cli(home.path(), args).output().unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(out.stdout.is_empty() && err.contains(step), "{err}");
    };
    fails(&["repair-messages", "--root", "none"], "Set --root to the");
    fails(&["repair-engines", "--root", "none"], "Set --root to the");
    let mode = |bits| fs::set_permissions(&messages, PermissionsExt::from_mode(bits)).unwrap();
    mode(0o000);
    let step = "Check that this account can read";
    fails(&["repair-messages", "--root", "bus/messages"], step);
    fails(&["repair-senders", "--root", "bus"], step);
    fails(&["repair-engines", "--root", "bus"], step);
    mode(0o700);
}

#[test]
fn empty_message_repair_creates_no_folder_or_report() {
    use std::os::unix::fs::PermissionsExt;
    for mode in [None, Some(0o755), Some(0o555)] {
        let home = tempfile::tempdir().unwrap();
        let bus = home.path().join("bus");
        let at = "2026-08-16T10:15:00+09:00";
        envelope(&bus, "2026-08-16/a.json", "Robin", at, at, "native");
        let dir = bus.join("quarantine");
        if let Some(mode) = mode {
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, PermissionsExt::from_mode(mode)).unwrap();
        }
        let before = contents(&bus);
        let out = cli(
            home.path(),
            &["repair-messages", "--root", "bus/messages", "--apply"],
        )
        .output()
        .unwrap();
        if mode.is_some() {
            fs::set_permissions(&dir, PermissionsExt::from_mode(0o700)).unwrap();
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        } else {
            assert!(!dir.exists());
        }
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8(out.stdout)
            .unwrap()
            .contains("Nothing to move."));
        assert_eq!(contents(&bus), before);
    }
}

#[test]
fn repairs_refuse_a_busy_store_before_scanning_and_leave_other_stores_free() {
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    store(&bus);
    store(&home.path().join("other"));
    std::os::unix::fs::symlink(&bus, home.path().join("alias")).unwrap();
    // Hold the manifest so the first repair stops between its scan and
    // the writes. Bound the wait even if a competing repair blocks by mistake.
    use std::io::{BufRead, BufReader};
    let manifest = agent_kakao_relay::files::lock_manifest(&bus).unwrap();
    let before = contents(&bus);
    let (release, wait) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _ = wait.recv_timeout(std::time::Duration::from_secs(15));
        drop(manifest);
    });
    let mut first = cli(home.path(), &["repair-senders", "--root", "bus", "--apply"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The CLI prints the plan only after the scan.
    let mut line = String::new();
    BufReader::new(first.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(!line.is_empty());
    for (command, root) in [
        ("repair-messages", "alias/messages"),
        ("repair-senders", "bus"),
        ("repair-engines", "alias"),
    ] {
        for apply in [None, Some("--apply")] {
            let out = cli(home.path(), &[command, "--root", root])
                .args(apply)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(1), "{command}");
            assert!(out.stdout.is_empty());
            let err = unwrapped(&String::from_utf8(out.stderr).unwrap());
            assert!(
                err.contains("another repair") && err.contains("nothing was moved"),
                "{err}"
            );
        }
    }
    assert_eq!(contents(&bus), before);
    run(&mut cli(
        home.path(),
        &["repair-engines", "--root", "other"],
    ));
    release.send(()).unwrap();
    holder.join().unwrap();
    let out = first.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    run(&mut cli(home.path(), &["repair-engines", "--root", "bus"]));
}

#[test]
fn all_repairs_name_unreadable_room_and_date_folders_before_moving_anything() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    store(&bus);
    let before = contents(&bus);
    for place in ["messages/room-a", "messages/room-a/2026-08-17"] {
        let blocked = bus.join(place);
        let permissions = fs::metadata(&blocked).unwrap().permissions();
        fs::set_permissions(&blocked, PermissionsExt::from_mode(0o000)).unwrap();
        for (command, root) in [
            ("repair-messages", "bus/messages"),
            ("repair-senders", "bus"),
            ("repair-engines", "bus"),
        ] {
            for apply in [None, Some("--apply")] {
                let out = cli(home.path(), &[command, "--root", root])
                    .args(apply)
                    .output()
                    .unwrap();
                let err = String::from_utf8(out.stderr).unwrap();
                assert_eq!(out.status.code(), Some(1), "{command}: {err}");
                assert!(out.stdout.is_empty());
                assert!(
                    err.split_whitespace().collect::<String>().contains(place),
                    "{err}"
                );
                assert!(unwrapped(&err).contains("nothing was moved"), "{err}");
            }
        }
        fs::set_permissions(&blocked, permissions).unwrap();
        assert_eq!(contents(&bus), before);
    }
}

/// `text` on one line: where it wraps depends on how long the temporary path
/// is, which differs between machines.
fn unwrapped(text: &str) -> String {
    let joined = text.replace("\\\n", " ");
    joined.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Runs the last `→` command of `text` in a shell, from another folder.
fn run_next(home: &Path, text: &str) -> std::process::Output {
    let (_, next) = text.rsplit_once("→").unwrap();
    let bin = Path::new(env!("CARGO_BIN_EXE_agent-kakao-relay"));
    Command::new("/bin/sh")
        .args(["-c", next.trim()])
        .env_clear()
        .env("HOME", home)
        .env("LANG", "ko_KR.UTF-8")
        .env("PATH", bin.parent().unwrap())
        .current_dir("/")
        .output()
        .unwrap()
}

/// A store that changed since the dry run is not repaired by a command
/// that was reviewed for another plan.
#[test]
fn the_printed_command_refuses_a_plan_nobody_reviewed() {
    let home = tempfile::tempdir().unwrap();
    let bus = home.path().join("bus");
    let at = |time: &str| format!("2026-08-16T{time}:00+09:00");
    let add = |name: &str, sender: &str, time: &str| {
        let captured = at("23:00");
        envelope(
            &bus,
            &format!("2026-08-16/{name}"),
            sender,
            &at(time),
            &captured,
            "native",
        );
    };
    add("a.json", "Alice", "10:15");
    add("b.json", "1\n10:15 AM", "10:15");
    add("c.json", "1\n11:20 AM", "11:20");
    let args = ["repair-senders", "--root", "bus"];
    let text = run(&mut cli(home.path(), &args));
    assert!(text.contains("keep  messages/room-a/2026-08-16/c.json"));

    // The corrected copy of c arrives: a new scan would move it too.
    add("d.json", "Alice", "11:20");
    let before = tree(&bus);
    let out = run_next(home.path(), &text);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(tree(&bus), before);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(unwrapped(&err).contains("nothing was moved"), "{err}");

    // Its next step is the dry run again, whose command then works.
    let text = String::from_utf8(run_next(home.path(), &err).stdout).unwrap();
    assert!(text.contains("2 to move"), "{text}");
    let done = String::from_utf8(run_next(home.path(), &text).stdout).unwrap();
    assert!(done.contains("Moved 2 records to"), "{done}");

    let out = cli(home.path(), &args)
        .args(["--plan", "x"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// An envelope edited in place keeps its path, but it is not the record that
/// was reviewed, whichever repair would move it.
#[test]
fn the_printed_command_refuses_a_record_edited_since() {
    let at = "2026-08-16T10:15:00+09:00";
    let late = "2026-08-17T03:00:00+09:00";
    for (kind, sender, edited, engine) in [
        ("messages", "Alice", "Alice ", "native"),
        ("senders", "1\n10:15 AM", "2\n10:15 AM", "native"),
        ("engines", "Alice", "Bob", "kmsg"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let bus = home.path().join("bus");
        envelope(&bus, "2026-08-16/a.json", "Alice", at, at, "native");
        let write = |sender: &str| envelope(&bus, "2026-08-17/b.json", sender, at, late, engine);
        write(sender);
        let root = if kind == "messages" {
            "bus/messages"
        } else {
            "bus"
        };
        let args = [&format!("repair-{kind}"), "--root", root];
        let text = run(&mut cli(home.path(), &args));
        assert!(text.contains("(1 to move"), "{text}");
        write(edited);
        // The edit alone does not change what a new scan selects.
        assert!(run(&mut cli(home.path(), &args)).contains("(1 to move"));
        let before = tree(&bus);
        let out = run_next(home.path(), &text);
        assert_eq!(out.status.code(), Some(1), "{kind}");
        assert_eq!(tree(&bus), before);
        // Put back, it is the reviewed record again.
        write(sender);
        let done = String::from_utf8(run_next(home.path(), &text).stdout).unwrap();
        assert!(done.contains("Moved 1 record to"), "{kind}: {done}");
    }
}

/// The same move list can depend on a different surviving file.
#[test]
fn the_printed_command_refuses_a_kept_copy_edited_since_the_dry_run() {
    for (command, root) in [
        ("repair-messages", "bus/messages"),
        ("repair-senders", "bus"),
        ("repair-engines", "bus"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let bus = home.path().join("bus");
        store(&bus);
        let args = [command, "--root", root];
        let dry = run(&mut cli(home.path(), &args));
        let kept = bus.join("messages/room-a/2026-08-16/a.json");
        let listed = fs::read_to_string(&kept).unwrap();
        fs::write(&kept, format!("{listed} ")).unwrap();
        let before = contents(&bus);
        let result = run_next(home.path(), &dry);
        assert_eq!(result.status.code(), Some(1), "{command}");
        assert_eq!(contents(&bus), before);
        assert!(!bus.join("quarantine").exists());
    }
}

/// A manifest line is reviewed whole, trailing spaces included.
#[test]
fn the_printed_command_refuses_a_manifest_line_edited_since() {
    let home = tempfile::tempdir().unwrap();
    let manifest = home.path().join("bus/media/captured.jsonl");
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    let bad = r#"{"room_slug":"room-a","sender":"3","name":"a.txt","size_bytes":1}"#;
    let good = bad.replace("\"3\"", "\"Alice\"");
    fs::write(&manifest, format!("{bad}\n{good}\n")).unwrap();
    let text = run(&mut cli(home.path(), &["repair-senders", "--root", "bus"]));
    assert!(text.contains("1 to move"), "{text}");
    let edited = format!("{bad} \n{good}\n");
    fs::write(&manifest, &edited).unwrap();
    let out = run_next(home.path(), &text);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), edited);
}

#[test]
fn pending_rename_diagnostics_follow_the_config_without_installing_or_logging() {
    use agent_kakao_relay::room_rename::{BLOCK, EDIT_STEP};
    let home = setup();
    let dir = home.path().join(".agent-kakao-relay");
    let state = dir.join("state");
    fs::create_dir(&state).unwrap();
    let config = dir.join("config.yaml");
    let journal = state.join("room-rename.json");
    let original = fs::read_to_string(&config).unwrap();
    let planned = format!("{original}# planned\n");
    let edited = format!("{original}# edited\n");
    let mut record = serde_json::json!({
        "original_config": original, "config": planned,
        "registry": "{}", "dedupe": "{}", "files": "{}", "last": "{}", "failing": "{}"
    });
    // A heartbeat from before the edit still carries the generic block.
    let mut beat: serde_json::Value = serde_json::from_str(HEARTBEAT).unwrap();
    beat["last_error"] = format!("2026-12-01T08:15:00+09:00 {BLOCK}").into();
    let heartbeat = beat.to_string();
    let bus = home.path().join("bus/status/relay.json");
    fs::write(&bus, &heartbeat).unwrap();
    let check = |bytes: &str, current: &str, changed: bool| {
        fs::write(&journal, bytes).unwrap();
        fs::write(&config, current).unwrap();
        let before = contents(home.path());
        for (command, code) in [("doctor", 1), ("status", 0)] {
            let out = cli(home.path(), &[command]).output().unwrap();
            assert_eq!(out.status.code(), Some(code), "{out:?}");
            let text = unwrapped(&String::from_utf8(out.stderr).unwrap());
            assert_eq!(text.contains(EDIT_STEP), changed, "{command}: {text}");
            assert_eq!(
                text.contains("Restore storage access"),
                !changed,
                "{command}: {text}"
            );
            let stdout = unwrapped(&String::from_utf8(out.stdout).unwrap());
            assert_eq!(
                stdout.contains("Restore storage access"),
                !changed && command == "status",
                "{stdout}"
            );
            assert_eq!(contents(home.path()), before);
        }
        assert_eq!(
            run(&mut cli(home.path(), &["status", "--json"])).trim_end(),
            heartbeat
        );
        assert_eq!(contents(home.path()), before);
    };
    check(&record.to_string(), &original, false);
    check(&record.to_string(), &planned, false);
    check(&record.to_string(), &edited, true);
    beat["last_error"] = "Unrelated error".into();
    fs::write(&bus, beat.to_string()).unwrap();
    let status = cli(home.path(), &["status"]).output().unwrap();
    assert!(unwrapped(&String::from_utf8(status.stdout).unwrap()).contains("Unrelated error"));
    fs::write(&bus, &heartbeat).unwrap();
    fs::write(&config, "chats: [").unwrap();
    let invalid = cli(home.path(), &["status"]).output().unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    assert!(unwrapped(&String::from_utf8(invalid.stderr).unwrap()).contains(EDIT_STEP));
    record.as_object_mut().unwrap().remove("original_config");
    check(&record.to_string(), &edited, false);
    check("unreadable journal", &edited, false);
}

/// `status` and the daemon start name the step for the kind of failure.
/// The daemon exits on each, before it touches anything.
#[test]
fn startup_recovery_distinguishes_contention_from_storage_failure() {
    let home = setup();
    let dir = home.path().join(".agent-kakao-relay/state");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("room-rename.json"), "{}").unwrap();
    let held = fs::File::create(dir.join("collection.lock")).unwrap();
    rustix::fs::flock(&held, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    let out = cli(home.path(), &[]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = unwrapped(&String::from_utf8(out.stderr).unwrap());
    assert!(err.contains("stop the extra relay"), "{err}");
    assert!(!err.contains("Restore state and bus access"), "{err}");
}

#[test]
fn a_config_failure_keeps_its_kind_up_to_the_step() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path, bits| {
        fs::set_permissions(path, PermissionsExt::from_mode(bits)).unwrap();
    };
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".agent-kakao-relay");
    let file = dir.join("config.yaml");
    let fails = |args: &[&str], what: &str, step: &str| {
        let out = cli(home.path(), args).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        let err = err.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            err.starts_with(&format!("agent-kakao-relay: {what}: ")),
            "{err}"
        );
        assert!(err.contains(&format!("→ {step}")), "{err}");
        assert_eq!(err.matches('→').count(), 1, "{err}");
    };
    let start = "Start the relay once without a command";
    let access = "Check that ~/.agent-kakao-relay/config.yaml is a file this account can read";
    let write = "Check that this account can write to ~/.agent-kakao-relay and";
    fails(&["status"], "load config", start);
    fails(&["repair-senders"], "load config", start);
    // A file where the folder belongs.
    fs::write(&dir, "").unwrap();
    fails(&["status"], "load config", access);
    fails(&[], "load config", access);
    fs::remove_file(&dir).unwrap();

    fs::create_dir(&dir).unwrap();
    mode(&dir, 0o500);
    fails(&["status"], "load config", start);
    fails(&[], "create config", write);
    mode(&dir, 0o700);
    fs::write(&file, "chats: [").unwrap();
    for args in [&["status"][..], &["status", "--json"], &[]] {
        fails(args, "load config", "Fix ~/.agent-kakao-relay/config.yaml");
        mode(&file, 0o000);
        fails(args, "load config", access);
        mode(&file, 0o600);
        mode(&dir, 0o000);
        fails(args, "load config", access);
        mode(&dir, 0o700);
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "chats: [");
}

/// `status --json` without a heartbeat leads to the view that knows how to
/// start the daemon; an unreadable one does not claim it is missing.
#[test]
fn a_heartbeat_that_cannot_be_read_is_not_a_missing_one() {
    use std::os::unix::fs::PermissionsExt;
    let home = setup();
    let file = home.path().join("bus/status/relay.json");
    let step = |args: &[&str]| {
        let out = cli(home.path(), args).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8(out.stderr).unwrap();
        let err = err.split_whitespace().collect::<Vec<_>>().join(" ");
        err.split_once("→ ").unwrap().1.to_string()
    };
    fs::set_permissions(&file, PermissionsExt::from_mode(0o000)).unwrap();
    for args in [&["status"][..], &["status", "--json"]] {
        assert!(step(args).starts_with("Check that status/relay.json"));
    }
    fs::remove_file(&file).unwrap();
    assert_eq!(step(&["status", "--json"]), "agent-kakao-relay status");
}

#[test]
fn registration_validates_all_options_before_loading_config_or_connecting() {
    let home = tempfile::tempdir().unwrap();
    let help = run(&mut cli(home.path(), &["rooms", "add", "--help"]));
    assert!(help.contains("--kind direct|group") && help.contains("--priority high|medium|low"));
    assert!(unwrapped(&help).contains("mark messages as read"));
    for args in [
        &["add"][..],
        &["add", " "],
        &["add", "Title", "--kind"],
        &["add", "Title", "--kind", "unknown"],
        &["add", "Title", "--kind", "group", "--kind", "group"],
        &["add", "Title", "--kind", "--ascii", "direct"],
        &["add", "Title", "--kind", "--help"],
        &["add", "Title", "--priority"],
        &["add", "Title", "--priority", "urgent"],
        &["add", "Title", "--priority", "high", "--priority", "low"],
        &["add", "Title", "--priority", "--color=never", "low"],
        &["add", "Title", "--kind", "--priority", "high"],
        &["add", "Title", "--send-allowed"],
        &["add", "Title", "extra"],
        &["disable", "Title", "--kind", "direct"],
        &["rename", "Title", "Other", "--priority", "high"],
    ] {
        let out = cli(home.path(), &["rooms"]).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?} {out:?}");
        assert!(out.stdout.is_empty() && String::from_utf8_lossy(&out.stderr).contains("Usage:"));
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn rooms_commands_use_the_authenticated_daemon_and_revision() {
    exercise_room_client(true);
    exercise_room_client(false);
}

fn exercise_room_client(explicit: bool) {
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use unicode_normalization::UnicodeNormalization;
    let home = setup();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let profile = home.path().join(".agent-kakao-relay");
    let mut config = agent_kakao_relay::config::Config::default();
    config.ui.bind = listener.local_addr().unwrap().to_string();
    config.ui.token = explicit.then(|| "synthetic bearer value".to_owned());
    config.save(&profile.join("config.yaml")).unwrap();
    let secret = config.ui.load_or_create_token(&profile).unwrap();
    if explicit {
        assert!(secret == "synthetic bearer value");
    }
    let server = std::thread::spawn(move || {
        let mut renamed = false;
        let mut additions = [
            json!({"name":"Alpha"}),
            json!({"name":"연습 방","kind":"group","priority":"high"}),
            json!({"name":"연습 방","kind":"group","priority":"low"}),
            json!({"name":"--kind","priority":"medium"}),
            json!({"name":"--help","kind":"direct"}),
            json!({"name":"--ascii"}),
            json!({"name":"Conflict","kind":"direct"}),
            json!({"name":"Ambiguous","kind":"group"}),
            json!({"name":"Drop","priority":"low"}),
        ]
        .into_iter();
        // The GET after a lost reply catches a retry or an extra fallback POST.
        for expected in std::iter::repeat_n("POST /api/rooms/add", additions.len()).chain([
            "GET /api/rooms",
            "POST /api/rooms/save",
            "GET /api/rooms",
            "POST /api/rooms/rename",
            "GET /api/rooms",
            "POST /api/rooms/rename",
        ]) {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            assert!(headers.starts_with(expected));
            assert!(headers.contains(&format!("Authorization: Bearer {secret}\r\n")));
            assert!(headers.contains(&format!(
                "Origin: http://{}",
                listener.local_addr().unwrap()
            )));
            let size = headers
                .lines()
                .find_map(|s| s.strip_prefix("Content-Length: "))
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            let mut response = None;
            if size > 0 {
                let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                if expected.ends_with("add") {
                    assert_eq!(payload, additions.next().unwrap());
                    response = match payload["name"].as_str().unwrap() {
                        "연습 방" if payload["priority"] == "low" => Some((
                            "200 OK",
                            r#"{"registration":{"status":"already_registered"},"rooms":[{"configured":true,"name":"연습 방","managed":false,"send_allowed":true,"priority":"high"}]}"#,
                        )),
                        "Conflict" => Some((
                            "409 Conflict",
                            r#"{"code":"kind_conflict","message":"The registered room has a different or unknown kind","action":"review_registered_room"}"#,
                        )),
                        "Ambiguous" => Some((
                            "400 Bad Request",
                            r#"{"code":"ambiguous_room","message":"Exact room validation was refused","detail":"Title is ambiguous","action":"review_exact_name_kind_and_kakao"}"#,
                        )),
                        "Drop" => continue,
                        _ => None,
                    };
                } else {
                    assert_eq!(payload["revision"], "version");
                    if expected.ends_with("rename") {
                        assert_eq!(payload["new"], "Beta");
                    } else {
                        assert_eq!(payload["rooms"][0]["managed"], false);
                        assert_eq!(payload["rooms"][0]["send_allowed"], true);
                    }
                }
            }
            let (status, data) = if let Some(reply) = response {
                reply
            } else if renamed && expected.ends_with("rename") {
                (
                    "500 Internal Server Error",
                    r#"{"message":"Collection stopped","detail":"Storage full","committed":true,"action":"restart_relay"}"#,
                )
            } else {
                (
                    "200 OK",
                    r#"{"revision":"version","rooms":[{"configured":true,"name":"Alpha","send_allowed":true}]}"#,
                )
            };
            renamed |= expected.ends_with("rename");
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                data.len(),
                data
            )
            .unwrap();
        }
    });
    let add = |args: &[&str], code: i32, expected: &str| {
        let out = cli(home.path(), &["rooms", "add"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let (message, other) = if code == 0 {
            (out.stdout, out.stderr)
        } else {
            (out.stderr, out.stdout)
        };
        let text = unwrapped(&String::from_utf8(message).unwrap());
        assert!(
            other.is_empty() && !text.contains("synthetic") && text.contains(expected),
            "{text}"
        );
    };
    let decomposed = "  연습 방  ".nfd().collect::<String>();
    add(&["Alpha"], 0, "Room registered");
    add(
        &[&decomposed, "--kind", "group", "--priority", "high"],
        0,
        "Room registered",
    );
    add(
        &["연습 방", "--priority", "low", "--kind", "group"],
        0,
        "Collection is off",
    );
    add(&["--kind", "--priority", "medium"], 0, "Room registered");
    add(&["--", "--help", "--kind", "direct"], 0, "Room registered");
    add(&["--", "--ascii"], 0, "Room registered");
    add(
        &["Conflict", "--kind", "direct"],
        1,
        "settings are unchanged",
    );
    add(&["Ambiguous", "--kind", "group"], 1, "Title is ambiguous");
    add(&["Drop", "--priority", "low"], 1, "outcome unknown");
    for args in [
        &["rooms", "disable", "Alpha"][..],
        &["rooms", "rename", "Alpha", "Beta"],
    ] {
        let text = run(&mut cli(home.path(), args));
        assert!(!text.contains("synthetic"));
    }
    let failed = cli(home.path(), &["rooms", "rename", "Alpha", "Beta"])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8(failed.stderr).unwrap();
    let text = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
    for phrase in [
        "Collection stopped",
        "Storage full",
        "committed",
        "restart the relay",
    ] {
        assert!(text.contains(phrase), "{text}");
    }
    server.join().unwrap();
}
