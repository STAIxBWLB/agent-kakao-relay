//! Exercise the real HTTP boundary without starting a poller or native client.
use agent_kakao_relay::{config::Config, state::RuntimeInfo, ui};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

async fn serve(profile: &Path) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let config_path = profile.join("config.yaml");
    let mut config = Config::load_or_create(&config_path).unwrap();
    config.sync_root = profile.join("bus").display().to_string();
    let state = Arc::new(ui::AppState {
        room_operation: RwLock::new(None),
        config_path,
        config: RwLock::new(config),
        runtime: Arc::new(RwLock::new(RuntimeInfo::default())),
        state_dir: profile.join("state"),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = ui::router(state, addr).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, task)
}

fn request(addr: SocketAddr, line: &str, headers: &str, expected: u16) -> String {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "{line} HTTP/1.1\r\n{headers}Connection: close\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    let status = reply.split_whitespace().nth(1).unwrap();
    assert_eq!(status, expected.to_string(), "{line}");
    reply
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_local_authenticated_requests_reach_handlers_across_restart() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    fs::create_dir(&profile).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        profile.join("config.yaml"),
        "chats: [{name: Garden, enabled: true}]\n",
    )
    .unwrap();
    let (addr, server) = serve(&profile).await;
    assert_eq!(
        fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let config = fs::read_to_string(profile.join("config.yaml")).unwrap();
    let token = fs::read_to_string(profile.join("ui.token")).unwrap();
    let host = format!("Host: {addr}\r\n");
    let auth = format!("Authorization: Bearer {}\r\n", token.trim());
    let origin = format!("Origin: http://{addr}\r\n");
    let good = format!("{host}{origin}{auth}");
    let state = profile.join("state");
    let pause = "POST /api/pause";
    let shell = request(addr, "GET /", &host, 200);
    assert!(!shell.contains(token.trim()) && !config.contains(token.trim()));
    assert!(shell.contains("frame-ancestors 'self'"));
    request(addr, "GET /", "Host: elsewhere.invalid\r\n", 403);
    for route in ["status", "files", "rooms", "outbox"] {
        let line = format!("GET /api/{route}");
        request(addr, &line, &host, 401);
        request(
            addr,
            &line,
            &format!("{host}Authorization: Bearer wrong\r\n"),
            401,
        );
        let ok = request(addr, &line, &format!("{host}{auth}"), 200);
        assert!(!ok.contains(token.trim()));
        if route == "rooms" {
            assert!(ok.contains("Garden"));
        }
    }
    request(addr, "GET /api/rooms?token=ignored", &host, 401);
    for route in [
        "pause",
        "resume",
        "rooms/add",
        "rooms/scan",
        "rooms/save",
        "rooms/rename",
        "collect",
        "send-test",
    ] {
        let line = format!("POST /api/{route}");
        request(addr, &line, &format!("{host}{origin}"), 401);
        request(addr, &line, &format!("{host}{auth}"), 403);
    }
    request(addr, pause, &format!("{good}{auth}"), 401);
    for invalid in [
        format!("{auth}{origin}"),
        format!("{good}{origin}"),
        format!("{good}{host}"),
        format!("Host: elsewhere.invalid\r\n{origin}{auth}"),
        format!("Host: 127.0.0.1:1\r\n{origin}{auth}"),
        format!("{host}{auth}Origin: null\r\n"),
        format!("{host}{auth}Origin: https://{addr}\r\n"),
        format!("{host}{auth}Origin: http://elsewhere.invalid\r\n"),
        format!("{host}{auth}Origin: http://localhost:{}\r\n", addr.port()),
    ] {
        request(addr, pause, &invalid, 403);
    }
    assert!(!state.exists());
    assert!(!profile.join("bus").exists());
    assert_eq!(
        fs::read_to_string(profile.join("config.yaml")).unwrap(),
        config
    );
    request(addr, pause, &good, 200);
    assert!(state.join("paused").exists());
    assert!(!fs::read_to_string(state.join("relay.log"))
        .unwrap()
        .contains(token.trim()));
    for (path, mode) in [
        (&state, 0o700),
        (&state.join("paused"), 0o600),
        (&state.join("relay.log"), 0o600),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
    server.abort();
    let _ = server.await;
    let (new, second) = serve(&profile).await;
    let localhost = format!("localhost:{}", new.port());
    // An embedded view loads the local document and uses its own origin.
    let embedded = format!(
        "Host: {localhost}\r\nOrigin: http://{localhost}\r\n{auth}Sec-Fetch-Site: same-origin\r\n"
    );
    request(new, "POST /api/resume", &embedded, 200);
    assert!(!state.join("paused").exists());
    assert!(fs::read_to_string(profile.join("ui.token")).unwrap() == token);
    second.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_credential_preserves_existing_rooms_and_skips_sidecar() {
    let root = tempfile::tempdir().unwrap();
    let config = "ui: {token: 'invented  value'}\nchats: [{name: Garden, enabled: true}]\n";
    fs::write(root.path().join("config.yaml"), config).unwrap();
    let (addr, server) = serve(root.path()).await;
    let rooms = request(
        addr,
        "GET /api/rooms",
        &format!("Host: {addr}\r\nAuthorization: Bearer invented  value\r\n"),
        200,
    );
    assert!(rooms.contains("Garden") && !rooms.contains("invented"));
    for wrong in [
        "xnvented  value",
        "invented  valux",
        "invented value",
        "inventedvalue",
        "invented  value!",
    ] {
        request(
            addr,
            "GET /api/rooms",
            &format!("Host: {addr}\r\nAuthorization: Bearer {wrong}\r\n"),
            401,
        );
    }
    assert!(!root.path().join("ui.token").exists());
    assert_eq!(
        fs::read_to_string(root.path().join("config.yaml")).unwrap(),
        config
    );
    server.abort();
}
