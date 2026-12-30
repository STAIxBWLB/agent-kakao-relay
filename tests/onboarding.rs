//! All processes run under an invented HOME. Only the sibling mock driver
//! can be called and no command can query or change a real launchd domain.
use agent_kakao_relay::{cli_views::service_id, config::Config, state};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const RELAY: &str = "agent-kakao-relay";
const DRIVER: &str = "agent-kakao-driver";

fn bin(home: &Path) -> PathBuf {
    home.join(".agent-kakao-relay/bin")
}

fn rig() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let dir = bin(home);
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir(home.join("Documents")).unwrap();
    fs::create_dir_all(home.join(".local/bin")).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_agent-kakao-relay"), dir.join(RELAY)).unwrap();
    symlink(dir.join(RELAY), home.join(".local/bin/akakao")).unwrap();
    fs::write(
        home.join("dump"),
        include_str!("../fixtures/native/one-to-one-en.json"),
    )
    .unwrap();
    let executable = |name: &Path, text: &str| {
        fs::write(name, text).unwrap();
        fs::set_permissions(name, fs::Permissions::from_mode(0o700)).unwrap();
    };
    for program in ["open", "osascript", DRIVER, "launchctl"] {
        executable(
            &home.join(program),
            "#!/bin/sh\n: > \"$HOME/unexpected\"\nexit 1\n",
        );
    }
    // The launcher directory is not a trusted place to look for the driver.
    symlink(home.join(DRIVER), home.join(".local/bin").join(DRIVER)).unwrap();
    executable(
        &dir.join(DRIVER),
        r#"#!/bin/sh
case "$1" in
  permissions)
    [ "$#" -eq 1 ] || exit 1
    printf '{"accessibility":"%s","automation":"%s","extra":"fixture-secret"}' "$AX" "$AE"
    exit 0 ;;
  setup-info)
    echo setup-info >> "$HOME/calls"
    if [ -f "$HOME/setup-info" ]; then
      echo 'private-helper-detail' >&2
      if [ -f "$HOME/timeout" ]; then exec /bin/sleep 30; fi
      /bin/cat "$HOME/setup-info"
      if [ -f "$HOME/fail" ]; then exit 1; fi
    else
      echo '{"reason":"ready","os_major":27,"app_version":"26.11.0","ui_language":"ko"}'
    fi
    exit 0 ;;
  open)
    if [ "$2" = Refused ]; then echo '{"error":"[AMBIGUOUS]"}'; echo refused >> "$HOME/calls"; exit 1; fi
    echo '{"ok":true,"title":"Sample Buddy","opened":true}' ;;
  read) /bin/cat "$HOME/dump" ;;
  *) : > "$HOME/unexpected"; exit 1 ;;
esac
echo "$*" >> "$HOME/calls"
"#,
    );
    let mut receipt = String::new();
    for name in [RELAY, DRIVER] {
        let hash = Sha256::digest(fs::read(dir.join(name)).unwrap());
        receipt.push_str(&format!("{hash:x}  {name}\n"));
    }
    fs::write(dir.join("installed.sha256"), receipt).unwrap();
    tmp
}

fn run(home: &Path, args: &[&str], grants: (&str, &str), input: &str, code: i32) -> Output {
    let mut child = Command::new(home.join(".local/bin/akakao"))
        .env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", home)
        .env("AGENT_KAKAO_RELAY_NO_LAUNCHD", "1")
        .env("AX", grants.0)
        .env("AE", grants.1)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(code), "{result:?}");
    assert!(!home.join("unexpected").exists());
    result
}

const GRANTED: (&str, &str) = ("granted", "granted");

