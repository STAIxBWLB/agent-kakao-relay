//! Synthetic, local-only export records and native transcripts.
use agent_kakao_relay::{
    config::{ChatConfig, Config, KakaoConfig},
    import_export::{apply, plan, ExportRecord, Kind, Precision, Report},
    kakao::{self, KakaoClient, RawMessage},
    native, poller, repair, state,
};
use jiff::{civil::date, tz::TimeZone, SignedDuration, Timestamp};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::PathBuf};

const ROOM: &str = "Test Room Z";
const SLUG: &str = "room-z";
const OTHER: &str = "sender-z";
const OWN: &str = "self-z";
const MIDNIGHT: &str = "2026-09-11T00:00:00+09:00";

fn record(text: &str) -> ExportRecord {
    ExportRecord {
        sender: Some(OTHER.into()),
        sent_at: Some("2026-09-10T15:00:00Z".parse().unwrap()),
        may_be_cut: false,
        precision: Precision::Minute,
        kind: Kind::Text,
        text: text.into(),
    }
}

struct Rig {
    tmp: tempfile::TempDir,
    config: Config,
    state: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("bus");
        let state = tmp.path().join("state");
        state::ensure_bus_dirs(&root).unwrap();
        fs::create_dir(&state).unwrap();
        let config = Config {
            sync_root: root.display().to_string(),
            timezone: Some(TimeZone::get("Asia/Seoul").unwrap()),
            kakao: KakaoConfig {
                own_name: Some(OWN.into()),
                ..Default::default()
            },
            chats: vec![ChatConfig {
                name: ROOM.into(),
                enabled: true,
                ..Default::default()
            }],
            ..Config::default()
        };
        let rig = Self { tmp, config, state };
        rig.registry(&[SLUG]);
        rig
    }

    fn registry(&self, slugs: &[&str]) {
        let rooms: Vec<_> = slugs.iter().map(|slug| json!({
            "name": ROOM, "slug": slug, "managed": true, "send_allowed": false, "priority":"medium"
        })).collect();
        fs::write(
            self.config.sync_root().join("rooms/rooms.json"),
            json!({"updated_at":"2026-09-11","rooms":rooms}).to_string(),
        )
        .unwrap();
    }

    fn seed(&self, text: &str, estimated: bool, occurrence: u32) {
        self.seed_in(ROOM, SLUG, text, estimated, occurrence);
    }

    // Expansion replaces the visible body after the native ID is assigned.
    fn seed_expanded(&self, preview: &str, full: &str, estimated: bool) {
        let file = self.seed_in(ROOM, SLUG, preview, estimated, 1);
        let mut saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        saved["message"]["text"] = full.into();
        saved["message"]["text_truncated"] = false.into();
        fs::write(file, saved.to_string()).unwrap();
    }

    fn seed_in(
        &self,
        room: &str,
        slug: &str,
        text: &str,
        estimated: bool,
        occurrence: u32,
    ) -> PathBuf {
        let mut raw = RawMessage {
            author: OTHER.into(),
            body: text.into(),
            ..Default::default()
        };
        if !estimated {
            raw.date = Some("2026-09-11".into());
            raw.time_raw = "12:00 AM".into();
        }
        let mut envelope = kakao::build_envelope(
            room,
            slug,
            &raw,
            &self.config.now(),
            occurrence,
            kakao::ENGINE_NATIVE,
        );
        envelope.message.captured_at = "2026-09-11T00:03:00+09:00".into();
        if estimated {
            envelope
                .message
                .sent_at
                .clone_from(&envelope.message.captured_at);
        }
        envelope.message.text_truncated = text.ends_with('…');
        poller::write_envelope(&self.config.sync_root(), &envelope).unwrap()
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let scan = repair::plan(&self.config.sync_root().join("messages")).unwrap();
        assert!(scan.skipped.is_empty());
        scan.keep
            .into_iter()
            .chain(scan.quarantine)
            .map(|p| {
                let bytes = fs::read(&p).unwrap();
                (p, bytes)
            })
            .collect()
    }

    fn preview(&self, records: &[ExportRecord]) -> Report {
        plan(&self.config, &self.state, SLUG, records, None).unwrap()
    }

    fn apply(&self, records: &[ExportRecord], id: &str) -> Result<Report, String> {
        apply(&self.config, &self.state, SLUG, records, None, id)
    }

    fn poll(&self, records: &[ExportRecord]) -> usize {
        self.poll_with_buttons(records, false)
    }

    // The subprocess only serves synthetic rows. Disable all UI and helper discovery.
    fn poll_with_buttons(&self, records: &[ExportRecord], expand_buttons: bool) -> usize {
        static NO_UI: std::sync::Once = std::sync::Once::new();
        NO_UI.call_once(|| std::env::set_var("AGENT_KAKAO_RELAY_NO_UI", "1"));
        let stub = self.tmp.path().join("stub");
        fs::write(&stub, r#"#!/bin/sh
case "$1" in
  status) echo '{"ok":true,"granted":true,"running":true,"main_window":true,"chat_ui":true,"logged_in":true,"locked":false}' ;;
  chats) echo '{"rows":[]}' ;;
  open) echo '{"ok":true,"opened":true}' ;;
  read)
    if test -e "$0.fail-save"; then
      mkdir "$(dirname "$0")/state/dedupe.json" || exit 1
    fi
    cat "$0.json" ;;
  *) exit 1 ;;
esac
"#).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
        let rows: Vec<_> = records
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let own = row.sender.as_deref() == Some(OWN);
                let mut items = vec![
                    json!({"role":"AXTextArea","value":row.text,"frame":{"x":120,"y":0,"w":80,"h":40}}),
                    json!({"role":"AXStaticText","value":"12:00 AM","help":"9/11/26",
                       "frame":{"x":if own { 20 } else { 220 },"w":50}}),
                ];
                if !own {
                    items.push(json!({"role":"AXStaticText","value":row.sender}));
                }
                if expand_buttons {
                    items.push(json!({"role":"AXButton","frame":{"x":120,"y":40,"w":80,"h":35}}));
                }
                json!({"index":index,"items":items})
            })
            .collect();
        let dump = json!({"chat":ROOM, "rows":rows}).to_string();
        if expand_buttons {
            let read = native::extract_messages(&native::parse_dump(&dump).unwrap(), 30);
            for (raw, row) in read.messages.iter().zip(records) {
                assert_eq!(raw.long_preview_row.is_some(), row.text.ends_with('…'));
            }
        }
        fs::write(stub.with_extension("json"), dump).unwrap();
        let mut runtime = state::RuntimeInfo::default();
        let report = poller::poll_once(
            &self.config,
            &KakaoClient::new(stub),
            &self.state,
            &mut runtime,
        );
        assert_eq!(
            runtime
                .errors
                .iter()
                .any(|e| e.contains("cannot persist dedupe store")),
            self.tmp.path().join("stub.fail-save").exists()
        );
        assert!(!report.collection_blocked);
        assert_eq!(report.rooms.len(), 1);
        assert_eq!(report.rooms[0].error, None);
        assert_eq!(report.rooms[0].read, records.len());
        report.new_messages
    }
}

fn messages(files: &BTreeMap<PathBuf, Vec<u8>>) -> BTreeMap<String, Value> {
    files
        .values()
        .map(|bytes| {
            let value: Value = serde_json::from_slice(bytes).unwrap();
            let message = &value["message"];
            (message["id"].as_str().unwrap().to_owned(), message.clone())
        })
        .collect()
}

#[test]
fn native_and_import_agree_on_midnight_twins_and_own_multiline_text() {
    let records = [
        record("echo"),
        record("echo"),
        ExportRecord {
            sender: Some(OWN.into()),
            ..record("first line\nsecond line")
        },
    ];
    let imported = Rig::new();
    imported.seed("range anchor", false, 1);
    let before = imported.snapshot();
    assert!(fs::read_dir(&imported.state).unwrap().next().is_none());
    let preview = imported.preview(&records);
    assert_eq!(preview.plan_id, imported.preview(&records).plan_id);
    assert_eq!((preview.missing, preview.written), (3, 0));
    for private in [ROOM, OTHER, OWN, "first line", "echo"] {
        assert!(!format!("{preview:?}").contains(private));
    }
    assert_eq!(before, imported.snapshot());
    assert!(fs::read_dir(&imported.state).unwrap().next().is_none());
    assert_eq!(
        imported.apply(&records, &preview.plan_id).unwrap().written,
        3
    );
    assert!(imported.apply(&records, &preview.plan_id).is_err());
    let after = imported.snapshot();
    assert_eq!(after.len(), 4);
    let engines = repair::plan_engines(&imported.config.sync_root()).unwrap();
    assert_eq!((engines.native_scanned, engines.unreadable), (4, 0));
    let by_id = messages(&after);
    assert_eq!(by_id.len(), 4);
    for message in by_id.values().filter(|m| m["text"] != "range anchor") {
        assert_eq!(message["engine"], kakao::ENGINE_EXPORT);
        assert_eq!(message["sent_at"], MIDNIGHT);
        assert_eq!(message["sent_at_estimated"], false);
    }
    let own = by_id.values().find(|m| m["is_me"] == true).unwrap();
    assert_eq!(own["sender"], kakao::SELF_AUTHOR);
    assert_eq!(own["text"], records[2].text);
    assert_eq!(imported.poll(&records), 0);
    assert_eq!(imported.snapshot(), after);

    let native = Rig::new();
    native.seed("range anchor", false, 1);
    assert_eq!(native.poll(&records), 3);
    let saved = native.snapshot();
    assert!(messages(&saved).keys().eq(by_id.keys()));
    let reverse = native.preview(&records);
    assert_eq!(
        (reverse.matched, reverse.missing, reverse.resaves),
        (3, 0, 0)
    );
    assert_eq!(native.apply(&records, &reverse.plan_id).unwrap().written, 0);
    assert_eq!(native.snapshot(), saved);
}

