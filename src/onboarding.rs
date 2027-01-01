//! Guided first use. Only the confirmed read touches a room. There is no
//! daemon, queue processing, automatic grant request or file-download pass.
use crate::{command_output, output, state, views, Config, ExitCode, OutputLimits};
use agent_kakao_relay::{
    atomic_file::{create_private_dir_all, open_regular, rename_new},
    cli_path::relay_executable,
    config::{self, ChatConfig, ScheduleConfig, SETUP_SYNC_ROOT},
    files::DRIVER_NAME,
    kakao::KakaoClient,
    poller, room_rename, rooms, service,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[derive(Clone, Copy)]
struct Language(bool);

impl Language {
    fn t(self, english: &'static str, korean: &'static str) -> &'static str {
        if self.0 {
            korean
        } else {
            english
        }
    }

    fn confirm(self, english: &'static str, korean: &'static str) -> bool {
        output::line(self.t(english, korean));
        matches!(answer().as_deref(), Some("yes" | "예"))
    }
}

fn answer() -> Option<String> {
    io::stdout().flush().ok()?;
    let mut text = String::new();
    (io::stdin().read_line(&mut text).ok()? > 0).then(|| text.trim().to_owned())
}

fn driver() -> Option<PathBuf> {
    let path = relay_executable().ok()?.with_file_name(DRIVER_NAME);
    fs::symlink_metadata(&path).ok()?.is_file().then_some(path)
}

enum InspectError {
    Failed,
    TimedOut,
}

// Only inspect the installed sibling. Never forward its diagnostic streams.
fn inspect(action: &str) -> Result<Value, InspectError> {
    let reply = command_output::run_bounded(
        Command::new(driver().ok_or(InspectError::Failed)?).arg(action),
        Duration::from_secs(10),
        OutputLimits::new(4096, 4096),
    )
    .map_err(|_| InspectError::Failed)?;
    if reply.termination == command_output::CommandTermination::TimedOut {
        return Err(InspectError::TimedOut);
    }
    if !reply.status.success() || reply.stdout_truncated {
        return Err(InspectError::Failed);
    }
    serde_json::from_slice(&reply.stdout).map_err(|_| InspectError::Failed)
}

fn permissions() -> Value {
    let data = inspect("permissions").unwrap_or_default();
    let grant = |field: &str| match data[field].as_str() {
        Some("granted") => "granted",
        Some("denied") => "denied",
        _ => "unknown",
    };
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "service_id": views::service_id(),
        "driver_identifier": format!("{}.driver", views::service_id()),
        "program": DRIVER_NAME,
        "scope": "current_invocation",
        "automation_target": "com.apple.systemevents",
        "accessibility": grant("accessibility"),
        "automation": grant("automation")
    })
}

pub fn run(command: &str, args: &[String]) -> ExitCode {
    if command == "permissions" {
        if !args.is_empty() {
            return output::usage(Some(command), "permissions prints JSON without arguments");
        }
        output::json(&permissions().to_string());
        return ExitCode::SUCCESS;
    }
    let lang = Language(match args {
        [] => std::env::var("LANG").is_ok_and(|v| v.starts_with("ko")),
        [flag, value] if flag == "--lang" && matches!(value.as_str(), "en" | "ko") => value == "ko",
        _ => return output::usage(Some(command), "expected --lang en|ko"),
    });
    let result = if command == "setup" {
        setup(lang)
    } else {
        uninstall(lang)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            output::diagnostic(command, reason, None);
            ExitCode::FAILURE
        }
    }
}