#[test]
fn permissions_report_invocation_only_without_prompts_launch_or_writes() {
    let temp = rig();
    let home = temp.path();
    let snapshot = || {
        let mut entries = Vec::new();
        let mut dirs = vec![home.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for item in fs::read_dir(dir).unwrap() {
                let item = item.unwrap();
                let meta = item.metadata().unwrap();
                if meta.is_dir() {
                    dirs.push(item.path());
                }
                entries.push((item.path(), meta.len(), meta.modified().unwrap()));
            }
        }
        entries.sort();
        entries
    };
    let before = snapshot();
    for (ax, ae, expected) in [
        ("granted", "denied", ("granted", "denied")),
        ("denied", "unknown", ("denied", "unknown")),
        ("unknown", "granted", ("unknown", "granted")),
        ("fixture-invalid", "fixture-invalid", ("unknown", "unknown")),
    ] {
        let out = run(home, &["permissions", "--color=always"], (ax, ae), "", 0);
        assert!(out.stderr.is_empty());
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            report,
            json!({
                "version":env!("CARGO_PKG_VERSION"), "service_id":service_id(),
                "driver_identifier":format!("{}.driver",service_id()),"program":DRIVER,
                "scope":"current_invocation","automation_target":"com.apple.systemevents",
                "accessibility":expected.0,"automation":expected.1
            })
        );
        assert_eq!(snapshot(), before);
    }
    fs::remove_file(bin(home).join(DRIVER)).unwrap();
    let out = run(home, &["permissions"], GRANTED, "", 0);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["accessibility"], "unknown");
    assert_eq!(report["automation"], "unknown");
}

#[test]
fn setup_reports_safe_environment_failures_before_opening_a_room() {
    let tmp = rig();
    let home = tmp.path();
    let profile = home.join(".agent-kakao-relay");
    let calls = home.join("calls");
    let reply = home.join("setup-info");
    let title = "Synthetic Room";
    let input = format!("\n{title}\nyes\n");
    let unknown = ("Cannot verify setup", "설정 환경을 확인할 수 없습니다");
    let failure = ("Driver check failed", "드라이버 확인에 실패했습니다");
    let ready = json!({
        "reason":"ready", "os_major":27, "app_version":"26.11.0", "ui_language":"en",
        "title":"private-window", "labels":["private-label"]
    });
    let mut missing = ready.clone();
    missing.as_object_mut().unwrap().remove("reason");
    let with = |field: &str, value: Value| {
        let mut info = ready.clone();
        info[field] = value;
        info
    };
    for (info, mode, (en, ko)) in [
        (
            json!({"reason":"not_running","os_major":27}),
            "",
            ("Start KakaoTalk", "카카오톡을 실행하고"),
        ),
        (
            json!({"reason":"no_main_window","os_major":27,"app_version":"26.11.0"}),
            "",
            ("Show the main window", "기본 창을 여세요"),
        ),
        (
            json!({
                "reason":"chats_label_not_found", "os_major":27,
                "app_version":"26.11.0", "ui_language":"unknown", "labels":["private-label"]
            }),
            "",
            (
                "Open the Chats tab. If it is already open, this KakaoTalk version may not be supported yet.",
                "채팅 탭을 여세요. 이미 열려 있다면 이 카카오톡 버전은 아직 지원되지 않을 수 있습니다.",
            ),
        ),
        (
            with("reason", json!("open_chat")),
            "",
            (
                "OpenChat is selected. Select Chats in KakaoTalk and retry setup.",
                "오픈채팅이 선택되어 있습니다. 카카오톡에서 채팅을 선택한 뒤 설정을 다시 시도하세요.",
            ),
        ),
        (
            with("reason", json!("unknown_tab")),
            "",
            (
                "Cannot identify the regular chat list. Select Chats in KakaoTalk. This version may not be supported yet.",
                "일반 채팅 목록을 확인할 수 없습니다. 카카오톡에서 채팅을 선택하세요. 이 버전은 아직 지원되지 않을 수 있습니다.",
            ),
        ),
        (
            with("os_major", json!(12)),
            "",
            ("Use macOS 13", "macOS 13 이상"),
        ),
        (with("reason", json!("private-reason")), "", unknown),
        (missing, "", unknown),
        (with("app_version", json!("private-version")), "", unknown),
        (with("ui_language", json!("private-label")), "", unknown),
        (with("reason", json!("inspection_failed")), "", failure),
        (ready.clone(), "invalid", failure),
        (ready.clone(), "fail", failure),
        (
            ready.clone(),
            "timeout",
            (
                "Driver check timed out",
                "드라이버 응답 시간이 초과됐습니다",
            ),
        ),
    ] {
        let body = if mode == "invalid" {
            "private-invalid".to_owned()
        } else {
            info.to_string()
        };
        fs::write(&reply, body).unwrap();
        if matches!(mode, "fail" | "timeout") {
            fs::write(home.join(mode), "").unwrap();
        }
        for (lang, expected) in [("en", en), ("ko", ko)] {
            let out = run(home, &["setup", "--lang", lang], GRANTED, &input, 1);
            let diagnostic = String::from_utf8(out.stderr).unwrap();
            let message = diagnostic.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(message.contains(expected), "{message}");
            for text in [String::from_utf8(out.stdout).unwrap(), diagnostic] {
                assert!(
                    !text.contains("private-") && !text.contains(title),
                    "{text}"
                );
            }
            assert_eq!(fs::read_to_string(&calls).unwrap(), "setup-info\n");
            fs::remove_file(&calls).unwrap();
            for file in ["config.yaml", "state", "ui.token"] {
                assert!(!profile.join(file).exists());
            }
            assert!(!home.join("Documents/agent-kakao-relay").exists());
            assert!(!home.join("Library").exists());
        }
        if matches!(mode, "fail" | "timeout") {
            fs::remove_file(home.join(mode)).unwrap();
        }
    }
}

