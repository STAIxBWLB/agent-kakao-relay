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

fn drawn(part: &Value) -> bool {
    part["frame"].is_object() && part.get("role").is_none_or(|role| role != "")
}

fn check_dump(case: &Value, result: &Value) -> Value {
    let text = result["dump"].as_str().unwrap();
    assert!(text.len() <= 1024 * 1024);
    let dump: Value = serde_json::from_str(text).unwrap();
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
    assert!(dump["first_minute_complete"].is_null() && dump["transcript"].is_object());
    let rows = dump["rows"].as_array().unwrap();
    for (at, row) in rows.iter().enumerate() {
        assert!(row["index"].is_u64());
        assert!(row.get("frame").is_none_or(Value::is_object));
        let items = row["items"].as_array().unwrap();
        if items.is_empty() {
            assert!(at + 1 == rows.len() && row["frame"] == dump["transcript"]);
        }
        for item in items {
            assert!(item["role"].is_string() && item.get("file_field").is_none());
            assert!(item.get("frame").is_none_or(Value::is_object));
        }
    }
    dump
}

/// Whether the consumer can convert the rows: all drawn, each with a message text, and no
/// file, because v1 does not say which label is the filename.
fn readable(dump: &Value) -> bool {
    dump["ready"] == true
        && dump["rows"].as_array().unwrap().iter().all(|row| {
            let items = row["items"].as_array().unwrap();
            let text = |item: &Value| item["role"] == "AXTextArea" && item["value"] != "";
            drawn(row)
                && items
                    .iter()
                    .all(|item| drawn(item) && item["title"] != "Save")
                && (items.is_empty() || items.iter().any(text))
        })
}

/// What the document tells the consumer to do with this answer.
fn decide(case: &Value) -> &'static str {
    let action = case["args"][0].as_str().unwrap();
    let after_lost_front = case
        .get("after")
        .is_some_and(|name| name == "not-frontmost");
    let output = case["stdout"].as_str().unwrap();
    let failed = case["exit"] != 0;
    let limit = match action {
        "read" if !failed => 2 * 1024 * 1024 + 4096,
        "chats" if !failed => 256 * 1024,
        _ => 4096,
    };
    assert!(output.len() <= limit);
    let line = output.strip_suffix('\n').unwrap();
    if line.contains('\n') {
        return "end-cycle";
    }
    let answer: Value = serde_json::from_str(line).unwrap();
    if failed {
        assert_eq!(keys(&answer), BTreeSet::from(["error"]));
        let tag = tag(&answer);
        assert_eq!(case["exit"], if tag == "[USAGE]" { 64 } else { 1 });
        return match (tag, action) {
            _ if after_lost_front => "end-cycle",
            ("[AMBIGUOUS]" | "[NOT_FOUND]" | "[REFUSED]", "open")
            | ("[WINDOW_CHANGED]", "read" | "close")
            | ("[DUMP_TOO_LARGE]", "read") => "skip-room",
            ("[NOT_FRONTMOST]", "chats" | "open" | "read") => "restart-once",
            _ => "end-cycle",
        };
    }
    assert_eq!(
        keys(&answer),
        BTreeSet::from(["action", "protocol", "result"])
    );
    assert_eq!(answer["action"], action);
    let result = &answer["result"];
    if answer["protocol"] != PROTOCOL
        || keys(result) != fields(action).iter().copied().collect()
        || option(case, "--window=").is_some_and(|asked| result["window_id"] != asked)
        || case
            .get("previous_scan_id")
            .is_some_and(|last| result["scan_id"].as_u64() <= last.as_u64())
    {
        return "end-cycle";
    }
    match action {
        "check" if result["accessibility"] != true => "end-cycle",
        "status"
            if result["running"] != true
                || result["locked"] == true
                || result["protected_dialog"] == true =>
        {
            "end-cycle"
        }
        "read" if readable(&check_dump(case, result)) => "gap",
        "read" => "retry-room",
        "close" if after_lost_front => "restart-once",
        _ => "accept",
    }
}

fn tag(answer: &Value) -> &str {
    answer["error"].as_str().unwrap().split(' ').next().unwrap()
}

#[test]
fn samples_keep_to_the_protocol() {
    let cases = cases();
    let names: BTreeSet<_> = cases.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), cases.len(), "a name is there twice");
    let mut succeeded = BTreeSet::new();
    let mut tags = BTreeSet::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        let verdict = case["consumer"].as_str().unwrap();
        assert_eq!(decide(case), verdict, "{name}");
        assert!(DOC.contains(&format!("| `{verdict}` |")), "{name}");
        if let Some(before) = case.get("after") {
            assert!(names.contains(before.as_str().unwrap()), "{name}");
        }
        if case["exit"] != 0 {
            let answer: Value = serde_json::from_str(case["stdout"].as_str().unwrap()).unwrap();
            tags.insert(format!("`{}`", tag(&answer)));
        } else if matches!(verdict, "accept" | "gap") {
            succeeded.insert(case["args"][0].as_str().unwrap());
        }
    }
    assert_eq!(
        succeeded,
        BTreeSet::from(["check", "chats", "close", "open", "read", "status"])
    );
    let table = DOC
        .split("\n## ")
        .find(|part| part.starts_with("Errors\n"))
        .unwrap();
    let documented: BTreeSet<_> = table
        .lines()
        .filter(|line| line.starts_with("| `["))
        .flat_map(|line| line.split('|').nth(1).unwrap().split([',', ' ']))
        .filter(|word| word.starts_with("`["))
        .map(str::to_owned)
        .collect();
    assert_eq!(tags, documented);
}
