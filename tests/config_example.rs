use agent_kakao_relay::config::{
    ChatConfig, CollectConfig, Config, ExportConfig, FilesConfig, KakaoConfig, MediaConfig,
    ScheduleConfig, SendConfig, UiConfig,
};
use serde_yaml::Value;

#[test]
fn example_covers_supported_config_keys() {
    let example = include_str!("../config.example.yaml");
    let active: Config = serde_yaml::from_str(example).unwrap();
    assert!(active.collect.expand_long);
    assert!(active.chats.iter().all(|chat| chat.kind.is_none()));

    // Count commented YAML keys at their actual indentation, never prose
    // mentioning a key or a field with the same name in another section.
    let mut documented = String::new();
    for line in example.lines() {
        let content = line.trim_start();
        let key = content.strip_prefix("# ").and_then(|s| s.split_once(':'));
        if key.is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        }) {
            documented.push_str(&line.replacen("# ", "", 1));
        } else {
            documented.push_str(line);
        }
        documented.push('\n');
    }
    let yaml: Value = serde_yaml::from_str(&documented).unwrap();
    let mut missing = Vec::new();
    // Destructure without '..' so adding even an optional field requires
    // documenting it or explicitly classifying it as internal here.
    macro_rules! check {
        ($section:expr, $ty:ident => $($field:ident),+ $(,)? $(; internal: $($skip:ident),+)?) => {{
            let $ty { $($field: _,)+ $($($skip: _,)+)? } = $ty::default();
            let sections = match $section {
                Value::Sequence(rows) => rows.as_slice(),
                section => std::slice::from_ref(section),
            };
            for key in [$(stringify!($field)),+] {
                if !sections.iter().any(|row| row.get(key).is_some()) {
                    missing.push(format!("{}.{key}", stringify!($ty)));
                }
            }
        }};
    }

    // Internal rename state, flattened unknown keys (including legacy kmsg)
    // and a runtime migration note. test_now exists only in library unit tests.
    check!(&yaml, Config =>
        kakao, timezone, schedule, poll_interval_seconds, read_limit, sync_root,
        chats, media, files, export, collect, send, ui;
        internal: renamed_slugs, extra, kmsg_note
    );
    check!(&yaml["kakao"], KakaoConfig => self_chat, own_name);
    check!(&yaml["schedule"], ScheduleConfig => time);
    check!(&yaml["chats"], ChatConfig =>
        name, enabled, priority, send_allowed, files_allowed, photos_allowed, export_allowed, kind
    );
    check!(&yaml["media"], MediaConfig => cache_dirs);
    check!(&yaml["files"], FilesConfig =>
        enabled, photos_enabled, download_dir, room_folders, max_mb, per_cycle_limit,
        max_pages, helper, room_time_budget_secs, accept_nonfriend_warning
    );
    check!(&yaml["export"], ExportConfig => enabled, folder);
    assert!(!active.export.enabled);
    assert!(active.chats.iter().all(|chat| !chat.export_allowed));
    check!(&yaml["collect"], CollectConfig => expand_long, skip_unchanged);
    check!(&yaml["send"], SendConfig => enabled, max_age_seconds);
    check!(&yaml["ui"], UiConfig => bind, token);
    assert!(
        missing.is_empty(),
        "Missing from config.example.yaml: {missing:?}"
    );
}