#[test]
fn first_run_requires_confirmation_and_grants_then_keeps_one_room_on_repeat() {
    let temp = rig();
    let home = temp.path();
    let profile = home.join(".agent-kakao-relay");
    let setup = ["setup", "--lang", "ko"];
    let data = home.join("Documents/agent-kakao-relay");
    let config = profile.join("config.yaml");
    let calls = home.join("calls");
    let yes = "\nSample Buddy\n예\nno\n";
    for (grants, input) in [
        (("denied", "granted"), yes),
        (("granted", "unknown"), yes),
        (GRANTED, "\nBad\tTitle\n"),
        (GRANTED, "~/Documents\nSample Buddy\nyes\n"),
    ] {
        run(home, &setup, grants, input, 1);
        assert!(!calls.exists() && !config.exists() && !profile.join("state").exists());
        assert!(!data.exists() && !home.join("Library").exists());
    }
    for input in ["", "\n\n", "\nSample Buddy\nno\n"] {
        let cancelled = run(home, &setup, GRANTED, input, 0);
        assert!(String::from_utf8_lossy(&cancelled.stdout).contains("취소했습니다"));
        assert!(cancelled.stderr.is_empty());
        assert!(!calls.exists() && !config.exists() && !profile.join("state").exists());
        assert!(!data.exists() && !home.join("Library").exists());
    }
    run(home, &setup, GRANTED, "\nRefused\nyes\n", 1);
    assert_eq!(fs::read_to_string(&calls).unwrap(), "setup-info\nrefused\n");
    assert!(!data.exists() && !config.exists());
    run(home, &setup, GRANTED, "\nDifferent\nyes\n", 1);
    assert!(!data.exists() && !config.exists());
    fs::remove_file(&calls).unwrap();
    let saved = run(home, &setup, GRANTED, yes, 0);
    let text = String::from_utf8_lossy(&saved.stdout);
    assert!(text.contains("메시지 1건") && text.contains("KakaoTalk 26.11.0"));
    assert!(!text.contains("Sample Buddy"));
    assert!(!home.join("Library").exists());
    let read = fs::read_to_string(&calls).unwrap();
    assert_eq!(
        read,
        "setup-info\nopen Sample Buddy\nread Sample Buddy --limit 30\n"
    );
    let cfg = Config::load(&config).unwrap();
    assert_eq!(cfg.sync_root(), data);
    assert_eq!(cfg.chats.len(), 1);
    assert!(cfg.chats[0].enabled && !cfg.chats[0].send_allowed && !cfg.chats[0].files_allowed);
    assert!(!cfg.send.enabled && !cfg.files.enabled);
    assert_eq!(cfg.schedule_minutes(), Some(180));
    let messages = data.join("messages/sample-buddy");
    let day = fs::read_dir(messages)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(fs::read_dir(&day).unwrap().count(), 1);
    let original = fs::read(&config).unwrap();
    run(home, &setup, GRANTED, yes, 0);
    assert_eq!(fs::read(&config).unwrap(), original);
    assert_eq!(fs::read_to_string(&calls).unwrap(), read);
    let status = run(home, &["status", "--lang", "ko"], GRANTED, "", 1);
    assert!(String::from_utf8_lossy(&status.stdout).contains("상태 확인 불가"));
    let uninstall = ["uninstall", "--lang", "en"];
    run(home, &uninstall, GRANTED, "no\n", 0);
    assert!(config.exists());
    let state = profile.join("state");
    fs::create_dir_all(state.join("send-inflight")).unwrap();
    let pending = state.join("send-inflight/fixture.json");
    fs::write(&pending, "fixture").unwrap();
    run(home, &uninstall, GRANTED, "yes\n", 1);
    assert!(pending.exists() && config.exists());
    fs::remove_file(&pending).unwrap();
    fs::write(state.join("relay.log"), "owned").unwrap();
    fs::write(state.join("file-receipts.json"), "{}").unwrap();
    fs::write(state.join("private.txt"), "unrelated").unwrap();
    symlink(&day, state.join("snapshots")).unwrap();
    run(home, &uninstall, GRANTED, "yes\n", 0);
    assert_eq!(
        fs::read_to_string(state.join("private.txt")).unwrap(),
        "unrelated"
    );
    assert!(!config.exists() && !state.join("relay.log").exists());
    assert!(!state.join("file-receipts.json").exists());
    assert!(!bin(home).exists() && !home.join(".local/bin/akakao").is_symlink());
    assert_eq!(fs::read_dir(day).unwrap().count(), 1);
}

