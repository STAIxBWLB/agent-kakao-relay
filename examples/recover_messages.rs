//! One-time offline recovery. Preview unless --apply is explicit.
use agent_kakao_relay::{
    config,
    recover::{self, Report},
    state,
};
use std::{path::PathBuf, process::ExitCode};

fn show(slug: &str, r: &Report) {
    println!("{slug} read={} candidates={} matched={:?} photos={} notices={} ambiguous={} missing={} range={}..{} written={}",
        r.read,r.candidates,r.matched,r.photos,r.notices,r.ambiguous,r.missing,r.first.as_deref().unwrap_or("-"),r.last.as_deref().unwrap_or("-"),r.written);
}

fn load_config(path: &std::path::Path) -> Result<config::Config, String> {
    config::Config::load(path).map_err(|_| {
        // A parser error can quote a chat name or a credential.
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) => return format!(
                "Cannot read relay configuration ({e}). Check config.yaml and its permissions."
            ),
        };
        match serde_yaml::from_str::<config::Config>(&raw).err().and_then(|e| e.location()) {
            Some(pos) => format!(
                "Invalid relay configuration at line {}, column {}. Check YAML syntax and field types in config.yaml.",
                pos.line(), pos.column()
            ),
            None => "Invalid relay configuration. Check schedule.time and other settings in config.yaml.".into(),
        }
    })
}

fn run() -> Result<(), String> {
    let usage = "usage: recover_messages --dumps DIR [--apply]";
    let mut args = std::env::args_os().skip(1);
    let mut dumps = None;
    let mut apply = false;
    while let Some(arg) = args.next() {
        if arg == "--dumps" && dumps.is_none() {
            dumps = Some(PathBuf::from(args.next().ok_or(usage)?));
        } else if arg == "--apply" && !apply {
            apply = true;
        } else {
            return Err(usage.into());
        }
    }
    let dir = dumps.ok_or(usage)?;
    let config = load_config(&config::config_path())?;
    let reports = recover::run(
        &dir,
        &config.sync_root(),
        &state::default_state_dir(),
        apply,
        &config.now(),
    )?;
    let mut total = Report::default();
    for (slug, r) in reports {
        show(&slug, &r);
        total.read += r.read;
        total.candidates += r.candidates;
        total.photos += r.photos;
        total.notices += r.notices;
        for (a, b) in total.matched.iter_mut().zip(r.matched) {
            *a += b;
        }
        total.ambiguous += r.ambiguous;
        total.missing += r.missing;
        total.written += r.written;
        total.first = total.first.into_iter().chain(r.first).min();
        total.last = total.last.max(r.last);
    }
    show("total", &total);
    Ok(())
}
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[test]
fn config_error_reports_location_without_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    assert!(load_config(&path).unwrap_err().contains("permissions"));
    std::fs::write(&path, "read_limit: confidential").unwrap();
    let error = load_config(&path).unwrap_err();
    assert!(error.contains("line 1") && !error.contains("confidential"));
}
