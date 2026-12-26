//! The daemon owns room writes and the native workflow lock. Do not retry
//! an uncertain POST or fall back to a separate local config write.
use crate::{config_error, config_path, output, Config, ExitCode};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

#[derive(Debug)]
struct Problem {
    message: String,
    next: &'static str,
}

impl From<&str> for Problem {
    fn from(message: &str) -> Self {
        Self {
            message: message.into(),
            next: "Check the running relay and review the room list before retrying",
        }
    }
}

fn refused(value: &Value) -> Problem {
    let mut message = value["message"]
        .as_str()
        .unwrap_or("Relay refused the request. Check the UI token and daemon version")
        .to_string();
    if let Some(detail) = value["detail"].as_str().filter(|s| !s.is_empty()) {
        message.push_str(&format!(" ({detail})"));
    }
    let next = if value["action"] == "restart_relay" {
        if value["committed"] == true {
            message.push_str(" The rename is committed. Do not resubmit it.");
        }
        "Restore storage access and restart the relay to finish the rename"
    } else if value["committed"] == true || value["commit_outcome"] == "unknown" {
        "Reload the room list and check the saved settings before making another change"
    } else {
        match value["action"].as_str() {
            Some("wait_for_active_operation") => "Wait for the active operation to finish before retrying",
            Some("finish_file_confirmation_then_retry") => "Answer the file save dialog in KakaoTalk, then retry",
            Some("review_and_repair_registry") => "Review and repair the room registry in the web UI room list before retrying",
            Some("scan_room_list_then_retry") => "Scan the room list once in the web UI and retry the rename. If the slug is invalid or still shared, check rooms/rooms.json and renamed_slugs in config.yaml",
            Some("install_driver") => "Install agent-kakao-driver or redeploy the relay before retrying",
            Some("review_kakao_and_permissions") if value["code"] == "driver_unavailable" => "Install agent-kakao-driver or redeploy the relay before retrying",
            Some("review_kakao_and_permissions") => "Check KakaoTalk and the relay's Accessibility and Automation permissions before retrying",
            Some("review_exact_name_kind_and_kakao") if value["code"] == "permission_or_accessibility" => "Check Accessibility and Automation permissions before retrying",
            _ => "Review the room settings and the reported cause in the relay",
        }
    };
    Problem { message, next }
}

fn transport(error: impl std::fmt::Display, writing: bool) -> Problem {
    if writing {
        Problem {message:format!("Room change outcome unknown ({error}). The relay may still be processing the request."), next:"Wait for the operation to finish and check the room list before retrying"}
    } else {
        Problem {
            message: format!("Cannot read rooms ({error})"),
            next: "Check the local relay and UI address",
        }
    }
}

fn connect(bind: &str) -> Result<(TcpStream, SocketAddr), Problem> {
    let problem = |reason: &str| {
        Problem {
        message: format!("Cannot use ui.bind {bind:?} for room commands ({reason})"),
        next: "Set ui.bind to a loopback address in config.yaml and restart the relay, or use the room list in the web UI",
    }
    };
    // Resolve once, then connect only to a checked socket address. Never
    // send an authorization header to an external address or retry a POST.
    let addresses = bind
        .to_socket_addrs()
        .map_err(|e| problem(&e.to_string()))?;
    let mut last_error = None;
    for addr in addresses.filter(|addr| addr.ip().is_loopback()) {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(stream) => return Ok((stream, addr)),
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(Problem {
            message: format!("Cannot reach the local relay at ui.bind {bind:?} ({error})"),
            next: "Check that the relay is running at ui.bind in config.yaml, or use the room list in the web UI",
        }),
        None => Err(problem("no loopback address")),
    }
}

fn token_error() -> Problem {
    Problem {
        message: "Invalid or rejected ui.token".into(),
        next:
            "Check ui.token in config.yaml against the running relay and remove control characters",
    }
}

fn request(config: &Config, suffix: &str, payload: Option<Value>) -> Result<Value, Problem> {
    let token = config.ui.token.as_deref().unwrap_or_default();
    if token.chars().any(char::is_control) {
        return Err(token_error());
    }
    let (mut stream, addr) = connect(&config.ui.bind)?;
    // A scan, open, read and stale retry can take several minutes.
    let timeout = Some(Duration::from_secs(600));
    stream
        .set_read_timeout(timeout)
        .map_err(|e| transport(e, false))?;
    stream
        .set_write_timeout(timeout)
        .map_err(|e| transport(e, false))?;
    let writing = payload.is_some();
    let method = if writing { "POST" } else { "GET" };
    let body = payload.map(|data| data.to_string()).unwrap_or_default();
    let request=format!("{method} /api/rooms{suffix} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len());
    stream
        .write_all(request.as_bytes())
        .map_err(|e| transport(e, writing))?;
    let mut response = String::new();
    stream
        .take(16 * 1024 * 1024)
        .read_to_string(&mut response)
        .map_err(|e| transport(e, writing))?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| transport("incomplete relay response", writing))?;
    let value = serde_json::from_str::<Value>(body).unwrap_or_default();
    match headers.split_whitespace().nth(1) {
        Some("200") => (),
        Some("401") => return Err(token_error()),
        _ => return Err(refused(&value)),
    }
    if !value["rooms"].is_array() {
        return Err(transport("cannot verify saved rooms", writing));
    }
    Ok(value)
}