#[test]
fn uninstall_removes_generated_dedupe_and_file_backups_only() {
    for snapshot in ["dedupe.json", "files.json"] {
        let tmp = rig();
        let home = tmp.path();
        let state = home.join(".agent-kakao-relay/state");
        fs::create_dir(&state).unwrap();
        fs::write(state.join(snapshot), r#"{"rings":{"Sample Room":"#).unwrap();
        if snapshot == "dedupe.json" {
            agent_kakao_relay::poller::DedupeStore::load(&state).unwrap();
        } else {
            agent_kakao_relay::files::FileRing::load(&state);
        }
        let prefix = format!("{snapshot}.corrupt-");
        let backup = fs::read_dir(&state)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .unwrap()
            .path();
        let other = state.join(format!("{prefix}2003-05-16T081752-0400-12"));
        fs::write(&other, "fixture").unwrap();
        let keep = [
            format!("{prefix}notes"),
            format!("{prefix}2003-04-31T081752+0900-0"),
            format!("{prefix}2003-05-16T081752+0900-01"),
            format!("{prefix}2003-05-16T081752+0900-0.txt"),
            "other.json.corrupt-2003-05-16T081752+0900-1".to_string(),
        ];
        for name in &keep {
            fs::write(state.join(name), "unrelated").unwrap();
        }
        let link = state.join(format!("{prefix}2003-05-16T081752+0900-3"));
        symlink(state.join(&keep[0]), &link).unwrap();
        run(home, &["uninstall"], GRANTED, "no\n", 0);
        assert!(backup.exists() && other.exists());
        run(home, &["uninstall"], GRANTED, "yes\n", 0);
        assert!(!backup.exists() && !other.exists(), "{snapshot}");
        assert!(link.is_symlink());
        for name in keep {
            assert_eq!(fs::read_to_string(state.join(name)).unwrap(), "unrelated");
        }
    }
}

#[test]
fn uninstall_removes_generated_dumps_but_keeps_unrelated_files() {
    let tmp = rig();
    let home = tmp.path();
    let state = home.join(".agent-kakao-relay/state");
    let dumps = [
        "snapshots/status-20261125-120000-123.json",
        "snapshots/dialog-20261125-120000-124.json",
        "stale-dumps/20261125-120000-123-sample-room.json",
        "would-skip-dumps/20261125-120000-123456789.json",
    ];
    for name in dumps {
        let file = state.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "{}").unwrap();
    }
    let unrelated = state.join("snapshots/status-notes.json");
    fs::write(&unrelated, "keep").unwrap();
    run(home, &["uninstall"], GRANTED, "yes\n", 0);
    for name in dumps {
        assert!(!state.join(name).exists(), "{name}");
    }
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep");
}