pub fn status(report: &Value, heartbeat: &Value, lang: &str) -> ExitCode {
    let l = Language(lang == "ko");
    let photo_review = agent_kakao_relay::files::photo_review(&state::default_state_dir());
    let exports = agent_kakao_relay::native::export_reviews(&state::default_state_dir());
    let unready = heartbeat["kakao"]["ready"] == false;
    // A state or lock error blocks collection even when the chat UI is ready.
    let blocked = heartbeat["kakao"]["block"]
        .as_str()
        .is_some_and(|reason| !reason.is_empty());
    let failing = heartbeat["rooms_failing"]
        .as_array()
        .is_some_and(|rooms| !rooms.is_empty())
        || heartbeat["rooms"]
            .as_array()
            .is_some_and(|rooms| rooms.iter().any(|room| room["error"].is_string()));
    let needs_attention = !matches!(&exports, Ok(rooms) if rooms.is_empty())
        || photo_review.is_some()
        || unready
        || blocked
        || failing;
    let label = match report["state"].as_str() {
        Some("running") if needs_attention => {
            l.t("Collection needs attention", "수집 상태 확인 필요")
        }
        Some("running") => l.t("Running", "실행 중"),
        Some("paused") => l.t("Paused", "일시 정지"),
        Some("transitioning") => l.t("Pause state is changing", "일시 정지 상태 전환 중"),
        Some("stale") => l.t("Heartbeat is stale", "상태 기록이 오래됨"),
        Some("blocked") => l.t("Collection blocked", "수집 차단됨"),
        _ => l.t("Cannot determine relay state", "릴레이 상태 확인 불가"),
    };
    output::line(label);
    if let Some(reasons) = report["reasons"].as_array() {
        for reason in reasons {
            output::line(match reason.as_str().unwrap_or_default() {
                "config_missing" => {
                    l.t("Run akakao setup first.", "먼저 akakao setup을 실행하세요.")
                }
                "config_invalid" | "config_unreadable" => {
                    l.t("Check config.yaml.", "config.yaml을 확인하세요.")
                }
                "heartbeat_missing" => l.t(
                    "Start the relay and wait a minute.",
                    "릴레이를 시작하고 1분 뒤 확인하세요.",
                ),
                "heartbeat_stale" => l.t(
                    "Check that the relay is running.",
                    "릴레이가 실행 중인지 확인하세요.",
                ),
                "heartbeat_future" => l.t("Check the Mac clock.", "Mac 시계를 확인하세요."),
                "rename_pending" => l.t(
                    "Complete the pending room rename.",
                    "대기 중인 방 이름 변경을 완료하세요.",
                ),
                "storage_unwritable" | "message_storage_failed" => l.t(
                    "Check storage access and free space.",
                    "저장 폴더 권한과 여유 공간을 확인하세요.",
                ),
                "pause_mismatch" => l.t(
                    "Wait for the next heartbeat.",
                    "다음 상태 기록을 기다리세요.",
                ),
                "paused" => l.t(
                    "Run akakao resume to resume.",
                    "다시 시작하려면 akakao resume을 실행하세요.",
                ),
                _ => l.t(
                    "Check the saved heartbeat and local flags.",
                    "저장된 상태 기록과 로컬 설정을 확인하세요.",
                ),
            });
        }
    }
    match exports {
        Ok(rooms) => {
            for room in rooms {
                output::line(&format!(
                    "{} {room}",
                    l.t("Export review needed for", "대화 내보내기 확인 필요")
                ));
            }
        }
        Err(reason) => output::line(if l.0 {
            "내보내기 기록을 확인할 수 없습니다. state/exports 폴더의 읽기 권한을 확인하세요. 심볼릭 링크는 사용할 수 없습니다."
        } else {
            &reason
        }),
    }
    if let Some(review) = photo_review {
        output::line(l.t(
            review,
            "사진 확인이 필요해 방 조작과 전송을 보류합니다. 메뉴와 다운로드 폴더, state/photo-pending.json을 확인하세요.",
        ));
    } else if unready {
        output::line(l.t(
            "KakaoTalk is not ready. Check your login and open the Chats tab.",
            "카카오톡이 준비되지 않았습니다. 로그인 상태를 확인하고 채팅 탭을 여세요.",
        ));
    } else if blocked {
        output::line(l.t(
            "Collection is blocked. Check the dashboard for the reason and review access to the state folder.",
            "수집이 차단됐습니다. 대시보드에서 원인을 확인하고 상태 폴더 접근 권한을 점검하세요.",
        ));
    }
    if failing {
        output::line(l.t(
            "Collection failed in some rooms. Run akakao status to review the affected rooms.",
            "일부 방의 수집에 실패했습니다. akakao status로 해당 방을 확인하세요.",
        ));
    }
    if report["state"] == "running" && !needs_attention {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn receipt() -> PathBuf {
    config::config_dir().join("bin/installed.sha256")
}

/// A read-only lock avoids creating a state folder for cancelled setup.
/// Builds outside the guided installer have no receipt.
pub fn installation_lock() -> io::Result<Option<fs::File>> {
    let file = match open_regular(&receipt()) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    Ok(Some(file))
}

fn installed() -> io::Result<PathBuf> {
    let profile = config::config_dir();
    let bin = profile.join("bin");
    let relay = relay_executable()?;
    if profile.is_symlink()
        || bin.is_symlink()
        || views::service_id().is_empty()
        || relay != bin.join(views::TOOL).canonicalize()?
    {
        return Err(io::Error::other("unmanaged installation"));
    }
    let mut expected = String::new();
    for name in [views::TOOL, DRIVER_NAME] {
        let mut hash = Sha256::new();
        io::copy(&mut open_regular(&bin.join(name))?, &mut hash)?;
        expected.push_str(&format!("{:x}  {name}\n", hash.finalize()));
    }
    if io::read_to_string(open_regular(&receipt())?)? != expected {
        return Err(io::Error::other("installation changed"));
    }
    Ok(relay)
}

fn plist() -> PathBuf {
    state::home_agents_dir().join(format!("{}.plist", views::service_id()))
}

fn absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

fn new_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    create_private_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)?;
    Ok(())
}