#[test]
fn long_import_keeps_the_whole_text_and_numbers_twin_previews_like_native() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let prefix = format!("🙂  {}", "가|".repeat(248));
    let preview = format!("{prefix}…");
    let records = [
        record(&prefix),
        record(&format!("{prefix}{}", "b".repeat(300))),
        record(&format!("{prefix}different tail")),
    ];
    let dry = rig.preview(&records);
    assert_eq!(rig.apply(&records, &dry.plan_id).unwrap().written, 3);
    let saved = rig.snapshot();
    let by_id = messages(&saved);
    let read = [record(&prefix), record(&preview), record(&preview)];
    for (i, row) in read.iter().enumerate() {
        let raw = RawMessage {
            author: OTHER.into(),
            body: row.text.clone(),
            date: Some("2026-09-11".into()),
            time_raw: "12:00 AM".into(),
            ..Default::default()
        };
        let expected = kakao::build_envelope(
            ROOM,
            SLUG,
            &raw,
            &rig.config.now(),
            [1, 1, 2][i],
            kakao::ENGINE_NATIVE,
        );
        assert_eq!(by_id[&expected.message.id]["text"], records[i].text);
    }
    assert_eq!(rig.poll_with_buttons(&read, true), 0);
    assert_eq!(rig.preview(&records).matched, 3);
    assert_eq!(rig.snapshot(), saved);

    let native = Rig::new();
    assert_eq!(native.poll_with_buttons(&read, true), 3);
    let before = native.snapshot();
    let reverse = native.preview(&records);
    assert_eq!(
        (reverse.matched, reverse.ambiguous, reverse.missing),
        (1, 2, 0)
    );
    assert_eq!(native.apply(&records, &reverse.plan_id).unwrap().written, 0);
    assert_eq!(native.snapshot(), before);
}

#[test]
fn long_import_refuses_a_split_surrogate_pair_and_retries_a_blocked_write() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let prefix = "z".repeat(499);
    let records = [
        record(&format!("{prefix}🙂more")),
        record(&format!("{prefix}ab")),
    ];
    let dry = rig.preview(&records);
    assert_eq!((dry.ambiguous, dry.missing), (1, 1));
    let day = rig
        .config
        .sync_root()
        .join("messages")
        .join(SLUG)
        .join("2026-09-11");
    if !rustix::process::geteuid().is_root() {
        let mode = fs::metadata(&day).unwrap().permissions();
        fs::set_permissions(&day, fs::Permissions::from_mode(0o500)).unwrap();
        let result = rig.apply(&records, &dry.plan_id);
        fs::set_permissions(&day, mode).unwrap();
        assert!(result.unwrap_err().contains("Published 0 messages"));
        assert_eq!(rig.preview(&records).plan_id, dry.plan_id);
    }
    assert_eq!(rig.apply(&records, &dry.plan_id).unwrap().written, 1);
    let read = [record(&format!("{prefix}a…"))];
    assert_eq!(rig.poll_with_buttons(&read, true), 0);
    let repeated = rig.preview(&records);
    assert_eq!(
        (repeated.ambiguous, repeated.matched, repeated.missing),
        (1, 1, 0)
    );
}

#[test]
fn long_unmarked_estimated_preview_at_another_minute_blocks_import() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let prefix = "z".repeat(500);
    let preview = format!("{prefix}…");
    let file = rig.seed_in(ROOM, SLUG, &preview, true, 1);
    let mut saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    saved["message"]
        .as_object_mut()
        .unwrap()
        .remove("text_truncated");
    fs::write(file, saved.to_string()).unwrap();
    let before = rig.snapshot();
    let rows = [record(&format!("{prefix}complete"))];
    let dry = rig.preview(&rows);
    assert_eq!((dry.ambiguous, dry.missing, dry.times), (1, 0, 0));
    assert_eq!(rig.apply(&rows, &dry.plan_id).unwrap().written, 0);
    assert_eq!(rig.snapshot(), before);
}

#[test]
fn long_estimate_matches_a_marked_preview_after_losing_the_ring() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let prefix = "a".repeat(500);
    let preview = format!("{prefix}…");
    let full = format!("{prefix}complete");
    rig.seed_expanded(&preview, &full, true);
    let before = rig.snapshot();
    let exported = [record(&full)];
    let dry = rig.preview(&exported);
    assert_eq!((dry.times, dry.missing), (1, 0));
    assert_eq!(rig.apply(&exported, &dry.plan_id).unwrap().written, 0);
    let read = [record(&preview), record(&preview)];
    assert_eq!(rig.poll_with_buttons(&read[..1], true), 0);
    fs::remove_file(rig.state.join("dedupe.json")).unwrap();
    assert_eq!(rig.poll_with_buttons(&read[..1], true), 0);
    assert_eq!(rig.snapshot(), before);
    assert_eq!(rig.preview(&exported).times, 0);
    let times = rig
        .config
        .sync_root()
        .join("messages")
        .join(SLUG)
        .join("times.jsonl");
    assert_eq!(fs::read_to_string(times).unwrap().lines().count(), 1);
    assert_eq!(rig.poll_with_buttons(&read, true), 1);
    assert_eq!(rig.poll_with_buttons(&read, true), 0);
}

#[test]
fn long_time_correction_cannot_cover_two_distinct_marked_previews() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let prefix = "x".repeat(498);
    let preview = format!("{prefix}ab…");
    let full = format!("{prefix}abcdef");
    rig.seed_expanded(&preview, &full, true);
    let rows = [record(&full)];
    let dry = rig.preview(&rows);
    assert_eq!(rig.apply(&rows, &dry.plan_id).unwrap().times, 1);
    // Trimming the space before the ellipsis leaves two plausible prefixes.
    let read = [record(&preview), record(&format!("{prefix}  …"))];
    assert_eq!(rig.poll_with_buttons(&read, true), 2);
    assert_eq!(rig.poll_with_buttons(&read, true), 0);
}

#[test]
fn long_expansion_needs_a_marked_preview_and_a_matching_tail_on_import() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let prefix = "a".repeat(500);
    let preview = format!("{prefix}…");
    let full = format!("{prefix}complete");
    rig.seed_expanded(&preview, &full, true);
    let exported = [record(&full)];
    let dry = rig.preview(&exported);
    rig.apply(&exported, &dry.plan_id).unwrap();
    assert_eq!(rig.poll(&[record(&preview)]), 1);

    let dated = Rig::new();
    dated.seed_expanded(&preview, &full, false);
    let dry = dated.preview(&[record(&format!("{prefix}other"))]);
    assert_eq!((dry.ambiguous, dry.matched, dry.missing), (1, 0, 0));
}

#[test]
fn learned_time_survives_restarts_and_does_not_hide_the_next_twin() {
    let rig = Rig::new();
    rig.seed("range anchor", false, 1);
    rig.seed("echo", true, 1);
    let before = rig.snapshot();
    let records = [record("echo"), record("echo")];
    let one = &records[..1];
    let preview = rig.preview(one);
    assert_eq!((preview.times, preview.missing), (1, 0));
    let times = rig
        .config
        .sync_root()
        .join("messages")
        .join(SLUG)
        .join("times.jsonl");
    assert!(!times.exists());
    assert_eq!(rig.apply(one, &preview.plan_id).unwrap().written, 0);
    let line = fs::read_to_string(&times).unwrap();
    assert_eq!(line.lines().count(), 1);
    let time: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(time["schema"], "kakao-time/v1");
    assert_eq!(time["sent_at"], MIDNIGHT);
    for key in ["precision", "source", "recorded_at"] {
        assert!(!time[key].as_str().unwrap().is_empty());
    }
    let old = messages(&before);
    let estimate = old
        .values()
        .find(|msg| msg["sent_at_estimated"] == true)
        .unwrap();
    assert_eq!(time["message_id"], estimate["id"]);
    // Break the ring save after the read, before any progress was persisted.
    let fail = rig.tmp.path().join("stub.fail-save");
    fs::write(&fail, "").unwrap();
    assert_eq!(rig.poll(one), 0);
    fs::remove_file(fail).unwrap();
    fs::remove_dir(rig.state.join("dedupe.json")).unwrap();
    for _ in 0..2 {
        assert_eq!(rig.poll(one), 0);
        let repeated = rig.preview(one);
        assert_eq!((repeated.times, repeated.missing), (0, 0));
        rig.apply(one, &repeated.plan_id).unwrap();
    }
    assert_eq!(rig.snapshot(), before);
    assert_eq!(fs::read_to_string(times).unwrap(), line);
    let next = rig.preview(&records);
    assert_eq!((next.matched, next.missing, next.ambiguous), (1, 1, 0));
    assert_eq!(rig.poll(&records), 1);
    assert_eq!(rig.poll(&records), 0);
    let complete = rig.snapshot();
    assert_eq!(complete.len(), 3);
    assert!(before
        .iter()
        .all(|(p, bytes)| complete.get(p) == Some(bytes)));
}

