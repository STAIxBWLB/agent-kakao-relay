//! Synthetic clocks and temporary profiles, independent of the test runner's zone.
use agent_kakao_relay::{config::Config, kakao, poller, state};
use jiff::{civil::date, tz::TimeZone, Timestamp};
use std::fs;

#[test]
fn omitted_zone_follows_the_system_and_an_invalid_override_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let default = Config::load_or_create(&path).unwrap();
    assert_eq!(default.time_zone(), TimeZone::system());
    default.save(&path).unwrap();
    assert!(!fs::read_to_string(&path).unwrap().contains("timezone:"));
    for invalid in ["Unknown/Invalid", "null", "''", "'+09:00'", "Etc/Unknown"] {
        fs::write(&path, format!("timezone: {invalid}\n")).unwrap();
        assert!(
            Config::load(&path)
                .unwrap_err()
                .to_string()
                .contains("timezone"),
            "{invalid}"
        );
    }
    fs::write(&path, "timezone: America/New_York\nfuture_key: 123\n").unwrap();
    let config = Config::load(&path).unwrap();
    assert_eq!(config.schedule_mode(), "legacy_interval");
    config.save(&path).unwrap();
    let loaded = Config::load(&path).unwrap();
    assert_eq!(loaded.time_zone().iana_name(), Some("America/New_York"));
    assert_eq!(loaded.extra, config.extra);
}

#[test]
fn gaps_move_forward_and_folded_hours_claim_one_local_day_even_after_restart() {
    for (day, target, first, later, next) in [
        (
            date(2026, 3, 8),
            "02:30",
            "2026-03-08T03:30:00-04:00",
            "2026-03-08T07:45:00Z",
            "2026-03-09T02:30:00-04:00",
        ),
        (
            date(2026, 11, 1),
            "01:30",
            "2026-11-01T01:30:00-04:00",
            "2026-11-01T01:05:00-05:00",
            "2026-11-02T01:30:00-05:00",
        ),
        (
            date(2026, 8, 23),
            "03:00",
            "2026-08-23T03:00:00-04:00",
            "2026-08-24T03:00:00Z",
            "2026-08-24T03:00:00-04:00",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(
            &path,
            format!("timezone: America/New_York\nschedule:\n  time: '{target}'\n"),
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        let at = first.parse::<Timestamp>().unwrap();
        let before = at - jiff::SignedDuration::from_secs(1);
        let due = |config: &Config, instant: Timestamp| {
            poller::collection_due(
                config,
                dir.path(),
                &instant.to_zoned_datetime(TimeZone::UTC),
                None,
            )
        };
        assert!(!due(&cfg, before));
        assert!(due(&cfg, at));
        let later = later.parse::<Timestamp>().unwrap();
        assert!(due(&cfg, later));
        let minutes = cfg.schedule_minutes().unwrap();
        let local = later.to_zoned_datetime(cfg.time_zone());
        assert_eq!(
            state::fmt_time(&state::next_schedule_at(&local, minutes, None)),
            first
        );
        assert!(state::claim_daily_run(dir.path(), day).unwrap());
        let restarted = Config::load(&path).unwrap();
        assert!(!due(&restarted, later));
        assert!(!state::claim_daily_run(dir.path(), day).unwrap());
        assert_eq!(
            state::fmt_time(&state::next_schedule_at(&local, minutes, Some(day))),
            next
        );
        assert!(due(&restarted, next.parse().unwrap()));
    }
}

#[test]
fn replay_orders_instants_across_offsets_and_keeps_the_original_kst_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut marks = poller::DedupeStore::default();
    marks.observe_high_water("fixture", "2026-11-01T01:55:00-04:00");
    marks.observe_high_water("fixture", "2026-11-01T01:05:00-05:00");
    marks.save(dir.path()).unwrap();
    let marks = poller::DedupeStore::load(dir.path()).unwrap();
    assert!(marks.below_high_water("fixture", "2026-11-01T01:59:00-04:00"));
    assert!(!marks.below_high_water("fixture", "2026-11-01T06:05:00Z"));

    let zone = TimeZone::get("Asia/Seoul").unwrap();
    let instant = "2026-09-01T18:00:00Z".parse::<Timestamp>().unwrap();
    let raw = kakao::RawMessage {
        author: "Alice".into(),
        body: "hello".into(),
        time_raw: "14:05".into(),
        ..Default::default()
    };
    let envelope = kakao::build_envelope(
        "Garden Club",
        "garden-club",
        &raw,
        &instant.to_zoned_datetime(zone),
        1,
        kakao::ENGINE_NATIVE,
    );
    assert_eq!(
        envelope.message.id,
        "sha256:e0745934af9625a7ba191be0368e8d4fd79bd6fa2c836308efca5eca8a755a30"
    );
    assert_eq!(envelope.message.sent_at, "2026-09-01T14:05:00+09:00");
    assert!(envelope.message.sent_at_estimated);
}

#[test]
fn midnight_estimates_rebuild_the_displayed_clock_on_the_previous_day() {
    let zone = TimeZone::get("America/New_York").unwrap();
    for (at, expected) in [
        ("2026-03-08T00:05:00-05:00", "2026-03-07T02:30:00-05:00"),
        ("2026-03-09T00:05:00-04:00", "2026-03-08T03:30:00-04:00"),
    ] {
        let read = at
            .parse::<Timestamp>()
            .unwrap()
            .to_zoned_datetime(zone.clone());
        let sent = kakao::derive_sent_at("02:30", &read);
        assert_eq!(state::fmt_time(&sent), expected);
    }
}