fn grants(l: Language) -> Result<(), &'static str> {
    let report = permissions();
    let ax = report["accessibility"] == "granted";
    let ae = report["automation"] == "granted";
    if !ax {
        output::line(l.t("Accessibility unavailable. In Privacy & Security > Accessibility, allow the driver and the app starting it.",
            "손쉬운 사용 권한을 확인할 수 없습니다. 개인정보 보호 및 보안 > 손쉬운 사용에서 드라이버와 실행 앱을 허용하세요."));
    }
    if !ae {
        output::line(l.t("Automation unavailable. Check Privacy & Security > Automation > System Events for the invoking app. Run the separate consent step in the README if needed.",
            "자동화 권한을 확인할 수 없습니다. 개인정보 보호 및 보안 > 자동화에서 실행 앱의 System Events 권한을 확인하세요. 필요하면 README의 별도 동의 단계를 진행하세요."));
    }
    if ax && ae {
        Ok(())
    } else {
        Err(l.t(
            "Check the installed driver and rerun akakao setup after granting access.",
            "설치한 드라이버와 권한을 확인한 뒤 akakao setup을 다시 실행하세요.",
        ))
    }
}

fn setup_environment(l: Language) -> Result<(), &'static str> {
    let failed = l.t(
        "Driver check failed. Run akakao permissions and verify the installed driver.",
        "드라이버 확인에 실패했습니다. akakao permissions로 권한을 확인하고 설치된 드라이버를 점검하세요.",
    );
    let unknown = l.t(
        "Cannot verify setup. Check the relay and driver versions and retry.",
        "설정 환경을 확인할 수 없습니다. 릴레이와 드라이버 버전을 확인한 뒤 다시 시도하세요.",
    );
    let info = inspect("setup-info").map_err(|err| match err {
        InspectError::Failed => failed,
        InspectError::TimedOut => l.t(
            "Driver check timed out. Wait for KakaoTalk to respond and retry.",
            "드라이버 응답 시간이 초과됐습니다. 카카오톡이 응답할 때 다시 시도하세요.",
        ),
    })?;
    let os = info["os_major"].as_u64();
    if os.is_some_and(|major| major < 13) {
        return Err(l.t(
            "Unsupported macOS version. Use macOS 13 or later.",
            "지원하지 않는 macOS 버전입니다. macOS 13 이상에서 실행하세요.",
        ));
    }
    match info["reason"].as_str() {
        Some("not_running") => {
            return Err(l.t(
                "KakaoTalk is not running. Start KakaoTalk and sign in.",
                "카카오톡이 실행 중이 아닙니다. 카카오톡을 실행하고 로그인하세요.",
            ))
        }
        Some("no_main_window") => {
            return Err(l.t(
                "Cannot find the KakaoTalk main window. Show the main window and retry.",
                "카카오톡 기본 창을 찾지 못했습니다. 기본 창을 여세요.",
            ))
        }
        Some("chats_label_not_found") => {
            return Err(l.t(
                "Chats label not found. Open the Chats tab. If it is already open, this KakaoTalk version may not be supported yet.",
                "채팅 표시를 찾지 못했습니다. 채팅 탭을 여세요. 이미 열려 있다면 이 카카오톡 버전은 아직 지원되지 않을 수 있습니다.",
            ))
        }
        Some("open_chat") => {
            return Err(l.t(
                "OpenChat is selected. Select Chats in KakaoTalk and retry setup.",
                "오픈채팅이 선택되어 있습니다. 카카오톡에서 채팅을 선택한 뒤 설정을 다시 시도하세요.",
            ))
        }
        Some("unknown_tab") => {
            return Err(l.t(
                "Cannot identify the regular chat list. Select Chats in KakaoTalk. This version may not be supported yet.",
                "일반 채팅 목록을 확인할 수 없습니다. 카카오톡에서 채팅을 선택하세요. 이 버전은 아직 지원되지 않을 수 있습니다.",
            ))
        }
        Some("inspection_failed") => return Err(failed),
        Some("ready") => {}
        _ => return Err(unknown),
    }
    let (Some(major), Some(version), Some(language @ ("ko" | "en"))) = (
        os,
        info["app_version"].as_str(),
        info["ui_language"].as_str(),
    ) else {
        return Err(unknown);
    };
    if version.split('.').any(|part| part.parse::<u32>().is_err()) {
        return Err(unknown);
    }
    output::line(&format!("macOS {major} · KakaoTalk {version} · {language}"));
    Ok(())
}