#[test]
fn only_since_can_extend_the_lower_bound_and_apply_rechecks_the_plan_under_lock() {
    let rig = Rig::new();
    rig.seed("range anchor", false, 1);
    let mut rows = [record("earlier"), record("missing"), record("later")];
    rows[0].sent_at = Some("2026-09-10T14:59:00Z".parse().unwrap());
    rows[2].sent_at = Some("2026-09-10T15:01:00Z".parse().unwrap());
    let preview = rig.preview(&rows);
    assert_eq!((preview.missing, preview.out_of_range), (1, 2));
    let extended = plan(
        &rig.config,
        &rig.state,
        SLUG,
        &rows,
        Some(date(2026, 9, 10)),
    )
    .unwrap();
    assert_eq!((extended.missing, extended.out_of_range), (2, 1));
    let lock = repair::lock_store(&rig.config.sync_root()).unwrap();
    assert!(rig.apply(&rows, &preview.plan_id).is_err());
    drop(lock);
    let collector = fs::File::create(rig.state.join("collection.lock")).unwrap();
    collector.try_lock().unwrap();
    assert!(rig.apply(&rows, &preview.plan_id).is_err());
    drop(collector);
    rows[1].text = "different".into();
    assert!(rig.apply(&rows, &preview.plan_id).is_err());
    assert_eq!(rig.snapshot().len(), 1);
}

#[test]
fn refuse_missing_own_name_unknown_slug_and_ambiguous_title_without_echoing_input() {
    let mut rig = Rig::new();
    let rows = [record("payload-z")];
    let check = |rig: &Rig, slug| {
        let error = plan(&rig.config, &rig.state, slug, &rows, None).unwrap_err();
        for private in [ROOM, OTHER, OWN, "payload-z", "unknown-z"] {
            assert!(!error.contains(private));
        }
    };
    check(&rig, "unknown-z");
    rig.config.kakao.own_name = None;
    check(&rig, SLUG);
    rig.config.kakao.own_name = Some(OWN.into());
    rig.registry(&[SLUG, "room-y"]);
    check(&rig, SLUG);
}

#[test]
fn previews_non_text_and_indistinguishable_estimates_are_never_published() {
    let rig = Rig::new();
    rig.seed("shortened…", false, 1);
    rig.seed("repeat", true, 1);
    rig.seed("repeat", true, 2);
    let mut records = vec![record("shortened but complete"), record("repeat")];
    for (kind, label) in [
        (Kind::Notice, "notice"),
        (Kind::FilePlaceholder, "File: test-z.pdf"),
        (Kind::PhotoPlaceholder, "Photo"),
        (Kind::Unknown, "unknown"),
    ] {
        records.push(ExportRecord {
            kind,
            ..record(label)
        });
    }
    let before = rig.snapshot();
    let preview = rig.preview(&records);
    assert_eq!(
        (preview.ambiguous, preview.missing, preview.times),
        (4, 0, 0)
    );
    let attachments = &preview.attachments;
    assert_eq!(
        (attachments.files, attachments.photos, attachments.ambiguous),
        (1, 0, 1)
    );
    rig.apply(&records, &preview.plan_id).unwrap();
    assert_eq!(rig.snapshot(), before);
}

#[test]
fn interrupted_after_times_and_one_message_a_new_plan_finishes_once() {
    let rig = Rig::new();
    rig.seed("estimate", true, 1);
    rig.seed("anchor", false, 1);
    let original = rig.snapshot();
    let room = rig.config.sync_root().join("messages").join(SLUG);
    let times = room.join("times.jsonl");
    let mut rows = [record("first"), record("second"), record("estimate")];
    rows[0].sent_at = Some("2026-09-08T00:00:00+09:00".parse().unwrap());
    rows[1].sent_at = Some("2026-09-09T00:00:00+09:00".parse().unwrap());
    rows[2].sent_at = Some("2026-09-11T00:00:17+09:00".parse().unwrap());
    rows[2].precision = Precision::Second;
    let since = Some(date(2026, 9, 8));
    let preview = || plan(&rig.config, &rig.state, SLUG, &rows, since).unwrap();
    let run = |id: &str| apply(&rig.config, &rig.state, SLUG, &rows, since, id);
    let dry = preview();
    assert_eq!((dry.missing, dry.times), (2, 1));
    // The second destination cannot be created. The first hard link and
    // the time suffix survive, with no ring snapshot yet.
    let blocked = room.join("2026-09-09");
    fs::write(&blocked, "occupied").unwrap();
    assert!(run(&dry.plan_id).is_err());
    assert_eq!(fs::read_to_string(&blocked).unwrap(), "occupied");
    fs::remove_file(blocked).unwrap();
    assert!(!rig.state.join("dedupe.json").exists());
    let partial = rig.snapshot();
    assert_eq!(partial.len(), original.len() + 1);
    let bytes = fs::read(&times).unwrap();
    let line: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(line["precision"], "second");
    assert_eq!(line["sent_at"], "2026-09-11T00:00:17+09:00");
    assert!(run(&dry.plan_id).is_err());
    assert_eq!(rig.snapshot(), partial);
    let next = preview();
    assert_eq!((next.missing, next.times), (1, 0));
    assert_eq!(run(&next.plan_id).unwrap().written, 1);
    assert_eq!(run(&preview().plan_id).unwrap().written, 0);
    let complete = rig.snapshot();
    assert_eq!(complete.len(), original.len() + 2);
    for (file, prior) in partial {
        assert_eq!(complete[&file], prior);
    }
    assert_eq!(fs::read(&times).unwrap(), bytes);
    assert_eq!(rig.poll(&rows[2..]), 0);
}

#[test]
fn resaves_and_competing_claims_are_counted_without_guessing() {
    let rig = Rig::new();
    rig.seed("already dated", false, 1);
    rig.seed("already dated", true, 1);
    rig.seed("shared", true, 1);
    let before = rig.snapshot();
    let rows = [record("already dated"), record("shared"), record("shared")];
    let dry = rig.preview(&rows);
    assert_eq!(
        (dry.resaves, dry.ambiguous, dry.times, dry.missing),
        (1, 3, 0, 0)
    );
    rig.apply(&rows, &dry.plan_id).unwrap();
    assert_eq!(rig.snapshot(), before);
}

#[test]
fn later_time_batch_preserves_the_prefix_and_invalid_input_is_private() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    rig.seed("a", true, 1);
    rig.seed("b", true, 1);
    let rows = [record("a"), record("b")];
    let times = rig
        .config
        .sync_root()
        .join("messages")
        .join(SLUG)
        .join("times.jsonl");
    let first = rig.preview(&rows[..1]);
    rig.apply(&rows[..1], &first.plan_id).unwrap();
    let prefix = fs::read(&times).unwrap();
    let next = rig.preview(&rows);
    assert_eq!(next.times, 1);
    // The scanner can still read the original line, but staging the
    // next batch fails. Root bypasses directory write permissions.
    if !rustix::process::geteuid().is_root() {
        let folder = times.parent().unwrap();
        let mode = fs::metadata(folder).unwrap().permissions();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).unwrap();
        let stopped = rig.apply(&rows, &next.plan_id);
        fs::set_permissions(folder, mode).unwrap();
        assert!(stopped.unwrap_err().contains("Cannot save time records"));
        assert_eq!(fs::read(&times).unwrap(), prefix);
        assert_eq!(rig.preview(&rows).plan_id, next.plan_id);
    }
    rig.apply(&rows, &next.plan_id).unwrap();
    let all = fs::read(&times).unwrap();
    assert!(all.starts_with(&prefix));
    assert_eq!(all.iter().filter(|&&b| b == b'\n').count(), 2);
    let dry = rig.preview(&rows);
    fs::write(&times, "private-fragment").unwrap();
    let error = rig.apply(&rows, &dry.plan_id).unwrap_err();
    assert!(!error.contains("private-fragment"));
    assert_eq!(fs::read_to_string(&times).unwrap(), "private-fragment");
    fs::write(times, all).unwrap();
    assert_eq!(rig.poll(&rows), 0);
}

#[test]
fn renamed_room_keeps_original_ids_and_rejects_changed_history() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let rows = [record("left|right")];
    fs::write(
        rig.state.join("dedupe.json"),
        json!({"rings":{}, "origins":{(ROOM):"original-z"}}).to_string(),
    )
    .unwrap();
    let dry = rig.preview(&rows);
    let stored = rig.snapshot().into_keys().next().unwrap();
    let mut contents = fs::read(&stored).unwrap();
    contents.push(b'\n');
    fs::write(&stored, &contents).unwrap();
    assert!(rig.apply(&rows, &dry.plan_id).is_err());
    let next = rig.preview(&rows);
    assert_eq!(rig.apply(&rows, &next.plan_id).unwrap().written, 1);
    assert_eq!(rig.poll(&rows), 0);
    let expected = kakao::message_hash("original-z", "2026-09-11T00:00", OTHER, "left|right");
    assert!(messages(&rig.snapshot()).contains_key(&format!("sha256:{expected}")));
    assert_eq!(fs::read(stored).unwrap(), contents);
}

