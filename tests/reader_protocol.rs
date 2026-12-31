//! Checks that the samples for docs/reader-protocol.md keep to that document, from the side
//! of a consumer. ReaderCoreTests checks the helper's library against the same samples.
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

/// Whether the action takes exactly these arguments, each once and within its limits.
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
            .all(|name| option(case, name).is_some_and(|value| allowed(name, value)))
}

fn allowed(name: &str, value: &str) -> bool {
    if name == "--title=" {
        value.len() <= 256 && !value.trim().is_empty() && !value.contains(char::is_control)
    } else {
        (1..=128).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }
}

/// Whether the values of a result have the documented types. `read` is checked with its dump.
fn typed(action: &str, result: &Value) -> bool {
    let known = |name: &str| result[name].is_boolean();
    match action {
        "check" => known("accessibility") && result["version"].is_string(),
        "status" => {
            known("running")
                && ["locked", "protected_dialog"]
                    .iter()
                    .all(|name| known(name) || result[*name].is_null())
        }
        "chats" => {
            known("complete")
                && result["fetched_at"].is_string()
                && result["rows"].as_array().is_some_and(|rows| {
                    rows.len() <= 200
                        && rows.iter().all(|row| {
                            shaped(row, &["index", "title"], &[])
                                && row["index"].is_u64()
                                && row["title"].is_string()
                        })
                })
        }
        "close" => known("closed"),
        _ => result["window_id"]
            .as_str()
            .is_some_and(|token| allowed("--window=", token)),
    }
}

fn sized(frame: &Value) -> bool {
    ["w", "h"]
        .iter()
        .all(|side| frame[side].as_f64().is_some_and(|n| n > 0.0))
}

fn drawn(part: &Value) -> bool {
    sized(&part["frame"]) && part.get("role").is_none_or(|role| role != "")
}

/// Whether the object has all of the first fields and no field outside both lists.
fn shaped(value: &Value, needed: &[&str], optional: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        needed.iter().all(|name| object.contains_key(*name))
            && object
                .keys()
                .all(|name| needed.contains(&name.as_str()) || optional.contains(&name.as_str()))
    })
}

fn is_frame(value: &Value) -> bool {
    shaped(value, &["x", "y", "w", "h"], &[])
        && value.as_object().unwrap().values().all(Value::is_number)
}

/// v1 never sends `file_field`, so it counts as unknown here.
fn is_item(item: &Value) -> bool {
    let texts = ["value", "title", "description", "help"];
    shaped(
        item,
        &["role"],
        &["value", "title", "description", "help", "frame"],
    ) && item["role"].is_string()
        && texts
            .iter()
            .all(|name| item.get(name).is_none_or(Value::is_string))
        && item.get("frame").is_none_or(is_frame)
}

fn is_row(row: &Value) -> bool {
    shaped(row, &["index", "items"], &["frame"])
        && row["index"].is_u64()
        && row.get("frame").is_none_or(is_frame)
        && row["items"]
            .as_array()
            .is_some_and(|items| items.iter().all(is_item))
}

fn is_dump(case: &Value, result: &Value, dump: &Value) -> bool {
    let fields = [
        "chat",
        "fetched_at",
        "first_minute_complete",
        "ready",
        "rows",
        "scan_id",
        "transcript",
        "window_id",
    ];
    shaped(dump, &fields, &[])
        && dump["chat"] == option(case, "--title=").unwrap()
        && dump["window_id"] == result["window_id"]
        && dump["scan_id"] == result["scan_id"]
        && dump["ready"].is_boolean()
        && dump["first_minute_complete"].is_null()
        && is_frame(&dump["transcript"])
        && dump["rows"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(is_row))
}

/// Milliseconds from the capture to the receipt.
fn age(file: &Value, case: &Value, dump: &Value) -> i64 {
    let ms = |time: &Value| {
        let time: jiff::Timestamp = time.as_str().unwrap().parse().unwrap();
        time.as_millisecond()
    };
    ms(case.get("received_at").unwrap_or(&file["received_at"])) - ms(&dump["fetched_at"])
}

fn decide_read(file: &Value, case: &Value, result: &Value) -> &'static str {
    let text = result["dump"].as_str().unwrap();
    assert!(text.len() <= 1024 * 1024);
    let dump: Value = serde_json::from_str(text).unwrap();
    if !is_dump(case, result, &dump) {
        return "end-cycle";
    }
    match age(file, case, &dump) {
        ..0 => "end-cycle",
        0..=5000 if readable(&dump) => "gap",
        _ => "retry-room",
    }
}

/// Whether the consumer can convert the rows: all drawn and in order, each with a message
/// text, and no file, because v1 does not say which label is the filename. Only the last
/// row may be empty, with the frame of the message area. The last message has a time,
/// which an earlier one of its run can leave out.
fn readable(dump: &Value) -> bool {
    let rows = dump["rows"].as_array().unwrap();
    let any_text = |item: &Value, wanted: fn(&str) -> bool| {
        ["value", "title", "description"]
            .iter()
            .any(|field| item[field].as_str().is_some_and(|text| wanted(text.trim())))
    };
    let message =
        |item: &Value| item["role"] == "AXTextArea" && any_text(item, |text| !text.is_empty());
    let file_button = |item: &Value| {
        item["role"] == "AXButton"
            && any_text(item, |text| {
                matches!(text, "Save" | "Save As" | "저장" | "다른 이름으로 저장")
            })
    };
    let usable = |(at, row): (usize, &Value)| {
        let items = row["items"].as_array().unwrap();
        drawn(row)
            && (at == 0 || row["index"].as_u64() == rows[at - 1]["index"].as_u64().map(|n| n + 1))
            && items.iter().all(|item| drawn(item) && !file_button(item))
            && if items.is_empty() {
                at > 0 && at + 1 == rows.len() && row["frame"] == dump["transcript"]
            } else {
                items.iter().any(message)
            }
    };
    let time = |item: &Value| {
        item["role"] == "AXStaticText"
            && any_text(item, |text| {
                text.lines()
                    .any(|line| line.starts_with("오전 ") || line.starts_with("오후 "))
            })
    };
    let last = rows
        .iter()
        .rev()
        .find_map(|row| row["items"].as_array().filter(|items| !items.is_empty()));
    dump["ready"] == true
        && last.is_some_and(|items| items.iter().any(time))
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
        let answer: Value = serde_json::from_str(before["stdout"].as_str().unwrap()).unwrap();
        before["args"][0] == "read"
            && action == "close"
            && before["exit"] == 1
            && tag(&answer) == "[NOT_FRONTMOST]"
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
        || !typed(action, result)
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
        "read" => decide_read(file, case, result),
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