fn setup(l: Language) -> Result<(), &'static str> {
    let profile = config::config_dir();
    let config_file = config::config_path();
    if !absent(&config_file) {
        output::line(l.t(
            "Existing configuration kept. Run akakao status to review it.",
            "기존 설정을 유지했습니다. akakao status로 상태를 확인하세요.",
        ));
        return Ok(());
    }
    let relay = installed().map_err(|_| {
        l.t(
            "Run deploy/setup.sh to install both programs first.",
            "먼저 deploy/setup.sh로 두 프로그램을 설치하세요.",
        )
    })?;
    let _lock = installation_lock().ok().flatten().ok_or(l.t(
        "Installation is busy.",
        "다른 작업이 설치 파일을 사용 중입니다.",
    ))?;
    let state_dir = state::default_state_dir();
    if !absent(&config_file)
        || !absent(&state_dir)
        || !absent(&profile.join("ui.token"))
        || !absent(&plist())
    {
        return Err(l.t(
            "Existing service or profile found. Review it before continuing.",
            "기존 서비스 또는 프로필을 발견했습니다. 내용을 먼저 확인하세요.",
        ));
    }
    grants(l)?;
    let cancel = || {
        output::line(l.t(
            "Cancelled. No room was read.",
            "취소했습니다. 방을 읽지 않았습니다.",
        ));
        Ok(())
    };
    output::line(l.t(
        "Unofficial tool, not affiliated with Kakao. Using it may get your account restricted. Whether you may keep other people's messages is unclear. Read Risks in README.md first.",
        "카카오와 관련 없는 비공식 도구입니다. 사용하면 계정 이용이 제한될 수 있습니다. 다른 사람의 메시지를 보관해도 되는지는 확인되지 않았습니다. README.ko.md의 위험 항목을 먼저 읽으세요.",
    ));
    output::line(l.t(
        "New data folder (absolute path or ~/..., Enter for default)",
        "새 데이터 폴더(절대 경로 또는 ~/..., 기본값은 Enter)",
    ));
    output::line(SETUP_SYNC_ROOT);
    let Some(folder) = answer() else {
        return cancel();
    };
    let root = config::expand_tilde(if folder.is_empty() {
        SETUP_SYNC_ROOT
    } else {
        &folder
    });
    if !root.is_absolute()
        || root.starts_with(&profile)
        || !absent(&root)
        || root
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        || !root.parent().is_some_and(Path::is_dir)
        || root
            .to_str()
            .is_none_or(|s| s.chars().any(char::is_control))
    {
        return Err(l.t(
            "Choose a new folder outside the profile with an existing parent.",
            "프로필 밖에 있는 기존 폴더 아래에 새 폴더를 지정하세요.",
        ));
    }
    output::line(l.t(
        "Open Chats in KakaoTalk. Enter one exact title, or leave blank to cancel.",
        "카카오톡의 채팅 탭을 열고 방 이름 하나를 정확히 입력하세요. 빈칸은 취소입니다.",
    ));
    let title = rooms::nfc(&answer().unwrap_or_default());
    if title.is_empty() {
        return cancel();
    }
    if title.chars().count() > 200 || title.chars().any(char::is_control) {
        return Err(l.t(
            "Enter a title of at most 200 characters without control characters.",
            "제어 문자를 제외하고 방 이름을 200자 이내로 입력하세요.",
        ));
    }
    output::line(&root.display().to_string());
    if !l.confirm("Open this room and save the latest message shown in full as plain text? It may mark the room as read. Type yes to confirm.",
        "이 방을 열고 전문이 보이는 가장 최근 메시지 한 건을 평문으로 저장할까요? 읽음으로 표시될 수 있습니다. 동의하면 예를 입력하세요.") {
        return cancel();
    }
    setup_environment(l)?;
    let config = Config {
        sync_root: root.display().to_string(),
        chats: vec![ChatConfig {
            name: title.clone(),
            enabled: true,
            ..ChatConfig::default()
        }],
        schedule: Some(ScheduleConfig::default()),
        ..Config::default()
    };
    let failed = l.t("Cannot verify a unique room and a readable message. Check the exact title and Chats tab. Nothing was saved.",
        "방과 메시지를 확인할 수 없습니다. 정확한 이름과 채팅 탭을 확인하세요. 저장하지 않았습니다.");
    let client = KakaoClient::new(driver().ok_or(failed)?);
    let read = client
        .read_native(&title, config.read_limit, false, None)
        .map_err(|_| failed)?;
    if rooms::nfc(&read.chat) != title
        || read.messages.is_empty()
        || client
            .read_waits()
            .last()
            .is_some_and(|w| w.ready == Some(false))
    {
        return Err(failed);
    }
    let entries = rooms::merge(
        &rooms::JoinedScan {
            rooms: vec![],
            unnamed_rows: 0,
            passes: 0,
        },
        &config,
        None,
    );
    let sample =
        poller::setup_sample(&read, &title, &entries[0].slug, config.read_limit).ok_or(l.t(
            "Only previews are visible. Nothing was saved. Choose another room or wait for a shorter message and retry.",
            "미리보기만 보여 저장하지 않았습니다. 다른 방을 선택하거나 짧은 메시지가 도착한 뒤 다시 시도하세요.",
        ))?;
    let storage = l.t(
        "Cannot save the sample. Check the destination and free space.",
        "저장 폴더와 여유 공간을 확인하세요.",
    );
    let stage = tempfile::tempdir_in(root.parent().unwrap()).map_err(|_| storage)?;
    state::ensure_bus_dirs(stage.path()).map_err(|_| storage)?;
    rooms::write_rooms_file(stage.path(), &rooms::rooms_file(entries, 0, 0))
        .map_err(|_| storage)?;
    poller::write_envelope(stage.path(), &sample).map_err(|_| storage)?;
    let yaml = serde_yaml::to_string(&config).map_err(|_| storage)?;
    rename_new(stage.path(), &root).map_err(|_| storage)?;
    output::line(l.t("Saved one message under", "메시지 1건 저장 위치"));
    output::line(&root.join("messages").display().to_string());
    new_file(&config_file, yaml.as_bytes()).map_err(|_| {
        l.t(
        "Message saved, but config.yaml could not be created. Check the profile before retrying.",
        "메시지는 저장했지만 설정 파일을 만들지 못했습니다. 프로필을 확인하세요.")
    })?;
    if l.confirm("Start at login from the next session? Type yes to install the login service. Enter skips it.",
        "다음 로그인부터 자동 시작할까요? 등록하려면 예를 입력하세요. Enter는 건너뜁니다.") {
        let startup = l.t("Setup saved. Login startup could not be installed.", "설정은 저장했지만 로그인 자동 시작을 등록하지 못했습니다.");
        create_private_dir_all(&state_dir).map_err(|_| startup)?;
        let agent = crate::launch_agent(views::service_id(), &relay, &state_dir);
        new_file(&plist(), agent.as_bytes()).map_err(|_| startup)?;
        output::line(l.t("Login startup installed. Check the service's grants separately after login.",
            "로그인 자동 시작을 등록했습니다. 로그인 후 서비스의 권한을 별도로 확인하세요."));
    }
    output::line(l.t(
        "Run akakao to start now. Stop with Ctrl+C.",
        "지금 시작하려면 akakao를 실행하세요. 중지는 Ctrl+C입니다.",
    ));
    Ok(())
}