#[test]
fn a_shared_legacy_id_cannot_receive_two_different_times() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    rig.seed("one", true, 1);
    let before = rig.snapshot();
    let (file, original) = before
        .iter()
        .find(|(_, data)| {
            serde_json::from_slice::<Value>(data).unwrap()["message"]["text"] == "one"
        })
        .unwrap();
    let mut other: Value = serde_json::from_slice(original).unwrap();
    other["message"]["text"] = "two".into();
    fs::write(file.with_file_name("other.json"), other.to_string()).unwrap();
    let records = [record("one"), record("two")];
    let preview = rig.preview(&records);
    assert_eq!(
        (preview.ambiguous, preview.times, preview.missing),
        (2, 0, 0)
    );
    rig.apply(&records, &preview.plan_id).unwrap();
    assert!(!rig
        .config
        .sync_root()
        .join("messages")
        .join(SLUG)
        .join("times.jsonl")
        .exists());
}

#[test]
fn incomplete_rows_and_possible_cuts_are_counted_once_and_never_filed() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let rows = [
        ExportRecord {
            sender: None,
            ..record("no author")
        },
        ExportRecord {
            sent_at: None,
            ..record("no time")
        },
        ExportRecord {
            sender: None,
            sent_at: None,
            ..record("neither")
        },
        ExportRecord {
            may_be_cut: true,
            ..record("a fragment without punctuation")
        },
    ];
    let before = rig.snapshot();
    let preview = rig.preview(&rows);
    assert_eq!(
        (preview.incomplete, preview.ambiguous, preview.out_of_range),
        (3, 1, 0)
    );
    assert_eq!(
        (
            preview.missing,
            preview.matched,
            preview.times,
            preview.conflicts
        ),
        (0, 0, 0, 0)
    );
    assert!(preview.per_month.is_empty());
    assert_eq!(rig.apply(&rows, &preview.plan_id).unwrap().written, 0);
    assert_eq!(rig.snapshot(), before);
}

#[test]
fn sender_and_clock_conflicts_stop_at_two_minutes_in_both_directions() {
    let rig = Rig::new();
    // Distinct stored rows so no conflict can borrow another one's evidence.
    for text in [
        "minus three",
        "minus two",
        "other sender",
        "plus two",
        "plus three",
    ] {
        rig.seed(text, false, 1);
    }
    rig.seed("upper bound", true, 1);
    let shifted = |text: &str, minutes: i64| ExportRecord {
        sent_at: Some(
            MIDNIGHT.parse::<Timestamp>().unwrap() + SignedDuration::from_secs(minutes * 60),
        ),
        ..record(text)
    };
    let rows = [
        shifted("minus three", -3),
        shifted("minus two", -2),
        ExportRecord {
            sender: Some("sender-y".into()),
            ..record("other sender")
        },
        shifted("plus two", 2),
        shifted("plus three", 3),
    ];
    let since = Some(date(2026, 9, 10));
    let dry = plan(&rig.config, &rig.state, SLUG, &rows, since).unwrap();
    assert_eq!(
        (dry.conflicts, dry.ambiguous, dry.matched, dry.missing),
        (3, 0, 0, 2)
    );
    let result = apply(&rig.config, &rig.state, SLUG, &rows, since, &dry.plan_id).unwrap();
    assert_eq!(result.written, 2);
    let mut published: Vec<_> = messages(&rig.snapshot())
        .into_values()
        .filter(|m| m["engine"] == kakao::ENGINE_EXPORT)
        .map(|m| m["text"].as_str().unwrap().to_owned())
        .collect();
    published.sort();
    assert_eq!(published, ["minus three", "plus three"]);
}

#[test]
fn one_stored_occurrence_covers_only_one_identical_second() {
    let rig = Rig::new();
    rig.seed("echo", false, 1);
    let row = ExportRecord {
        precision: Precision::Second,
        sent_at: Some("2026-09-11T00:00:17+09:00".parse().unwrap()),
        ..record("echo")
    };
    let rows = vec![row; 3];
    let dry = rig.preview(&rows);
    assert_eq!((dry.matched, dry.missing, dry.conflicts), (1, 2, 0));
    assert_eq!(rig.apply(&rows, &dry.plan_id).unwrap().written, 2);
    let next = rig.preview(&rows);
    assert_eq!((next.matched, next.missing, next.conflicts), (3, 0, 0));
    assert_eq!(messages(&rig.snapshot()).len(), 3);
    assert_eq!(rig.poll(&rows), 0);
}

#[test]
fn a_conflict_is_consumed_once_and_an_old_repetition_stays_distinct() {
    let rig = Rig::new();
    rig.seed("again", false, 1);
    let twin = ExportRecord {
        sender: Some("sender-y".into()),
        sent_at: Some("2026-09-11T00:00:17+09:00".parse().unwrap()),
        precision: Precision::Second,
        ..record("again")
    };
    let rows = [
        ExportRecord {
            sent_at: Some("2026-08-01T12:00:00+09:00".parse().unwrap()),
            ..record("again")
        },
        twin.clone(),
        twin,
    ];
    let since = Some(date(2026, 8, 1));
    let dry = plan(&rig.config, &rig.state, SLUG, &rows, since).unwrap();
    assert_eq!((dry.conflicts, dry.missing, dry.ambiguous), (1, 2, 0));
    assert_eq!(
        dry.per_month,
        BTreeMap::from([("2026-08".into(), 1), ("2026-09".into(), 1)])
    );
    assert_eq!(
        apply(&rig.config, &rig.state, SLUG, &rows, since, &dry.plan_id)
            .unwrap()
            .written,
        2
    );
    let next = plan(&rig.config, &rig.state, SLUG, &rows, since).unwrap();
    assert_eq!((next.matched, next.conflicts, next.missing), (2, 1, 0));
}

#[test]
fn sibling_history_never_extends_the_selected_folders_range() {
    let rig = Rig::new();
    let file = rig.seed_in(ROOM, "old-z", "earlier", false, 1);
    let earlier = "2026-09-10T00:00:00+09:00";
    let mut old: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    old["message"]["sent_at"] = earlier.into();
    fs::write(file, old.to_string()).unwrap();
    let rows = [ExportRecord {
        sent_at: Some(earlier.parse().unwrap()),
        ..record("gap")
    }];
    for empty in [true, false] {
        if !empty {
            rig.seed("anchor", false, 1);
        }
        let dry = rig.preview(&rows);
        assert_eq!((dry.out_of_range, dry.missing), (1, 0));
    }
    let since = Some(date(2026, 9, 10));
    let extended = plan(&rig.config, &rig.state, SLUG, &rows, since).unwrap();
    assert_eq!((extended.out_of_range, extended.missing), (0, 1));
}

#[test]
fn sibling_copies_do_not_mask_a_local_match_or_time_correction() {
    let rig = Rig::new();
    rig.seed("exact", false, 1);
    rig.seed("estimate", true, 1);
    for text in ["exact", "estimate"] {
        rig.seed_in(ROOM, "old-z", text, false, 1);
    }
    let rows = [record("exact"), record("estimate")];
    let before = rig.snapshot();
    let dry = rig.preview(&rows);
    assert_eq!((dry.matched, dry.times, dry.other_folder), (2, 1, 0));
    assert_eq!((dry.resaves, dry.ambiguous, dry.missing), (0, 0, 0));
    assert_eq!(rig.apply(&rows, &dry.plan_id).unwrap().written, 0);
    let repeated = rig.preview(&rows);
    assert_eq!(
        (repeated.matched, repeated.times, repeated.resaves),
        (2, 0, 0)
    );
    assert_eq!(rig.snapshot(), before);
    let twins = rig.preview(&[record("exact"), record("exact")]);
    assert_eq!(
        (twins.matched, twins.missing, twins.other_folder),
        (1, 1, 0)
    );
}

#[test]
fn sibling_exact_match_precedes_a_nearby_local_conflict() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    rig.seed_in(ROOM, "old-z", "nearby", false, 1);
    let raw = RawMessage {
        author: OTHER.into(),
        body: "nearby".into(),
        date: Some("2026-09-11".into()),
        time_raw: "12:01 AM".into(),
        ..Default::default()
    };
    let near = kakao::build_envelope(ROOM, SLUG, &raw, &rig.config.now(), 1, kakao::ENGINE_NATIVE);
    poller::write_envelope(&rig.config.sync_root(), &near).unwrap();
    let dry = rig.preview(&[record("nearby"), record("nearby")]);
    assert_eq!((dry.other_folder, dry.conflicts, dry.missing), (1, 1, 0));
}