fn change(config: &Config, action: &str, name: &str, new: Option<&str>) -> Result<(), Problem> {
    let name = agent_kakao_relay::rooms::nfc(name.trim());
    if action == "add" {
        let result = request(config, "/add", Some(json!({"name":name})))?;
        if result["registration"]["status"] == "already_registered" {
            let disabled = result["rooms"].as_array().unwrap().iter().any(|r| {
                r["configured"] == true
                    && r["managed"] == false
                    && r["name"]
                        .as_str()
                        .is_some_and(|s| agent_kakao_relay::rooms::nfc(s) == name)
            });
            if disabled {
                output::line("Room already registered. Collection is off. Search for the room in the web UI, enable management and save the settings to resume collection.");
            } else {
                output::line("Room already registered. Existing settings retained.");
            }
        } else {
            output::line("Room registered.");
        }
        return Ok(());
    }
    let current = request(config, "", None)?;
    let room = current["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["configured"] == true
                && r["name"]
                    .as_str()
                    .is_some_and(|s| agent_kakao_relay::rooms::nfc(s) == name)
        })
        .ok_or("Unknown registered room")?;
    let revision = &current["revision"];
    if let Some(new) = new {
        request(
            config,
            "/rename",
            Some(json!({"old":name,"new":new,"revision":revision})),
        )?;
        output::line("Room renamed. Collection history retained.");
    } else {
        request(
            config,
            "/save",
            Some(
                json!({"revision":revision,"rooms":[{"name":name,"managed":false,"send_allowed":room["send_allowed"]}]}),
            ),
        )?;
        output::line("Collection disabled. History retained.");
    }
    Ok(())
}

pub fn run(args: &[String]) -> ExitCode {
    let (action, name, new) = match args {
        [op, name] if matches!(op.as_str(), "add" | "disable") => (op, name, None),
        [op, old, new] if op == "rename" => (op, old, Some(new.as_str())),
        _ => {
            return output::usage(
                Some("rooms"),
                "expected add TITLE, disable TITLE or rename OLD NEW",
            )
        }
    };
    let config = match Config::load(&config_path()) {
        Ok(config) => config,
        Err(error) => return config_error(&error),
    };
    match change(&config, action, name, new) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            output::diagnostic("change room", &error.message, Some(error.next));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_bind_refusal_identifies_setting_and_alternative() {
        let mut config = Config::default();
        config.ui.bind = "192.0.2.1:8787".into();
        let error = request(&config, "", None).unwrap_err();
        assert!(error.message.contains("ui.bind") && error.message.contains(&config.ui.bind));
        assert!(error.next.contains("config.yaml") && error.next.contains("room list"));
    }

    #[test]
    fn localhost_uses_loopback_and_token_errors_never_echo_the_secret() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = format!("localhost:{}", listener.local_addr().unwrap().port());
        let (_, address) = connect(&bind).unwrap();
        assert_eq!(address, listener.local_addr().unwrap());
        let mut config = Config::default();
        config.ui.token = Some("private\nvalue".into());
        let error = request(&config, "", None).unwrap_err();
        assert!(error.next.contains("ui.token") && !error.message.contains("private"));
    }

    #[test]
    fn committed_rename_includes_the_server_message_detail_and_restart_step() {
        let error = refused(
            &json!({"message":"Collection stopped","detail":"Disk full","action":"restart_relay","committed":true}),
        );
        assert!(
            error.message.contains("Collection stopped") && error.message.contains("Disk full")
        );
        assert!(error.message.contains("committed") && error.next.contains("restart"));
        let timeout = transport("timeout", true);
        assert!(
            timeout.message.contains("outcome unknown")
                && timeout.next.contains("check the room list")
        );
    }

    #[test]
    fn busy_refusal_next_step() {
        let problem = refused(&json!({"action":"wait_for_active_operation","message":"Refused"}));
        assert!(problem.next.contains("Wait for the active operation"));
    }

    #[test]
    fn file_confirmation_refusal_next_step() {
        let problem =
            refused(&json!({"action":"finish_file_confirmation_then_retry","message":"Refused"}));
        assert!(problem.next.contains("file save dialog"));
    }

    #[test]
    fn registry_refusal_next_step() {
        let problem = refused(&json!({"action":"review_and_repair_registry","message":"Refused"}));
        assert!(problem.next.contains("repair the room registry"));
    }

    #[test]
    fn rename_slug_refusal_suggests_one_scan_before_retrying() {
        let problem = refused(&json!({
            "action": "scan_room_list_then_retry",
            "code": "rename_refused",
            "message": "Room rename refused",
            "detail": "Invalid or shared source slug"
        }));
        assert!(problem.message.contains("Invalid or shared source slug"));
        assert!(problem.next.contains("Scan the room list"));
        assert!(problem.next.contains("retry"));
        assert!(problem.next.contains("invalid or still shared"));
        assert!(!problem.next.contains("repair the room registry"));
    }

    #[test]
    fn permissions_refusal_next_step() {
        let problem =
            refused(&json!({"action":"review_kakao_and_permissions","message":"Refused"}));
        assert!(problem.next.contains("Accessibility"));
    }

    #[test]
    fn missing_driver_requires_installation_for_registration_and_rename() {
        for (action, code) in [
            ("review_kakao_and_permissions", "driver_unavailable"),
            ("install_driver", "rename_refused"),
        ] {
            let problem = refused(&json!({"action":action, "code":code, "message":"Refused"}));
            assert!(problem.next.contains("Install agent-kakao-driver"));
        }
    }

    #[test]
    fn permission_code_refines_the_general_validation_action() {
        let problem = refused(&json!({
            "action":"review_exact_name_kind_and_kakao",
            "code":"permission_or_accessibility",
            "message":"Exact room validation was refused"
        }));
        assert!(problem.next.contains("Accessibility"));
    }

    #[test]
    fn unknown_refusal_next_step() {
        let problem = refused(&json!({"action":"future_action","message":"Refused"}));
        assert!(problem.next.contains("reported cause"));
    }
}