#[test]
fn setup_with_only_previews_leaves_no_profile_data_or_sample() {
    let tmp = rig();
    let home = tmp.path();
    let mut dump: Value =
        serde_json::from_str(include_str!("../fixtures/native/long-message.json")).unwrap();
    dump["chat"] = json!("Sample Buddy");
    dump["rows"].as_array_mut().unwrap().truncate(2);
    fs::write(home.join("dump"), dump.to_string()).unwrap();
    for (lang, hint, notice) in [
        (
            "en",
            "shorter message",
            [
                "Unofficial tool, not affiliated with Kakao",
                "account restricted",
                "keep other people's messages is unclear",
            ],
        ),
        (
            "ko",
            "짧은 메시지",
            [
                "카카오와 관련 없는 비공식 도구",
                "계정 이용이 제한될 수",
                "다른 사람의 메시지를 보관해도 되는지는 확인되지",
            ],
        ),
    ] {
        let out = run(
            home,
            &["setup", "--lang", lang],
            GRANTED,
            "\nSample Buddy\nyes\n",
            1,
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains(hint));
        // The notice comes before the first question.
        let stdout = String::from_utf8_lossy(&out.stdout);
        let first = stdout.lines().next().unwrap();
        assert!(notice.iter().all(|part| first.contains(part)), "{stdout}");
        assert!(!home.join("Documents/agent-kakao-relay").exists());
        assert!(!home.join(".agent-kakao-relay/config.yaml").exists());
        assert!(!home.join(".agent-kakao-relay/state").exists());
        assert!(!home.join("Library").exists());
    }

    // Retrying is safe as soon as one complete message is available,
    // even when the last row is still a preview.
    let first = dump["rows"][0]["items"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|item| item["role"] == "AXTextArea")
        .unwrap();
    first["value"] = json!("Complete reply");
    fs::write(home.join("dump"), dump.to_string()).unwrap();
    let out = run(home, &["setup"], GRANTED, "\nSample Buddy\nyes\nno\n", 0);
    assert!(String::from_utf8_lossy(&out.stdout).contains("latest message shown in full"));
    let folder = home.join("Documents/agent-kakao-relay/messages/sample-buddy/2026-11-22");
    let files = fs::read_dir(folder)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(files.len(), 1);
    let sample: Value = serde_json::from_slice(&fs::read(files[0].path()).unwrap()).unwrap();
    assert_eq!(sample["message"]["text"], "Complete reply");
    assert!(sample["message"].get("text_truncated").is_none());
}

#[test]
fn localized_status_reports_collection_problems_without_changing_health() {
    let tmp = rig();
    let home = tmp.path();
    fs::write(
        home.join(".agent-kakao-relay/config.yaml"),
        "sync_root: ~/bus\n",
    )
    .unwrap();
    let dir = home.join(".agent-kakao-relay/state");
    let config = Config {
        sync_root: home.join("bus").display().to_string(),
        timezone: Some(jiff::tz::TimeZone::get("Asia/Seoul").unwrap()),
        ..Config::default()
    };
    state::ensure_bus_dirs(&config.sync_root()).unwrap();
    let mut runtime = state::RuntimeInfo {
        kakao_detail: Some("fixture-detail".into()),
        ..Default::default()
    };
    for (ready, failing, blocked) in [
        (true, false, true),
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (false, true, false),
    ] {
        let mut rooms = state::RoomsFailing::default();
        if failing {
            rooms.rooms.entry("fixture-room".into()).or_default().count = 2;
        }
        rooms.save(&dir).unwrap();
        runtime.kakao_ready = Some(ready);
        runtime.collection_error = blocked.then(|| "fixture-state-error".to_string());
        state::write_heartbeat(&config, &dir, &runtime).unwrap();
        let heartbeat: Value =
            serde_json::from_slice(&fs::read(home.join("bus/status/relay.json")).unwrap()).unwrap();
        assert_eq!(
            heartbeat["kakao"].get("block"),
            Some(&json!(runtime.collection_error))
        );
        let code = i32::from(!ready || failing || blocked);
        for (lang, kakao, room, ok) in [
            (
                "en",
                "Check your login",
                "Collection failed in some rooms",
                "Running",
            ),
            ("ko", "로그인 상태", "일부 방의 수집에 실패", "실행 중"),
        ] {
            let out = run(home, &["status", "--lang", lang], GRANTED, "", code);
            let text = String::from_utf8(out.stdout).unwrap();
            let step = if lang == "ko" {
                "대시보드"
            } else {
                "dashboard"
            };
            assert_eq!(text.contains(step), blocked);
            assert_eq!(text.contains(kakao), !ready);
            assert_eq!(text.contains(room), failing);
            assert_eq!(text.contains("akakao status"), failing);
            assert_eq!(text.contains(ok), code == 0);
            assert!(!text.contains("fixture-"));
        }
        let out = run(home, &["status", "--health"], GRANTED, "", 0);
        let health: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(health["heartbeat_age_seconds"].is_i64());
        assert_eq!(
            health,
            json!({
                "version": 1,
                "state": "running",
                "heartbeat_age_seconds": health["heartbeat_age_seconds"],
                "reasons": [],
            })
        );
    }
}