#[test]
fn unregistered_old_folder_blocks_refiling_only_for_the_same_title() {
    let rig = Rig::new();
    rig.seed("anchor", false, 1);
    let sibling = rig.seed_in(ROOM, "old-z", "carried over", false, 1);
    rig.seed_in("Unrelated test room", "room-y", "new here", false, 1);
    let rows = [record("carried over"), record("new here")];
    let dry = rig.preview(&rows);
    assert_eq!(
        (
            dry.other_folder,
            dry.missing,
            dry.matched,
            dry.ambiguous,
            dry.conflicts
        ),
        (1, 1, 0, 0, 0)
    );
    assert!(!format!("{dry:?}").contains("old-z"));

    // Only the sibling bytes change. Identical counts do not authorize a stale plan.
    let mut bytes = fs::read(&sibling).unwrap();
    bytes.push(b'\n');
    fs::write(&sibling, &bytes).unwrap();
    assert!(rig.apply(&rows, &dry.plan_id).is_err());
    let before = rig.snapshot();
    assert_eq!(before.len(), 3);
    let next = rig.preview(&rows);
    assert_eq!(rig.apply(&rows, &next.plan_id).unwrap().written, 1);
    let after = rig.snapshot();
    assert_eq!(after.len(), 4);
    assert!(before.iter().all(|(p, data)| after.get(p) == Some(data)));
    let saved = messages(&after);
    let added = saved
        .values()
        .find(|m| m["engine"] == kakao::ENGINE_EXPORT)
        .unwrap();
    assert_eq!(added["text"], "new here");
    assert_eq!(added["room_slug"], SLUG);
}

#[test]
fn monthly_counts_cover_only_publishable_rows_on_the_configured_clock() {
    let rig = Rig::new();
    rig.seed("end", false, 1);
    // Starting Aug 17 at midnight in Seoul leaves 15 complete August days.
    // The first nine hours of local September are still August in UTC.
    let start: Timestamp = "2026-08-16T15:00:00Z".parse().unwrap();
    let mut rows: Vec<_> = (0..35_000_i64)
        .map(|i| ExportRecord {
            sent_at: Some(start + SignedDuration::from_secs(i * 60)),
            ..record("synthetic batch")
        })
        .collect();
    rows.push(record("end"));
    rows.push(ExportRecord {
        may_be_cut: true,
        ..record("fragment")
    });
    let before = rig.snapshot();
    let dry = plan(
        &rig.config,
        &rig.state,
        SLUG,
        &rows,
        Some(date(2026, 8, 17)),
    )
    .unwrap();
    assert_eq!((dry.missing, dry.matched, dry.ambiguous), (35_000, 1, 1));
    assert_eq!(
        dry.per_month,
        BTreeMap::from([("2026-08".into(), 21_600), ("2026-09".into(), 13_400)])
    );
    assert_eq!(rig.snapshot(), before);
}

#[test]
fn large_preview_preserves_all_occurrences_of_the_same_frequent_text() {
    let rig = Rig::new();
    rig.seed("frequent", false, 1);
    let start = MIDNIGHT.parse::<Timestamp>().unwrap();
    // Pairs in the same second, including the occurrence already stored.
    // The exact ID reserves it before any nearby-minute conflict.
    let rows: Vec<_> = (0..200_000_i64)
        .map(|i| ExportRecord {
            sent_at: Some(start - SignedDuration::from_secs((99_999 - i / 2) * 60)),
            precision: Precision::Second,
            ..record("frequent")
        })
        .collect();
    let preview = plan(&rig.config, &rig.state, SLUG, &rows, Some(date(2026, 7, 1))).unwrap();
    assert_eq!(
        (preview.missing, preview.matched, preview.conflicts),
        (199_999, 1, 0)
    );
    assert_eq!(preview.per_month.values().sum::<usize>(), preview.missing);
    assert_eq!(rig.snapshot().len(), 1);
}

mod parser {
    use super::*;
    use agent_kakao_relay::export_parser::read;
    use std::io::{BufWriter, Seek, SeekFrom, Write};
    use std::os::unix::fs::symlink;

    const ENGLISH: &[u8] = include_bytes!("fixtures/export/english.csv");
    const DELETED: &str = ",\"\",\"The message has been deleted.\"\n";

    fn header() -> &'static str {
        std::str::from_utf8(ENGLISH)
            .unwrap()
            .split_inclusive('\n')
            .next()
            .unwrap()
    }

    fn parse(bytes: impl AsRef<[u8]>) -> Result<Vec<ExportRecord>, String> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("private-test-z.csv");
        fs::write(&file, bytes.as_ref()).unwrap();
        let parsed =
            read(&file, &TimeZone::get("Asia/Seoul").unwrap(), false).map(|export| export.records);
        assert_eq!(fs::read(&file).unwrap(), bytes.as_ref());
        parsed
    }

    fn refused(bytes: impl AsRef<[u8]>, line: usize) {
        let Err(error) = parse(bytes) else {
            panic!("accepted invalid input at line {line}")
        };
        assert!(error.contains(&format!("line {line}")), "{error}");
        for private in ["private-test-z", "secret-z", "body-z", "2026-09-31"] {
            assert!(!error.contains(private));
        }
    }

    #[test]
    fn english_export_preserves_seconds_order_and_empty_fields() {
        let rows = parse(ENGLISH).unwrap();
        assert_eq!(rows.len(), 15);
        assert!(rows
            .iter()
            .all(|row| matches!(row.precision, Precision::Second)));
        assert_eq!(
            rows[0].sent_at,
            Some("2026-09-10T15:00:07Z".parse().unwrap())
        );
        assert_eq!(rows[0].sender.as_deref(), Some(OTHER));
        assert_eq!(rows[0].text, "Back at the start");
        assert_eq!(rows[1].sender.as_deref(), Some("sender, \"q\""));
        assert_eq!(
            rows[1].text,
            "Left column\nright column, with a \"quote\" and a\ttab"
        );
        assert_eq!(rows[2].sent_at, rows[3].sent_at);
        assert!(rows[2..4]
            .iter()
            .all(|row| matches!(row.kind, Kind::PhotoPlaceholder)));
        assert!(matches!(rows[4].kind, Kind::GroupedPhotos(3)));
        assert_eq!(
            rows.iter()
                .map(ExportRecord::photo_count)
                .collect::<Vec<_>>(),
            [0, 0, 1, 1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(matches!(rows[5].kind, Kind::Unknown));
        assert!(matches!(rows[6].kind, Kind::Unknown));
        assert!(matches!(rows[7].kind, Kind::FilePlaceholder));
        assert_eq!(rows[7].text, "File: test-grid-z.pdf");
        assert!(matches!(rows[8].kind, Kind::Notice));
        assert!(rows[8].sender.is_none() && rows[8].sent_at.is_none());
        assert!(matches!(rows[9].kind, Kind::Text));
        assert!(rows[9].sender.is_none() && rows[9].sent_at.is_some());
        assert!(rows[10..]
            .iter()
            .all(|row| matches!(row.kind, Kind::Notice)));
        assert!(rows[12].sender.is_none());

        let groups = parse(include_bytes!("fixtures/export/grouped-photos.csv")).unwrap();
        assert!(matches!(groups[0].kind, Kind::GroupedPhotos(2)));
        assert!(matches!(groups[1].kind, Kind::GroupedPhotos(30)));
        assert!(matches!(groups[2].kind, Kind::Text));
        assert_eq!(groups[1].photo_count(), 30);
    }

    fn quoted(user: &str, text: &str) -> String {
        format!(
            "{}{DELETED}2026-09-11 00:00:00,\"{}\",\"{}\"\n",
            header(),
            user.replace('"', "\"\""),
            text.replace('"', "\"\"")
        )
    }

    #[test]
    fn quoted_controls_and_line_endings_are_data() {
        let text = "  lead\rreturn\nline\r\npair\t\"quoted\", tail  ";
        let rows = parse(quoted("a,\"b\"", text)).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].sender.as_deref(), Some("a,\"b\""));
        assert_eq!(rows[1].text, text);
    }

    #[test]
    fn user_limit_is_bytes_and_message_limit_is_decoded_code_points() {
        let user = "é".repeat(512);
        let short = "한".repeat(3997) + "🧩";
        let cut = short.clone() + "\"";
        let rows = parse(quoted(&user, &short)).unwrap();
        assert!(!rows[1].may_be_cut);
        let rows = parse(quoted(&user, &cut)).unwrap();
        assert_eq!(rows[1].text, cut);
        assert!(rows[1].may_be_cut);
        refused(quoted(&user, &(cut + "x")), 3);
        refused(quoted(&(user + "x"), "body-z"), 3);
        refused(quoted("secret-z", &"x".repeat(32 * 1024 + 1)), 3);
    }

    #[test]
    fn malformed_or_unordered_input_reports_only_the_physical_line() {
        let valid = quoted("secret-z", "body-z\nsecond line");
        refused(
            valid.replacen("Date,User,Message", "Date,secret-z,Message", 1),
            1,
        );
        refused(&valid[valid.find("Date,").unwrap()..], 1);
        refused(
            format!("{valid},\"secret-z\",\"The message has been deleted.\"\n"),
            5,
        );
        refused(format!("{valid},\"\",\"body-z\"\n"), 5);
        refused(quoted("secret-z\nwrapped", "body-z"), 3);
        refused(quoted("secret-z", "é"), 3);
        let mut bad = valid.as_bytes().to_vec();
        bad.extend_from_slice(b"2026-09-11 00:00:01,\"secret-z\",\"body-z");
        bad.push(255);
        bad.extend_from_slice(b"\"\n");
        refused(bad, 5);
        for date in [
            "2026-09-31 12:00:00",
            "2026-09-11 24:00:00",
            "2026-09-11 00:00:60",
            "2026-09-11 0:01:00",
            "2026-09-11T00:01:00",
            "2026-09-11 00:01:00Z",
            "2026-09-10 23:59:59",
            "\"2026-09-11 00:01:00\"",
        ] {
            refused(format!("{valid}{date},\"secret-z\",\"body-z\"\n"), 5);
        }
        for fields in [
            "secret-z,\"body-z\"\n",
            "\"secret-z\",body-z\n",
            "\"secret-z\"\n",
            "\"secret-z\",\"body-z\",\"fourth\"\n",
            "\"secret-z\",\"body-z\"tail\n",
            "\"secret-z\",\"body-z",
            "\"secret-z\",\"body-z\"",
            "\"secret-z\",\"body-z\"\r\n",
        ] {
            refused(format!("{valid}2026-09-11 00:00:01,{fields}"), 5);
        }
    }

    #[test]
    fn local_date_must_resolve_to_one_instant() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().canonicalize().unwrap().join("zone.csv");
        let zone = TimeZone::get("America/New_York").unwrap();
        for wall in ["2026-03-08 02:30:00", "2026-11-01 01:30:00"] {
            fs::write(
                &file,
                format!("{}{DELETED}{wall},\"secret-z\",\"body-z\"\n", header()),
            )
            .unwrap();
            let Err(error) = read(&file, &zone, false) else {
                panic!("guessed a local time")
            };
            assert!(error.contains("line 3") && !error.contains("secret-z"));
        }
    }

    #[test]
    fn refuses_links_at_any_depth_directories_and_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("sample.csv");
        fs::write(&file, ENGLISH).unwrap();
        symlink(&file, root.join("linked.csv")).unwrap();
        symlink(&root, root.join("alias")).unwrap();
        for path in [
            root.join("linked.csv"),
            root.join("alias/sample.csv"),
            root.clone(),
        ] {
            assert!(read(&path, &TimeZone::UTC, false).is_err());
        }
        let fifo = root.join("pipe");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        // A blocking open on a FIFO with no writer would hang the suite.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(read(&fifo, &TimeZone::UTC, false).is_err())
                .unwrap()
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn file_and_record_limits_are_inclusive() {
        const BYTES: usize = 64 * 1024 * 1024;
        const COUNT: usize = 200_000;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("size.csv");
        // Both maxima in a single valid file. Distribute the remaining
        // bytes between two legal row sizes, without a second 64 MiB buffer.
        let prefix = format!("{}{DELETED}", header());
        let bytes = BYTES - prefix.len();
        let count = COUNT - 1;
        let mut file = BufWriter::new(fs::File::create(&path).unwrap());
        file.write_all(prefix.as_bytes()).unwrap();
        let extra = bytes % count;
        for (size, repeat) in [(bytes / count, count - extra), (bytes / count + 1, extra)] {
            let mut row = "2026-09-11 00:00:07,\"sender-z\",\"".to_string();
            row.push_str(&"x".repeat(size - row.len() - 2));
            row.push_str("\"\n");
            for _ in 0..repeat {
                file.write_all(row.as_bytes()).unwrap();
            }
        }
        file.flush().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), BYTES as u64);
        assert_eq!(
            read(&path, &TimeZone::UTC, false).unwrap().records.len(),
            COUNT
        );
        file.seek(SeekFrom::End(-2)).unwrap();
        file.write_all(b"x\"\n").unwrap();
        file.flush().unwrap();
        assert!(read(&path, &TimeZone::UTC, false).is_err());
        drop(file);
        fs::write(&path, format!("{}{}", header(), DELETED.repeat(COUNT + 1))).unwrap();
        assert!(read(&path, &TimeZone::UTC, false).is_err());
    }
}

