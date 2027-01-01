//! Isolated registration API fixture, without a poller or send queue.
//! ROOT must be a new directory. Native mode requires the production relay paused.
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use agent_kakao_relay::config::{Config, Priority};
use agent_kakao_relay::{files, kakao, rooms, state, ui};
use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};

async fn scope(
    State(allowed): State<String>,
    request: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Response {
    if request.method() != Method::GET {
        let path = request.uri().path().to_string();
        if path != "/api/rooms/add" && path != "/api/rooms/save" {
            return StatusCode::FORBIDDEN.into_response();
        }
        if path == "/api/rooms/add" {
            let (parts, body) = request.into_parts();
            let Ok(bytes) = axum::body::to_bytes(body, 4096).await else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            if body["name"].as_str().map(|name| rooms::nfc(name.trim())) != Some(allowed) {
                return StatusCode::FORBIDDEN.into_response();
            }
            return next
                .run(axum::http::Request::from_parts(parts, bytes.into()))
                .await;
        }
    }
    next.run(request).await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 4 || !matches!(args[3].as_str(), "native" | "stored") {
        return Err("usage: registration_fixture ROOT PORT EXACT_NAME native|stored".into());
    }
    let root = PathBuf::from(&args[0]);
    let port: u16 = args[1].parse()?;
    let name = rooms::nfc(args[2].trim());
    if name.is_empty() || name.chars().count() > 200 {
        return Err("an exact chat name is required".into());
    }
    let native = args[3] == "native";
    if native {
        let production = state::default_state_dir();
        if !state::is_paused(&production) || files::FileRing::load(&production).has_awaiting() {
            return Err(
                "pause the production relay and resolve protected Save confirmations first".into(),
            );
        }
    }
    std::fs::create_dir(&root)?;
    let state_dir = root.join("state");
    std::fs::create_dir(&state_dir)?;
    let mut config = Config {
        sync_root: root.join("bus").display().to_string(),
        ..Config::default()
    };
    config.ui.bind = format!("127.0.0.1:{port}");
    config.send.enabled = false;
    config.files.enabled = false;
    config.kakao.self_chat = Some(name.clone());
    if !native {
        config.chats.push(agent_kakao_relay::config::ChatConfig {
            name: name.clone(),
            enabled: true,
            priority: Priority::Medium,
            send_allowed: false,
            files_allowed: false,
            photos_allowed: false,
            export_allowed: false,
            kind: None,
        });
        let file = rooms::rooms_file(
            vec![rooms::RoomEntry {
                name: name.clone(),
                chat_id: None,
                last_message: None,
                slug: rooms::slug_for(&name, &Default::default()),
                managed: true,
                send_allowed: false,
                priority: "medium".into(),
                last_activity: None,
                scan_row: None,
                ambiguous: false,
                kind: None,
                candidate_kinds: Vec::new(),
            }],
            0,
            0,
        );
        rooms::write_rooms_file(&config.sync_root(), &file)?;
    }
    let config_path = root.join("config.yaml");
    config.save(&config_path)?;
    let mut runtime = state::RuntimeInfo {
        started_at: Some(config.now_string()),
        ..Default::default()
    };
    if native {
        let driver = files::driver_path().ok_or("native driver not installed")?;
        let probe = kakao::kakao_probe(Some(kakao::driver_status(
            &driver,
            &state_dir.join("snapshots"),
        )));
        if probe.ready != Some(true) {
            return Err("KakaoTalk must report ready for the native fixture".into());
        }
        runtime.kakao_ready = probe.ready;
        runtime.kakao_detail = Some(probe.detail);
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    let app = ui::router(
        Arc::new(ui::AppState {
            config_path,
            config: RwLock::new(config),
            runtime: Arc::new(RwLock::new(runtime)),
            state_dir,
            room_operation: RwLock::new(None),
        }),
        listener.local_addr()?,
    )?
    .layer(middleware::from_fn_with_state(name, scope));
    println!("isolated registration fixture listening on 127.0.0.1:{port}; no poller or sends");
    axum::serve(listener, app).await?;
    Ok(())
}
