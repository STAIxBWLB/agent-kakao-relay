//! Embedded local web UI (axum). Assets are compiled in via include_str! —
//! no frontend build step.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::config::{ChatConfig, Config, Priority, RoomKind};
use crate::kakao::KakaoClient;
use crate::state::{self, RuntimeInfo};
use sha2::{Digest, Sha256};

const INDEX_HTML: &str = include_str!("static/index.html");
const ROOM_STATE_JS: &str = include_str!("static/room-state.js");
const DASHBOARD_JS: &str = include_str!("static/dashboard.js");
const APP_JS: &str = include_str!("static/app.js");
const STYLE_CSS: &str = include_str!("static/style.css");

pub struct AppState {
    pub room_operation: RwLock<Option<RoomOperation>>,
    pub config_path: PathBuf,
    pub config: RwLock<Config>,
    pub runtime: Arc<RwLock<RuntimeInfo>>,
    pub state_dir: PathBuf,
}

pub fn router(app_state: Arc<AppState>, addr: std::net::SocketAddr) -> std::io::Result<Router> {
    if !addr.ip().is_loopback() {
        return Err(std::io::Error::other("UI requires loopback"));
    }
    let profile = app_state
        .config_path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing profile"))?;
    let token = app_state
        .config
        .read()
        .unwrap()
        .ui
        .load_or_create_token(profile)?;
    let mut bearer = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| std::io::Error::other("invalid UI credential"))?;
    bearer.set_sensitive(true);
    let api = Router::new()
        .route("/api/status", get(api_status))
        .route("/api/files", get(api_files))
        .route("/api/pause", post(api_pause))
        .route("/api/resume", post(api_resume))
        .route("/api/rooms", get(api_rooms))
        .route("/api/rooms/rename", post(api_rooms_rename))
        .route("/api/rooms/add", post(api_rooms_add))
        .route("/api/rooms/scan", post(api_rooms_scan))
        .route("/api/rooms/save", post(api_rooms_save))
        .route("/api/collect", post(api_collect))
        .route("/api/send-test", post(api_send_test))
        .route("/api/outbox", get(api_outbox))
        .layer(middleware::from_fn_with_state(bearer, bearer_auth));

    Ok(Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_js))
        .route("/room-state.js", get(serve_room_state))
        .route("/dashboard.js", get(serve_dashboard))
        .route("/style.css", get(serve_css))
        .merge(api)
        .layer(middleware::from_fn_with_state(addr, local_request))
        .with_state(app_state))
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn serve_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
}

async fn serve_room_state() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        ROOM_STATE_JS,
    )
}

async fn serve_dashboard() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        DASHBOARD_JS,
    )
}

async fn serve_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

// ---------------------------------------------------------------------------
// Auth

fn single_header(headers: &HeaderMap, name: header::HeaderName) -> Option<&HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

// Apply to the static shell too. Compare the entire authority, including
// the actual port, without resolving request-supplied names.
async fn local_request(
    State(addr): State<std::net::SocketAddr>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers = request.headers();
    let host = single_header(headers, header::HOST)
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;
    let local = crate::config::http_authority(addr);
    let localhost = if addr.port() == 80 {
        "localhost".into()
    } else {
        format!("localhost:{}", addr.port())
    };
    if (host != local && host != localhost)
        || request
            .uri()
            .authority()
            .is_some_and(|a| a.as_str() != host)
        || request.uri().scheme_str().is_some_and(|s| s != "http")
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if headers.contains_key(header::ORIGIN)
        || !matches!(*request.method(), Method::GET | Method::HEAD)
    {
        let origin = single_header(headers, header::ORIGIN).ok_or(StatusCode::FORBIDDEN)?;
        if origin.as_bytes() != format!("http://{host}").as_bytes() {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'self'; base-uri 'none'; connect-src 'self'"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// Check the length first, then visit every byte. Accumulate differences
// with OR so that two equal bit flips cannot cancel each other out.
fn bearer_matches(received: &[u8], expected: &[u8]) -> bool {
    if received.len() != expected.len() {
        return false;
    }
    let difference = received
        .iter()
        .zip(expected)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b));
    std::hint::black_box(difference) == 0
}

async fn bearer_auth(
    State(expected): State<HeaderValue>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let received =
        single_header(request.headers(), header::AUTHORIZATION).ok_or(StatusCode::UNAUTHORIZED)?;
    if !bearer_matches(received.as_bytes(), expected.as_bytes()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
}

// ---------------------------------------------------------------------------
// Dashboard

async fn api_status(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let snapshot_state = state.clone();
    // Read config and its paired registry under the same publication lock.
    let (config, paused, room_blockers, room_resolved, nights, nights_error, photo_review) =
        tokio::task::spawn_blocking(move || {
            let _commit = ROOM_COMMIT
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let config = snapshot_state.config.read().unwrap().clone();
            let paused = state::is_paused(&snapshot_state.state_dir);
            let photo_review = crate::files::photo_review(&snapshot_state.state_dir);
            let (blockers, resolved) = blocker_views(&config, &snapshot_state.state_dir);
            let (mut nights, nights_error) =
                match crate::cycle_record::nights(&snapshot_state.state_dir) {
                    Ok(nights) => (nights, None),
                    Err(err) => (Vec::new(), Some(err)),
                };
            // A strip of 14, and one more for a night that is not over.
            nights.drain(..nights.len().saturating_sub(15));
            (
                config,
                paused,
                blockers,
                resolved,
                nights,
                nights_error,
                photo_review,
            )
        })
        .await
        .expect("status snapshot worker");
    let runtime = state.runtime.read().unwrap();
    let sync_root = config.sync_root();
    let zone = config.time_zone();
    let mut status = serde_json::json!({
        "rename_pending": crate::room_rename::pending(&state.state_dir),
        "room_operation": state.room_operation.read().unwrap().clone(),
        "paused": paused,
        "poll_interval_seconds": config.poll_interval_seconds,
        "schedule": {
            "mode": runtime.schedule_mode.as_deref().unwrap_or(config.schedule_mode()),
            "time": runtime.schedule_time.as_deref().or_else(|| config.schedule.as_ref().map(|s| s.time.as_str())),
            "timezone": runtime.schedule_timezone.as_deref().or_else(|| zone.iana_name()),
            "next_run_at": runtime.next_run_at,
            "last_claimed_kst_date": runtime.last_claimed_kst_date,
            "due": runtime.schedule_due,
            "heartbeat_interval_seconds": 60,
            "interval_seconds": runtime.schedule_interval_seconds,
            "running": runtime.cycle_in_progress,
        },
        "heartbeat_interval_seconds": 60,
        "interval_seconds": 60,
        "legacy_interval_seconds": runtime.schedule_interval_seconds,
        "read_limit": config.read_limit,
        "send_enabled": config.send.enabled,
        "self_chat": config.kakao.self_chat,
        "sync_root": sync_root.display().to_string(),
        "sync_root_writable": runtime.sync_root_writable,
        "kakao": {
            "ready": runtime.kakao_ready,
            "detail": runtime.kakao_detail,
            "driver": runtime.kakao_driver,
            "block": runtime.kakao_block(photo_review),
        },
        "started_at": runtime.started_at,
        "last_cycle_started": runtime.last_cycle_started,
        "last_cycle_finished": runtime.last_cycle_finished,
        "next_poll_at": runtime.next_poll_at,
        "next_run_at": runtime.next_run_at,
        "cycle_kind": runtime.cycle_kind,
        "manual_pending": runtime.pending_manual.is_some(),
        "room_counts": runtime.room_counts,
        "room_blockers": room_blockers,
        "room_resolved": room_resolved,
        "files_captured_last_cycle": runtime.files_captured_last_cycle,
        "truncated_last_cycle": runtime.truncated_last_cycle,
        "last_cycle_summary": runtime.last_cycle_summary,
        // Kept out of the heartbeat's copy of the summary.
        "last_cycle_new_messages": runtime.last_cycle_summary.as_ref().map(|s| s.new_messages),
        "last_cycle_files": runtime.last_cycle_summary.as_ref().map(|s| s.files_captured),
        "nights": nights,
        // Why `nights` is empty although nights may have been recorded.
        "nights_error": nights_error,
        "files_pass_ms_last_cycle": runtime.files_pass_ms_last_cycle,
        "open_scan_ms_last_cycle": runtime.open_scan_ms_last_cycle,
        "stale_retries_last_cycle": runtime.stale_retries_last_cycle,
        "read_wait_ms_last_cycle": runtime.read_wait_ms_last_cycle,
        "read_not_ready_last_cycle": runtime.read_not_ready_last_cycle,
        "files_dialog_refusals_last_cycle": runtime.files_dialog_refusals_last_cycle,
        "files_confirmed_last_cycle": runtime.files_confirmed_last_cycle,
        "files_awaiting_confirmation": runtime.files_awaiting_confirmation,
        "last_error": runtime.last_error,
        "errors": runtime.errors.iter().collect::<Vec<_>>(),
    });
    // Keep the main json! object below the macro recursion limit.
    status["manual_active"] = serde_json::json!(runtime.manual_active);
    status["last_manual"] = serde_json::json!(runtime.last_manual);
    Json(status)
}

/// The Files panel: the newest captures and what has not arrived.
async fn api_files(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    const ROWS: usize = 50;
    let sync_root = state.config.read().unwrap().sync_root();
    let state_dir = state.state_dir.clone();
    tokio::task::spawn_blocking(move || crate::files::recent_files(&sync_root, &state_dir, ROWS))
        .await
        .expect("files worker")
        .map(|files| Json(serde_json::json!({ "files": files })))
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err))
}

/// The rooms blocked now and the blocks a read without error cleared lately,
/// from `rooms-failing.json` as the heartbeat reads it (a restart
/// shows them at once), each with its room name and, for a blocker, the
/// operator's step.
fn blocker_views(config: &Config, state_dir: &Path) -> (serde_json::Value, serde_json::Value) {
    let failing = state::RoomsFailing::load(state_dir);
    let chats: HashMap<String, String> = crate::poller::build_slug_map(config, &config.sync_root())
        .unwrap_or_default() // Status remains available without guessing room names.
        .into_iter()
        .map(|(chat, slug)| (slug, chat))
        .collect();
    let managed: HashSet<&str> = config
        .managed_chats()
        .iter()
        .map(|chat| chat.name.as_str())
        .collect();
    let blockers: Vec<_> = failing
        .rooms
        .iter()
        .filter_map(|(slug, room)| {
            let blocker = room.blocker.as_ref()?;
            let on = chats
                .get(slug)
                .is_some_and(|chat| managed.contains(chat.as_str()));
            Some(serde_json::json!({
                "slug": slug,
                "chat": chats.get(slug),
                "cause": blocker.cause,
                "detail": blocker.detail,
                "first_seen": blocker.first_seen,
                "last_seen": blocker.last_seen,
                "count": room.count,
                "nights": room.nights,
                "managed": on,
                // Turned off, it is no longer the operator's problem; the
                // entry itself goes at the next cycle.
                "escalated": room.escalated_at.is_some() && on,
                "escalated_at": room.escalated_at,
                "step": blocker.cause.step(),
            }))
        })
        .collect();
    let resolved: Vec<_> = failing
        .resolved
        .iter()
        .map(|(slug, resolved)| {
            serde_json::json!({
                "slug": slug,
                "chat": chats.get(slug),
                "cause": resolved.cause,
                "blocked_since": resolved.blocked_since,
                "resolved_at": resolved.resolved_at,
                "read": resolved.read,
            })
        })
        .collect();
    (blockers.into(), resolved.into())
}

async fn api_pause(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    state::set_paused(&state.state_dir, true).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    state::log_line(&state.state_dir, "paused via UI");
    Ok(Json(serde_json::json!({"paused": true})))
}

async fn api_resume(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    state::set_paused(&state.state_dir, false).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    state::log_line(&state.state_dir, "resumed via UI");
    Ok(Json(serde_json::json!({"paused": false})))
}

// ---------------------------------------------------------------------------
// Rooms

#[derive(Debug, Clone, Serialize)]
struct RoomView {
    name: String,
    chat_id: Option<String>,
    slug: String,
    managed: bool,
    send_allowed: bool,
    files_allowed: bool,
    priority: String,
    configured: bool,
    discovered: bool,
    last_error: Option<String>,
    last_activity: Option<String>,
    scan_row: Option<u32>,
    kind: Option<RoomKind>,
    candidate_kinds: Vec<RoomKind>,
    ambiguous: bool,
}

fn room_views(
    config: &Config,
    file: Option<&crate::rooms::RoomsFile>,
    runtime: &RuntimeInfo,
) -> Vec<RoomView> {
    let discovered = file.map(|file| file.rooms.as_slice()).unwrap_or_default();
    let mut taken: HashSet<_> = config.renamed_slugs.values().cloned().collect();
    let mut views = Vec::new();

    for chat in &config.chats {
        let scanned = discovered
            .iter()
            .find(|room| crate::rooms::nfc(&room.name) == crate::rooms::nfc(&chat.name));
        let slug = config
            .renamed_slugs
            .get(&chat.name)
            .cloned()
            .or_else(|| scanned.map(|room| room.slug.clone()))
            .unwrap_or_else(|| crate::rooms::slug_for(&chat.name, &taken));
        taken.insert(slug.clone());
        views.push(RoomView {
            name: chat.name.clone(),
            chat_id: scanned.and_then(|room| room.chat_id.clone()),
            slug,
            managed: chat.enabled,
            send_allowed: chat.send_allowed,
            files_allowed: chat.files_allowed,
            priority: chat.priority.as_str().to_string(),
            configured: true,
            // A configured room carried over from a previous scan has no scan_row;
            // only a room the last scan actually named counts as discovered.
            discovered: scanned.is_some_and(|room| room.scan_row.is_some()),
            last_error: runtime
                .room_counts
                .iter()
                .find(|count| count.chat == chat.name)
                .and_then(|count| count.error.clone()),
            last_activity: scanned.and_then(|room| room.last_activity.clone()),
            scan_row: scanned.and_then(|room| room.scan_row),
            kind: chat.kind.or_else(|| scanned.and_then(|room| room.kind)),
            candidate_kinds: scanned
                .map(|room| room.candidate_kinds.clone())
                .unwrap_or_default(),
            ambiguous: scanned.is_some_and(|room| room.ambiguous),
        });
    }

    for room in discovered {
        if crate::rooms::config_chat(config, &room.name).is_some() {
            continue;
        }
        let slug = if taken.contains(&room.slug) {
            crate::rooms::slug_for(&room.name, &taken)
        } else {
            room.slug.clone()
        };
        taken.insert(slug.clone());
        views.push(RoomView {
            name: room.name.clone(),
            chat_id: room.chat_id.clone(),
            slug,
            managed: false,
            send_allowed: false,
            files_allowed: false,
            priority: "medium".to_string(),
            configured: false,
            discovered: true,
            last_error: None,
            last_activity: room.last_activity.clone(),
            scan_row: room.scan_row,
            kind: room.kind,
            candidate_kinds: room.candidate_kinds.clone(),
            ambiguous: room.ambiguous,
        });
    }
    views
}

fn registry_consistent(config: &Config, file: Option<&crate::rooms::RoomsFile>) -> bool {
    config.chats.iter().all(|chat| {
        let Some(file) = file else {
            return false;
        };
        let matches: Vec<_> = file
            .rooms
            .iter()
            .filter(|room| crate::rooms::nfc(&room.name) == crate::rooms::nfc(&chat.name))
            .collect();
        let [room] = matches.as_slice() else {
            return false;
        };
        room.managed == chat.enabled
            && room.send_allowed == (chat.send_allowed && !room.ambiguous)
            && room.priority == chat.priority.as_str()
            && chat.kind.is_none_or(|kind| room.kind == Some(kind))
    })
}

fn rooms_response(
    config: &Config,
    file: Option<&crate::rooms::RoomsFile>,
    runtime: &RuntimeInfo,
) -> serde_json::Value {
    serde_json::json!({
        "revision": rooms_revision(config),
        "files_enabled": config.files.enabled,
        "files_download_dir_configured": config.files_download_dir().is_some(),
        "registry_consistent": registry_consistent(config, file),
        "updated_at": file.map(|file| file.updated_at.as_str()),
        "unnamed_rows": file.map(|file| file.unnamed_rows).unwrap_or(0),
        "scan_passes": file.map(|file| file.scan_passes).unwrap_or(0),
        "rooms": room_views(config, file, runtime),
    })
}

async fn api_rooms(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, RoomError> {
    let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    let config = state.config.read().unwrap().clone();
    let file = crate::rooms::read_rooms_file(&config.sync_root()).map_err(|message| (
        StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"code":"registry_unavailable","message":message,"action":"review_and_repair_registry"}))
    ))?;
    let runtime = state.runtime.read().unwrap();
    Ok(Json(rooms_response(&config, file.as_ref(), &runtime)))
}

/// Refuse a UI-driven KakaoTalk scan while a collection cycle is running: the
/// scan's window guard can close the chat window the poller is mid file-pass
/// on. Call this before any `spawn_blocking` that drives the UI. This is a
/// cheap one-time read, not the reservation itself — see `reserve_workflow`.
fn refuse_while_collecting(state: &AppState) -> Result<(), (StatusCode, String)> {
    if state.runtime.read().unwrap().cycle_in_progress {
        return Err((
            StatusCode::CONFLICT,
            "collection cycle in progress; try again after it finishes".to_string(),
        ));
    }
    Ok(())
}

/// Reserve the KakaoTalk UI for the duration of one workflow. Call this as
/// the first statement inside the `spawn_blocking` closure that drives the
/// driver,
/// so the reservation is held for the whole blocking operation and released
/// when the closure returns. Unlike `refuse_while_collecting` (a one-time
/// pre-check that a cycle could start right after), this actually blocks a
/// concurrent poller cycle from starting mid-operation: `try_lock` refuses
/// instead of waiting, since a poller cycle can run for minutes.
fn reserve_workflow() -> Result<std::sync::MutexGuard<'static, ()>, (StatusCode, String)> {
    match crate::kakao::WORKFLOW.try_lock() {
        Ok(guard) => Ok(guard),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => Err((
            StatusCode::CONFLICT,
            "collection cycle in progress; try again after it finishes".to_string(),
        )),
    }
}

// Serializes paired-store reads and UI commits. Native workflows reserve WORKFLOW
// before taking this lock; never wait for native input while holding ROOM_COMMIT.
static ROOM_COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
static OP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
pub struct RoomOperation {
    id: String,
    kind: &'static str,
    room: Option<String>,
    stage: &'static str,
    started_at: String,
}

type RoomError = (StatusCode, Json<serde_json::Value>);

fn room_error(
    status: StatusCode,
    code: &str,
    message: &str,
    action: &str,
    operation: &RoomOperation,
    committed: bool,
    detail: Option<String>,
) -> RoomError {
    (
        status,
        Json(
            serde_json::json!({"code":code,"message":message,"action":action,
        "stage":operation.stage,"operation_id":operation.id,"committed":committed,
        "detail":detail}),
        ),
    )
}