#[test]
fn install_through_akakao_writes_the_program_uninstall_recognizes() {
    let temp = rig();
    // Even on systems where current_exe resolves the link, HOME can contain
    // a symlink. Compare the same executable path for both commands.
    let alias = temp.path().join("home-alias");
    symlink(temp.path(), &alias).unwrap();
    let home = alias.as_path();
    let link = home.join(".local/bin/akakao");
    fs::remove_file(&link).unwrap();
    symlink(bin(home).join(RELAY), &link).unwrap();
    run(home, &["install"], GRANTED, "", 0);
    let plist = home.join(format!("Library/LaunchAgents/{}.plist", service_id()));
    let program = bin(home).join(RELAY).canonicalize().unwrap();
    let contents = fs::read_to_string(&plist).unwrap();
    assert!(contents.contains(&format!("<string>{}</string>", program.display())));
    assert!(!contents.contains(".local/bin/akakao"));

    // Ownership must pass before the confirmation. With launchd disabled
    // we cannot verify a stop, so removal must still refuse until the
    // synthetic login job has been removed.
    run(home, &["uninstall"], GRANTED, "no\n", 0);
    let blocked = run(home, &["uninstall"], GRANTED, "yes\n", 1);
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("Cannot verify a stopped login service")
    );
    assert_eq!(fs::read_to_string(&plist).unwrap(), contents);
    fs::remove_file(plist).unwrap();
    run(home, &["uninstall"], GRANTED, "yes\n", 0);
    assert!(!link.is_symlink() && !bin(home).exists());
}

#[test]
fn startup_distinguishes_a_busy_installation_from_an_unreadable_receipt() {
    let temp = rig();
    let home = temp.path();
    // Never reach the daemon loop even if a lock check regresses.
    fs::write(home.join(".agent-kakao-relay/config.yaml"), "chats: [").unwrap();
    let receipt = bin(home).join("installed.sha256");
    let locked = fs::File::open(&receipt).unwrap();
    rustix::fs::flock(
        &locked,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .unwrap();
    let failure = || {
        let out = run(home, &[], GRANTED, "", 1);
        String::from_utf8_lossy(&out.stderr)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let busy = failure();
    assert!(busy.contains("installation is busy") && busy.contains("Stop the other relay"));
    drop(locked);
    fs::remove_file(&receipt).unwrap();
    symlink(home.join("missing"), &receipt).unwrap();
    let unreadable = failure();
    assert!(unreadable.contains("installed.sha256") && unreadable.contains("Check that"));
    assert!(!unreadable.contains("busy"));
}

#[test]
fn login_startup_needs_separate_consent_and_removal_refuses_foreign_files() {
    let temp = rig();
    let home = temp.path();
    run(
        home,
        &["setup", "--lang", "en"],
        GRANTED,
        "~/New data\nSample Buddy\nyes\nyes\n",
        0,
    );
    let plist = home.join(format!("Library/LaunchAgents/{}.plist", service_id()));
    assert!(home.join("New data/messages").is_dir());
    assert!(fs::read_to_string(&plist)
        .unwrap()
        .contains("<key>RunAtLoad</key>"));
    fs::write(&plist, "foreign").unwrap();
    run(home, &["uninstall"], GRANTED, "yes\n", 1);
    assert_eq!(fs::read_to_string(&plist).unwrap(), "foreign");
    fs::remove_file(&plist).unwrap();
    fs::write(bin(home).join(DRIVER), "foreign driver").unwrap();
    run(home, &["uninstall"], GRANTED, "yes\n", 1);
    assert_eq!(
        fs::read_to_string(bin(home).join(DRIVER)).unwrap(),
        "foreign driver"
    );
    assert!(home.join(".agent-kakao-relay/config.yaml").exists());
}