// A directory can contain unrelated files. Never recurse through links or
// delete by a path read from the configuration or a user-editable manifest.
fn remove_known(path: &Path) -> io::Result<()> {
    if absent(path) {
        return Ok(());
    }
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    fs::remove_file(path)
}

fn remove_empty(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

// Match only the local timestamp and collision counter written by
// atomic_file::load_snapshot. The prefix alone could name a user's file.
fn snapshot_backup(name: &str) -> bool {
    let Some((stamp, counter)) = name
        .strip_prefix("dedupe.json.corrupt-")
        .or_else(|| name.strip_prefix("files.json.corrupt-"))
        .and_then(|suffix| suffix.rsplit_once('-'))
    else {
        return false;
    };
    const FORMAT: &str = "%Y-%m-%dT%H%M%S%z";
    stamp.len() == 22
        && counter
            .parse::<u32>()
            .is_ok_and(|n| n.to_string() == counter)
        && jiff::ZonedDateTime::strptime(FORMAT, stamp)
            .is_ok_and(|time| time.strftime(FORMAT).to_string() == stamp)
}

fn generated_dump(dir: &str, name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    let stamp = match dir {
        "snapshots" => stem
            .strip_prefix("status-")
            .or_else(|| stem.strip_prefix("dialog-")),
        "stale-dumps" => stem
            .get(..19)
            .filter(|_| stem.as_bytes().get(19) == Some(&b'-')),
        "would-skip-dumps" => Some(stem),
        _ => None,
    };
    let pattern = if dir == "would-skip-dumps" {
        "%Y%m%d-%H%M%S-%9f"
    } else {
        "%Y%m%d-%H%M%S-%3f"
    };
    stamp.is_some_and(|s| {
        jiff::civil::DateTime::strptime(pattern, s)
            .is_ok_and(|d| d.strftime(pattern).to_string() == s)
    })
}

fn remove_state(dir: &Path) -> io::Result<()> {
    if absent(dir) {
        return Ok(());
    }
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("unsafe state"));
    }
    for item in fs::read_dir(dir)? {
        let item = item?;
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        let path = item.path();
        let kind = item.file_type()?;
        let daily = name
            .strip_prefix(state::DAILY_CLAIM_PREFIX)
            .is_some_and(|day| {
                jiff::civil::Date::strptime("%Y-%m-%d", day).is_ok_and(|d| d.to_string() == day)
            });
        if kind.is_file()
            && (daily
                || snapshot_backup(&name)
                || matches!(
                    name.as_str(),
                    "collection.lock"
                        | "send-queue.lock"
                        | "cycle-history.json"
                        | "dedupe.json"
                        | "last-read.json"
                        | "rooms-failing.json"
                        | "files.json"
                        | "file-receipts.json"
                        | "skip-unchanged.json"
                        | "paused"
                        | "relay.log"
                        | "relay.log.old"
                        | "launchd.out.log"
                        | "launchd.err.log"
                        | "kmsg-note-logged"
                        | state::DAILY_CLAIM_FILE
                ))
        {
            remove_known(&path)?;
        } else if kind.is_dir()
            && matches!(
                name.as_str(),
                "snapshots" | "stale-dumps" | "would-skip-dumps"
            )
        {
            for file in fs::read_dir(&path)? {
                let file = file?;
                if file.file_type()?.is_file()
                    && generated_dump(&name, &file.file_name().to_string_lossy())
                {
                    remove_known(&file.path())?;
                }
            }
            remove_empty(&path)?;
        }
    }
    remove_empty(&dir.join("send-inflight"))?;
    remove_empty(dir)
}