fn refuse_pending_photo(state: &AppState, operation: &RoomOperation) -> Result<(), RoomError> {
    let Some(review) = crate::files::photo_review(&state.state_dir) else {
        return Ok(());
    };
    Err(room_error(
        StatusCode::CONFLICT,
        "photo_review_required",
        review,
        "review_photo_pending",
        operation,
        false,
        None,
    ))
}

impl AppState {
    // The journal can also appear in another process. Check immediately
    // before each entry into native automation, even with WORKFLOW held.
    fn check_photo_input(&self) -> Result<(), String> {
        crate::files::photo_review(&self.state_dir).map_or(Ok(()), |review| Err(review.into()))
    }

    fn ui_client(&self, config: &Config) -> Result<KakaoClient, String> {
        #[cfg(test)]
        self.assert_native_allowed();
        self.check_photo_input()?;
        KakaoClient::resolve(config).map_err(|err| err.to_string())
    }

    // An attempted call fails the synthetic workflow instead of falling
    // through to a desktop dependency. A worker panic yields "interrupted",
    // which the tests distinguish from a photo review refusal.
    #[cfg(test)]
    fn assert_native_allowed(&self) {
        assert!(!self.state_dir.join("forbid-native-input").exists());
    }

    fn ensure_chats_tab(&self, client: &KakaoClient, close_strays: bool) -> Result<bool, String> {
        self.ensure_chats_tab_with(client, close_strays, &crate::kakao_window::OsaScript)
    }

    fn ensure_chats_tab_with(
        &self,
        client: &KakaoClient,
        close_strays: bool,
        runner: &dyn crate::kakao_window::ScriptRunner,
    ) -> Result<bool, String> {
        #[cfg(test)]
        self.assert_native_allowed();
        self.check_photo_input()?;
        crate::native::check_export_ui(client.driver(), &self.state_dir)?;
        crate::kakao_window::ensure_chats_tab(client, runner, close_strays)
    }
}

struct RoomWorkflow {
    state: Arc<AppState>,
    operation: RoomOperation,
    _workflow: std::sync::MutexGuard<'static, ()>,
    result: &'static str,
}

impl RoomWorkflow {
    fn start(
        state: Arc<AppState>,
        kind: &'static str,
        room: Option<String>,
    ) -> Result<Self, RoomError> {
        let operation = RoomOperation {
            id: format!(
                "room-{}-{}",
                std::process::id(),
                OP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            kind,
            room,
            stage: "prepare",
            started_at: state.config.read().unwrap().now_string(),
        };
        let busy = || {
            let owner = state.room_operation.read().unwrap().clone();
            let runtime = state.runtime.read().unwrap();
            let message = if owner.is_some() {
                "another room operation is in progress"
            } else if runtime.cycle_in_progress || runtime.pending_manual.is_some() {
                "collection cycle in progress or queued"
            } else {
                "automation is busy; its owner is unknown"
            };
            let (status, Json(mut body)) = room_error(
                StatusCode::CONFLICT,
                "automation_busy",
                message,
                "wait_for_active_operation",
                &operation,
                false,
                None,
            );
            body["owner"] =
                serde_json::json!(owner.as_ref().map(|operation| operation.kind).unwrap_or(
                    if runtime.cycle_in_progress || runtime.pending_manual.is_some() {
                        "collection"
                    } else {
                        "unknown"
                    }
                ));
            body["operation"] = serde_json::to_value(owner).unwrap();
            state::log_line(
                &state.state_dir,
                &format!(
                    "room_operation id={} kind={} stage=prepare result=automation_busy",
                    operation.id, operation.kind
                ),
            );
            (status, Json(body))
        };
        if kind != "save" {
            refuse_pending_photo(&state, &operation)?;
        }
        let collecting = {
            let runtime = state.runtime.read().unwrap();
            runtime.cycle_in_progress || runtime.pending_manual.is_some()
        };
        if collecting {
            return Err(busy());
        }
        let workflow = match crate::kakao::WORKFLOW.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(busy()),
        };
        if kind != "save" {
            refuse_pending_photo(&state, &operation)?;
        }
        // The journal may have appeared while acquiring WORKFLOW.
        if crate::room_rename::pending(&state.state_dir) {
            return Err(room_error(
                StatusCode::CONFLICT,
                "rename_pending",
                crate::room_rename::BLOCK,
                "restart_relay",
                &operation,
                true,
                None,
            ));
        }
        *state.room_operation.write().unwrap() = Some(operation.clone());
        state::log_line(
            &state.state_dir,
            &format!(
                "room_operation id={} kind={} stage=prepare result=started",
                operation.id, kind
            ),
        );
        Ok(Self {
            state,
            operation,
            _workflow: workflow,
            result: "interrupted",
        })
    }
    fn stage(&mut self, stage: &'static str) {
        self.operation.stage = stage;
        *self.state.room_operation.write().unwrap() = Some(self.operation.clone());
        state::log_line(
            &self.state.state_dir,
            &format!(
                "room_operation id={} kind={} stage={} result=running",
                self.operation.id, self.operation.kind, stage
            ),
        );
    }
    fn registry(&mut self, config: &Config) -> Result<Option<crate::rooms::RoomsFile>, RoomError> {
        crate::rooms::read_rooms_file(&config.sync_root()).map_err(|detail| {
            self.fail(
                "registry_unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
                "Room registry unavailable",
                "review_and_repair_registry",
                Some(detail),
            )
        })
    }

    fn fail(
        &mut self,
        code: &'static str,
        status: StatusCode,
        message: &str,
        action: &str,
        detail: Option<String>,
    ) -> RoomError {
        self.result = code;
        room_error(
            status,
            code,
            message,
            action,
            &self.operation,
            false,
            detail,
        )
    }
}
impl Drop for RoomWorkflow {
    fn drop(&mut self) {
        state::log_line(
            &self.state.state_dir,
            &format!(
                "room_operation id={} kind={} stage={} result={}",
                self.operation.id, self.operation.kind, self.operation.stage, self.result
            ),
        );
        *self.state.room_operation.write().unwrap() = None;
    }
}

fn rooms_revision(config: &Config) -> String {
    let mut settings: Vec<_> = config
        .chats
        .iter()
        .map(|chat| {
            (
                crate::rooms::nfc(&chat.name),
                chat.enabled,
                chat.send_allowed,
                chat.files_allowed,
                chat.priority.as_str(),
                chat.kind.map(RoomKind::as_str),
            )
        })
        .collect();
    settings.sort();
    let policy = (config.send.enabled, config.files.enabled);
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(policy, settings)).unwrap())
    )
}

async fn api_rooms_scan(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, RoomError> {
    let task_state = state.clone();
    tokio::task::spawn_blocking(move || {
        let mut operation = RoomWorkflow::start(task_state.clone(), "scan", None)?;
        let config = task_state.config.read().unwrap().clone();
        operation.registry(&config)?;
        operation.stage("scan");
        let scan = (|| {
            let client = task_state.ui_client(&config)?;
            task_state
                .ensure_chats_tab(&client, !crate::files::any_awaiting(&task_state.state_dir))?;
            client.chats_native()
        })()
        .map_err(|detail| {
            operation.fail(
                "scan_failed",
                StatusCode::BAD_GATEWAY,
                "Chat discovery failed",
                "review_kakao_and_permissions",
                Some(detail),
            )
        })?;
        operation.stage("persist");
        let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        let current = task_state.config.read().unwrap().clone();
        let file = crate::rooms::publish_joined(&current.sync_root(), &scan, &current).map_err(
            |detail| {
                operation.fail(
                    "persistence_failed",
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Discovery was not saved",
                    "review_storage_then_retry",
                    Some(detail),
                )
            },
        )?;
        operation.result = "saved";
        let runtime = task_state.runtime.read().unwrap();
        let mut response = rooms_response(&current, Some(&file), &runtime);
        response["operation_id"] = serde_json::json!(operation.operation.id);
        Ok(Json(response))
    })
    .await
    .map_err(|_| interrupted_error("scan"))?
}

fn interrupted_error(kind: &'static str) -> RoomError {
    let operation = RoomOperation {
        id: "unknown".into(),
        kind,
        room: None,
        stage: "prepare",
        started_at: state::now_local_string(),
    };
    let (status, Json(mut body)) = room_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "operation_interrupted",
        "Operation was interrupted; commit outcome is unknown",
        "reload_and_review_before_retry",
        &operation,
        false,
        None,
    );
    body["commit_outcome"] = serde_json::json!("unknown");
    (status, Json(body))
}

#[derive(Debug, Deserialize)]
struct AddRoomBody {
    name: String,
    priority: Option<String>,
    kind: Option<RoomKind>,
}

fn validate_exact_room(
    requested_name: &str,
    output: &crate::kakao::ReadOutput,
) -> Result<(), String> {
    if crate::rooms::nfc(&output.chat) != crate::rooms::nfc(requested_name) {
        return Err(format!(
            "exact room validation failed: requested {:?}, opened {:?}",
            requested_name, output.chat
        ));
    }
    Ok(())
}

/// Validate & Add's checks once KakaoTalk shows its chat list: the
/// chats scan must succeed and must not find the name ambiguous, and the
/// room must then open as exactly that name. The driver's `open` checks the
/// whole chat list, so a same-titled twin below the scanned rows is a
/// refusal and final; a name below the scanned rows is left to that check.
#[cfg(test)]
fn validate_new_room(
    client: &KakaoClient,
    config: &Config,
    name: &str,
) -> Result<crate::rooms::JoinedScan, String> {
    validate_new_room_staged(client, config, name, || {})
}

fn validate_new_room_staged(
    client: &KakaoClient,
    config: &Config,
    name: &str,
    before_open: impl FnOnce(),
) -> Result<crate::rooms::JoinedScan, String> {
    let scan = client
        .chats_native()
        .map_err(|error| format!("exact room validation failed: the chats scan failed: {error}"))?;
    let wanted = crate::rooms::nfc(name);
    if crate::rooms::by_title(&scan, config)
        .iter()
        .any(|(row, ambiguous)| *ambiguous && crate::rooms::nfc(&row.title) == wanted)
    {
        return Err(format!(
            "exact room validation failed: {name:?} is ambiguous (more than one chat room has this title)"
        ));
    }
    let kind = config.chat(name).and_then(|chat| chat.kind);
    before_open();
    let output = client
        .read_native(name, 1, false, kind)
        .map_err(|error| error.to_string())?;
    validate_exact_room(name, &output)?;
    Ok(scan)
}

#[derive(Debug)]
struct PersistenceError {
    detail: String,
    committed: bool,
}

// Call with ROOM_COMMIT held, before replacing the complete configuration.
fn check_disk_config(state: &AppState, previous: &Config) -> Result<(), String> {
    previous.check_disk(&state.config_path)
}

fn persist_room_state(
    state: &AppState,
    previous: &Config,
    next: &Config,
    rooms: Option<&crate::rooms::RoomsFile>,
) -> Result<(), PersistenceError> {
    check_disk_config(state, previous).map_err(|detail| PersistenceError {
        detail,
        committed: false,
    })?;
    persist_room_state_with(
        state,
        previous,
        next,
        rooms,
        |config| config.save(&state.config_path),
        |rooms| crate::rooms::write_rooms_file(&next.sync_root(), rooms),
    )
}

// Callers hold ROOM_COMMIT, so a failed rollback can never overwrite a later
// successful writer. Both disk boundaries are injectable for deterministic tests.
fn persist_room_state_with(
    state: &AppState,
    previous: &Config,
    next: &Config,
    rooms: Option<&crate::rooms::RoomsFile>,
    mut save_config: impl FnMut(&Config) -> Result<(), String>,
    save_rooms: impl FnOnce(&crate::rooms::RoomsFile) -> Result<(), String>,
) -> Result<(), PersistenceError> {
    save_config(next).map_err(|detail| PersistenceError {
        detail,
        committed: false,
    })?;
    if let Some(rooms) = rooms {
        if let Err(error) = save_rooms(rooms) {
            let rollback = save_config(previous);
            let committed = rollback.is_err();
            if committed {
                *state.config.write().unwrap() = next.clone();
            }
            return Err(PersistenceError {
                committed,
                detail: match rollback {
                    Ok(()) => format!("{error}; config rollback succeeded"),
                    Err(rollback_error) => {
                        format!("{error}; config rollback also failed: {rollback_error}")
                    }
                },
            });
        }
    }
    *state.config.write().unwrap() = next.clone();
    Ok(())
}

fn upsert_room(file: &mut crate::rooms::RoomsFile, config: &Config, name: &str) {
    let chat = config.chat(name).expect("upsert requires configured room");
    // The collector maps raw names in iteration order, so the last exact
    // configured name already owns its stable slug. Prefer it over NFC aliases;
    // when no exact name exists, retain the last normalized match deterministically.
    let normalized = crate::rooms::nfc(&chat.name);
    let canonical = file
        .rooms
        .iter()
        .rposition(|room| room.name == chat.name)
        .or_else(|| {
            file.rooms
                .iter()
                .rposition(|room| crate::rooms::nfc(&room.name) == normalized)
        });
    if let Some(canonical) = canonical {
        let room = &mut file.rooms[canonical];
        room.name = chat.name.clone();
        if let Some(slug) = config.renamed_slugs.get(&chat.name) {
            room.slug.clone_from(slug);
        }
        room.managed = chat.enabled;
        room.send_allowed = chat.send_allowed && !room.ambiguous;
        room.priority = chat.priority.as_str().into();
        room.kind = chat.kind.or(room.kind);
        let mut index = 0;
        file.rooms.retain(|room| {
            let keep = index == canonical || crate::rooms::nfc(&room.name) != normalized;
            index += 1;
            keep
        });
    } else {
        let taken = file
            .rooms
            .iter()
            .map(|room| room.slug.clone())
            .chain(config.renamed_slugs.values().cloned())
            .collect();
        file.rooms.push(crate::rooms::RoomEntry {
            name: name.into(),
            chat_id: None,
            last_message: None,
            slug: config
                .renamed_slugs
                .get(name)
                .cloned()
                .unwrap_or_else(|| crate::rooms::slug_for(name, &taken)),
            managed: chat.enabled,
            send_allowed: chat.send_allowed,
            priority: chat.priority.as_str().into(),
            last_activity: None,
            scan_row: None,
            ambiguous: false,
            kind: chat.kind,
            candidate_kinds: Vec::new(),
        });
    }
}

// Called only after full-driver exact-room validation succeeded. A sidebar row
// is fresh discovery evidence; an out-of-prefix target has no invented row/id.
fn apply_registration_observation(
    file: &mut crate::rooms::RoomsFile,
    scan: &crate::rooms::JoinedScan,
    config: &Config,
    name: &str,
) {
    let configured_kind = config.chat(name).and_then(|chat| chat.kind);
    let found = crate::rooms::by_title(scan, config)
        .into_iter()
        .find(|(row, _)| crate::rooms::nfc(&row.title) == crate::rooms::nfc(name))
        // A title alone cannot bind a kind-pinned room to the scanned twin.
        // Unknown row kind supplies no evidence for the requested kind either.
        .filter(|(row, ambiguous)| {
            !ambiguous && configured_kind.is_none_or(|kind| row.kind == Some(kind))
        });
    let entry = file
        .rooms
        .iter_mut()
        .find(|room| room.name == name)
        .expect("registration upserts before applying observations");
    // The driver's successful exact-kind/full-list check supersedes an old
    // ambiguous cache mark. Registration does not publish message previews.
    entry.ambiguous = false;
    entry.last_message = None;
    entry.candidate_kinds = crate::rooms::observed_kinds(scan, name);
    if let Some((row, _)) = found {
        entry.scan_row = Some(row.row);
        entry.chat_id = Some(row.chat_id.clone());
        entry.last_activity = row.last_activity.map(|date| date.to_string());
        entry.kind = configured_kind.or(row.kind);
    } else {
        entry.scan_row = None;
        entry.chat_id = None;
        entry.last_activity = None;
        entry.kind = configured_kind;
    }
}

#[derive(Deserialize)]
struct RenameRoom {
    old: String,
    new: String,
    revision: String,
}

fn prepare_rename(
    previous: &Config,
    file: &mut crate::rooms::RoomsFile,
    old: &str,
    new: &str,
) -> Result<(Config, String), (&'static str, String)> {
    let invalid = |detail: &str| ("review_exact_name_kind_and_kakao", detail.to_string());
    let registry = |detail: &str| ("review_and_repair_registry", detail.to_string());
    let nfc = crate::rooms::nfc;
    if new.is_empty()
        || new.chars().count() > 200
        || new.chars().any(char::is_control)
        || crate::rooms::config_chat(previous, new).is_some()
    {
        return Err(invalid(
            "Choose a new, unregistered title of 1 to 200 characters",
        ));
    }
    if !registry_consistent(previous, Some(file)) {
        return Err(registry("Repair the room registry before renaming"));
    }
    let mut config = previous.clone();
    let chat = config
        .chats
        .iter_mut()
        .find(|c| c.name == old && c.enabled)
        .ok_or_else(|| invalid("Source must be a managed room"))?;
    let src = file
        .rooms
        .iter()
        .find(|r| nfc(&r.name) == nfc(old))
        .ok_or_else(|| registry("Missing source room"))?;
    let slug = previous.renamed_slugs.get(old).unwrap_or(&src.slug).clone();
    if !crate::rooms::valid_slug(&slug)
        || file
            .rooms
            .iter()
            .any(|r| r.slug == slug && nfc(&r.name) != nfc(old))
    {
        return Err((
            "scan_room_list_then_retry",
            "Invalid or shared source slug".into(),
        ));
    }
    let mut targets = file.rooms.iter().filter(|r| nfc(&r.name) == new);
    if let Some(target) = targets.next() {
        if target.ambiguous || target.managed || targets.next().is_some() {
            return Err(invalid("Destination is ambiguous or already managed"));
        }
    }
    chat.name = new.to_owned();
    if config
        .kakao
        .self_chat
        .as_ref()
        .is_some_and(|s| nfc(s) == nfc(old))
    {
        config.kakao.self_chat = Some(new.into());
    }
    config.renamed_slugs.remove(old);
    config.renamed_slugs.insert(new.to_owned(), slug.clone());
    config.validate().map_err(|detail| invalid(&detail))?;
    file.rooms.retain(|r| nfc(&r.name) != new);
    let entry = file
        .rooms
        .iter_mut()
        .find(|r| nfc(&r.name) == nfc(old))
        .unwrap();
    entry.slug.clone_from(&slug);
    entry.name = new.to_owned();
    entry.send_allowed = previous.chat(old).unwrap().send_allowed;
    entry.ambiguous = false;
    file.updated_at = config.now_string();
    Ok((config, slug))
}

