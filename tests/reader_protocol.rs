//! Checks that the samples for docs/reader-protocol.md keep to that document. No helper
//! speaks this protocol yet, so this tests the agreement and not a program.
use serde_json::Value;
use std::collections::BTreeSet;

const PROTOCOL: &str = "agent-kakao-reader/v1";
const DOC: &str = include_str!("../docs/reader-protocol.md");
const CASES: &str =
    include_str!("../helpers/agent-kakao-driver/Tests/Fixtures/reader-v1/cases.json");

/// The highest whole number that every JSON reader keeps exactly is one less.
const SCAN_LIMIT: u64 = 1 << 53;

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

/// Whether the action takes exactly these arguments, each once.
fn supported(case: &Value) -> bool {
    let mut args: Vec<_> = case["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let options: &[&str] = match args.remove(0) {
        "check" | "status" | "chats" => &[],
        "open" => &["--title="],
        "read" | "close" => &["--title=", "--window="],
        _ => return false,
    };
    args.len() == options.len()
        && options
            .iter()
            .all(|name| option(case, name).is_some_and(|v| !v.is_empty()))
}

fn sized(frame: &Value) -> bool {
    ["w", "h"]
        .iter()
        .all(|side| frame[side].as_f64().is_some_and(|n| n > 0.0))
}

fn drawn(part: &Value) -> bool {
    sized(&part["frame"]) && part.get("role").is_none_or(|role| role != "")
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
    for row in rows {
        assert!(row["index"].is_u64());
        assert!(row.get("frame").is_none_or(Value::is_object));
        for item in row["items"].as_array().unwrap() {
            assert!(item["role"].is_string() && item.get("file_field").is_none());
            assert!(item.get("frame").is_none_or(Value::is_object));
        }
    }
    dump
}

/// Whether the consumer can convert the rows: all drawn and in order, each with a message
/// text, and no file, because v1 does not say which label is the filename. Only the last
/// row may be empty, with the frame of the message area.
fn readable(dump: &Value) -> bool {
    let rows = dump["rows"].as_array().unwrap();
    let message = |item: &Value| {
        item["role"] == "AXTextArea"
            && ["value", "title", "description"].iter().any(|field| {
                item[field]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            })
    };
    let usable = |(at, row): (usize, &Value)| {
        let items = row["items"].as_array().unwrap();
        drawn(row)
            && (at == 0 || row["index"].as_u64() == rows[at - 1]["index"].as_u64().map(|n| n + 1))
            && items
                .iter()
                .all(|item| drawn(item) && item["title"] != "Save")
            && if items.is_empty() {
                at > 0 && at + 1 == rows.len() && row["frame"] == dump["transcript"]
            } else {
                items.iter().any(message)
            }
    };
    dump["ready"] == true
        && sized(&dump["transcript"])
        && rows.len() >= 2
        && rows.iter().enumerate().all(usable)
}

/// What the document tells the consumer to do with this answer.
fn decide(file: &Value, case: &Value) -> &'static str {
    let action = case["args"][0].as_str().unwrap();
    let after_lost_front = case.get("after").is_some_and(|name| {
        let cases = file["cases"].as_array().unwrap();
        let before = cases.iter().find(|other| other["name"] == *name).unwrap();
        assert_eq!(
            before["args"].as_array().unwrap()[1..],
            case["args"].as_array().unwrap()[1..]
        );
        let error = before["stdout"]
            .as_str()
            .unwrap()
            .starts_with("{\"error\":\"[NOT_FRONTMOST] ");
        before["args"][0] == "read" && action == "close" && error
    });
    let output = case["stdout"].as_str().unwrap();
    let failed = case["exit"] != 0;
    assert_eq!(supported(case), case["exit"] != 64);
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
        || result.get("scan_id").is_some_and(|scan| {
            let last = case
                .get("previous_scan_id")
                .map_or(0, |last| last.as_u64().unwrap());
            !scan.as_u64().is_some_and(|n| n > last && n < SCAN_LIMIT)
        })
    {
        return "end-cycle";
    }
    match action {
        "check"
            if result["accessibility"] != true || result["version"] != file["helper_version"] =>
        {
            "end-cycle"
        }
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
    let file: Value = serde_json::from_str(CASES).unwrap();
    assert_eq!(file["protocol"], PROTOCOL);
    let cases = file["cases"].as_array().unwrap();
    let names: BTreeSet<_> = cases.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), cases.len(), "a name is there twice");
    let mut succeeded = BTreeSet::new();
    let mut tags = BTreeSet::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let verdict = case["consumer"].as_str().unwrap();
        assert_eq!(decide(&file, case), verdict, "{name}");
        assert!(DOC.contains(&format!("| `{verdict}` |")), "{name}");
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