mod attachments {
    use super::*;
    use std::collections::BTreeSet;
    use unicode_normalization::UnicodeNormalization;

    fn room() -> Rig {
        let rig = Rig::new();
        rig.seed("lower bound", false, 1);
        rig.seed("upper bound", true, 1);
        rig
    }

    fn placeholder(kind: Kind, label: &str, minute: i64) -> ExportRecord {
        ExportRecord {
            kind,
            sent_at: Some(
                MIDNIGHT.parse::<Timestamp>().unwrap() + SignedDuration::from_secs(60 * minute),
            ),
            precision: Precision::Second,
            ..record(label)
        }
    }

    fn file(name: &str, minute: i64) -> ExportRecord {
        placeholder(Kind::FilePlaceholder, &format!("File: {name}"), minute)
    }

    fn ledger(rig: &Rig) -> PathBuf {
        rig.config
            .sync_root()
            .join("messages")
            .join(SLUG)
            .join("attachments.jsonl")
    }

    fn entries(rig: &Rig) -> Vec<Value> {
        fs::read_to_string(ledger(rig))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn native_file(rig: &Rig, name: &str, at: &str, occurrence: u32) -> String {
        native_file_on(rig, name, "2026-09-11", at, occurrence)
    }

    fn native_file_on(rig: &Rig, name: &str, day: &str, at: &str, occurrence: u32) -> String {
        let raw = RawMessage {
            author: OTHER.into(),
            body: name.into(),
            has_attachment: true,
            attachment_count: 1,
            attachment_names: vec![name.into()],
            date: Some(day.into()),
            time_raw: at.into(),
            ..Default::default()
        };
        let envelope = kakao::build_envelope(
            ROOM,
            SLUG,
            &raw,
            &rig.config.now(),
            occurrence,
            kakao::ENGINE_NATIVE,
        );
        poller::write_envelope(&rig.config.sync_root(), &envelope).unwrap();
        envelope.message.id
    }

    fn saved(rig: &Rig, name: &str, time: &str) -> PathBuf {
        let path = rig.tmp.path().join(name);
        fs::write(&path, b"fixture").unwrap();
        let capture = json!({
            "schema": "kakao-file/v1", "chat": ROOM, "room_slug": SLUG, "sender": OTHER,
            "name": name, "size_label": "7 B", "size_bytes": 7, "expiry": null, "time_raw": time,
            "saved_path": path, "captured_at": "2026-09-11T00:04:00+09:00",
            "adopted": false, "extension": {"source": "synthetic", "version": 1}
        });
        let manifest = rig.config.sync_root().join("media/captured.jsonl");
        // Preserve the original bytes even when re-encoding would lose spaces.
        fs::write(&manifest, format!("  {capture}  \n")).unwrap();
        manifest
    }

    #[test]
    fn pending_ids_preserve_repeated_photos_and_count_a_group_as_one_message() {
        let rig = room();
        let photo = placeholder(Kind::PhotoPlaceholder, "Photo", 1);
        let rows = [
            file("test-z.pdf", 1),
            photo.clone(),
            photo,
            placeholder(Kind::GroupedPhotos(3), "3 photos", 1),
        ];
        let before = rig.snapshot();
        let dry = rig.preview(&rows);
        let counts = &dry.attachments;
        assert_eq!((counts.files, counts.photos, counts.ambiguous), (1, 5, 0));
        assert_eq!((counts.expired, counts.unavailable, dry.missing), (0, 0, 0));
        assert!(!format!("{dry:?}").contains("test-z.pdf"));
        assert!(!ledger(&rig).exists());
        assert_eq!(rig.apply(&rows, &dry.plan_id).unwrap().written, 0);
        let pending = entries(&rig);
        assert_eq!(pending.len(), 4);
        let mut ids = BTreeSet::new();
        let mut photos = Vec::new();
        for entry in &pending {
            let id = entry["message_id"].as_str().unwrap();
            assert!(!id.is_empty() && ids.insert(id));
            assert_eq!(entry["status"], "pending");
            assert_eq!(entry["sent_at"], "2026-09-11T00:01:00+09:00");
            if entry["name"].is_null() {
                photos.push(entry["count"].as_u64().unwrap());
            } else {
                assert_eq!(entry["name"], "test-z.pdf");
                assert_eq!(entry["count"], 1);
            }
        }
        photos.sort_unstable();
        assert_eq!(photos, [1, 1, 3]);
        for (name, count, occurrence) in [("test-z.pdf", 0, 1), ("", 1, 1), ("", 1, 2), ("", 3, 1)]
        {
            let raw = RawMessage {
                author: OTHER.into(),
                body: name.into(),
                has_image: count != 0,
                image_count: count,
                has_attachment: count == 0,
                date: Some("2026-09-11".into()),
                time_raw: "12:01 AM".into(),
                ..Default::default()
            };
            let expected = kakao::build_envelope(
                ROOM,
                SLUG,
                &raw,
                &rig.config.now(),
                occurrence,
                kakao::ENGINE_NATIVE,
            );
            assert!(ids.contains(expected.message.id.as_str()));
        }
        let again = rig.preview(&rows);
        rig.apply(&rows, &again.plan_id).unwrap();
        assert_eq!(entries(&rig), pending);
        assert_eq!(rig.snapshot(), before);
    }

    #[test]
    fn importing_again_does_not_reopen_expired_or_unavailable_requests() {
        let rig = room();
        let rows = [
            file("test-z.pdf", 1),
            placeholder(Kind::GroupedPhotos(3), "3 photos", 2),
        ];
        rig.apply(&rows, &rig.preview(&rows).plan_id).unwrap();
        // Model a completed collection pass, without opening a room.
        let mut settled = entries(&rig);
        let mut bytes = Vec::new();
        for item in &mut settled {
            let status = if item["name"].is_null() {
                "unavailable"
            } else {
                "expired"
            };
            item["status"] = status.into();
            serde_json::to_writer(&mut bytes, item).unwrap();
            bytes.push(b'\n');
        }
        fs::write(ledger(&rig), &bytes).unwrap();
        let dry = rig.preview(&rows);
        let counts = &dry.attachments;
        assert_eq!(
            (
                counts.files,
                counts.photos,
                counts.expired,
                counts.unavailable
            ),
            (0, 0, 1, 3)
        );
        rig.apply(&rows, &dry.plan_id).unwrap();
        assert_eq!(entries(&rig), settled);
    }

    #[test]
    fn same_minute_row_in_a_previous_folder_makes_the_photo_ambiguous() {
        let rig = Rig::new();
        rig.seed("upper bound", true, 1);
        rig.seed_in(ROOM, "old-z", "possible photo", false, 1);
        let mut different = placeholder(Kind::PhotoPlaceholder, "Photo", 0);
        different.sender = Some("sender-y".into());
        let rows = [placeholder(Kind::PhotoPlaceholder, "Photo", 0), different];
        let since = Some(date(2026, 9, 11));
        let dry = plan(&rig.config, &rig.state, SLUG, &rows, since).unwrap();
        assert_eq!((dry.attachments.ambiguous, dry.attachments.photos), (1, 1));
        apply(&rig.config, &rig.state, SLUG, &rows, since, &dry.plan_id).unwrap();
        assert_eq!(entries(&rig).len(), 1);
    }

    #[test]
    fn late_links_respect_the_absolute_capture_minute_even_without_a_clock() {
        for (at, raw, expected) in [
            ("2026-09-01T00:01:15+09:00", Some("00:01"), 0),
            ("2026-09-01T00:01:15+09:00", None, 0),
            ("2026-09-10T15:00:59.999Z", Some("00:01"), 0),
            ("2026-09-10T15:01:00Z", Some("00:01"), 1),
            ("2026-09-12T00:04:00+09:00", None, 1),
        ] {
            let rig = room();
            let name = "recurring-z.pdf";
            let id = native_file(&rig, name, "12:01 AM", 1);
            let mut row = file(name, 1);
            row.sent_at = Some("2026-09-11T00:01:45+09:00".parse().unwrap());
            let rows = [row];
            let manifest = saved(&rig, name, "00:01");
            let mut capture: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            capture["captured_at"] = at.into();
            capture["time_raw"] = raw.into();
            let before = format!("{capture}\n");
            fs::write(&manifest, &before).unwrap();
            let dry = rig.preview(&rows);
            let c = &dry.attachments;
            assert_eq!(
                (c.links, c.unlinked, c.files),
                (expected, 1 - expected, 1 - expected),
                "{at}"
            );
            rig.apply(&rows, &dry.plan_id).unwrap();
            let after = fs::read_to_string(&manifest).unwrap();
            if expected == 0 {
                assert_eq!(after, before);
                assert_eq!(entries(&rig)[0]["status"], "pending");
            } else {
                let link: Value =
                    serde_json::from_str(after.strip_prefix(&before).unwrap()).unwrap();
                assert_eq!(link["message_id"], id);
            }
            assert_eq!(rig.preview(&rows).attachments.links, 0);
        }
    }

    #[test]
    fn only_messages_already_sent_can_compete_for_a_late_link() {
        for clock in [Some("00:01"), None] {
            let rig = room();
            let name = "recurring-z.pdf";
            let early = native_file_on(&rig, name, "2026-09-01", "12:01 AM", 1);
            let late = native_file(&rig, name, "12:01 AM", 1);
            let rows = [file(name, 1 - 10 * 1440), file(name, 1)];
            let manifest = saved(&rig, name, "00:01");
            let mut capture: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            capture["time_raw"] = clock.into();
            capture["captured_at"] = "2026-09-01T00:01:00+09:00".into();
            let before = format!("  {capture}  \n");
            fs::write(&manifest, &before).unwrap();
            let dry = rig.preview(&rows);
            let counts = &dry.attachments;
            assert_eq!((counts.links, counts.unlinked, counts.files), (1, 0, 1));
            assert_eq!(fs::read_to_string(&manifest).unwrap(), before);
            rig.apply(&rows, &dry.plan_id).unwrap();
            let after = fs::read_to_string(&manifest).unwrap();
            let link: Value = serde_json::from_str(after.strip_prefix(&before).unwrap()).unwrap();
            capture["message_id"] = early.into();
            assert_eq!(link, capture);
            assert!(entries(&rig)
                .iter()
                .any(|item| item["message_id"] == late && item["status"] == "pending"));
            assert_eq!(rig.preview(&rows).attachments.links, 0);
        }
    }

    #[test]
    fn an_estimated_namesake_with_a_different_read_clock_blocks_a_late_link() {
        let rig = room();
        let name = "estimated-z.pdf";
        native_file(&rig, name, "12:01 AM", 1);
        // Another sender keeps the estimate out of the export row match.
        // The saved file has no reliable sender or send date.
        let path = rig.seed_in(ROOM, SLUG, "estimate", true, 1);
        let mut envelope: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        envelope["message"]["attachments"] = json!([{"type":"file","name":name}]);
        envelope["message"]["sender"] = "other-z".into();
        envelope["message"]["text"] = name.into();
        fs::write(path, envelope.to_string()).unwrap();
        let rows = [file(name, 1)];
        let manifest = saved(&rig, name, "00:01");
        let mut capture: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        capture["sender"] = Value::Null;
        let before = format!("{capture}\n");
        fs::write(&manifest, &before).unwrap();
        let dry = rig.preview(&rows);
        let counts = &dry.attachments;
        assert_eq!((counts.links, counts.unlinked, counts.files), (0, 1, 1));
        rig.apply(&rows, &dry.plan_id).unwrap();
        assert_eq!(fs::read_to_string(&manifest).unwrap(), before);
        assert_eq!(entries(&rig)[0]["status"], "pending");
    }

    #[test]
    fn estimated_photo_ambiguity_uses_sender_capture_time_and_attachment_kind() {
        for (read, sender, photo, ambiguous) in [
            ("00:02:00", OTHER, true, true),
            ("00:01:15", OTHER, true, true),
            ("00:00:59", OTHER, true, false),
            ("00:02:00", OTHER, false, false),
            ("00:02:00", "other-z", true, false),
            // Any same-sender row in the send minute still wins.
            ("00:01:00", OTHER, false, true),
        ] {
            let rig = room();
            let path = rig.seed_in(ROOM, SLUG, "sample", true, 1);
            let mut envelope: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let at = format!("2026-09-11T{read}+09:00");
            let msg = &mut envelope["message"];
            msg["sender"] = sender.into();
            msg["sent_at"] = at.clone().into();
            msg["captured_at"] = at.into();
            if photo {
                msg["attachments"] = json!([{"type":"photo","name":null,"path":null}]);
            }
            fs::write(path, envelope.to_string()).unwrap();
            let mut rows = [
                placeholder(Kind::PhotoPlaceholder, "Photo", 1),
                placeholder(Kind::GroupedPhotos(3), "3 photos", 1),
            ];
            for row in &mut rows {
                row.sent_at = Some("2026-09-11T00:01:15+09:00".parse().unwrap());
            }
            let dry = rig.preview(&rows);
            assert_eq!(
                (dry.attachments.ambiguous, dry.attachments.photos),
                if ambiguous { (2, 0) } else { (0, 4) },
                "{read} {sender} {photo}"
            );
            rig.apply(&rows, &dry.plan_id).unwrap();
            assert_eq!(ledger(&rig).exists(), !ambiguous);
        }
    }

    fn shows_apply_hint(preview: &Report) -> bool {
        let mut output = staix_cli_output::Report::default();
        agent_kakao_relay::cli_views::import_export(
            &mut output,
            preview,
            agent_kakao_relay::export_parser::EnglishEvidence::Confirmed,
            false,
        );
        output
            .render(false)
            .unwrap()
            .join("\n")
            .contains(&format!("--apply --plan {}", preview.plan_id))
    }

    #[test]
    fn resume_hint_survives_a_link_append_without_the_list_write() {
        let rig = room();
        let name = "resume-z.pdf";
        native_file(&rig, name, "12:01 AM", 1);
        let rows = [file(name, 1)];
        let manifest = saved(&rig, name, "00:01");
        let dry = rig.preview(&rows);
        assert_eq!(dry.attachments.links, 1);
        assert!(shows_apply_hint(&dry));
        rig.apply(&rows, &dry.plan_id).unwrap();
        let linked = fs::read(&manifest).unwrap();
        let list = fs::read(ledger(&rig)).unwrap();
        // Recreate the exact state after the append and before list publication.
        fs::remove_file(ledger(&rig)).unwrap();
        let retry = rig.preview(&rows);
        let a = &retry.attachments;
        assert_eq!(
            (retry.missing, retry.times, a.files, a.photos, a.links),
            (0, 0, 0, 0, 0)
        );
        assert!(shows_apply_hint(&retry));
        assert!(!ledger(&rig).exists());
        rig.apply(&rows, &retry.plan_id).unwrap();
        assert_eq!(fs::read(ledger(&rig)).unwrap(), list);
        assert_eq!(fs::read(manifest).unwrap(), linked);
        assert!(!shows_apply_hint(&rig.preview(&rows)));
    }

    #[test]
    fn an_unchanged_pending_list_needs_no_apply_hint() {
        let rig = room();
        let rows = [file("pending-z.pdf", 1)];
        let dry = rig.preview(&rows);
        assert!(shows_apply_hint(&dry));
        rig.apply(&rows, &dry.plan_id).unwrap();
        let same = rig.preview(&rows);
        assert_eq!(same.attachments.files, 1);
        assert!(!shows_apply_hint(&same));
    }

    #[test]
    fn estimated_file_is_ambiguous_only_if_the_read_could_have_seen_it() {
        for (captured, ambiguous) in [
            ("2026-09-11T00:02:00+09:00", 1),
            ("2026-09-11T00:01:15+09:00", 1),
            ("2026-09-11T00:01:14+09:00", 0),
            ("2026-09-10T23:59:59+09:00", 0),
        ] {
            let rig = room();
            let name = "estimated-z.pdf";
            let path = rig.seed_in(ROOM, SLUG, name, true, 1);
            let mut envelope: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            envelope["message"]["attachments"] = json!([{"type":"file","name":name,"path":null}]);
            envelope["message"]["sent_at"] = captured.into();
            envelope["message"]["captured_at"] = captured.into();
            fs::write(path, envelope.to_string()).unwrap();
            let manifest = saved(&rig, name, "00:01");
            let mut saved: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            saved["message_id"] = envelope["message"]["id"].clone();
            fs::write(&manifest, saved.to_string()).unwrap();
            let mut row = file(name, 1);
            row.sent_at = Some("2026-09-11T00:01:15+09:00".parse().unwrap());
            let rows = [row];
            let dry = rig.preview(&rows);
            assert_eq!(
                (dry.attachments.ambiguous, dry.attachments.files),
                (ambiguous, 1 - ambiguous),
                "{captured}"
            );
            rig.apply(&rows, &dry.plan_id).unwrap();
            assert_eq!(ledger(&rig).exists(), ambiguous == 0);
            assert_eq!(fs::read_to_string(manifest).unwrap(), saved.to_string());
        }
    }

    #[test]
    fn link_uses_nfc_name_and_clock_and_appends_once_even_after_an_interruption() {
        let rig = room();
        let name = "café-z.pdf";
        let expected = native_file(&rig, name, "12:01 AM", 1);
        native_file(&rig, name, "12:02 AM", 1);
        let rows = [file(name, 1), file(name, 2)];
        let stale = rig.preview(&rows);
        let manifest = saved(&rig, &name.nfd().collect::<String>(), "00:01");
        let prefix = fs::read(&manifest).unwrap();
        assert!(rig.apply(&rows, &stale.plan_id).is_err());
        assert_eq!(fs::read(&manifest).unwrap(), prefix);
        let dry = rig.preview(&rows);
        assert_eq!((dry.attachments.links, dry.attachments.unlinked), (1, 0));

        if !rustix::process::geteuid().is_root() {
            let path = ledger(&rig);
            let folder = path.parent().unwrap();
            let mode = fs::metadata(folder).unwrap().permissions();
            fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).unwrap();
            let stopped = rig.apply(&rows, &dry.plan_id);
            fs::set_permissions(folder, mode).unwrap();
            assert!(stopped.is_err());
            assert!(!path.exists());
            assert_eq!(fs::read_to_string(&manifest).unwrap().lines().count(), 2);
        }
        let retry = rig.preview(&rows);
        rig.apply(&rows, &retry.plan_id).unwrap();
        let linked = fs::read(&manifest).unwrap();
        let suffix = linked.strip_prefix(prefix.as_slice()).unwrap();
        assert_eq!(suffix.iter().filter(|&&b| b == b'\n').count(), 1);
        let mut original: Value = serde_json::from_slice(&prefix).unwrap();
        original["message_id"] = expected.clone().into();
        assert_eq!(serde_json::from_slice::<Value>(suffix).unwrap(), original);
        let after = entries(&rig);
        assert!(after
            .iter()
            .any(|entry| entry["status"] == "linked" && entry["message_id"] == expected));
        let again = rig.preview(&rows);
        assert_eq!(again.attachments.links, 0);
        rig.apply(&rows, &again.plan_id).unwrap();
        assert_eq!(fs::read(manifest).unwrap(), linked);
        assert_eq!(entries(&rig), after);
    }