async fn api_rooms_rename(
    State(state): State<Arc<AppState>>,
    Json(body): Json<RenameRoom>,
) -> Result<Json<serde_json::Value>, RoomError> {
    tokio::task::spawn_blocking(move || {
        let mut op = RoomWorkflow::start(state.clone(), "rename", Some(body.old.clone()))?;
        let _snapshot = crate::room_rename::SNAPSHOT.try_write().map_err(|_| {
            op.fail(
                "automation_busy",
                StatusCode::CONFLICT,
                "Collection is active",
                "wait_for_active_operation",
                None,
            )
        })?;
        let previous = state.config.read().unwrap().clone();
        let new = crate::rooms::nfc(body.new.trim());
        let old =
            crate::rooms::config_chat(&previous, &body.old).map_or(body.old.as_str(), |c| &c.name);
        let mut action = "review_exact_name_kind_and_kakao";
        let result = (|| -> Result<_, String> {
            if rooms_revision(&previous) != body.revision {
                return Err("Room settings changed. Reload and try again".into());
            }
            if crate::files::any_awaiting(&state.state_dir) {
                action = "finish_file_confirmation_then_retry";
                return Err("Resolve the protected file dialog first".into());
            }
            action = "review_and_repair_registry";
            let root = previous.sync_root();
            let mut file = crate::rooms::read_registry(&root)?.ok_or_else(|| {
                "Missing rooms/rooms.json. Review the room registry before renaming.".to_string()
            })?;
            let (config, slug) =
                prepare_rename(&previous, &mut file, old, &new).map_err(|(step, detail)| {
                    action = step;
                    detail
                })?;
            op.stage("scan");
            action = "install_driver";
            let client = state.ui_client(&config)?;
            action = "review_kakao_and_permissions";
            state.ensure_chats_tab(&client, true)?;
            // Validate without a kind override so a twin is refused even for
            // a previously kind-pinned source.
            let mut unpinned = config.clone();
            unpinned
                .chats
                .iter_mut()
                .find(|c| c.name == new)
                .unwrap()
                .kind = None;
            action = "review_exact_name_kind_and_kakao";
            let scan = validate_new_room_staged(&client, &unpinned, &new, || op.stage("open_read"))
                .inspect_err(|detail| {
                    if validation_error_code(detail) == "permission_or_accessibility" {
                        action = "review_kakao_and_permissions";
                    }
                })?;
            let kind = config.chat(&new).unwrap().kind;
            if kind.is_some()
                && !scan
                    .rooms
                    .iter()
                    .any(|r| crate::rooms::nfc(&r.title) == new && r.kind == kind)
            {
                return Err("The destination kind could not be verified".into());
            }
            apply_registration_observation(&mut file, &scan, &config, &new);
            op.stage("persist");
            let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
            let original =
                std::fs::read_to_string(&state.config_path).map_err(|e| e.to_string())?;
            check_disk_config(&state, &previous)?;
            crate::room_rename::commit(
                &state.state_dir,
                &state.config_path,
                &config,
                &file,
                original,
                (old, &new),
                &slug,
            )?;
            *state.config.write().unwrap() = config.clone();
            let mut runtime = state.runtime.write().unwrap();
            runtime.room_counts.retain(|r| r.chat != old);
            let mut result = rooms_response(&config, Some(&file), &runtime);
            result["operation_id"] = serde_json::json!(op.operation.id);
            Ok(Json(result))
        })();
        match result {
            Ok(data) => {
                op.result = "saved";
                Ok(data)
            }
            Err(error) if error == state::COLLECTION_BUSY => Err(op.fail(
                "automation_busy",
                StatusCode::CONFLICT,
                "Collection is active",
                "wait_for_active_operation",
                Some(error),
            )),
            Err(error) if crate::room_rename::pending(&state.state_dir) => {
                crate::poller::note_block(
                    &state.state_dir,
                    &mut state.runtime.write().unwrap(),
                    crate::room_rename::BLOCK,
                );
                Err(room_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "rename_pending",
                    crate::room_rename::BLOCK,
                    "restart_relay",
                    &op.operation,
                    true,
                    Some(error),
                ))
            }
            Err(error) => Err(op.fail(
                "rename_refused",
                StatusCode::CONFLICT,
                "Room rename refused",
                action,
                Some(error),
            )),
        }
    })
    .await
    .map_err(|_| interrupted_error("rename"))?
}

async fn api_rooms_add(
    State(state): State<Arc<AppState>>,
    Json(body): Json<AddRoomBody>,
) -> Result<Json<serde_json::Value>, RoomError> {
    tokio::task::spawn_blocking(move || {
        let name = crate::rooms::nfc(body.name.trim());
        // Idempotent registration is a read-only result and needs no automation.
        {
            let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
            let config = state.config.read().unwrap().clone();
            if let Some(chat) = crate::rooms::config_chat(&config, &name) {
                let op = RoomOperation { id: format!("room-{}", OP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)), kind: "registration", room: Some(name.clone()), stage: "prepare", started_at: state::now_local_string() };
                refuse_pending_photo(&state, &op)?;
                if body.kind.is_some() && body.kind != chat.kind {
                    state::log_line(&state.state_dir, &format!("room_operation id={} kind=registration stage=prepare result=kind_conflict", op.id));
                    return Err(room_error(StatusCode::CONFLICT, "kind_conflict", "The registered room has a different or unknown kind", "review_registered_room", &op, false, None));
                }
                let file = crate::rooms::read_rooms_file(&config.sync_root()).map_err(|detail| room_error(StatusCode::SERVICE_UNAVAILABLE,"registry_unavailable","Room registry unavailable","review_and_repair_registry",&op,false,Some(detail)))?;
                let mut result = rooms_response(&config, file.as_ref(), &state.runtime.read().unwrap());
                result["operation_id"] = serde_json::json!(op.id);
                result["registration"] = serde_json::json!({"operation_id":op.id,"status":"already_registered","name":chat.name});
                state::log_line(&state.state_dir, &format!("room_operation id={} kind=registration stage=prepare result=already_registered", op.id));
                return Ok(Json(result));
            }
        }
        let mut operation = RoomWorkflow::start(state.clone(), "registration", Some(name.clone()))?;
        if name.is_empty() || name.chars().count() > 200 {
            return Err(operation.fail("invalid_name", StatusCode::BAD_REQUEST, "Room name must contain 1 to 200 characters", "enter_exact_name", None));
        }
        let priority = match body.priority.as_deref() {
            None => Priority::Medium,
            Some(value) => Priority::parse(value).ok_or_else(|| operation.fail("invalid_priority", StatusCode::BAD_REQUEST, "Unknown priority", "choose_priority", None))?,
        };
        if crate::files::any_awaiting(&state.state_dir) {
            return Err(operation.fail("file_confirmation_pending", StatusCode::CONFLICT, "A file confirmation needs attention", "finish_file_confirmation_then_retry", None));
        }
        let previous = {
            let _commit = ROOM_COMMIT.lock().unwrap_or_else(|error| error.into_inner());
            let config = state.config.read().unwrap().clone();
            let file = operation.registry(&config)?;
            if !registry_consistent(&config, file.as_ref()) {
                return Err(operation.fail("registry_inconsistent", StatusCode::CONFLICT,
                    "Saved room settings and the room registry need reconciliation",
                    "review_and_repair_registry", None));
            }
            config
        };
        let mut prospective = previous.clone();
        set_room_config(&mut prospective, &name, true, priority, false);
        prospective.chats.iter_mut().find(|chat| chat.name == name).unwrap().kind = body.kind;
        operation.stage("scan");
        let client = state.ui_client(&prospective).map_err(|e| operation.fail("driver_unavailable", StatusCode::BAD_GATEWAY, "KakaoTalk validation is unavailable", "review_kakao_and_permissions", Some(e)))?;
        state.ensure_chats_tab(&client, true)
            .map_err(|e| operation.fail("window_unavailable", StatusCode::BAD_GATEWAY, "KakaoTalk chat list is unavailable", "review_kakao_and_permissions", Some(e)))?;
        let scan = validate_new_room_staged(&client, &prospective, &name, || operation.stage("open_read")).map_err(|detail| {
            let code = validation_error_code(&detail);
            operation.fail(code, StatusCode::BAD_REQUEST, "Exact room validation was refused", "review_exact_name_kind_and_kakao", Some(detail))
        })?;
        operation.stage("persist");
        let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        let previous = state.config.read().unwrap().clone();
        let mut config = previous.clone();
        set_room_config(&mut config, &name, true, priority, false);
        config.chats.iter_mut().find(|chat| chat.name == name).unwrap().kind = body.kind;
        let mut file = operation.registry(&config)?.unwrap_or_else(|| crate::rooms::rooms_file(Vec::new(), 0, 0));
        upsert_room(&mut file, &config, &name);
        apply_registration_observation(&mut file, &scan, &config, &name);
        file.updated_at = config.now_string();
        if let Err(error) = persist_room_state(&state, &previous, &config, Some(&file)) {
            operation.result = if error.committed { "rollback_failed" } else { "persistence_failed" };
            return Err(room_error(StatusCode::INTERNAL_SERVER_ERROR, operation.result, "Registration persistence failed", "reload_and_review_before_retry", &operation.operation, error.committed, Some(error.detail)));
        }
        operation.result = "saved";
        let mut result = rooms_response(&config, Some(&file), &state.runtime.read().unwrap());
        result["operation_id"] = serde_json::json!(operation.operation.id);
        result["registration"] = serde_json::json!({"operation_id":operation.operation.id,"status":"saved","name":name});
        Ok(Json(result))
    }).await.map_err(|_| interrupted_error("registration"))?
}

fn validation_error_code(detail: &str) -> &'static str {
    if detail.contains("AMBIGUOUS") || detail.contains("is ambiguous") {
        "ambiguous_room"
    } else if detail.contains("STALE") || detail.contains("stale dump") {
        "stale_read"
    } else if detail.contains("requested") && detail.contains("opened") {
        "wrong_room"
    } else if detail.contains("PERMISSION")
        || detail.contains("AX")
        || detail.contains("accessibility permission is not granted for agent-kakao-driver")
    {
        "permission_or_accessibility"
    } else if detail.contains("scan failed") {
        "scan_failed"
    } else {
        "validation_refused"
    }
}

#[derive(Debug, Deserialize)]
struct RoomFlags {
    name: String,
    managed: bool,
    send_allowed: bool,
    files_allowed: Option<bool>,
    priority: Option<String>,
}

fn validate_room_flags(config: &Config, flags: &[RoomFlags]) -> Result<(), String> {
    if let Some(flag) = flags.iter().find(|flag| {
        crate::rooms::config_chat(config, &crate::rooms::nfc(flag.name.trim())).is_none()
    }) {
        return Err(format!(
            "room {:?} is not configured; validate and register it first in the web UI",
            flag.name
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct SaveRoomsBody {
    rooms: Vec<RoomFlags>,
    revision: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SaveRoomsPayload {
    Versioned(SaveRoomsBody),
    Legacy(Vec<RoomFlags>),
}

async fn api_rooms_save(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<SaveRoomsPayload>,
) -> Result<Json<serde_json::Value>, RoomError> {
    tokio::task::spawn_blocking(move || {
        let body = match payload {
            SaveRoomsPayload::Versioned(body) => body,
            SaveRoomsPayload::Legacy(rooms) => SaveRoomsBody {
                rooms,
                revision: None,
            },
        };
        let mut operation = RoomWorkflow::start(state.clone(), "save", None)?;
        let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        let previous = state.config.read().unwrap().clone();
        match body.revision.as_deref() {
            None => {
                return Err(operation.fail(
                    "revision_required",
                    StatusCode::PRECONDITION_REQUIRED,
                    "Reload room settings before saving",
                    "review_latest_settings",
                    None,
                ))
            }
            Some(revision) if revision != rooms_revision(&previous) => {
                return Err(operation.fail(
                    "revision_conflict",
                    StatusCode::CONFLICT,
                    "Room settings changed since this draft",
                    "review_latest_settings",
                    None,
                ))
            }
            _ => {}
        }
        validate_room_flags(&previous, &body.rooms).map_err(|detail| {
            operation.fail(
                "invalid_room",
                StatusCode::BAD_REQUEST,
                "An unregistered room cannot be saved",
                "register_room_first",
                Some(detail),
            )
        })?;
        let mut config = previous.clone();
        for flag in &body.rooms {
            let name = crate::rooms::nfc(flag.name.trim());
            let chat = crate::rooms::config_chat(&previous, &name).unwrap();
            if !flag.managed && !chat.send_allowed && flag.send_allowed {
                return Err(operation.fail(
                    "room_disabled",
                    StatusCode::FORBIDDEN,
                    "Enable the room before granting outbound permission",
                    "review_latest_settings",
                    None,
                ));
            }
            if !config.send.enabled && chat.send_allowed != flag.send_allowed {
                return Err(operation.fail(
                    "sending_disabled",
                    StatusCode::FORBIDDEN,
                    "Outbound permission changes require sending to be enabled",
                    "preserve_outbound_permission",
                    None,
                ));
            }
            let priority = match flag.priority.as_deref() {
                None => chat.priority,
                Some(value) => Priority::parse(value).ok_or_else(|| {
                    operation.fail(
                        "invalid_priority",
                        StatusCode::BAD_REQUEST,
                        "Unknown priority",
                        "choose_priority",
                        None,
                    )
                })?,
            };
            let updated = config
                .chats
                .iter_mut()
                .find(|c| c.name == chat.name)
                .unwrap();
            updated.enabled = flag.managed;
            updated.priority = priority;
            updated.send_allowed = flag.send_allowed;
            if let Some(allowed) = flag.files_allowed {
                updated.files_allowed = allowed;
            }
        }
        let mut file = operation
            .registry(&config)?
            .unwrap_or_else(|| crate::rooms::rooms_file(Vec::new(), 0, 0));
        // Check the original registry before upsert can collapse duplicate titles.
        // An old client omitting the flag, or a revocation, needs no new consent.
        for (old, chat) in previous.chats.iter().zip(&config.chats) {
            if chat.files_allowed && !old.files_allowed {
                if !config.files.enabled || !old.enabled || !chat.enabled {
                    return Err(operation.fail(
                        "files_disabled",
                        StatusCode::FORBIDDEN,
                        "Enable global downloads and room collection before granting file access",
                        "review_latest_settings",
                        None,
                    ));
                }
                let name = crate::rooms::nfc(&chat.name);
                let mut matches = file
                    .rooms
                    .iter()
                    .filter(|r| crate::rooms::nfc(&r.name) == name);
                if !matches.next().is_some_and(|r| r.managed && !r.ambiguous)
                    || matches.next().is_some()
                    || config
                        .chats
                        .iter()
                        .filter(|c| crate::rooms::nfc(&c.name) == name)
                        .count()
                        != 1
                {
                    return Err(operation.fail(
                        "ambiguous_room",
                        StatusCode::FORBIDDEN,
                        "File access requires one unambiguous registered room",
                        "review_latest_settings",
                        None,
                    ));
                }
            }
            upsert_room(&mut file, &config, &chat.name);
        }
        file.updated_at = config.now_string();
        operation.stage("persist");
        if let Err(error) = persist_room_state(&state, &previous, &config, Some(&file)) {
            operation.result = if error.committed {
                "rollback_failed"
            } else {
                "persistence_failed"
            };
            return Err(room_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                operation.result,
                "Room settings persistence failed",
                "reload_and_review_before_retry",
                &operation.operation,
                error.committed,
                Some(error.detail),
            ));
        }
        operation.result = "saved";
        let mut response = rooms_response(&config, Some(&file), &state.runtime.read().unwrap());
        response["operation_id"] = serde_json::json!(operation.operation.id);
        response["saved"] = serde_json::json!(body.rooms.len());
        Ok(Json(response))
    })
    .await
    .map_err(|_| interrupted_error("save"))?
}

fn set_room_config(
    config: &mut Config,
    name: &str,
    managed: bool,
    priority: Priority,
    send_allowed: bool,
) {
    match config.chats.iter_mut().find(|chat| chat.name == name) {
        Some(chat) => {
            chat.enabled = managed;
            chat.priority = priority;
            chat.send_allowed = send_allowed;
        }
        None => config.chats.push(ChatConfig {
            name: name.to_string(),
            enabled: managed,
            priority,
            send_allowed,
            files_allowed: false,
            photos_allowed: false,
            export_allowed: false,
            kind: None,
        }),
    }
}

// ---------------------------------------------------------------------------
// Manual collection

/// An absent body (or an absent `rooms` key) means every managed room.
#[derive(Debug, Deserialize, Default)]
struct CollectBody {
    #[serde(default)]
    rooms: Vec<String>,
}

/// Queue a collection for the poll loop to pick up on its next tick. The
/// request is only queued here: the loop owns the WORKFLOW lock, the runtime
/// write-back and the cycle itself, so the HTTP handler never drives the
/// driver. A missing driver is reported by the loop's error path instead of
/// being probed here (resolving holds the AUTOMATION lock, which a running
/// cycle can hold for the length of a room read).
async fn api_collect(
    State(state): State<Arc<AppState>>,
    body: Option<Json<CollectBody>>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let _workflow = crate::kakao::WORKFLOW.try_lock().map_err(|_| {
        let active = state.room_operation.read().unwrap().clone();
        (
            StatusCode::CONFLICT,
            match active {
                Some(op) => format!(
                    "{} operation {} is in progress; wait for it to finish",
                    op.kind, op.id
                ),
                None => "automation is busy; its owner is unknown".to_string(),
            },
        )
    })?;
    if crate::room_rename::pending(&state.state_dir) {
        return Err((StatusCode::CONFLICT, crate::room_rename::BLOCK.into()));
    }
    let requested = body.map(|Json(body)| body.rooms).unwrap_or_default();
    let config = state.config.read().unwrap().clone();
    let rooms = crate::poller::select_rooms(&config, &requested)
        .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
    if rooms.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "no managed rooms".to_string()));
    }
    let names: Vec<String> = rooms.iter().map(|chat| chat.name.clone()).collect();
    // IDs must not repeat when an open dashboard outlives the daemon.
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot assign a collection operation ID".to_string(),
        )
    })?;
    let id = format!("{:032x}", u128::from_ne_bytes(bytes));
    if !state
        .runtime
        .write()
        .unwrap()
        .queue_manual(id.clone(), names.clone())
    {
        return Err((
            StatusCode::CONFLICT,
            "collection cycle in progress; try again after it finishes".to_string(),
        ));
    }
    state::log_line(
        &state.state_dir,
        &format!("manual collection requested via UI: {}", names.join(", ")),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "queued": true,
            "rooms": names,
            "operation_id": id,
            "state": state::ManualState::Queued,
        })),
    ))
}

// ---------------------------------------------------------------------------
// Send test (self chat only)

#[derive(Debug, Deserialize)]
struct SendTestBody {
    text: Option<String>,
}

