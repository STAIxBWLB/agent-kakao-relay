//! The relay's launchd service: what is known of it, and every launchctl
//! step the CLI prints. No other module formats a launchctl command.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::cli_views::{service_id, shell_quote, Step, TOOL};
use crate::command_output::{run_bounded, CommandTermination, OutputLimits};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// `launchctl print` for a service that is not loaded, as observed. A
/// missing gui domain exits 112, so it is not this.
const NOT_FOUND: i32 = 113;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plist {
    Present,
    Absent,
    /// Its metadata cannot be read.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launchd {
    Loaded,
    NotLoaded,
    /// No answer, or one that says neither.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    /// Get the daemon running.
    Run,
    /// Load the plist that was just written.
    Reload,
}

/// Two separate facts, and what the commands need to name the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub label: &'static str,
    pub plist: Plist,
    pub launchd: Launchd,
    pub plist_path: String,
    pub uid: String,
}

impl Service {
    /// Ask once, read-only. `home` is the folder whose owner runs the relay.
    pub fn probe(plist: &Path, home: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        let label = service_id();
        if label.is_empty() {
            return Self {
                label,
                plist: Plist::Unknown,
                launchd: Launchd::Unknown,
                plist_path: String::new(),
                uid: String::new(),
            };
        }
        let uid = std::fs::metadata(home).map(|home| home.uid().to_string());
        let launchd = uid.as_ref().map_or(Launchd::Unknown, |uid| {
            // A temporary HOME does not isolate the caller's launchd domain.
            // Offline CLI tests can suppress the probe, never redirect it.
            if std::env::var_os("AGENT_KAKAO_RELAY_NO_LAUNCHD").is_some() {
                return Launchd::Unknown;
            }
            let mut command = Command::new("/bin/launchctl");
            command.args(["print", &format!("gui/{uid}/{label}")]);
            launchd(&mut command, PROBE_TIMEOUT)
        });
        Self {
            label,
            plist: plist_state(plist),
            launchd,
            plist_path: plist.display().to_string(),
            uid: uid.unwrap_or_else(|_| "$(id -u)".into()),
        }
    }

    /// The commands that reach `goal`, each safe in every state the facts
    /// allow.
    pub fn steps(&self, goal: Goal) -> Vec<Step> {
        if self.label.is_empty() {
            return vec![Step::Do(crate::cli_views::RESTORE_SERVICE_ID.into())];
        }
        let service = format!("gui/{}/{}", self.uid, self.label);
        let bootstrap = format!(
            "launchctl bootstrap gui/{} {}",
            self.uid,
            shell_quote(&self.plist_path)
        );
        let commands = match (self.launchd, goal, self.plist) {
            (Launchd::Unknown, _, _) => vec![format!("launchctl print {service}")],
            (Launchd::Loaded, Goal::Run, _) => {
                vec![format!("launchctl kickstart -k {service}")]
            }
            // launchd keeps the old definition until the service is unloaded.
            (Launchd::Loaded, Goal::Reload, _) => {
                vec![format!("launchctl bootout {service}"), bootstrap]
            }
            (Launchd::NotLoaded, Goal::Reload, _) | (Launchd::NotLoaded, _, Plist::Present) => {
                vec![bootstrap]
            }
            // `install` only writes the plist.
            (Launchd::NotLoaded, Goal::Run, Plist::Absent) => {
                vec![format!("{TOOL} install"), bootstrap]
            }
            (Launchd::NotLoaded, Goal::Run, Plist::Unknown) => {
                let text = "Check that this account can read ~/Library/LaunchAgents";
                return vec![Step::Do(text.into())];
            }
        };
        commands.into_iter().map(Step::Run).collect()
    }

    /// What could not be found out, for the line above the steps.
    pub fn unknown(&self) -> Option<&'static str> {
        match (self.launchd, self.plist) {
            _ if self.label.is_empty() => Some("this build has no service ID"),
            (Launchd::Unknown, _) => Some("service state unknown"),
            (Launchd::NotLoaded, Plist::Unknown) => Some("LaunchAgent plist cannot be checked"),
            _ => None,
        }
    }
}

fn plist_state(path: &Path) -> Plist {
    match std::fs::metadata(path) {
        Ok(_) => Plist::Present,
        Err(err) if err.kind() == ErrorKind::NotFound => Plist::Absent,
        Err(_) => Plist::Unknown,
    }
}

/// Only called after matching the generated plist byte for byte and getting
/// confirmation. A matching label alone does not establish ownership.
pub fn unload_for_removal(plist: &Path, executable: &Path) -> bool {
    if std::env::var_os("AGENT_KAKAO_RELAY_NO_LAUNCHD").is_some() {
        return false;
    }
    unload(Path::new("/bin/launchctl"), plist, executable)
}

fn unload(tool: &Path, plist: &Path, executable: &Path) -> bool {
    let domain = format!("gui/{}", rustix::process::getuid().as_raw());
    let target = format!("{domain}/{}", service_id());
    let run = |cmd: &mut Command| {
        run_bounded(cmd, PROBE_TIMEOUT, OutputLimits::default())
            .ok()
            .filter(|o| o.termination == CommandTermination::Exited && !o.stdout_truncated)
    };
    let inspect = || run(Command::new(tool).args(["print", &target]));
    let Some(report) = inspect() else {
        return false;
    };
    if report.status.code() == Some(NOT_FOUND) {
        return true;
    }
    let text = String::from_utf8_lossy(&report.stdout);
    let matches = |key: &str, value: &Path| {
        let expected = format!("{key} = {}", value.display());
        text.lines().any(|line| line.trim() == expected)
    };
    report.status.success()
        && matches("path", plist)
        && matches("program", executable)
        && run(Command::new(tool).args(["bootout", &domain]).arg(plist))
            .is_some_and(|result| result.status.success())
        && inspect().is_some_and(|result| result.status.code() == Some(NOT_FOUND))
}