    #[test]
    fn an_unfiled_repeat_blocks_the_other_occurrence_and_keeps_its_own_id() {
        let rig = room();
        let name = "test-z.pdf";
        let id = native_file(&rig, name, "12:01 AM", 1);
        let rows = vec![file(name, 1); 2];
        let manifest = saved(&rig, name, "00:01");
        let prefix = fs::read(&manifest).unwrap();
        let dry = rig.preview(&rows);
        assert_eq!(
            (
                dry.attachments.files,
                dry.attachments.links,
                dry.attachments.unlinked
            ),
            (2, 0, 1)
        );
        rig.apply(&rows, &dry.plan_id).unwrap();
        let items = entries(&rig);
        assert_eq!(items.len(), 2);
        assert!(items.iter().any(|item| item["message_id"] == id));
        assert_eq!(fs::read(manifest).unwrap(), prefix);
    }

    fn later_match_with_unfiled_occurrence(status: &str) {
        let rig = room();
        let name = "later-z.pdf";
        let rows = vec![file(name, 1); 2];
        rig.apply(&rows, &rig.preview(&rows).plan_id).unwrap();
        let id = native_file(&rig, name, "12:01 AM", 1);
        let manifest = saved(&rig, name, "00:01");
        let prefix = fs::read(&manifest).unwrap();
        let blocked = rig.preview(&rows);
        assert_eq!(blocked.attachments.links, 0);
        let mut data = String::new();
        for mut item in entries(&rig) {
            if item["message_id"] != id {
                item["status"] = status.into();
            }
            data.push_str(&format!("{item}\n"));
        }
        fs::write(ledger(&rig), &data).unwrap();
        assert!(rig.apply(&rows, &blocked.plan_id).is_err());
        assert_eq!(fs::read(&manifest).unwrap(), prefix);
        let dry = rig.preview(&rows);
        if status == "unavailable" {
            assert_eq!((dry.attachments.links, dry.attachments.unavailable), (0, 1));
            assert_eq!(dry.attachments.unlinked, 1);
            rig.apply(&rows, &dry.plan_id).unwrap();
            assert_eq!(fs::read(&manifest).unwrap(), prefix);
            return;
        }
        assert_eq!((dry.attachments.links, dry.attachments.expired), (1, 1));
        rig.apply(&rows, &dry.plan_id).unwrap();
        assert_eq!(rig.preview(&rows).attachments.links, 0);
        let linked = fs::read(&manifest).unwrap();
        let entry: Value =
            serde_json::from_slice(linked.strip_prefix(prefix.as_slice()).unwrap()).unwrap();
        assert_eq!(entry["message_id"], id);
    }