fn validate_send_test_config(config: &Config) -> Result<(), String> {
    if !config.send.enabled {
        return Err("send test blocked: send.enabled is false".to_string());
    }
    let Some(self_chat) = self_chat(config) else {
        return Err("send test blocked: kakao.self_chat is not set".to_string());
    };
    let target = config
        .chat(self_chat)
        .ok_or_else(|| "send test blocked: self chat is not configured".to_string())?;
    if !target.enabled {
        return Err("send test blocked: self chat is disabled".to_string());
    }
    if !target.send_allowed {
        return Err("send test blocked: self chat is not send-allowed".to_string());
    }
    Ok(())
}

/// The configured self chat, when `kakao.self_chat` is set and not blank.
fn self_chat(config: &Config) -> Option<&str> {
    config
        .kakao
        .self_chat
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn validate_send_test_target(
    config: &Config,
    scan: &crate::rooms::JoinedScan,
) -> Result<(), String> {
    validate_send_test_config(config)?;
    let self_chat = self_chat(config).unwrap_or_default();
    let wanted = crate::rooms::nfc(self_chat);
    match crate::rooms::by_title(scan, config)
        .into_iter()
        .find(|(row, _)| crate::rooms::nfc(&row.title) == wanted)
    {
        Some((_, false)) => Ok(()),
        Some((_, true)) => Err(format!(
            "send test blocked: {self_chat:?} is ambiguous (more than one chat room has this title)"
        )),
        None => Err(format!(
            "send test blocked: expected one exact match for {self_chat:?}, found 0"
        )),
    }
}

async fn api_send_test(
    State(state): State<Arc<AppState>>,
    body: Option<Json<SendTestBody>>,
) -> Json<serde_json::Value> {
    if state::is_paused(&state.state_dir) {
        return Json(serde_json::json!({
            "ok": false,
            "error": "send test blocked: relay is paused"
        }));
    }
    if let Err(reason) = state.check_photo_input() {
        return Json(serde_json::json!({"ok": false, "error": reason}));
    }
    if let Err((_, message)) = refuse_while_collecting(&state) {
        return Json(serde_json::json!({"ok": false, "error": message}));
    }
    let text = body
        .and_then(|b| b.text.clone())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "agent-kakao-relay send test {}",
                state.config.read().unwrap().now_string()
            )
        });
    let state_dir = state.state_dir.clone();
    let task_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let _workflow = reserve_workflow().map_err(|(_, message)| message)?;
        task_state.check_photo_input()?;
        if state::is_paused(&state_dir) {
            return Err("send test blocked: relay is paused".into());
        }
        if crate::room_rename::pending(&state_dir) {
            return Err(crate::room_rename::BLOCK.into());
        }
        let config = task_state.config.read().unwrap().clone();
        validate_send_test_config(&config)?;
        let client = task_state.ui_client(&config)?;
        task_state.ensure_chats_tab(&client, !crate::files::any_awaiting(&state_dir))?;
        let scan = client.chats_native()?;
        validate_send_test_target(&config, &scan)?;
        let self_chat = self_chat(&config).unwrap_or_default().to_string();
        let kind = config.chat(&self_chat).and_then(|chat| chat.kind);
        if state::is_paused(&state_dir) {
            return Err("send test blocked: relay is paused".into());
        }
        {
            let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
            check_disk_config(&task_state, &config)?;
        }
        task_state.check_photo_input()?;
        client
            .send(&self_chat, &text, kind)
            .map_err(|e| e.to_string())
    })
    .await;
    match result {
        Ok(Ok(())) => {
            state::log_line(&state.state_dir, "send test: ok");
            Json(serde_json::json!({"ok": true, "error": null}))
        }
        Ok(Err(err)) => {
            state::log_line(&state.state_dir, &format!("send test failed: {err}"));
            Json(serde_json::json!({"ok": false, "error": err}))
        }
        Err(err) => Json(serde_json::json!({"ok": false, "error": err.to_string()})),
    }
}

// ---------------------------------------------------------------------------
// Outbox view

fn outbox_rows(dir: &Path, done: bool) -> (Vec<serde_json::Value>, &'static str) {
    let Ok((mut paths, mut partial)) = crate::send_queue::queue_listing(dir) else {
        return (vec![], "unavailable");
    };
    if done {
        paths.reverse();
        paths.truncate(20);
    }
    let mut rows = Vec::new();
    for path in paths {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        if done {
            rows.push(
                crate::send_queue::receipt_preview(&path).unwrap_or_else(|| {
                    partial = true;
                    serde_json::json!({"file":file, "receipt_state":"unavailable"})
                }),
            );
        } else {
            let request = crate::send_queue::pending_preview(&path);
            let unreadable = !request.as_ref().is_some_and(serde_json::Value::is_object);
            let request = request.unwrap_or_else(|| serde_json::json!({"unparsed": true}));
            partial |= unreadable;
            rows.push(serde_json::json!({"file":file, "request":request, "unreadable":unreadable}));
        }
    }
    let state = if partial {
        "partial"
    } else if rows.is_empty() {
        "empty"
    } else {
        "ok"
    };
    (rows, state)
}

async fn api_outbox(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let config = state.config.read().unwrap().clone();
    tokio::task::spawn_blocking(move || {
        let outbox = config.sync_root().join("outbox");
        let (pending, pending_state) = outbox_rows(&outbox.join("pending"), false);
        let (done, done_state) = outbox_rows(&outbox.join("done"), true);
        Json(serde_json::json!({
            "send_enabled": config.send.enabled,
            "pending": pending,
            "pending_state": pending_state,
            "done": done,
            "done_state": done_state,
        }))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn bearer_comparison_rejects_length_changes_and_each_differing_byte() {
        let expected = b"Bearer synthetic";
        assert!(bearer_matches(expected, expected));
        assert!(!bearer_matches(b"Bearer syntheti", expected));
        assert!(!bearer_matches(b"Bearer synthetic!", expected));
        for index in 0..expected.len() {
            let mut changed = *expected;
            changed[index] ^= 1;
            assert!(!bearer_matches(&changed, expected));
        }
        assert!(!bearer_matches(b"Bearer syntheuhc", expected));
    }

    #[test]
    fn configured_rooms_are_visible_without_a_scan() {
        let config: Config = serde_yaml::from_str(
            r#"
chats:
  - {name: "Configured Room", enabled: true, priority: medium, send_allowed: false}
"#,
        )
        .unwrap();
        let views = room_views(&config, None, &RuntimeInfo::default());
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].name, "Configured Room");
        assert!(views[0].managed);
        assert!(!views[0].discovered);
    }

    #[test]
    fn disabling_a_room_keeps_it_in_configuration() {
        let mut config = Config::default();
        set_room_config(&mut config, "Keep Me", true, Priority::Medium, false);
        set_room_config(&mut config, "Keep Me", false, Priority::Low, false);
        assert_eq!(config.chats.len(), 1);
        assert!(!config.chats[0].enabled);
        assert_eq!(config.chats[0].priority, Priority::Low);
    }

    #[test]
    fn outbound_flag_cannot_be_enabled_implicitly() {
        let mut config = Config::default();
        set_room_config(&mut config, "Safe Room", true, Priority::Medium, false);
        assert!(!config.send.enabled);
        assert!(!config.chats[0].send_allowed);
        assert!(!config.chats[0].files_allowed);
    }

    #[test]
    fn save_rejects_discovered_only_rooms() {
        let config = Config::default();
        let flags = vec![RoomFlags {
            name: "Unvalidated Room".to_string(),
            managed: true,
            send_allowed: false,
            files_allowed: Some(true),
            priority: Some("medium".to_string()),
        }];
        assert!(validate_room_flags(&config, &flags)
            .unwrap_err()
            .contains("validate and register"));
        assert!(config.chats.is_empty());
    }

    #[test]
    fn preserved_config_room_is_not_reported_as_discovered() {
        let config: Config = serde_yaml::from_str(
            "sync_root: /tmp/x\nchats:\n- name: Old Room\n  enabled: true\n  priority: medium\n  send_allowed: false\n",
        )
        .unwrap();
        let file = crate::rooms::RoomsFile {
            updated_at: "2026-09-02T00:00:00+09:00".to_string(),
            rooms: vec![crate::rooms::RoomEntry {
                name: "Old Room".to_string(),
                chat_id: None,
                last_message: None,
                slug: "old-room".to_string(),
                managed: true,
                send_allowed: false,
                priority: "medium".to_string(),
                last_activity: None,
                scan_row: None,
                ambiguous: false,
                kind: None,
                candidate_kinds: Vec::new(),
            }],
            unnamed_rows: 0,
            scan_passes: 2,
        };
        let views = room_views(&config, Some(&file), &RuntimeInfo::default());
        assert_eq!(views.len(), 1);
        assert!(views[0].configured);
        assert!(
            !views[0].discovered,
            "a carried-over room must keep the stale badge"
        );
    }

    #[test]
    fn room_api_does_not_expose_message_bodies() {
        let config: Config = serde_yaml::from_str(
            r#"
chats:
  - {name: "Configured Room", enabled: true, priority: medium, send_allowed: false}
"#,
        )
        .unwrap();
        let file = crate::rooms::RoomsFile {
            updated_at: "now".to_string(),
            rooms: vec![crate::rooms::RoomEntry {
                name: "Configured Room".to_string(),
                chat_id: Some("id".to_string()),
                last_message: Some("private message body".to_string()),
                slug: "configured-room".to_string(),
                managed: true,
                send_allowed: false,
                priority: "medium".to_string(),
                last_activity: Some("2026-08-30".to_string()),
                scan_row: Some(3),
                ambiguous: false,
                kind: None,
                candidate_kinds: Vec::new(),
            }],
            unnamed_rows: 5,
            scan_passes: 2,
        };
        let response = rooms_response(&config, Some(&file), &RuntimeInfo::default());
        assert_eq!(response["rooms"][0]["last_activity"], "2026-08-30");
        assert_eq!(response["unnamed_rows"], 5);
        assert_eq!(response["scan_passes"], 2);
        let json = response.to_string();
        assert!(!json.contains("private message body"));
        assert!(!json.contains("last_message"));
    }

    #[test]
    fn send_test_requires_all_three_safety_gates() {
        let exact_scan = crate::rooms::JoinedScan {
            rooms: vec![crate::rooms::ScanRow {
                title: "Notes to Self".to_string(),
                chat_id: "self".to_string(),
                last_message: None,
                last_activity: None,
                row: 0,
                kind: None,
            }],
            unnamed_rows: 0,
            passes: 1,
        };
        let mut config = Config::default();
        config.kakao.self_chat = Some("Notes to Self".to_string());
        assert!(validate_send_test_target(&config, &exact_scan)
            .unwrap_err()
            .contains("send.enabled"));

        config.send.enabled = true;
        assert!(validate_send_test_target(&config, &exact_scan)
            .unwrap_err()
            .contains("not configured"));

        set_room_config(&mut config, "Notes to Self", true, Priority::Medium, false);
        assert!(validate_send_test_target(&config, &exact_scan)
            .unwrap_err()
            .contains("not send-allowed"));

        config.chats[0].send_allowed = true;
        config.chats[0].enabled = false;
        assert!(validate_send_test_target(&config, &exact_scan)
            .unwrap_err()
            .contains("disabled"));
        config.chats[0].enabled = true;
        let wrong_scan = crate::rooms::JoinedScan {
            rooms: vec![crate::rooms::ScanRow {
                title: "Other Room".to_string(),
                chat_id: "other".to_string(),
                last_message: None,
                last_activity: None,
                row: 0,
                kind: None,
            }],
            unnamed_rows: 0,
            passes: 1,
        };
        assert!(validate_send_test_target(&config, &wrong_scan)
            .unwrap_err()
            .contains("found 0"));
        validate_send_test_target(&config, &exact_scan).unwrap();

        // Two rooms with the self chat's title block the test.
        let mut twins = exact_scan.clone();
        twins.rooms.push(crate::rooms::ScanRow {
            row: 1,
            chat_id: "self-twin".to_string(),
            ..twins.rooms[0].clone()
        });
        assert!(validate_send_test_target(&config, &twins)
            .unwrap_err()
            .contains("ambiguous"));
    }

    #[test]
    fn self_send_test_requires_one_canonical_title_match() {
        use unicode_normalization::UnicodeNormalization;

        let nfc = "가든 모임";
        let nfd: String = nfc.nfd().collect();
        assert_ne!(nfc, nfd);
        for (configured, scanned) in [(nfc, nfd.as_str()), (nfd.as_str(), nfc)] {
            let mut config = Config::default();
            config.send.enabled = true;
            config.kakao.self_chat = Some(configured.to_string());
            set_room_config(&mut config, configured, true, Priority::Medium, true);
            let mut scan = crate::rooms::JoinedScan {
                rooms: vec![crate::rooms::ScanRow {
                    title: scanned.into(),
                    chat_id: "first".into(),
                    last_message: None,
                    last_activity: None,
                    row: 0,
                    kind: None,
                }],
                unnamed_rows: 0,
                passes: 1,
            };
            validate_send_test_target(&config, &scan).unwrap();
            assert_eq!(self_chat(&config), Some(configured));
            let file = crate::rooms::rooms_file(crate::rooms::merge(&scan, &config, None), 0, 1);
            let response = rooms_response(&config, Some(&file), &RuntimeInfo::default());
            assert_eq!(response["rooms"][0]["name"], configured);

            scan.rooms.push(crate::rooms::ScanRow {
                title: configured.into(),
                chat_id: "second".into(),
                row: 1,
                ..scan.rooms[0].clone()
            });
            assert!(validate_send_test_target(&config, &scan)
                .unwrap_err()
                .contains("ambiguous"));
        }
    }

    #[test]
    fn exact_add_rejects_a_partial_name() {
        let output = crate::kakao::ReadOutput {
            skipped_notices: 0,
            chat: "Exact Room".to_string(),
            count: Some(0),
            fetched_at: None,
            messages: Vec::new(),
            engine: crate::kakao::ENGINE_NATIVE.to_string(),
            stale_retry: None,
            open_strategy: None,
            open_unreadable_rows: 0,
            open_rescans: 0,
            open_scan_ms: None,
            open_passes_ms: Vec::new(),
            open_list_rows: 0,
            open_activation_ms: None,
            rows_sha256: None,
            photo_sha256: None,
        };
        assert!(validate_exact_room("Partial", &output).is_err());
        validate_exact_room("Exact Room", &output).unwrap();
    }

    /// A driver whose `chats` serves `chats` (exit 1 when it is an error),
    /// whose `open` answers with `open_reply` (likewise) and whose `read`
    /// serves the one-to-one fixture retitled to the room. Records its argv
    /// in `<driver>.args`.
    fn add_rig(dir: &Path, chats: &str, open_reply: &str) -> (KakaoClient, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let file = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            path.display().to_string()
        };
        let chats = file("chats.json", chats);
        let open = file("open.json", open_reply);
        let dump = file(
            "dump.json",
            include_str!("../fixtures/native/one-to-one-en.json"),
        );
        let driver = dir.join("agent-kakao-driver");
        std::fs::write(
            &driver,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.args"
case "$1" in
  export-check) cat "$0.check" ;;
  tab) echo '{{"tab":"chats"}}' ;;
  chats) cat '{chats}'; grep -q '"error"' '{chats}' && exit 1; exit 0 ;;
  open) cat '{open}'; grep -q '"error"' '{open}' && exit 1; exit 0 ;;
  read) sed "s/Sample Buddy/$2/g" '{dump}' ;;
