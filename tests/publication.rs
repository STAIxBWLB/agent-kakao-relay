//! Offline source checks. No GitHub requests, real profiles or delivery attempts.
use agent_kakao_relay::config::{ChatConfig, Config};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn publication_defaults_match_both_readmes() {
    let cfg = Config::default();
    let room = ChatConfig::default();
    for readme in [
        include_str!("../README.md"),
        include_str!("../README.ko.md"),
    ] {
        for (key, value) in [
            ("sync_root", cfg.sync_root.clone()),
            ("ui.bind", cfg.ui.bind.clone()),
            ("read_limit", cfg.read_limit.to_string()),
            (
                "poll_interval_seconds",
                cfg.poll_interval_seconds.to_string(),
            ),
            ("send.enabled", cfg.send.enabled.to_string()),
            ("files.enabled", cfg.files.enabled.to_string()),
            ("chats[].enabled", room.enabled.to_string()),
            ("chats[].send_allowed", room.send_allowed.to_string()),
            ("chats[].files_allowed", room.files_allowed.to_string()),
        ] {
            assert!(
                readme.contains(&format!("| `{key}` | `{value}` |")),
                "{key}"
            );
        }
        for link in ["(SECURITY.md)", "(LICENSE)", "(THIRD_PARTY_NOTICES.md)"] {
            assert!(readme.contains(link), "{link}");
        }
    }
}

#[test]
fn publication_reporting_routes_match() {
    let policy = include_str!("../SECURITY.md");
    let links = include_str!("../.github/ISSUE_TEMPLATE/config.yml");
    let report = "https://github.com/STAIxBWLB/agent-kakao-relay/security/advisories/new";
    assert!(policy.contains(report) && links.contains(report));
    assert!(links.contains("blank_issues_enabled: false"));
    for template in [
        include_str!("../.github/ISSUE_TEMPLATE/bug_report.md"),
        include_str!("../.github/ISSUE_TEMPLATE/feature_request.md"),
    ] {
        assert!(template.contains("Report a vulnerability"));
        assert!(template.contains("Never attach real dumps") && template.contains("logs"));
    }
}

#[test]
fn publication_inventory_tracks_locked_versions_and_vendored_files() {
    let inventory: BTreeSet<_> = include_str!("../THIRD_PARTY_NOTICES.md")
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|key| key.contains('@'))
        .collect();
    let locked: BTreeSet<_> = include_str!("../Cargo.lock")
        .split("[[package]]")
        .filter(|section| section.contains("\nsource = "))
        .map(|section| {
            let field = |prefix| {
                section
                    .lines()
                    .find_map(|s| s.strip_prefix(prefix))
                    .unwrap()
                    .trim_matches('"')
            };
            format!("{}@{}", field("name = "), field("version = "))
        })
        .collect();
    assert!(!locked.is_empty());
    assert_eq!(inventory, locked.iter().map(String::as_str).collect());

    let vendor = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/cli-output");
    let sums = include_str!("../vendor/cli-output/SHA256SUMS");
    assert!(sums.contains("  LICENSE\n"));
    for line in sums.lines() {
        let (expected, relative) = line.split_once("  ").unwrap();
        let file = vendor.join(relative).canonicalize().unwrap();
        assert!(file.starts_with(vendor.canonicalize().unwrap()));
        let digest = Sha256::digest(fs::read(file).unwrap());
        assert_eq!(format!("{digest:x}"), expected, "{relative}");
    }
}

#[test]
fn publication_bundle_requires_all_notices() {
    assert!(Command::new("python3")
        .args(["-I", "scripts/release_notices.py", "--self-test"])
        .status()
        .unwrap()
        .success());
}