    #[test]
    fn an_expired_unfiled_occurrence_does_not_block_a_later_unique_match() {
        later_match_with_unfiled_occurrence("expired");
    }

    #[test]
    fn an_unavailable_unfiled_occurrence_still_blocks_a_later_match() {
        later_match_with_unfiled_occurrence("unavailable");
    }

    #[test]
    fn a_different_import_cannot_link_an_earlier_request() {
        let rig = room();
        let name = "test-z.pdf";
        let first = [file(name, 1)];
        rig.apply(&first, &rig.preview(&first).plan_id).unwrap();
        native_file(&rig, name, "12:01 AM", 1);
        let manifest = saved(&rig, name, "00:01");
        let prefix = fs::read(&manifest).unwrap();
        let rows = [file("test-y.pdf", 2)];
        let dry = rig.preview(&rows);
        assert_eq!(dry.attachments.links, 0);
        rig.apply(&rows, &dry.plan_id).unwrap();
        assert_eq!(fs::read(manifest).unwrap(), prefix);
        assert_eq!(rig.preview(&first).attachments.links, 1);
    }

    #[test]
    fn no_link_without_a_unique_stored_file_at_the_right_time() {
        let name = "test-z.pdf";
        for (saved_name, time, candidates) in [
            (name, "00:01", 0),
            (name, "00:01", 2),
            (name, "00:02", 1),
            ("different-z.pdf", "00:01", 1),
        ] {
            let rig = room();
            for occurrence in 1..=candidates {
                native_file(&rig, name, "12:01 AM", occurrence);
            }
            let rows = vec![file(name, 1); candidates.max(1) as usize];
            let manifest = saved(&rig, saved_name, time);
            let prefix = fs::read(&manifest).unwrap();
            let dry = rig.preview(&rows);
            assert_eq!((dry.attachments.links, dry.attachments.unlinked), (0, 1));
            rig.apply(&rows, &dry.plan_id).unwrap();
            assert_eq!(fs::read(manifest).unwrap(), prefix);
        }
    }
}