esac
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = KakaoClient::new(driver.clone());
        (client, driver)
    }

    fn args_of(binary: &Path) -> Vec<String> {
        std::fs::read_to_string(binary.with_extension("args"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A chats dump of (title, label after it) rows.
    fn chats_dump(rows: &[(&str, &str)]) -> String {
        let rows: Vec<String> = rows
            .iter()
            .enumerate()
            .map(|(index, (title, label))| {
                format!(
                    r#"{{"index":{index},"items":[{{"role":"AXStaticText","value":"{title}"}},{{"role":"AXStaticText","value":"{label}"}}]}}"#
                )
            })
            .collect();
        format!(r#"{{"rows":[{}]}}"#, rows.join(","))
    }

    const OPENED: &str =
        r#"{"ok":true,"title":"Garden Club","opened":true,"strategy":"list_select"}"#;

    /// Validate & Add rejects a title the scan finds on two rows,
    /// before any `open`.
    #[cfg(unix)]
    #[test]
    fn add_rejects_an_ambiguous_title_before_opening_it() {
        let tmp = tempfile::tempdir().unwrap();
        let chats = chats_dump(&[
            ("Garden Club", "12"),
            ("Chess Circle", "Sep 15"),
            ("Garden Club", "Sep 14"),
        ]);
        let (client, driver) = add_rig(tmp.path(), &chats, OPENED);
        let error = validate_new_room(&client, &Config::default(), "Garden Club").unwrap_err();
        assert!(error.contains("is ambiguous"), "{error}");
        assert_eq!(args_of(&driver), ["chats --limit 500"]);
        // The other room on the same list is fine.
        let chess = r#"{"ok":true,"title":"Chess Circle","opened":true,"strategy":"list_select"}"#;
        let (client, _) = add_rig(tmp.path(), &chats, chess);
        validate_new_room(&client, &Config::default(), "Chess Circle").unwrap();
    }

    /// A scan that fails rejects the add; nothing is opened.
    #[cfg(unix)]
    #[test]
    fn add_rejects_when_the_scan_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let (client, driver) = add_rig(
            tmp.path(),
            r#"{"error":"[WINDOW_NOT_READY] no chat-list table in the main window"}"#,
            OPENED,
        );
        let error = validate_new_room(&client, &Config::default(), "Garden Club").unwrap_err();
        assert!(error.contains("the chats scan failed"), "{error}");
        assert!(!args_of(&driver).iter().any(|line| line.starts_with("open")));
    }

    /// The scan holds the name once, but `open` finds its twin below
    /// the scanned rows and refuses: rejected.
    #[cfg(unix)]
    #[test]
    fn add_rejects_when_open_refuses_a_twin_below_the_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let chats = chats_dump(&[("Garden Club", "Sep 14"), ("Chess Circle", "Sep 15")]);
        let (client, driver) = add_rig(
            tmp.path(),
            &chats,
            r#"{"error":"[AMBIGUOUS] 2 chat-list rows are titled 'Garden Club' (0 rows unreadable on the first pass)"}"#,
        );
        let error = validate_new_room(&client, &Config::default(), "Garden Club").unwrap_err();
        assert!(error.contains("[AMBIGUOUS]"), "{error}");
        assert_eq!(args_of(&driver), ["chats --limit 500", "open Garden Club"]);
    }

    /// The configured kind reaches `open`, and the room opens as itself.
    #[cfg(unix)]
    #[test]
    fn add_opens_the_room_with_its_configured_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let chats = chats_dump(&[("Garden Club", "12"), ("Garden Club", "Sep 14")]);
        let reply = r#"{"ok":true,"title":"Garden Club","opened":true,"strategy":"list_select","kind":"direct"}"#;
        let (client, driver) = add_rig(tmp.path(), &chats, reply);
        let config: Config = serde_yaml::from_str(
            "chats:\n  - {name: Garden Club, enabled: true, priority: medium, send_allowed: false, kind: direct}\n",
        )
        .unwrap();
        validate_new_room(&client, &config, "Garden Club").unwrap();
        assert_eq!(
            args_of(&driver),
            [
                "chats --limit 500",
                "open Garden Club --kind direct",
                "read Garden Club --limit 1"
            ]
        );
    }

    #[tokio::test]
    async fn status_schedule_contract_matches_heartbeat_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let daily_config = Config {
            sync_root: tmp.path().join("daily-bus").display().to_string(),
            schedule: Some(crate::config::ScheduleConfig::default()),
            ..Config::default()
        };
        let daily_state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("daily.yaml"),
            config: RwLock::new(daily_config),
            runtime: Arc::new(RwLock::new(RuntimeInfo {
                schedule_mode: Some("daily".to_string()),
                schedule_time: Some("03:00".to_string()),
                schedule_interval_seconds: None,
                cycle_kind: Some("manual"),
                pending_manual: Some(vec!["a".to_string()]),
                kakao_ready: Some(false),
                ..RuntimeInfo::default()
            })),
            state_dir: tmp.path().join("daily-state"),
        });
        let Json(daily) = api_status(State(daily_state)).await;
        assert_eq!(daily["schedule"]["mode"], "daily");
        assert_eq!(daily["schedule"]["time"], "03:00");
        assert_eq!(daily["cycle_kind"], "manual");
        assert_eq!(daily["manual_pending"], true);
        assert_eq!(daily["kakao"]["ready"], false);
        assert_eq!(
            daily["schedule"]["interval_seconds"],
            serde_json::Value::Null
        );
        assert_eq!(daily["interval_seconds"], 60);

        let legacy_state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("legacy.yaml"),
            config: RwLock::new(Config::default()),
            runtime: Arc::new(RwLock::new(RuntimeInfo {
                schedule_mode: Some("legacy_interval".to_string()),
                schedule_interval_seconds: Some(300),
                ..RuntimeInfo::default()
            })),
            state_dir: tmp.path().join("legacy-state"),
        });
        let Json(legacy) = api_status(State(legacy_state)).await;
        assert_eq!(legacy["schedule"]["mode"], "legacy_interval");
        assert_eq!(legacy["schedule"]["time"], serde_json::Value::Null);
        assert_eq!(legacy["schedule"]["interval_seconds"], 300);
        assert_eq!(legacy["interval_seconds"], 60);
        assert_eq!(legacy["cycle_kind"], serde_json::Value::Null);
        assert_eq!(legacy["manual_pending"], false);
    }

    /// `/api/status` lists each blocked room with its cause, operator
    /// step and sightings, and the blocks a read without error cleared,
    /// read from `rooms-failing.json`.
    #[tokio::test]
    async fn status_lists_room_blockers_and_resolutions() {
        use crate::kakao::BlockerCause;
        let tmp = tempfile::tempdir().unwrap();
        let config: Config = serde_yaml::from_str(&format!(
            "sync_root: {}\nchats:\n  - {{name: Garden Club, enabled: true, priority: medium, send_allowed: false}}\n  - {{name: Chess Circle, enabled: true, priority: medium, send_allowed: false}}\n",
            tmp.path().join("bus").display()
        ))
        .unwrap();
        let state_dir = tmp.path().join("state");
        let now = jiff::civil::date(2026, 10, 9)
            .at(3, 17, 10, 0)
            .to_zoned_datetime(state::kst())
            .unwrap();
        let mut failing = state::RoomsFailing::default();
        let refusal = "driver refused: <garden> (2 rows titled; direct 1, group 1)";
        let blocked = Err((BlockerCause::OpenWindowSharedTitle, refusal.to_string()));
        failing.record("garden-club", blocked, "2026-10-09", &now);
        let missed = Err((BlockerCause::SearchMiss, "missed".to_string()));
        failing.record("chess-circle", missed, "2026-10-09", &now);
        failing.record("chess-circle", Ok(30), "2026-10-09", &now);
        failing.save(&state_dir).unwrap();
        let state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("config.yaml"),
            config: RwLock::new(config),
            runtime: Arc::new(RwLock::new(RuntimeInfo::default())),
            state_dir,
        });
        let Json(status) = api_status(State(state)).await;
        assert_eq!(
            status["room_blockers"],
            serde_json::json!([{
                "slug": "garden-club",
                "chat": "Garden Club",
                "cause": "open_window_shared_title",
                "detail": refusal,
                "first_seen": "2026-10-09T03:17:10+09:00",
                "last_seen": "2026-10-09T03:17:10+09:00",
                "count": 1,
                "nights": 0,
                "managed": true,
                "escalated": false,
                "escalated_at": null,
                "step": BlockerCause::OpenWindowSharedTitle.step(),
            }])
        );
        assert_eq!(
            status["room_resolved"],
            serde_json::json!([{
                "slug": "chess-circle",
                "chat": "Chess Circle",
                "cause": "search_miss",
                "blocked_since": "2026-10-09T03:17:10+09:00",
                "resolved_at": "2026-10-09T03:17:10+09:00",
                "read": 30,
            }])
        );
    }

    fn collect_state(tmp: &Path, runtime: RuntimeInfo) -> Arc<AppState> {
        let config: Config = serde_yaml::from_str(
            r#"
chats:
  - {name: "c", enabled: true, priority: low, send_allowed: false}
  - {name: "a", enabled: true, priority: high, send_allowed: false}
  - {name: "b", enabled: false, priority: high, send_allowed: false}
"#,
        )
        .unwrap();
        Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.join("config.yaml"),
            config: RwLock::new(config),
            runtime: Arc::new(RwLock::new(runtime)),
            state_dir: tmp.join("state"),
        })
    }

    #[tokio::test]
    async fn collect_queues_selected_rooms_in_priority_order() {
        let tmp = tempfile::tempdir().unwrap();
        let state = collect_state(tmp.path(), RuntimeInfo::default());
        state.config.write().unwrap().sync_root = tmp.path().join("bus").display().to_string();
        let (status, Json(body)) = api_collect(
            State(state.clone()),
            Some(Json(CollectBody {
                rooms: vec!["c".to_string(), "a".to_string()],
            })),
        )
        .await
        .expect("a queued manual run must be accepted");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["queued"], true);
        assert_eq!(body["rooms"], serde_json::json!(["a", "c"]));
        assert_eq!(body["state"], "queued");
        assert_eq!(body["operation_id"].as_str().unwrap().len(), 32);
        let Json(status) = api_status(State(state.clone())).await;
        assert_eq!(status["manual_active"]["id"], body["operation_id"]);
        assert_eq!(status["manual_active"]["selected"], 2);
        assert_eq!(status["manual_active"]["state"], "queued");
        assert!(status["last_manual"].is_null());
        let heartbeat = serde_json::to_value(&*state.runtime.read().unwrap()).unwrap();
        assert!(heartbeat.get("manual_active").is_none());
        assert!(heartbeat.get("last_manual").is_none());
        assert_eq!(
            state.runtime.read().unwrap().pending_manual.as_deref(),
            Some(["a".to_string(), "c".to_string()].as_slice())
        );
    }

    #[tokio::test]
    async fn collect_rejects_unmanaged_and_unknown_rooms() {
        let tmp = tempfile::tempdir().unwrap();
        let state = collect_state(tmp.path(), RuntimeInfo::default());
        for room in ["b", "zzz"] {
            let err = api_collect(
                State(state.clone()),
                Some(Json(CollectBody {
                    rooms: vec![room.to_string()],
                })),
            )
            .await
            .expect_err("only managed rooms are collectable");
            assert_eq!(err.0, StatusCode::BAD_REQUEST);
            assert!(err.1.contains(room), "unexpected error: {}", err.1);
            assert!(state.runtime.read().unwrap().pending_manual.is_none());
            assert!(state.runtime.read().unwrap().manual_active.is_none());
        }
    }

    #[tokio::test]
    async fn collect_is_refused_while_a_cycle_runs_or_a_request_is_pending() {
        let tmp = tempfile::tempdir().unwrap();
        for runtime in [
            RuntimeInfo {
                cycle_in_progress: true,
                ..RuntimeInfo::default()
            },
            RuntimeInfo {
                pending_manual: Some(vec!["a".to_string()]),
                ..RuntimeInfo::default()
            },
        ] {
            let state = collect_state(tmp.path(), runtime);
            let err = api_collect(State(state), None)
                .await
                .expect_err("a second collection must be refused");
            assert_eq!(err.0, StatusCode::CONFLICT);
            assert!(err.1.contains("collection cycle in progress"));
        }
    }

    #[tokio::test]
    async fn scan_is_refused_while_a_collection_cycle_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("config.yaml"),
            config: RwLock::new(Config::default()),
            runtime: Arc::new(RwLock::new(RuntimeInfo {
                cycle_in_progress: true,
                ..RuntimeInfo::default()
            })),
            state_dir: tmp.path().join("state"),
        });
        let err = api_rooms_scan(State(state))
            .await
            .expect_err("scan must be refused mid-cycle");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1 .0["message"]
            .as_str()
            .unwrap()
            .contains("collection cycle in progress"));
    }

    /// The cheap `cycle_in_progress` pre-check can pass right before the
    /// poller starts a cycle and takes the WORKFLOW lock. This test holds
    /// the lock directly (standing in for a just-started poller cycle) and
    /// confirms the handler still refuses: the guard acquired inside
    /// `spawn_blocking` (on another thread) must see the lock held and
    /// `try_lock` must return WouldBlock, not silently proceed.
    // Deliberately holds a std Mutex across .await: the test stands in for a
    // concurrently running poller cycle, on another "thread", not an actual
    // async task that needs to yield the lock.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn scan_is_refused_while_the_workflow_lock_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("config.yaml"),
            config: RwLock::new(Config::default()),
            runtime: Arc::new(RwLock::new(RuntimeInfo {
                cycle_in_progress: false,
                ..RuntimeInfo::default()
            })),
            state_dir: tmp.path().join("state"),
        });
        let _workflow = crate::kakao::WORKFLOW.lock().unwrap();
        let err = api_rooms_scan(State(state))
            .await
            .expect_err("scan must be refused while the workflow lock is held");
        assert_eq!(err.1 .0["code"], "automation_busy");
        assert!(err.1 .0["message"].as_str().unwrap().contains("unknown"));
    }

    #[tokio::test]
    async fn send_test_is_refused_while_a_collection_cycle_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("config.yaml"),
            config: RwLock::new(Config::default()),
            runtime: Arc::new(RwLock::new(RuntimeInfo {
                cycle_in_progress: true,
                ..RuntimeInfo::default()
            })),
            state_dir: tmp.path().join("state"),
        });
        let Json(response) = api_send_test(State(state), None).await;
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("collection cycle in progress"));
    }

    #[tokio::test]
    async fn send_test_is_refused_while_paused() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("config.yaml"),
            config: RwLock::new(Config::default()),
            runtime: Arc::new(RwLock::new(RuntimeInfo::default())),
            state_dir: tmp.path().join("state"),
        });
        state::set_paused(&state.state_dir, true).unwrap();
        let Json(response) = api_send_test(State(state), None).await;
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "send test blocked: relay is paused");
    }

    /// Saving flags never makes an ambiguous room sendable.
    #[tokio::test]
    async fn saving_flags_keeps_an_ambiguous_room_unsendable() {
        let tmp = tempfile::tempdir().unwrap();
        let bus = tmp.path().join("bus");
        let config: Config = serde_yaml::from_str(&format!(
            "sync_root: {}\nchats:\n  - {{name: Garden Club, enabled: true, priority: medium, send_allowed: false}}\n  - {{name: Chess Circle, enabled: true, priority: medium, send_allowed: false}}\n",
            bus.display()
        ))
        .unwrap();
        let entry = |name: &str, ambiguous: bool| crate::rooms::RoomEntry {
            name: name.to_string(),
            chat_id: None,
            last_message: None,
            slug: crate::rooms::slugify_base(name),
            managed: true,
            send_allowed: false,
            priority: "medium".to_string(),
            last_activity: None,
            scan_row: Some(0),
            ambiguous,
            kind: None,
            candidate_kinds: Vec::new(),
        };
        let file = crate::rooms::rooms_file(
            vec![entry("Garden Club", true), entry("Chess Circle", false)],
            0,
            1,
        );
        crate::rooms::write_rooms_file(&bus, &file).unwrap();
        let state = Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.path().join("config.yaml"),
            config: RwLock::new(config),
            runtime: Arc::new(RwLock::new(RuntimeInfo::default())),
            state_dir: tmp.path().join("state"),
        });
        let flags = ["Garden Club", "Chess Circle"].map(|name| RoomFlags {
            name: name.to_string(),
            managed: true,
            send_allowed: true,
            files_allowed: None,
            priority: None,
        });
        state.config.write().unwrap().send.enabled = true;
        state
            .config
            .read()
            .unwrap()
            .save(&state.config_path)
            .unwrap();
        let revision = rooms_revision(&state.config.read().unwrap());
        let _ = api_rooms_save(
            State(state.clone()),
            Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                rooms: flags.into(),
                revision: Some(revision),
            })),
        )
        .await
        .unwrap();
        let saved = crate::rooms::read_rooms_file(&bus).unwrap().unwrap();
        assert!(saved.rooms[0].ambiguous && !saved.rooms[0].send_allowed);
        assert!(saved.rooms[1].send_allowed);
        // The config keeps the operator's choice; only the published entry is held back.
        assert!(
            state
                .config
                .read()
                .unwrap()
                .chat("Garden Club")
                .unwrap()
                .send_allowed
        );
    }

    fn persistence_state(tmp: &Path) -> Arc<AppState> {
        let mut config: Config =
            serde_yaml::from_str(&format!("sync_root: {}", tmp.join("bus").display())).unwrap();
        set_room_config(&mut config, "Existing", true, Priority::Medium, false);
        config.save(&tmp.join("config.yaml")).unwrap();
        Arc::new(AppState {
            room_operation: RwLock::new(None),
            config_path: tmp.join("config.yaml"),
            config: RwLock::new(config),
            runtime: Arc::new(RwLock::new(RuntimeInfo::default())),
            state_dir: tmp.join("state"),
        })
    }

    #[test]
    fn dashboard_export_check_precedes_scan_and_all_window_input() {
        struct Scripts(std::cell::Cell<usize>);
        impl crate::kakao_window::ScriptRunner for Scripts {
            fn run_osascript(&self, _: &str) -> Result<String, String> {
                self.0.set(self.0.get() + 1);
                Ok("0".into())
            }
        }
        let scripts = Scripts(std::cell::Cell::new(0));
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let (client, driver) = add_rig(tmp.path(), &chats_dump(&[("Garden Club", "12")]), OPENED);
        let dir = state.state_dir.join("exports");
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("example.pending");
        std::fs::write(&marker, "Example Room").unwrap();
        let scan = || {
            state.ensure_chats_tab_with(&client, true, &scripts)?;
            client.chats_native()
        };
        for reply in ["unreadable", r#"{"clear":false}"#] {
            std::fs::write(driver.with_extension("check"), reply).unwrap();
            assert!(scan().unwrap_err().contains("Example Room"));
            assert_eq!(scripts.0.get(), 0);
        }
        std::fs::write(driver.with_extension("check"), r#"{"clear":true}"#).unwrap();
        scan().unwrap();
        assert!(marker.exists());
        let calls = args_of(&driver);
        assert_eq!(
            &calls[..4],
            ["export-check", "export-check", "export-check", "tab"]
        );
        assert_eq!(calls.len(), 5);
        assert!(calls[4].starts_with("chats --limit "));
        assert_eq!(scripts.0.get(), 2);
        std::fs::remove_file(marker).unwrap();
        scan().unwrap();
        assert_eq!(&args_of(&driver)[5..], &calls[3..]);
    }

    #[test]
    fn rename_and_add_classify_driver_accessibility_before_scan_failure() {
        let refusal = "accessibility permission is not granted for agent-kakao-driver";
        let scan = "exact room validation failed: the chats scan failed: agent-kakao-driver chats:";
        for detail in [refusal.to_string(), format!("{scan} {refusal}")] {
            assert_eq!(
                validation_error_code(&detail),
                "permission_or_accessibility"
            );
        }
        assert_eq!(
            validation_error_code(&format!("{scan} no reply")),
            "scan_failed"
        );
    }

    #[tokio::test]
    async fn collection_contention_is_visible_and_refuses_rename_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let app = persistence_state(tmp.path());
        let dir = &app.state_dir;
        let config = app.config.read().unwrap().clone();
        let mut file = crate::rooms::rooms_file(vec![], 0, 1);
        upsert_room(&mut file, &config, "Existing");
        let (next, slug) = prepare_rename(&config, &mut file, "Existing", "Next").unwrap();
        let original = std::fs::read_to_string(&app.config_path).unwrap();
        let held = state::collection_lock(dir).unwrap();
        let rename = || {
            crate::room_rename::commit(
                dir,
                &app.config_path,
                &next,
                &file,
                original.clone(),
                ("Existing", "Next"),
                &slug,
            )
        };
        assert!(rename().unwrap_err().contains("another collector"));
        assert!(!crate::room_rename::pending(dir));
        assert!(!dir.join("dedupe.json").exists());
        assert_eq!(std::fs::read_to_string(&app.config_path).unwrap(), original);

        let client = KakaoClient::new(tmp.path().join("unused-driver"));
        let run = || crate::poller::run_manual_cycle(&config, &[], &client, dir, &app.runtime);
        assert!(run().collection_blocked);
        let Json(status) = api_status(State(app.clone())).await;
        let reason = status["kakao"]["block"].as_str().unwrap();
        assert!(reason.contains("stop the extra relay"));
        assert!(status["last_error"].as_str().unwrap().contains(reason));
        state::refresh_contention(dir, &app.runtime);
        assert!(app.runtime.read().unwrap().collection_error.is_some());
        drop(held);
        state::refresh_contention(dir, &app.runtime);
        let Json(status) = api_status(State(app.clone())).await;
        assert!(status["kakao"]["block"].is_null());
        assert!(status["last_error"].as_str().unwrap().contains(reason));
        assert!(!run().collection_blocked);
        let Json(status) = api_status(State(app.clone())).await;
        assert!(status["kakao"]["block"].is_null());
        rename().unwrap();
    }

    #[test]
    fn rename_before_journal_does_not_recommend_moving_the_config() {
        let tmp = tempfile::tempdir().unwrap();
        let app = persistence_state(tmp.path());
        let config = app.config.read().unwrap().clone();
        let mut file = crate::rooms::rooms_file(vec![], 0, 1);
        upsert_room(&mut file, &config, "Existing");
        let (next, slug) = prepare_rename(&config, &mut file, "Existing", "Next").unwrap();
        let original = std::fs::read_to_string(&app.config_path).unwrap();
        let edited = format!("{original}\n# manual edit\n");
        std::fs::write(&app.config_path, &edited).unwrap();
        let error = crate::room_rename::commit(
            &app.state_dir,
            &app.config_path,
            &next,
            &file,
            original,
            ("Existing", "Next"),
            &slug,
        )
        .unwrap_err();
        assert!(!crate::room_rename::pending(&app.state_dir));
        assert_eq!(std::fs::read_to_string(&app.config_path).unwrap(), edited);
        assert!(error.contains("Reload the relay"));
        assert!(!error.contains(crate::room_rename::EDIT_STEP));
    }

    #[tokio::test]
    async fn pending_rename_is_visible_and_refuses_manual_collection() {
        let tmp = tempfile::tempdir().unwrap();
        let app = persistence_state(tmp.path());
        std::fs::create_dir_all(&app.state_dir).unwrap();
        let config = app.config.read().unwrap().clone();
        let bus = config.sync_root();
        let registry = bus.join("rooms/rooms.json");
        std::fs::create_dir_all(&registry).unwrap();
        let mut file = crate::rooms::rooms_file(vec![], 0, 1);
        upsert_room(&mut file, &config, "Existing");
        let (next, slug) = prepare_rename(&config, &mut file, "Existing", "Next").unwrap();
        // The four state writes succeed. A directory at the destination
        // refuses publication of the registry and leaves the journal intact.
        assert!(crate::room_rename::commit(
            &app.state_dir,
            &app.config_path,
            &next,
            &file,
            std::fs::read_to_string(&app.config_path).unwrap(),
            ("Existing", "Next"),
            &slug,
        )
        .is_err());
        assert!(crate::room_rename::pending(&app.state_dir));
        for _ in 0..2 {
            assert!(crate::poller::rename_blocks_collection(
                &app.state_dir,
                &app.runtime
            ));
        }
        let Json(status) = api_status(State(app.clone())).await;
        assert_eq!(status["rename_pending"], true);
        assert_eq!(status["kakao"]["block"], crate::room_rename::BLOCK);
        assert_eq!(app.runtime.read().unwrap().errors.len(), 1);
        let (code, _) = api_collect(State(app.clone()), None).await.unwrap_err();
        assert_eq!(code, StatusCode::CONFLICT);
        assert!(app.runtime.read().unwrap().pending_manual.is_none());
        state::write_heartbeat(&config, &app.state_dir, &app.runtime.read().unwrap()).unwrap();
        let heartbeat: serde_json::Value =
            crate::room_rename::read(&bus.join("status/relay.json")).unwrap();
        assert!(heartbeat["last_error"]
            .as_str()
            .unwrap()
            .contains(crate::room_rename::BLOCK));
        let log = std::fs::read_to_string(app.state_dir.join("relay.log")).unwrap();
        assert_eq!(log.matches(crate::room_rename::BLOCK).count(), 1);
        std::fs::remove_dir(&registry).unwrap();
        crate::room_rename::recover_rename(&app.state_dir, &app.config_path).unwrap();
        assert!(!crate::poller::rename_blocks_collection(
            &app.state_dir,
            &app.runtime
        ));
        assert!(Config::load(&app.config_path)
            .unwrap()
            .chat("Next")
            .is_some());
        assert_eq!(
            crate::rooms::read_rooms_file(&bus).unwrap().unwrap().rooms[0].slug,
            slug
        );
    }

    #[test]
    fn scan_before_rename_preserves_source_slug_and_blocker_mapping() {
        let mut config = Config::default();
        set_room_config(&mut config, "Alpha!", true, Priority::Medium, false);
        let mut previous = crate::rooms::rooms_file(vec![], 0, 1);
        upsert_room(&mut previous, &config, "Alpha!");
        let original = previous.rooms[0].slug.clone();
        let scan = crate::rooms::JoinedScan {
            rooms: vec![crate::rooms::ScanRow {
                title: "Alpha".into(),
                chat_id: "synthetic".into(),
                last_message: None,
                last_activity: None,
                row: 0,
                kind: None,
            }],
            unnamed_rows: 0,
            passes: 1,
        };
        let mut file =
            crate::rooms::rooms_file(crate::rooms::merge(&scan, &config, Some(&previous)), 0, 1);
        assert_eq!(
            file.rooms.iter().find(|r| r.slug == original).unwrap().name,
            "Alpha!"
        );
        let (next, slug) = prepare_rename(&config, &mut file, "Alpha!", "Alpha").unwrap();
        assert_eq!(slug, original);
        assert_eq!(
            crate::rooms::merge(&scan, &next, Some(&file))[0].slug,
            original
        );
    }

    #[test]
    fn rename_after_removal_scan_and_registration_keeps_the_filing_slug() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut config = Config::default();
        set_room_config(&mut config, "First", true, Priority::Medium, false);
        let mut file = crate::rooms::rooms_file(vec![], 0, 1);
        upsert_room(&mut file, &config, "First");
        let (mut config, original) = prepare_rename(&config, &mut file, "First", "Second").unwrap();
        config.chats.clear();
        let scan = crate::rooms::JoinedScan {
            rooms: vec![crate::rooms::ScanRow {
                title: "Second".into(),
                chat_id: "synthetic".into(),
                last_message: None,
                last_activity: None,
                row: 0,
                kind: None,
            }],
            unnamed_rows: 0,
            passes: 1,
        };
        let mut file =
            crate::rooms::rooms_file(crate::rooms::merge(&scan, &config, Some(&file)), 0, 1);
        let scanned = file.rooms[0].slug.clone();
        assert_ne!(scanned, original);
        set_room_config(&mut config, "Second", true, Priority::Medium, false);
        upsert_room(&mut file, &config, "Second");
        let check = |cfg: &Config, registry: &crate::rooms::RoomsFile, name: &str| {
            crate::rooms::write_rooms_file(root, registry).unwrap();
            assert_eq!(
                crate::rooms::read_rooms_file(root).unwrap().unwrap().rooms[0].slug,
                original
            );
            assert_eq!(cfg.renamed_slugs[name], original);
            assert_eq!(
                crate::poller::build_slug_map(cfg, root).unwrap()[name],
                original
            );
        };
        check(&config, &file, "Second");
        let mut damaged = file.clone();
        damaged.rooms[0].slug = scanned.clone();
        let mut other = damaged.rooms[0].clone();
        other.name = "Other".into();
        other.managed = false;
        other.slug = original.clone();
        damaged.rooms.push(other);
        let (action, detail) =
            prepare_rename(&config, &mut damaged, "Second", "Third").unwrap_err();
        assert_eq!(action, "scan_room_list_then_retry");
        assert!(detail.contains("shared source slug"));
        // Rename immediately on both a fresh registration and a stale registry.
        for slug in [original.clone(), scanned] {
            let mut registry = file.clone();
            registry.rooms[0].slug = slug;
            let (next, kept) = prepare_rename(&config, &mut registry, "Second", "Third").unwrap();
            assert_eq!(kept, original);
            check(&next, &registry, "Third");
        }
    }

    #[test]
    fn rename_moves_settings_and_state_and_refuses_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let app = persistence_state(tmp.path());
        let dir = &app.state_dir;
        std::fs::create_dir_all(dir).unwrap();
        let cfg = app.config.read().unwrap().clone();
        let mut file = crate::rooms::rooms_file(vec![], 0, 1);
        upsert_room(&mut file, &cfg, "Existing");
        let slug = file.rooms[0].slug.clone();
        let mut target = file.rooms[0].clone();
        target.slug = "unused".into();
        target.name = "Next".into();
        file.rooms.push(target);
        assert!(prepare_rename(&cfg, &mut file, "Existing", "Next").is_err());
        file.rooms[1].managed = false;
        file.rooms[1].ambiguous = true;
        assert!(prepare_rename(&cfg, &mut file, "Existing", "Next").is_err());
        file.rooms[1].ambiguous = false;
        let (next, kept) = prepare_rename(&cfg, &mut file, "Existing", "Next").unwrap();
        assert_eq!(slug, kept);
        assert_eq!(file.rooms.len(), 1);
        let mut last = state::LastRead::default();
        let day = crate::rooms::today_local();
        last.record(&slug, "Existing", day);
        last.save(dir).unwrap();
        let mut failing = state::RoomsFailing::default();
        failing.rooms.insert(slug.clone(), Default::default());
        failing.save(dir).unwrap();
        std::fs::write(
            dir.join("dedupe.json"),
            r#"{"rings":{"Existing":["hash"]},"retry":{"Existing":["failed"]}}"#,
        )
        .unwrap();
        crate::room_rename::commit(
            dir,
            &app.config_path,
            &next,
            &file,
            std::fs::read_to_string(&app.config_path).unwrap(),
            ("Existing", "Next"),
            &slug,
        )
        .unwrap();
        let saved = Config::load(&app.config_path).unwrap();
        assert!(saved.chat("Next").unwrap().enabled && saved.chat("Existing").is_none());
        assert_eq!(state::LastRead::load(dir).date_of(&slug, "Next"), Some(day));
        assert!(state::RoomsFailing::load(dir).rooms.is_empty());
        let store = crate::poller::DedupeStore::load(dir).unwrap();
        assert!(store.seen("Next", "hash"));
        store.save(dir).unwrap();
        let data: serde_json::Value = crate::room_rename::read(&dir.join("dedupe.json")).unwrap();
        assert_eq!(data["retry"]["Next"][0], "failed");
        assert_eq!(
            crate::rooms::read_rooms_file(&saved.sync_root())
                .unwrap()
                .unwrap()
                .rooms[0]
                .slug,
            slug
        );
    }

    #[test]
    fn revision_contains_settings_and_policy_but_not_tokens_or_discovery() {
        let mut config = Config::default();
        set_room_config(&mut config, "Existing", true, Priority::Medium, false);
        let revision = rooms_revision(&config);
        config.ui.token = Some("private-token".into());
        assert_eq!(rooms_revision(&config), revision);
        config.chats[0].priority = Priority::High;
        assert_ne!(rooms_revision(&config), revision);
        config.chats[0].priority = Priority::Medium;
        config.send.enabled = true;
        assert_ne!(rooms_revision(&config), revision);
        config.send.enabled = false;
        config.files.enabled = true;
        assert_ne!(rooms_revision(&config), revision);
        assert!(!revision.contains("private-token"));
    }

    #[test]
    fn discovered_entry_upsert_preserves_identity_and_observed_metadata() {
        let mut config = Config::default();
        set_room_config(&mut config, "Existing", true, Priority::High, false);
        let mut entry: crate::rooms::RoomEntry = serde_json::from_value(serde_json::json!({
            "name":"Existing", "slug":"legacy-existing", "chat_id":"observed-id",
            "managed":false,"send_allowed":false,"priority":"medium", "scan_row":7,
            "last_activity":"2026-10-01","kind":"group","candidate_kinds":["group"]
        }))
        .unwrap();
        entry.last_message = Some("private fixture body".into());
        let mut file = crate::rooms::rooms_file(vec![entry], 3, 2);
        upsert_room(&mut file, &config, "Existing");
        let room = &file.rooms[0];
        assert!(room.managed && !room.send_allowed);
        assert_eq!(room.priority, "high");
        assert_eq!(room.slug, "legacy-existing");
        assert_eq!(room.chat_id.as_deref(), Some("observed-id"));
        assert_eq!(room.scan_row, Some(7));
        assert_eq!(room.kind, Some(RoomKind::Group));
        assert_eq!(room.last_message.as_deref(), Some("private fixture body"));
    }

    #[tokio::test]
    async fn configured_add_is_idempotent_even_with_pending_collection() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        {
            let mut config = state.config.write().unwrap();
            config.chats[0].priority = Priority::High;
            config.chats[0].send_allowed = true;
            config.chats[0].kind = Some(RoomKind::Group);
        }
        state.runtime.write().unwrap().cycle_in_progress = true;
        let before = rooms_revision(&state.config.read().unwrap());
        let Json(result) = api_rooms_add(
            State(state.clone()),
            Json(AddRoomBody {
                name: " Existing ".into(),
                priority: Some("low".into()),
                kind: Some(RoomKind::Group),
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["registration"]["status"], "already_registered");
        assert_eq!(
            result["operation_id"],
            result["registration"]["operation_id"]
        );
        assert_eq!(result["revision"], before);
        assert!(state.room_operation.read().unwrap().is_none());
        let error = api_rooms_add(
            State(state.clone()),
            Json(AddRoomBody {
                name: "Existing".into(),
                priority: None,
                kind: Some(RoomKind::Direct),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.1 .0["code"], "kind_conflict");
        assert_eq!(rooms_revision(&state.config.read().unwrap()), before);
    }

    #[test]
    fn failed_registry_write_rolls_back_only_its_own_config_transaction() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        let previous = state.config.read().unwrap().clone();
        let mut next = previous.clone();
        set_room_config(&mut next, "Another", true, Priority::High, false);
        let file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        let error = persist_room_state_with(
            &state,
            &previous,
            &next,
            Some(&file),
            |config| config.save(&state.config_path),
            |_| Err("fixture registry refusal".into()),
        )
        .unwrap_err();
        assert!(!error.committed);
        assert_eq!(
            rooms_revision(&state.config.read().unwrap()),
            rooms_revision(&previous)
        );
        assert_eq!(
            rooms_revision(&Config::load(&state.config_path).unwrap()),
            rooms_revision(&previous)
        );
        // The next successful transaction reads the recovered current state.
        persist_room_state(&state, &previous, &next, Some(&file)).unwrap();
        assert!(state.config.read().unwrap().chat("Another").is_some());
    }

    #[test]
    fn room_persistence_refuses_a_stale_cached_config() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        state.config.write().unwrap().send.enabled = true;
        let previous = state.config.read().unwrap().clone();
        let mut next = previous.clone();
        next.chats[0].priority = Priority::High;
        let file = crate::rooms::rooms_file(Vec::new(), 0, 0);

        let error = persist_room_state(&state, &previous, &next, Some(&file)).unwrap_err();

        assert!(!error.committed);
        assert!(error.detail.contains("Config changed on disk"));
        let saved = Config::load(&state.config_path).unwrap();
        assert!(!saved.send.enabled);
        assert_eq!(saved.chats[0].priority, previous.chats[0].priority);
    }

    #[test]
    fn rollback_failure_reports_partial_commit_and_matches_disk_config() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
        let previous = state.config.read().unwrap().clone();
        let mut next = previous.clone();
        next.chats[0].priority = Priority::High;
        let file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        let mut writes = 0;
        let error = persist_room_state_with(
            &state,
            &previous,
            &next,
            Some(&file),
            |config| {
                writes += 1;
                if writes == 2 {
                    Err("fixture rollback refusal".into())
                } else {
                    config.save(&state.config_path)
                }
            },
            |_| Err("fixture registry refusal".into()),
        )
        .unwrap_err();
        assert!(error.committed);
        assert!(error.detail.contains("rollback also failed"));
        assert_eq!(
            rooms_revision(&state.config.read().unwrap()),
            rooms_revision(&next)
        );
        assert_eq!(
            rooms_revision(&Config::load(&state.config_path).unwrap()),
            rooms_revision(&next)
        );
    }

    #[test]
    fn commit_lock_prevents_scan_publication_from_using_an_old_settings_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let mut rows = crate::rooms::JoinedScan {
            rooms: Vec::new(),
            unnamed_rows: 0,
            passes: 1,
        };
        rows.rooms.push(crate::rooms::ScanRow {
            title: "Existing".into(),
            chat_id: "row-1".into(),
            last_message: None,
            last_activity: None,
            row: 0,
            kind: Some(RoomKind::Group),
        });
        for (index, title) in ["Scanned Alpha", "Scanned Beta"].into_iter().enumerate() {
            rows.rooms.push(crate::rooms::ScanRow {
                title: title.into(),
                chat_id: format!("extra-{index}"),
                last_message: None,
                last_activity: None,
                row: index as u32 + 1,
                kind: Some(RoomKind::Direct),
            });
        }
        let old = state.config.read().unwrap().clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (publish_tx, publish_rx) = std::sync::mpsc::channel();
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || {
            ready_tx.send(()).unwrap(); // Long scan obtained rows under old config.
            publish_rx.recv().unwrap();
            let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
            let latest = worker_state.config.read().unwrap().clone();
            crate::rooms::publish_joined(&latest.sync_root(), &rows, &latest).unwrap()
        });
        ready_rx.recv().unwrap();
        {
            let _commit = ROOM_COMMIT.lock().unwrap_or_else(|e| e.into_inner());
            let mut next = old.clone();
            next.chats[0].priority = Priority::High;
            let file = crate::rooms::rooms_file(Vec::new(), 0, 0);
            persist_room_state(&state, &old, &next, Some(&file)).unwrap();
        }
        publish_tx.send(()).unwrap();
        let file = worker.join().unwrap();
        assert_eq!(file.rooms[0].priority, "high");
        assert_eq!(
            state.config.read().unwrap().chats[0].priority,
            Priority::High
        );
    }

    #[test]
    fn legacy_save_payload_keeps_missing_revision_explicit() {
        let payload: SaveRoomsPayload = serde_json::from_value(serde_json::json!([
            {"name":"Existing","managed":true,"send_allowed":false,"priority":"high"}
        ]))
        .unwrap();
        assert!(matches!(payload, SaveRoomsPayload::Legacy(_)));
        let versioned: SaveRoomsPayload = serde_json::from_value(serde_json::json!({
            "rooms":[],"revision":"observed-revision"
        }))
        .unwrap();
        assert!(matches!(versioned, SaveRoomsPayload::Versioned(_)));
    }

    #[test]
    fn two_add_commits_preserve_each_other_and_failed_later_write_cannot_undo_them() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        for name in ["Alpha", "Beta"] {
            let _commit = ROOM_COMMIT
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let previous = state.config.read().unwrap().clone();
            let mut next = previous.clone();
            set_room_config(&mut next, name, true, Priority::Medium, false);
            let mut file = crate::rooms::read_rooms_file(&next.sync_root())
                .unwrap()
                .unwrap_or_else(|| crate::rooms::rooms_file(Vec::new(), 0, 0));
            for chat in &next.chats {
                upsert_room(&mut file, &next, &chat.name);
            }
            persist_room_state(&state, &previous, &next, Some(&file)).unwrap();
        }
        let _commit = ROOM_COMMIT
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = state.config.read().unwrap().clone();
        let mut failed = previous.clone();
        set_room_config(&mut failed, "Gamma", true, Priority::High, false);
        let file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        let error = persist_room_state_with(
            &state,
            &previous,
            &failed,
            Some(&file),
            |config| config.save(&state.config_path),
            |_| Err("fixture later write failure".into()),
        )
        .unwrap_err();
        assert!(!error.committed);
        let disk = Config::load(&state.config_path).unwrap();
        for name in ["Alpha", "Beta"] {
            assert!(disk.chat(name).is_some());
        }
        assert!(disk.chat("Gamma").is_none());
        let registry = crate::rooms::read_rooms_file(&disk.sync_root())
            .unwrap()
            .unwrap();
        for name in ["Alpha", "Beta"] {
            assert!(registry
                .rooms
                .iter()
                .any(|room| room.name == name && room.managed));
        }
    }

    #[test]
    fn two_save_snapshots_cannot_both_match_after_the_first_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let _commit = ROOM_COMMIT
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = state.config.read().unwrap().clone();
        let first_revision = rooms_revision(&previous);
        let second_revision = first_revision.clone();
        let mut next = previous.clone();
        next.chats[0].priority = Priority::High;
        let mut file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        upsert_room(&mut file, &next, "Existing");
        persist_room_state(&state, &previous, &next, Some(&file)).unwrap();
        let current_revision = rooms_revision(&state.config.read().unwrap());
        assert_ne!(
            current_revision, second_revision,
            "the delayed second Save must conflict"
        );
        assert_eq!(
            crate::rooms::read_rooms_file(&next.sync_root())
                .unwrap()
                .unwrap()
                .rooms[0]
                .priority,
            "high"
        );
    }

    #[test]
    fn observed_kind_metadata_is_unknown_for_legacy_cache_and_complete_for_twins() {
        let legacy: crate::rooms::RoomEntry = serde_json::from_value(serde_json::json!({
            "name":"Twin", "slug":"twin", "managed":false,"send_allowed":false,"priority":"medium"
        }))
        .unwrap();
        let legacy_file = crate::rooms::rooms_file(vec![legacy], 0, 1);
        let views = room_views(
            &Config::default(),
            Some(&legacy_file),
            &RuntimeInfo::default(),
        );
        assert_eq!(views[0].kind, None);
        assert!(views[0].candidate_kinds.is_empty());
        let scan = crate::rooms::JoinedScan {
            rooms: [RoomKind::Direct, RoomKind::Group]
                .into_iter()
                .enumerate()
                .map(|(index, kind)| crate::rooms::ScanRow {
                    title: "Twin".into(),
                    chat_id: format!("twin-{index}"),
                    last_message: None,
                    last_activity: None,
                    row: index as u32,
                    kind: Some(kind),
                })
                .collect(),
            unnamed_rows: 0,
            passes: 1,
        };
        let entries = crate::rooms::merge(&scan, &Config::default(), None);
        assert!(entries[0].ambiguous);
        assert_eq!(entries[0].kind, None);
        assert_eq!(
            entries[0].candidate_kinds,
            [RoomKind::Direct, RoomKind::Group]
        );
    }

    /// The dashboard's Stop collecting is a save of one room. The room
    /// keeps its slug, the flag goes at once, and dedupe state is not touched.
    #[tokio::test]
    async fn turning_an_escalated_room_off_keeps_its_slug_and_dedupe_state() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let (config, sync_root) = {
            let config = state.config.read().unwrap();
            (config.clone(), config.sync_root())
        };
        let mut file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        upsert_room(&mut file, &config, "Existing");
        file.rooms[0].slug = "kept-slug".to_string();
        crate::rooms::write_rooms_file(&sync_root, &file).unwrap();
        std::fs::create_dir_all(&state.state_dir).unwrap();
        let dedupe = state.state_dir.join("dedupe.json");
        std::fs::write(&dedupe, "untouched").unwrap();
        let mut failing = state::RoomsFailing::default();
        let now = state::now_local();
        for night in ["2026-12-01", "2026-12-02", "2026-12-03"] {
            let missed = Err((crate::kakao::BlockerCause::SearchMiss, "missed".into()));
            failing.record("kept-slug", missed, night, &now);
            failing.count_night("kept-slug", night, &now);
        }
        failing.save(&state.state_dir).unwrap();

        for (managed, escalated) in [(true, true), (false, false), (true, true)] {
            let (revision, chat) = {
                let config = state.config.read().unwrap();
                (rooms_revision(&config), config.chats[0].clone())
            };
            let Json(saved) = api_rooms_save(
                State(state.clone()),
                Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                    rooms: vec![RoomFlags {
                        name: "Existing".into(),
                        managed,
                        send_allowed: chat.send_allowed,
                        files_allowed: None,
                        priority: Some(chat.priority.as_str().into()),
                    }],
                    revision: Some(revision),
                })),
            )
            .await
            .unwrap();
            assert_eq!(saved["rooms"][0]["managed"], managed);
            assert_eq!(saved["rooms"][0]["slug"], "kept-slug");
            let Json(status) = api_status(State(state.clone())).await;
            assert_eq!(status["room_blockers"][0]["escalated"], escalated);
            assert_eq!(status["room_blockers"][0]["nights"], 3);
            assert_eq!(std::fs::read(&dedupe).unwrap(), b"untouched");
        }
    }

    #[tokio::test]
    async fn save_api_rejects_missing_and_stale_revisions_without_touching_stores() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let bytes = std::fs::read(&state.config_path).unwrap();
        let missing = api_rooms_save(State(state.clone()), Json(SaveRoomsPayload::Legacy(vec![])))
            .await
            .unwrap_err();
        assert_eq!(missing.0, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(missing.1 .0["code"], "revision_required");
        let stale = api_rooms_save(
            State(state.clone()),
            Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                rooms: vec![],
                revision: Some("stale".into()),
            })),
        )
        .await
        .unwrap_err();
        assert_eq!(stale.0, StatusCode::CONFLICT);
        assert_eq!(stale.1 .0["code"], "revision_conflict");
        assert_eq!(std::fs::read(&state.config_path).unwrap(), bytes);
        assert!(!state
            .config
            .read()
            .unwrap()
            .sync_root()
            .join("rooms/rooms.json")
            .exists());
    }

    #[tokio::test]
    async fn save_api_refuses_a_new_grant_for_a_disabled_room() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let mut config = state.config.read().unwrap().clone();
        config.send.enabled = true;
        config.chats[0].enabled = false;
        config.chats[0].send_allowed = false;
        config.save(&state.config_path).unwrap();
        *state.config.write().unwrap() = config.clone();
        let error = api_rooms_save(
            State(state.clone()),
            Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                rooms: vec![RoomFlags {
                    name: config.chats[0].name.clone(),
                    managed: false,
                    send_allowed: true,
                    files_allowed: None,
                    priority: None,
                }],
                revision: Some(rooms_revision(&config)),
            })),
        )
        .await
        .unwrap_err();
        assert_eq!(error.0, StatusCode::FORBIDDEN);
        assert_eq!(error.1 .0["code"], "room_disabled");
        assert!(!Config::load(&state.config_path).unwrap().chats[0].send_allowed);
    }

    async fn save_file_permission(
        state: &Arc<AppState>,
        revision: &str,
        allowed: bool,
    ) -> Result<Json<serde_json::Value>, RoomError> {
        let body = serde_json::json!({
            "rooms": [{"name": "Existing", "managed": true, "send_allowed": false,
                       "files_allowed": allowed}],
            "revision": revision,
        });
        api_rooms_save(
            State(state.clone()),
            Json(serde_json::from_value(body).unwrap()),
        )
        .await
    }

    #[tokio::test]
    async fn file_grants_require_current_consent_and_one_enabled_registered_room() {
        for case in [
            "global_off",
            "room_off",
            "ambiguous",
            "duplicate",
            "missing",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let state = persistence_state(tmp.path());
            let mut config = state.config.read().unwrap().clone();
            config.files.enabled = case != "global_off";
            config.chats[0].enabled = case != "room_off";
            config.save(&state.config_path).unwrap();
            *state.config.write().unwrap() = config.clone();
            let mut file = crate::rooms::rooms_file(vec![], 0, 0);
            upsert_room(&mut file, &config, "Existing");
            match case {
                "ambiguous" => file.rooms[0].ambiguous = true,
                "duplicate" => file.rooms.push(file.rooms[0].clone()),
                "missing" => file.rooms.clear(),
                _ => {}
            }
            crate::rooms::write_rooms_file(&config.sync_root(), &file).unwrap();
            let before = std::fs::read(&state.config_path).unwrap();
            let registry = config.sync_root().join("rooms/rooms.json");
            let registry_before = std::fs::read(&registry).unwrap();
            let error = save_file_permission(&state, &rooms_revision(&config), true)
                .await
                .unwrap_err();
            assert_eq!(error.0, StatusCode::FORBIDDEN, "{case}");
            assert!(!state.config.read().unwrap().chats[0].files_allowed);
            assert_eq!(std::fs::read(&state.config_path).unwrap(), before);
            assert_eq!(std::fs::read(&registry).unwrap(), registry_before);
        }
    }

    #[tokio::test]
    async fn file_permission_save_reload_and_revocation_gate_the_next_fake_cycle() {
        use crate::poller::tests::{dialog_cycle, dialog_rig};
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let (mut config, client, _) = dialog_rig(tmp.path(), &["Existing", "Other"]);
        let mut file = crate::rooms::rooms_file(vec![], 0, 0);
        for chat in &mut config.chats {
            chat.files_allowed = false;
        }
        for chat in &config.chats {
            upsert_room(&mut file, &config, &chat.name);
        }
        crate::rooms::write_rooms_file(&config.sync_root(), &file).unwrap();
        config.save(&state.config_path).unwrap();
        *state.config.write().unwrap() = config.clone();
        let revision = rooms_revision(&config);
        let Json(saved) = save_file_permission(&state, &revision, true).await.unwrap();
        assert_eq!(saved["files_enabled"], true);
        assert_eq!(saved["files_download_dir_configured"], true);
        assert_eq!(saved["rooms"][0]["files_allowed"], true);
        assert_eq!(saved["rooms"][1]["files_allowed"], false);
        let stale = save_file_permission(&state, &revision, false)
            .await
            .unwrap_err();
        assert_eq!(stale.1 .0["code"], "revision_conflict");
        let granted = Config::load(&state.config_path).unwrap();
        assert!(granted.chats[0].files_allowed);
        assert!(!granted.chats[1].files_allowed);
        // The fake refuses the press before a dialog opens. No pending confirmation
        // or captured file can suppress a second press and mask a failed revoke.
        let refusal = "agent-kakao-driver press-save: [REFUSED] a dialog is open on the room's window ('Existing')";
        let (calls, _, runtime) =
            dialog_cycle(tmp.path(), &granted, &client, None, Some(refusal.into()));
        assert_eq!(calls.iter().filter(|call| *call == "save").count(), 1);
        assert!(runtime.files_awaiting_confirmation.is_empty());
        let Json(saved) = save_file_permission(&state, &rooms_revision(&granted), false)
            .await
            .unwrap();
        assert_eq!(saved["rooms"][0]["files_allowed"], false);
        let revoked = Config::load(&state.config_path).unwrap();
        let (calls, room, _) = dialog_cycle(tmp.path(), &revoked, &client, None, None);
        assert!(room.read > 0);
        assert!(!calls.iter().any(|call| call == "save"));
    }

    #[tokio::test]
    async fn saving_rooms_preserves_the_export_grant_and_leaves_new_rooms_off() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let mut config = state.config.read().unwrap().clone();
        config.export.enabled = true;
        config.chats[0].export_allowed = true;
        set_room_config(&mut config, "New", true, Priority::Medium, false);
        config.save(&state.config_path).unwrap();
        *state.config.write().unwrap() = config.clone();
        let body = serde_json::json!({
            "rooms": [
                {"name": "Existing", "managed": true, "priority": "high", "send_allowed": false},
                {"name": "New", "managed": true, "priority": "low", "send_allowed": false}
            ],
            "revision": rooms_revision(&config),
        });
        let Json(saved) = api_rooms_save(
            State(state.clone()),
            Json(serde_json::from_value(body).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(saved["saved"], 2);
        let saved = Config::load(&state.config_path).unwrap();
        assert!(saved.export.allows(saved.chat("Existing").unwrap()));
        assert!(!saved.chat("New").unwrap().export_allowed);
    }

    #[tokio::test]
    async fn legacy_fields_preserve_permissions_and_files_can_be_revoked_while_off() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        state.config.write().unwrap().chats[0].send_allowed = true;
        state.config.write().unwrap().chats[0].files_allowed = true;
        state
            .config
            .read()
            .unwrap()
            .save(&state.config_path)
            .unwrap();
        let revision = rooms_revision(&state.config.read().unwrap());
        let error = api_rooms_save(
            State(state.clone()),
            Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                rooms: vec![RoomFlags {
                    name: "Existing".into(),
                    managed: true,
                    send_allowed: false,
                    files_allowed: None,
                    priority: Some("high".into()),
                }],
                revision: Some(revision.clone()),
            })),
        )
        .await
        .unwrap_err();
        assert_eq!(error.0, StatusCode::FORBIDDEN);
        assert_eq!(error.1 .0["code"], "sending_disabled");
        let body = serde_json::json!({
            "rooms": [{"name": "Existing", "managed": true, "priority": "high", "send_allowed": true}],
            "revision": revision,
        });
        let submit = |body| {
            api_rooms_save(
                State(state.clone()),
                Json(serde_json::from_value(body).unwrap()),
            )
        };
        let Json(result) = submit(body.clone()).await.unwrap();
        assert_eq!(result["saved"], 1);
        assert!(!state.config.read().unwrap().send.enabled);
        assert!(state.config.read().unwrap().chats[0].send_allowed);
        assert_eq!(result["files_enabled"], false);
        assert_eq!(result["rooms"][0]["files_allowed"], true);
        let mut revoke = body;
        revoke["revision"] = result["revision"].clone();
        revoke["rooms"][0]["files_allowed"] = false.into();
        let Json(result) = submit(revoke).await.unwrap();
        assert_eq!(result["rooms"][0]["files_allowed"], false);
        assert!(Config::load(&state.config_path).unwrap().chats[0].send_allowed);
    }

    #[tokio::test]
    async fn registration_blocks_any_pending_confirmation_before_driver_resolution() {
        for awaiting in [
            crate::files::AWAITING_CONFIRMATION,
            crate::files::AWAITING_PRESS_UNKNOWN,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let state = persistence_state(tmp.path());
            let pending = serde_json::json!({"rings":{},"pending":{"Protected":[{
                "key":"fixture-key","slug":"protected","name":"fixture.pdf","size_label":"1KB",
                "pressed_at":"2026-10-09T12:00:00+09:00","awaiting":awaiting
            }]}});
            crate::atomic_file::write_atomic(
                &state.state_dir.join("files.json"),
                pending.to_string().as_bytes(),
            )
            .unwrap();
            let config_bytes = std::fs::read(&state.config_path).unwrap();
            let error = api_rooms_add(
                State(state.clone()),
                Json(AddRoomBody {
                    name: "New Room".into(),
                    priority: None,
                    kind: None,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(error.1 .0["code"], "file_confirmation_pending");
            assert_eq!(error.1 .0["stage"], "prepare");
            assert_eq!(error.1 .0["committed"], false);
            assert_eq!(std::fs::read(&state.config_path).unwrap(), config_bytes);
            assert!(crate::files::any_awaiting(&state.state_dir));
        }
    }

    #[tokio::test]
    async fn pending_photo_journal_refuses_scan_registration_rename_and_send_test() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        std::fs::create_dir_all(&state.state_dir).unwrap();
        std::fs::write(state.state_dir.join("forbid-native-input"), b"").unwrap();
        let photo_journal = state.state_dir.join("photo-pending.json");
        std::fs::write(&photo_journal, b"{ malformed synthetic photo journal").unwrap();
        let mut permissions = std::fs::metadata(&photo_journal).unwrap().permissions();
        permissions.set_mode(0o0);
        std::fs::set_permissions(&photo_journal, permissions).unwrap();
        assert!(crate::files::photos::pending(&state.state_dir));

        let assert_photo_review = |(status, Json(body)): &RoomError| {
            assert_eq!(*status, StatusCode::CONFLICT);
            assert_eq!(body["code"], "photo_review_required");
            assert_eq!(body["message"], crate::files::photos::REVIEW);
            assert_eq!(body["action"], "review_photo_pending");
        };

        let scan = api_rooms_scan(State(state.clone()))
            .await
            .expect_err("scan must stop before resolving a client");
        assert_photo_review(&scan);

        for name in ["New synthetic room", "Existing"] {
            let registration = api_rooms_add(
                State(state.clone()),
                Json(AddRoomBody {
                    name: name.into(),
                    priority: None,
                    kind: None,
                }),
            )
            .await
            .expect_err("new and idempotent registration must both stop");
            assert_photo_review(&registration);
        }

        let revision = rooms_revision(&state.config.read().unwrap());
        let rename = api_rooms_rename(
            State(state.clone()),
            Json(RenameRoom {
                old: "Existing".into(),
                new: "Renamed synthetic room".into(),
                revision,
            }),
        )
        .await
        .expect_err("rename must stop before resolving a client");
        assert_photo_review(&rename);

        let Json(send_test) = api_send_test(State(state), None).await;
        assert_eq!(send_test["ok"], false);
        assert_eq!(send_test["error"], crate::files::photos::REVIEW);
    }

    #[tokio::test]
    async fn status_reports_pending_photo_review_before_collection_heartbeat() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        std::fs::create_dir_all(&state.state_dir).unwrap();
        // Malformed content is still an unresolved journal; status must not
        // hide it behind an older runtime blocker or a not-yet-run poll cycle.
        std::fs::write(state.state_dir.join("photo-pending.json"), b"{").unwrap();
        state.runtime.write().unwrap().block_logged = Some("synthetic old block".into());

        let Json(status) = api_status(State(state)).await;
        assert_eq!(status["kakao"]["block"], crate::files::photos::REVIEW);
    }

    #[tokio::test]
    async fn corrupt_registry_refuses_room_operations_but_keeps_status_available() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let config = state.config.read().unwrap().clone();
        let path = config.sync_root().join("rooms/rooms.json");
        crate::atomic_file::write_atomic(&path, b"{").unwrap();
        let before = std::fs::read(&state.config_path).unwrap();
        let Json(status) = api_status(State(state.clone())).await;
        assert!(status["paused"].is_boolean());
        let save = SaveRoomsPayload::Versioned(SaveRoomsBody {
            rooms: vec![],
            revision: Some(rooms_revision(&config)),
        });
        for error in [
            api_rooms(State(state.clone())).await.unwrap_err(),
            api_rooms_save(State(state.clone()), Json(save))
                .await
                .unwrap_err(),
            api_rooms_scan(State(state.clone())).await.unwrap_err(),
            api_rooms_add(
                State(state.clone()),
                Json(AddRoomBody {
                    name: "New Lab".into(),
                    kind: None,
                    priority: None,
                }),
            )
            .await
            .unwrap_err(),
        ] {
            assert_eq!(error.1 .0["code"], "registry_unavailable");
            assert_eq!(error.1 .0["action"], "review_and_repair_registry");
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
        assert_eq!(std::fs::read(&state.config_path).unwrap(), before);
    }

    #[test]
    fn pending_preview_accepts_a_request_with_its_own_unparsed_field() {
        let tmp = tempfile::tempdir().unwrap();
        let request = serde_json::json!({
            "schema": "kakao-send/v1", "id": "note", "chat": "Orchard", "text": "fixture",
            "unparsed": true
        });
        let file = tmp.path().join("note.json");
        std::fs::write(&file, request.to_string()).unwrap();
        let (rows, status) = outbox_rows(tmp.path(), false);
        assert_eq!(status, "ok");
        assert_eq!(rows[0]["unreadable"], false);
        assert_eq!(rows[0]["request"], request);

        std::fs::write(file, "{").unwrap();
        let (rows, status) = outbox_rows(tmp.path(), false);
        assert_eq!(status, "partial");
        assert_eq!(rows[0]["unreadable"], true);
    }

    #[tokio::test]
    async fn outbox_distinguishes_empty_partial_and_unavailable_without_mutation() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let bus = state.config.read().unwrap().sync_root();
        let done = bus.join("outbox/done");
        let pending = bus.join("outbox/pending");
        fs::create_dir_all(&done).unwrap();
        fs::create_dir_all(pending.parent().unwrap()).unwrap();
        fs::write(&pending, "inaccessible").unwrap();
        let Json(empty) = api_outbox(State(state.clone())).await.unwrap();
        assert_eq!(empty["done_state"], "empty");
        assert_eq!(empty["pending_state"], "unavailable");
        fs::remove_file(&pending).unwrap();
        fs::create_dir(&pending).unwrap();
        fs::write(pending.join("a.json"), "{}").unwrap();
        fs::write(pending.join("b.json"), "{").unwrap();
        let marker = state.state_dir.join("send-inflight/a.json");
        crate::atomic_file::write_atomic(&marker, b"untouched").unwrap();
        let at = "2026-05-01T09:00:00+09:00";
        let fixtures = [
            serde_json::json!({"ok":true,"error":null,"sent_at":at}),
            serde_json::json!({"ok":false,"error":"refused","sent_at":at}),
            serde_json::json!({"ok":false,"error":"[SEND_UNVERIFIED] sample","sent_at":at}),
            serde_json::json!({"ok":"false","error":null,"sent_at":at}),
            serde_json::json!({"ok":true}),
            serde_json::json!({"ok":true,"error":null,"sent_at":"invalid"}),
            serde_json::json!({"ok":true,"error":"conflict","sent_at":at}),
        ];
        for (id, result) in fixtures.iter().enumerate() {
            let row =
                serde_json::json!({"id":id,"chat":"Lab","receipt_state":"success","result":result});
            fs::write(done.join(format!("{id}.json")), row.to_string()).unwrap();
        }
        fs::write(done.join("invalid.json"), b"{").unwrap();
        fs::File::create(done.join("large.json"))
            .unwrap()
            .set_len(8 * 1024 * 1024 + 1)
            .unwrap();
        let snapshot = || {
            let mut files: Vec<_> = [&done, &pending]
                .into_iter()
                .flat_map(|dir| fs::read_dir(dir).unwrap())
                .map(|entry| {
                    let entry = entry.unwrap();
                    let meta = entry.metadata().unwrap();
                    (entry.path(), meta.len(), meta.modified().unwrap())
                })
                .collect();
            files.sort();
            files
        };
        let before = snapshot();
        let Json(view) = api_outbox(State(state.clone())).await.unwrap();
        assert_eq!(view["done_state"], "partial");
        assert_eq!(view["pending_state"], "partial");
        let rows = view["done"].as_array().unwrap();
        assert_eq!(rows.len(), 9);
        for (id, outcome) in ["success", "failure", "unverified"].iter().enumerate() {
            let row = rows.iter().find(|r| r["id"] == id).unwrap();
            assert_eq!(row["result"], fixtures[id]);
            assert_eq!(row["receipt_state"], *outcome);
        }
        assert_eq!(
            rows.iter()
                .filter(|r| r["receipt_state"] == "unavailable" && r.get("result").is_none())
                .count(),
            6
        );
        assert_eq!(snapshot(), before);
        assert_eq!(fs::read(marker).unwrap(), b"untouched");
    }

    #[tokio::test]
    async fn missing_registry_is_visible_and_blocks_new_registration_but_keeps_add_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let Json(snapshot) = api_rooms(State(state.clone())).await.unwrap();
        assert_eq!(snapshot["registry_consistent"], false);
        let Json(existing) = api_rooms_add(
            State(state.clone()),
            Json(AddRoomBody {
                name: "Existing".into(),
                priority: None,
                kind: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(existing["registration"]["status"], "already_registered");
        assert_eq!(existing["registry_consistent"], false);
        let before = std::fs::read(&state.config_path).unwrap();
        let error = api_rooms_add(
            State(state.clone()),
            Json(AddRoomBody {
                name: "New Room".into(),
                priority: None,
                kind: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.1 .0["code"], "registry_inconsistent");
        assert_eq!(error.1 .0["stage"], "prepare");
        assert_eq!(std::fs::read(&state.config_path).unwrap(), before);
        assert!(registry_consistent(&Config::default(), None));
    }

    #[tokio::test]
    async fn explicit_empty_save_repairs_missing_and_divergent_registry_without_resetting_settings()
    {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        {
            let mut config = state.config.write().unwrap();
            config.chats[0].priority = Priority::High;
            config.chats[0].send_allowed = true;
            config.chats[0].kind = Some(RoomKind::Group);
            config.save(&state.config_path).unwrap();
        }
        let revision = rooms_revision(&state.config.read().unwrap());
        let Json(repaired) = api_rooms_save(
            State(state.clone()),
            Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                rooms: vec![],
                revision: Some(revision.clone()),
            })),
        )
        .await
        .unwrap();
        assert_eq!(repaired["saved"], 0);
        assert_eq!(repaired["registry_consistent"], true);
        assert_eq!(repaired["revision"], revision);
        let config = state.config.read().unwrap().clone();
        let mut file = crate::rooms::read_rooms_file(&config.sync_root())
            .unwrap()
            .unwrap();
        file.rooms[0].slug = "retained-identity".into();
        file.rooms[0].priority = "low".into();
        file.rooms[0].kind = Some(RoomKind::Direct);
        crate::rooms::write_rooms_file(&config.sync_root(), &file).unwrap();
        assert!(!registry_consistent(&config, Some(&file)));
        let Json(repaired_again) = api_rooms_save(
            State(state.clone()),
            Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                rooms: vec![],
                revision: Some(revision),
            })),
        )
        .await
        .unwrap();
        assert_eq!(repaired_again["registry_consistent"], true);
        let file = crate::rooms::read_rooms_file(&config.sync_root())
            .unwrap()
            .unwrap();
        assert_eq!(file.rooms[0].slug, "retained-identity");
        assert_eq!(file.rooms[0].priority, "high");
        assert_eq!(file.rooms[0].kind, Some(RoomKind::Group));
        assert!(file.rooms[0].send_allowed);
        assert!(!state.config.read().unwrap().send.enabled);
    }

    #[test]
    fn failed_explicit_registry_repair_remains_visible_and_preserves_config_revision() {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let _commit = ROOM_COMMIT
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let config = state.config.read().unwrap().clone();
        let mut file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        upsert_room(&mut file, &config, "Existing");
        let revision = rooms_revision(&config);
        let failure = persist_room_state_with(
            &state,
            &config,
            &config,
            Some(&file),
            |config| config.save(&state.config_path),
            |_| Err("fixture repair refusal".into()),
        )
        .unwrap_err();
        assert!(!failure.committed);
        let current = state.config.read().unwrap().clone();
        assert_eq!(rooms_revision(&current), revision);
        let registry = crate::rooms::read_rooms_file(&current.sync_root()).unwrap();
        assert_eq!(
            rooms_response(&current, registry.as_ref(), &RuntimeInfo::default())
                ["registry_consistent"],
            false
        );
    }

    #[test]
    fn consistency_uses_effective_ambiguous_permission_and_configured_kind() {
        let mut config = Config::default();
        set_room_config(&mut config, "Existing", true, Priority::High, true);
        config.chats[0].kind = Some(RoomKind::Group);
        let mut file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        upsert_room(&mut file, &config, "Existing");
        file.rooms[0].ambiguous = true;
        file.rooms[0].send_allowed = false;
        assert!(registry_consistent(&config, Some(&file)));
        file.rooms[0].send_allowed = true;
        assert!(!registry_consistent(&config, Some(&file)));
        file.rooms[0].send_allowed = false;
        file.rooms[0].kind = None;
        assert!(!registry_consistent(&config, Some(&file)));
        config.chats[0].kind = None;
        assert!(registry_consistent(&config, Some(&file)));
    }

    fn duplicate_registry_entry(name: &str, slug: &str, id: &str) -> crate::rooms::RoomEntry {
        serde_json::from_value(serde_json::json!({
            "name":name,"slug":slug,"chat_id":id,"last_message":format!("preview-{id}"),
            "managed":false,"send_allowed":false,"priority":"low","last_activity":"2026-10-01",
            "scan_row":7,"kind":"group","candidate_kinds":["group"]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn empty_save_reconciles_exact_duplicates_using_collectors_last_slug_without_changing_candidates(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let state = persistence_state(tmp.path());
        let config = state.config.read().unwrap().clone();
        let file = crate::rooms::rooms_file(
            vec![
                duplicate_registry_entry("Existing", "first-existing", "first"),
                duplicate_registry_entry("Unconfigured", "candidate-first", "candidate-1"),
                duplicate_registry_entry("Existing", "last-existing", "last"),
                duplicate_registry_entry("Unconfigured", "candidate-last", "candidate-2"),
            ],
            0,
            1,
        );
        crate::rooms::write_rooms_file(&config.sync_root(), &file).unwrap();
        let before_slug = crate::poller::build_slug_map(&config, &config.sync_root()).unwrap()
            ["Existing"]
            .clone();
        let Json(response) = api_rooms_save(
            State(state.clone()),
            Json(SaveRoomsPayload::Versioned(SaveRoomsBody {
                rooms: vec![],
                revision: Some(rooms_revision(&config)),
            })),
        )
        .await
        .unwrap();
        assert_eq!(response["registry_consistent"], true);
        assert!(response["operation_id"]
            .as_str()
            .unwrap()
            .starts_with("room-"));
        let repaired = crate::rooms::read_rooms_file(&config.sync_root())
            .unwrap()
            .unwrap();
        let configured: Vec<_> = repaired
            .rooms
            .iter()
            .filter(|room| room.name == "Existing")
            .collect();
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].slug, before_slug);
        assert_eq!(configured[0].chat_id.as_deref(), Some("last"));
        assert_eq!(configured[0].last_message.as_deref(), Some("preview-last"));
        assert_eq!(configured[0].scan_row, Some(7));
        assert_eq!(configured[0].kind, Some(RoomKind::Group));
        assert!(configured[0].managed && !configured[0].send_allowed);
        let candidates: Vec<_> = repaired
            .rooms
            .iter()
            .filter(|room| room.name == "Unconfigured")
            .collect();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].slug, "candidate-first");
        assert_eq!(candidates[1].slug, "candidate-last");
        assert_eq!(
            crate::poller::build_slug_map(&config, &config.sync_root()).unwrap()["Existing"],
            before_slug
        );
    }

    #[test]
    fn duplicate_repair_prefers_last_exact_configured_name_over_later_nfc_aliases() {
        use unicode_normalization::UnicodeNormalization;
        let name = "가든 모임";
        let alias: String = name.nfd().collect();
        let mut config = Config::default();
        set_room_config(&mut config, name, true, Priority::High, false);
        let mut file = crate::rooms::rooms_file(
            vec![
                duplicate_registry_entry(name, "exact-first", "first"),
                duplicate_registry_entry(name, "exact-last", "canonical"),
                duplicate_registry_entry(&alias, "alias-later", "alias"),
            ],
            0,
            1,
        );
        assert!(!registry_consistent(&config, Some(&file)));
        upsert_room(&mut file, &config, name);
        assert!(registry_consistent(&config, Some(&file)));
        assert_eq!(file.rooms.len(), 1);
        assert_eq!(file.rooms[0].name, name);
        assert_eq!(file.rooms[0].slug, "exact-last");
        assert_eq!(file.rooms[0].chat_id.as_deref(), Some("canonical"));
        assert_eq!(file.rooms[0].priority, "high");
    }

    #[test]
    fn duplicate_repair_without_exact_name_retains_last_normalized_metadata() {
        use unicode_normalization::UnicodeNormalization;
        let name = "가든 모임";
        let alias: String = name.nfd().collect();
        let mut config = Config::default();
        set_room_config(&mut config, name, true, Priority::High, false);
        let mut file = crate::rooms::rooms_file(
            vec![
                duplicate_registry_entry(&alias, "alias-first", "first"),
                duplicate_registry_entry(&alias, "alias-last", "canonical"),
            ],
            0,
            1,
        );
        upsert_room(&mut file, &config, name);
        assert!(registry_consistent(&config, Some(&file)));
        assert_eq!(file.rooms.len(), 1);
        assert_eq!(file.rooms[0].name, name);
        assert_eq!(file.rooms[0].slug, "alias-last");
        assert_eq!(file.rooms[0].chat_id.as_deref(), Some("canonical"));
        // Running the repair again does not derive a new slug or reset metadata.
        upsert_room(&mut file, &config, name);
        assert_eq!(file.rooms[0].slug, "alias-last");
        assert_eq!(file.rooms[0].chat_id.as_deref(), Some("canonical"));
    }

    #[test]
    fn newly_validated_scan_candidate_is_discovered_without_publishing_message_preview() {
        let mut config = Config::default();
        set_room_config(&mut config, "New Room", true, Priority::Medium, false);
        let scan = crate::rooms::JoinedScan {
            rooms: vec![crate::rooms::ScanRow {
                title: "New Room".into(),
                chat_id: "fresh-row-id".into(),
                row: 4,
                kind: Some(RoomKind::Direct),
                last_activity: jiff::civil::Date::new(2026, 10, 9).ok(),
                last_message: Some("private observed preview".into()),
            }],
            unnamed_rows: 0,
            passes: 1,
        };
        let mut file = crate::rooms::rooms_file(Vec::new(), 0, 0);
        upsert_room(&mut file, &config, "New Room");
        let slug = file.rooms[0].slug.clone();
        apply_registration_observation(&mut file, &scan, &config, "New Room");
        let room = &file.rooms[0];
        assert_eq!(room.slug, slug);
        assert_eq!(room.scan_row, Some(4));
        assert_eq!(room.chat_id.as_deref(), Some("fresh-row-id"));
        assert_eq!(room.last_activity.as_deref(), Some("2026-10-09"));
        assert_eq!(room.kind, Some(RoomKind::Direct));
        assert_eq!(room.candidate_kinds, [RoomKind::Direct]);
        assert_eq!(room.last_message, None);
        let snapshot = rooms_response(&config, Some(&file), &RuntimeInfo::default());
        assert_eq!(snapshot["rooms"][0]["discovered"], true);
        assert!(!snapshot.to_string().contains("private observed preview"));
    }

    #[test]
    fn validated_out_of_prefix_target_clears_stale_ambiguity_without_fabricating_discovery() {
        let mut config = Config::default();
        set_room_config(&mut config, "Outside Prefix", true, Priority::Medium, false);
        let mut entry =
            duplicate_registry_entry("Outside Prefix", "retained-outside", "old-row-id");
        entry.ambiguous = true;
        let mut file = crate::rooms::rooms_file(vec![entry], 0, 1);
        upsert_room(&mut file, &config, "Outside Prefix");
        let scan = crate::rooms::JoinedScan {
            rooms: vec![],
            unnamed_rows: 0,
            passes: 1,
        };
        apply_registration_observation(&mut file, &scan, &config, "Outside Prefix");
        let room = &file.rooms[0];
        assert!(!room.ambiguous);
        assert_eq!(room.slug, "retained-outside");
        assert_eq!(room.scan_row, None);
        assert_eq!(room.chat_id, None);
        assert_eq!(room.last_activity, None);
        assert_eq!(room.kind, None);
        assert!(room.candidate_kinds.is_empty());
        assert_eq!(room.last_message, None);
        let snapshot = rooms_response(&config, Some(&file), &RuntimeInfo::default());
        assert_eq!(snapshot["rooms"][0]["discovered"], false);
        assert_eq!(snapshot["rooms"][0]["ambiguous"], false);
        // An explicitly validated configured kind remains authoritative even
        // when this discovery prefix supplied no target row.
        config.chats[0].kind = Some(RoomKind::Group);
        apply_registration_observation(&mut file, &scan, &config, "Outside Prefix");
        assert_eq!(file.rooms[0].kind, Some(RoomKind::Group));
        assert_eq!(file.rooms[0].scan_row, None);
    }

    #[test]
    fn kind_pinned_registration_does_not_bind_an_out_of_prefix_room_to_a_scanned_twin() {
        for observed_kind in [Some(RoomKind::Group), None, Some(RoomKind::Direct)] {
            let mut config = Config::default();
            set_room_config(&mut config, "Shared Title", true, Priority::Medium, false);
            config.chats[0].kind = Some(RoomKind::Direct);
            let scan = crate::rooms::JoinedScan {
                rooms: vec![crate::rooms::ScanRow {
                    title: "Shared Title".into(),
                    chat_id: "scanned-twin-id".into(),
                    row: 8,
                    kind: observed_kind,
                    last_activity: jiff::civil::Date::new(2026, 10, 9).ok(),
                    last_message: Some("scanned twin private preview".into()),
                }],
                unnamed_rows: 0,
                passes: 1,
            };
            let mut file = crate::rooms::rooms_file(
                vec![duplicate_registry_entry(
                    "Shared Title",
                    "retained-shared",
                    "old-id",
                )],
                0,
                1,
            );
            upsert_room(&mut file, &config, "Shared Title");
            apply_registration_observation(&mut file, &scan, &config, "Shared Title");
            let entry = &file.rooms[0];
            assert_eq!(entry.kind, Some(RoomKind::Direct));
            assert_eq!(entry.slug, "retained-shared");
            assert!(!entry.ambiguous);
            assert_eq!(entry.last_message, None);
            let snapshot = rooms_response(&config, Some(&file), &RuntimeInfo::default());
            if observed_kind == Some(RoomKind::Direct) {
                assert_eq!(entry.scan_row, Some(8));
                assert_eq!(entry.chat_id.as_deref(), Some("scanned-twin-id"));
                assert_eq!(snapshot["rooms"][0]["discovered"], true);
            } else {
                assert_eq!(entry.scan_row, None);
                assert_eq!(entry.chat_id, None);
                assert_eq!(entry.last_activity, None);
                assert_eq!(snapshot["rooms"][0]["discovered"], false);
            }
        }
    }
}