fn uninstall(l: Language) -> Result<(), &'static str> {
    let unknown = l.t("Cannot verify the installed programs or service. Keep the installation and review its files.",
        "설치 파일 또는 서비스를 확인할 수 없습니다. 설치 경로와 파일을 확인하세요.");
    let relay = installed().map_err(|_| unknown)?;
    let state = state::default_state_dir();
    let profile = config::config_dir();
    let bin = profile.join("bin");
    let agent = plist();
    let expected = crate::launch_agent(views::service_id(), &relay, &state);
    let owned = || {
        open_regular(&agent)
            .and_then(io::read_to_string)
            .is_ok_and(|s| s == expected)
    };
    let unsafe_state = || {
        let inflight = state.join("send-inflight");
        state.is_symlink()
            || !absent(&state.join(room_rename::JOURNAL))
            || !absent(&state.join("photo-pending.json"))
            || (!absent(&inflight)
                && (inflight.is_symlink()
                    || fs::read_dir(inflight).map_or(true, |mut files| files.next().is_some())))
    };
    let blocked = l.t(
        "Resolve pending renames or uncertain sends before removal. Check the state directory.",
        "상태 폴더를 확인하고 대기 중인 방 이름 변경과 전송 결과 미확인 건을 먼저 처리하세요.",
    );
    if unsafe_state() {
        return Err(blocked);
    }
    if !absent(&agent) && !owned() {
        return Err(unknown);
    }
    if !l.confirm("Stop and remove the login service, programs, settings, UI token and local state? Collected files and downloads stay. Type yes to confirm.",
        "로그인 서비스, 프로그램, 설정, UI 토큰과 로컬 상태를 제거할까요? 수집 파일과 다운로드는 보존합니다. 동의하면 예를 입력하세요.") {
        output::line(l.t("Cancelled.", "취소했습니다."));
        return Ok(());
    }
    if !absent(&agent) && (!owned() || !service::unload_for_removal(&agent, &relay)) {
        return Err(l.t(
            "Cannot verify a stopped login service. No files removed.",
            "로그인 서비스 중지를 확인할 수 없어 파일을 제거하지 않았습니다.",
        ));
    }
    let _lock = installation_lock().ok().flatten().ok_or(l.t(
        "Stop the foreground relay and retry.",
        "먼저 실행 중인 릴레이를 중지하세요.",
    ))?;
    installed().map_err(|_| unknown)?;
    if unsafe_state() {
        return Err(blocked);
    }
    let remove = || -> io::Result<()> {
        if owned() {
            remove_known(&agent)?;
        }
        remove_state(&state)?;
        remove_known(&profile.join("ui.token"))?;
        remove_known(&config::config_path())?;
        let link = config::home_dir().join(".local/bin/akakao");
        // The installer writes the literal HOME path, which may itself
        // include a symlink. Only remove that exact link.
        let installed_path = bin.join(views::TOOL);
        if fs::read_link(&link).is_ok_and(|target| target == installed_path) {
            fs::remove_file(link)?;
        }
        remove_known(&bin.join(DRIVER_NAME))?;
        remove_known(&installed_path)?;
        remove_known(&receipt())?;
        remove_empty(&bin)?;
        remove_empty(&profile)
    };
    remove().map_err(|_| {
        l.t(
            "Removal incomplete. Check permissions and remaining profile files.",
            "제거를 완료하지 못했습니다. 프로필에 남은 파일과 권한을 확인하세요.",
        )
    })?;
    output::line(l.t(
        "Removed. Collected files, downloads and unrelated files were kept.",
        "제거했습니다. 수집 파일과 다운로드, 다른 파일은 유지했습니다.",
    ));
    Ok(())
}