fn launchd(command: &mut Command, timeout: Duration) -> Launchd {
    match run_bounded(command, timeout, OutputLimits::new(4096, 4096)) {
        Ok(output) if output.termination == CommandTermination::TimedOut => Launchd::Unknown,
        Ok(output) if output.status.success() => Launchd::Loaded,
        Ok(output) if output.status.code() == Some(NOT_FOUND) => Launchd::NotLoaded,
        _ => Launchd::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn removal_only_stops_a_matching_loaded_definition_and_checks_again() {
        let temp = tempfile::tempdir().unwrap();
        let tool = temp.path().join("mock");
        let marker = temp.path().join("mock.stopped");
        std::fs::write(
            &tool,
            r#"#!/bin/sh
if [ "$1" = print ]; then
  [ ! -f "$0.stopped" ] || exit 113
  echo 'path = /fixture agent'
  echo 'program = /fixture program'
elif [ "$1" = bootout ] && [ "$3" = '/fixture agent' ]; then
  : > "$0.stopped"
else
  exit 1
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        let owned = Path::new("/fixture agent");
        let program = Path::new("/fixture program");
        assert!(!unload(&tool, owned, Path::new("/other")));
        assert!(!unload(&tool, Path::new("/other"), program));
        assert!(!marker.exists());
        assert!(unload(&tool, owned, program));
        assert!(marker.exists());
        assert!(unload(&tool, owned, program));
    }

    #[test]
    fn only_exit_0_and_113_decide_the_launchd_state() {
        let ask = |script: &str, millis: u64| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            launchd(&mut command, Duration::from_millis(millis))
        };
        assert_eq!(ask("exit 0", 5000), Launchd::Loaded);
        assert_eq!(ask("exit 113", 5000), Launchd::NotLoaded);
        for script in ["exit 1", "exit 112", "kill -9 $$"] {
            assert_eq!(ask(script, 5000), Launchd::Unknown, "{script}");
        }
        assert_eq!(ask("sleep 5", 100), Launchd::Unknown, "a timeout");
        let mut missing = Command::new("/nonexistent/launchctl");
        assert_eq!(launchd(&mut missing, PROBE_TIMEOUT), Launchd::Unknown);
    }

    #[test]
    fn a_plist_that_cannot_be_checked_is_not_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("LaunchAgents");
        let plist = dir.join("x.plist");
        assert_eq!(plist_state(&plist), Plist::Absent);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&plist, "").unwrap();
        assert_eq!(plist_state(&plist), Plist::Present);
        let mode = |bits| std::fs::set_permissions(&dir, PermissionsExt::from_mode(bits)).unwrap();
        mode(0o000);
        let state = plist_state(&plist);
        mode(0o700);
        assert_eq!(state, Plist::Unknown);
    }

    /// Every state with both goals.
    #[test]
    fn every_state_has_steps_that_work_in_it() {
        const SERVICE: &str = "gui/501/test.agent-kakao-relay";
        let print = format!("launchctl print {SERVICE}");
        let kickstart = format!("launchctl kickstart -k {SERVICE}");
        let bootout = format!("launchctl bootout {SERVICE}");
        let bootstrap = "launchctl bootstrap gui/501 '/a b/x.plist'".to_string();
        let install = "agent-kakao-relay install".to_string();
        let access = "Check that this account can read ~/Library/LaunchAgents".to_string();
        use {Launchd::*, Plist::*};
        for (launchd, plist, run, reload) in [
            (
                Loaded,
                Present,
                vec![&kickstart],
                vec![&bootout, &bootstrap],
            ),
            (Loaded, Absent, vec![&kickstart], vec![&bootout, &bootstrap]),
            (
                Loaded,
                Plist::Unknown,
                vec![&kickstart],
                vec![&bootout, &bootstrap],
            ),
            (NotLoaded, Present, vec![&bootstrap], vec![&bootstrap]),
            (
                NotLoaded,
                Absent,
                vec![&install, &bootstrap],
                vec![&bootstrap],
            ),
            (NotLoaded, Plist::Unknown, vec![&access], vec![&bootstrap]),
            (Launchd::Unknown, Present, vec![&print], vec![&print]),
            (Launchd::Unknown, Absent, vec![&print], vec![&print]),
            (Launchd::Unknown, Plist::Unknown, vec![&print], vec![&print]),
        ] {
            let service = Service {
                label: "test.agent-kakao-relay",
                plist,
                launchd,
                plist_path: "/a b/x.plist".into(),
                uid: "501".into(),
            };
            for (goal, expected) in [(Goal::Run, run), (Goal::Reload, reload)] {
                let steps = service.steps(goal);
                let texts: Vec<_> = steps
                    .iter()
                    .map(|step| match step {
                        Step::Run(text) | Step::Do(text) => text,
                    })
                    .collect();
                assert_eq!(texts, expected, "{launchd:?} {plist:?} {goal:?}");
            }
            assert_eq!(
                service.unknown() == Some("service state unknown"),
                launchd == Launchd::Unknown
            );
        }
    }

    /// One source for launchctl commands. Comments may name it.
    #[test]
    fn no_other_module_formats_a_launchctl_command() {
        let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut seen = 0;
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") || path.ends_with("service.rs") {
                    continue;
                }
                seen += 1;
                for line in std::fs::read_to_string(&path).unwrap().lines() {
                    let code = !line.trim_start().starts_with("//");
                    assert!(!(code && line.contains("launchctl")), "{path:?}: {line}");
                }
            }
        }
        assert!(seen > 10);
    }
}
