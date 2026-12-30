//! Checks that the samples for docs/reader-protocol.md keep to that document. No helper
//! speaks this protocol yet, so this tests the agreement and not a program.
use serde_json::Value;
use std::collections::BTreeSet;

const PROTOCOL: &str = "agent-kakao-reader/v1";
const DOC: &str = include_str!("../docs/reader-protocol.md");
const CASES: &str =
    include_str!("../helpers/agent-kakao-driver/Tests/Fixtures/reader-v1/cases.json");

fn cases() -> Vec<Value> {
    let file: Value = serde_json::from_str(CASES).unwrap();
    assert_eq!(file["protocol"], PROTOCOL);
    file["cases"].as_array().unwrap().clone()
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

fn fields(action: &str) -> &'static [&'static str] {
    match action {
        "check" => &["accessibility", "version"],
        "status" => &["locked", "protected_dialog", "running"],
        "chats" => &["complete", "fetched_at", "rows"],
        "open" => &["window_id"],
        "read" => &["dump", "scan_id", "window_id"],
        "close" => &["closed", "scan_id", "window_id"],
        other => panic!("{other}"),
    }
}

fn option<'a>(case: &'a Value, name: &str) -> Option<&'a str> {
    let args = case["args"].as_array().unwrap();
    args.iter()
        .find_map(|arg| arg.as_str().unwrap().strip_prefix(name))
}

/// Why a consumer may not use this answer, or `None` for one that keeps to the framing.
fn broken(case: &Value) -> Option<&'static str> {
    let line = case["stdout"].as_str().unwrap().strip_suffix('\n').unwrap();
    if line.contains('\n') {
        return Some("output");
    }
    let answer: Value = serde_json::from_str(line).unwrap();
    let action = case["args"][0].as_str().unwrap();
    let limit = match action {
        "read" => 2 * 1024 * 1024 + 4096,
        "chats" => 256 * 1024,
        _ => 4096,
    };
    assert!(line.len() < limit);
    if case["exit"] != 0 {
        assert_eq!(keys(&answer), BTreeSet::from(["error"]));
        let tag = answer["error"].as_str().unwrap().split(' ').next().unwrap();
        assert!(DOC.contains(&format!("`{tag}`")), "{tag}");
        assert_eq!(case["exit"], if tag == "[USAGE]" { 64 } else { 1 });
        return None;
    }
    assert_eq!(
        keys(&answer),
        BTreeSet::from(["action", "protocol", "result"])
    );
    assert_eq!(answer["action"], action);
    if answer["protocol"] != PROTOCOL {
        return Some("version");
    }
    let result = &answer["result"];
    if keys(result) != fields(action).iter().copied().collect() {
        return Some("field");
    }
    if option(case, "--window=").is_some_and(|asked| result["window_id"] != asked) {
        return Some("window");
    }
    if action == "read" {
        let dump: Value = serde_json::from_str(result["dump"].as_str().unwrap()).unwrap();
        assert_eq!(
            keys(&dump),
            BTreeSet::from([
                "chat",
                "fetched_at",
                "first_minute_complete",
                "ready",
                "rows",
                "scan_id",
                "transcript",
                "window_id",
            ])
        );
        assert_eq!(dump["chat"], option(case, "--title=").unwrap());
        assert_eq!(dump["window_id"], result["window_id"]);
        assert_eq!(dump["scan_id"], result["scan_id"]);
        assert!(dump["first_minute_complete"].is_null());
        let rows = dump["rows"].as_array().unwrap();
        assert_eq!(rows.last().unwrap()["frame"], dump["transcript"]);
        for item in rows.iter().flat_map(|row| row["items"].as_array().unwrap()) {
            assert!(item["role"].is_string() && item["frame"].is_object());
            assert!(item.get("file_field").is_none());
        }
    }
    None
}

#[test]
fn samples_keep_to_the_protocol() {
    let mut names = BTreeSet::new();
    let mut accepted = BTreeSet::new();
    for case in cases() {
        let name = case["name"].as_str().unwrap().to_owned();
        let verdict = case["consumer"].as_str().unwrap();
        assert!(DOC.contains(&format!("| `{verdict}` |")), "{name}");
        let expected = match name.as_str() {
            "extra-output" => Some("output"),
            "version-mismatch" => Some("version"),
            "unknown-field" => Some("field"),
            "changed-window-in-answer" => Some("window"),
            _ => None,
        };
        assert_eq!(broken(&case), expected, "{name}");
        if expected.is_some() {
            assert_eq!(verdict, "end-cycle", "{name}");
        } else if case["exit"] == 0 && matches!(verdict, "accept" | "gap") {
            accepted.insert(case["args"][0].as_str().unwrap().to_owned());
        }
        assert!(names.insert(name.clone()), "{name} is there twice");
    }
    assert_eq!(
        accepted,
        ["check", "chats", "close", "open", "read", "status"]
            .map(String::from)
            .into()
    );
}
