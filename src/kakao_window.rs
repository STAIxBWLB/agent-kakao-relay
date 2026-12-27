//! Keep KakaoTalk's main window on the Chats tab before the driver drives it.
//! The driver refuses to act off that tab, and after an unattended
//! lock-screen unlock the app comes back on Friends, where `chats` lists
//! friends instead of rooms.

use std::process::Command;
use std::time::Duration;

use crate::command_output::{self, OutputLimits};
use crate::kakao::{DriverTab, KakaoClient, TabReadError};

const OSASCRIPT_TIMEOUT: Duration = Duration::from_secs(15);
const OSASCRIPT_OUTPUT_LIMITS: OutputLimits = OutputLimits::new(4096, 4096);
const PRESS_SETTLE: Duration = Duration::from_millis(500);

// A minimized/hidden KakaoTalk process can keep running after its main window
// disappeared. Reopen it before cleanup; cleanup must never close the only
// remaining chat window and leave the process with no usable window at all.
const ENSURE_MAIN_WINDOW_SCRIPT: &str = r#"set mainWindowFound to false
tell application "System Events"
  if exists process "KakaoTalk" then
    tell process "KakaoTalk"
      repeat with w in every window
        try
          if (name of w) is "KakaoTalk" and (subrole of w) is "AXStandardWindow" then
            set mainWindowFound to true
            exit repeat
          end if
        end try
      end repeat
    end tell
  end if
end tell
if not mainWindowFound then
  do shell script "/usr/bin/open -a KakaoTalk"
  repeat with attempt from 1 to 5
    delay 0.4
    tell application "System Events" to tell process "KakaoTalk"
      repeat with w in every window
        try
          if (name of w) is "KakaoTalk" and (subrole of w) is "AXStandardWindow" then
            set mainWindowFound to true
            exit repeat
          end if
        end try
      end repeat
    end tell
    if mainWindowFound then exit repeat
  end repeat
end if
if not mainWindowFound then error "main KakaoTalk window is missing after reopen"
return "main KakaoTalk window ready""#;

// Target the main window by title, never by position: a stray chat or
// Settings window left open by a timed-out driver call can be frontmost
// (window 1), which would read or drive that window instead.
// System Events cannot filter on AX attributes inside a `whose` clause
// (-1728 "Can't get attribute"), so the button is found by iterating.
const PRESS_CHATS_SCRIPT: &str = r#"tell application "System Events" to tell process "KakaoTalk"
  repeat with b in (every button of window "KakaoTalk")
    try
      if (value of attribute "AXIdentifier" of b) is "chatrooms" then
        click b
        exit repeat
      end if
    end try
  end repeat
end tell"#;
// Closes every AXStandardWindow except the main one (stray chat windows,
// "Settings", etc. left open by a timed-out driver call), then clears the
// search mode so a stale search does not keep filtering the chat list.
// A window with a sheet is under a dialog and is never closed, and no window
// is closed at all when `{{CLOSE_STRAYS}}` is false: a room awaiting a Save
// confirmation may own a dialog that is its own window. Before any of
// that, any KakaoTalk window whose subrole is AXDialog, titled or not, fails
// the script (`DIALOG_OPEN`): a long message's window left open must
// not see its room window closed, nor any input. A subrole that cannot be
// read fails it too.
// Toggle the observed Search button; Escape closes the main window even
// when a search field exists, and setting AXValue alone does not reset the
// search results. Returns the number of standard windows closed.
const CLOSE_STRAY_WINDOWS_SCRIPT: &str = r#"tell application "System Events" to tell process "KakaoTalk"
  set closedCount to 0
  set winList to every window
  set mainWindowFound to false
  repeat with w in winList
    try
      if (name of w) is "KakaoTalk" and (subrole of w) is "AXStandardWindow" then
        set mainWindowFound to true
        exit repeat
      end if
    end try
  end repeat
  if not mainWindowFound then error "main KakaoTalk window is missing; refusing to close windows"
  repeat with w in winList
    if (subrole of w) is "AXDialog" then error "{{DIALOG_OPEN}}"
  end repeat
  if {{CLOSE_STRAYS}} then
    repeat with i from (count of winList) to 1 by -1
      set w to item i of winList
      if (name of w) is not "KakaoTalk" and (subrole of w) is "AXStandardWindow" then
        set hasSheet to true
        try
          set hasSheet to ((count of sheets of w) > 0)
        end try
        if not hasSheet then
          set closedOne to false
          repeat with b in every button of w
            try
              if (subrole of b) is "AXCloseButton" then
                click b
                set closedOne to true
                exit repeat
              end if
            end try
          end repeat
          if closedOne then set closedCount to closedCount + 1
        end if
      end if
    end repeat
  end if
  try
    set w to first window whose title is "KakaoTalk"
    perform action "AXRaise" of w
    set frontmost to true
  end try
  if (count of text fields of w) > 0 then
    set searchDismissed to false
    repeat with b in every button of w
      if (description of b) is "Search" or (description of b) is "검색" then
        click b
        set searchDismissed to true
        exit repeat
      end if
    end repeat
    if not searchDismissed then error "cannot dismiss KakaoTalk search safely"
    if (count of text fields of w) > 0 then error "KakaoTalk search field is still open"
  end if
  return closedCount as text
end tell"#;

pub trait ScriptRunner {
    fn run_osascript(&self, script: &str) -> Result<String, String>;
}

/// Real runner: `osascript -e <script>` with a 15 s timeout and bounded output.
pub struct OsaScript;

impl ScriptRunner for OsaScript {
    fn run_osascript(&self, script: &str) -> Result<String, String> {
        // See crate::kakao::AUTOMATION: serializes against the driver so the
        // two never fight over KakaoTalk's search field or window focus.
        let _guard = crate::kakao::AUTOMATION
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut command = Command::new("osascript");
        command.args(["-e", script]);
        let output =
            command_output::run_bounded(&mut command, OSASCRIPT_TIMEOUT, OSASCRIPT_OUTPUT_LIMITS)
                .map_err(|err| err.to_string())?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("osascript exited with {}", output.status)
        } else {
            stderr
        })
    }
}

/// Why the chats-tab guard blocks while a KakaoTalk AXDialog window is open,
/// with the step that ends the block.
pub const DIALOG_OPEN: &str = "[DIALOG_OPEN] a KakaoTalk dialog window is open (an AXDialog, such as a long message's window titled 'Window'): close it in KakaoTalk; collection resumes by itself once no KakaoTalk dialog is open";

/// `CLOSE_STRAY_WINDOWS_SCRIPT` closing strays or not.
fn close_stray_windows_script(close_strays: bool) -> String {
    CLOSE_STRAY_WINDOWS_SCRIPT
        .replace("{{CLOSE_STRAYS}}", &close_strays.to_string())
        .replace("{{DIALOG_OPEN}}", DIALOG_OPEN)
}

/// Close every KakaoTalk window other than the main one, and clear the main
/// window's search mode. Returns the number of windows closed. Any
/// KakaoTalk AXDialog window fails it before anything is closed or pressed
/// (`DIALOG_OPEN`). A stray window left open by a timed-out driver call can end up frontmost, which
/// would make later scripts (keyed on the main window by title) miss it,
/// but a stray window can also intercept clicks meant for the main window,
/// so it's worth clearing before every read regardless. A window with a
/// sheet is never closed, and with `close_strays` false (a Save confirmation
/// is awaiting) none is: only the search is cleared.
pub fn close_stray_windows(runner: &dyn ScriptRunner, close_strays: bool) -> Result<u32, String> {
    let raw = runner
        .run_osascript(&close_stray_windows_script(close_strays))
        .map_err(|err| format!("chats-tab guard: {err}"))?;
    raw.parse()
        .map_err(|_| format!("chats-tab guard: unexpected close-stray-windows reply {raw:?}"))
}

fn ensure_main_window(runner: &dyn ScriptRunner) -> Result<(), String> {
    runner
        .run_osascript(ENSURE_MAIN_WINDOW_SCRIPT)
        .map(|_| ())
        .map_err(|err| format!("chats-tab guard: {err}"))
}

const OPEN_CHAT: &str = "OpenChat is selected. Select Chats in KakaoTalk and retry.";
const UNKNOWN_TAB: &str = "Cannot identify the regular chat list. Select Chats in KakaoTalk. This version may not be supported yet.";
const OTHER_TAB: &str = "KakaoTalk is still not on the Chats tab after pressing it. Select Chats in KakaoTalk and retry.";
const PRESS_FAILED: &str = "Could not switch tabs. Select Chats in KakaoTalk and retry.";

const READ_FAILED: &str =
    "Cannot read the KakaoTalk tab. Check the driver and its Accessibility permission, then retry.";
const INVALID_REPLY: &str =
    "Unrecognized tab reply. Check the driver version and update the relay and driver together.";

fn read_tab(client: &KakaoClient) -> Result<DriverTab, String> {
    client.tab().map_err(|error| match error {
        TabReadError::Failed => READ_FAILED.into(),
        TabReadError::InvalidReply => INVALID_REPLY.into(),
    })
}

/// A completed refusal or an uncertain press is final for this guard.
pub(crate) fn tab_refused(reason: &str) -> bool {
    matches!(reason, OPEN_CHAT | UNKNOWN_TAB | OTHER_TAB | PRESS_FAILED)
}

/// Ensure KakaoTalk's main window is on the Chats tab, pressing it if needed.
/// Closing stray windows (see [`close_stray_windows`]) is a side effect run
/// first, so a leftover chat or Settings window can't be mistaken for the
/// main window. `Ok(true)` means it had to press the tab; `Ok(false)` means
/// it was already there. `close_strays` is false while a Save confirmation
/// is awaiting (`files::any_awaiting`).
pub fn ensure_chats_tab(
    client: &KakaoClient,
    runner: &dyn ScriptRunner,
    close_strays: bool,
) -> Result<bool, String> {
    chats_tab_guard(client, runner)(close_strays)
}

/// Keep the pending confirmation across the poller's bounded retries.
/// After a press, a failed tab read permits only another read. A completed
/// confirmation starts the next room with its own window checks.
pub(crate) fn chats_tab_guard<'a>(
    client: &'a KakaoClient,
    runner: &'a dyn ScriptRunner,
) -> impl FnMut(bool) -> Result<bool, String> + 'a {
    let mut confirming = false;
    move |close_strays| {
        if !confirming {
            ensure_main_window(runner)?;
            close_stray_windows(runner, close_strays)?;
            if read_tab(client)? == DriverTab::Chats {
                return Ok(false);
            }
            runner
                .run_osascript(PRESS_CHATS_SCRIPT)
                .map_err(|_| PRESS_FAILED.to_string())?;
            confirming = true;
            std::thread::sleep(PRESS_SETTLE);
        }
        let tab = read_tab(client)?;
        confirming = false;
        match tab {
            DriverTab::Chats => Ok(true),
            DriverTab::OpenChat => Err(OPEN_CHAT.into()),
            DriverTab::Unknown => Err(UNKNOWN_TAB.into()),
            DriverTab::Other => Err(OTHER_TAB.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn tab_client(first: &str, second: &str) -> (tempfile::TempDir, KakaoClient) {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let driver = temp.path().join("agent-kakao-driver");
        std::fs::write(
            &driver,
            format!(
                r#"#!/bin/sh
if [ -e "$0.args" ]; then
    printf '%s\n' '{second}'
else
    printf '%s\n' '{first}'
fi
printf '%s\n' "$*" >> "$0.args"
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o700)).unwrap();
        (temp, KakaoClient::new(driver))
    }

    const CHATS: &str = r#"{"tab":"chats"}"#;
    const OTHER: &str = r#"{"tab":"other"}"#;

    // Compile only, never execute: catches malformed embedded AppleScript
    // that a fake runner accepting arbitrary strings cannot detect.
    #[test]
    #[cfg(target_os = "macos")]
    fn guard_scripts_compile_without_running_ui_actions() {
        let tmp = tempfile::tempdir().unwrap();
        for script in [
            ENSURE_MAIN_WINDOW_SCRIPT,
            &close_stray_windows_script(true),
            &close_stray_windows_script(false),
            PRESS_CHATS_SCRIPT,
        ] {
            let output = Command::new("/usr/bin/osacompile")
                .args(["-o"])
                .arg(tmp.path().join("guard.scpt"))
                .args(["-e", script])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    struct FakeRunner {
        calls: RefCell<Vec<String>>,
        replies: RefCell<Vec<Result<String, String>>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<Result<String, String>>) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                replies: RefCell::new(replies),
            }
        }
    }

    impl ScriptRunner for FakeRunner {
        fn run_osascript(&self, script: &str) -> Result<String, String> {
            self.calls.borrow_mut().push(script.to_string());
            self.replies.borrow_mut().remove(0)
        }
    }

    #[test]
    fn presses_when_starting_on_friends_then_confirms_chats() {
        let (_temp, client) = tab_client(OTHER, CHATS);
        let runner = FakeRunner::new(vec![
            Ok("main KakaoTalk window ready".to_string()),
            Ok("0".to_string()),
            Ok(String::new()),
        ]);
        assert_eq!(ensure_chats_tab(&client, &runner, true), Ok(true));
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], ENSURE_MAIN_WINDOW_SCRIPT);
        assert_eq!(calls[1], close_stray_windows_script(true));
        assert_eq!(
            calls
                .iter()
                .filter(|s| s.as_str() == PRESS_CHATS_SCRIPT)
                .count(),
            1
        );
    }

    #[test]
    fn no_press_when_already_on_chats() {
        let (_temp, client) = tab_client(CHATS, "");
        let runner = FakeRunner::new(vec![
            Ok("main KakaoTalk window ready".to_string()),
            Ok("0".to_string()),
        ]);
        assert_eq!(ensure_chats_tab(&client, &runner, false), Ok(false));
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], ENSURE_MAIN_WINDOW_SCRIPT);
        // Awaiting a Save confirmation: the search is still cleared, no
        // window is closed.
        assert_eq!(calls[1], close_stray_windows_script(false));
    }

    #[test]
    fn tab_refusals_stop_after_one_press_without_echoing_the_reply() {
        for (reply, expected) in [
            (r#"{"tab":"open_chat"}"#, OPEN_CHAT),
            (r#"{"tab":"unknown"}"#, UNKNOWN_TAB),
            (OTHER, OTHER_TAB),
        ] {
            let (_temp, client) = tab_client(reply, reply);
            let runner =
                FakeRunner::new(vec![Ok(String::new()), Ok("0".into()), Ok(String::new())]);
            let error = ensure_chats_tab(&client, &runner, true).unwrap_err();
            assert_eq!(error, expected);
            assert!(tab_refused(&error));
            assert_eq!(
                runner.calls.borrow().as_slice(),
                [
                    ENSURE_MAIN_WINDOW_SCRIPT,
                    &close_stray_windows_script(true),
                    PRESS_CHATS_SCRIPT,
                ]
            );
            assert_eq!(
                std::fs::read_to_string(client.driver().with_extension("args")).unwrap(),
                "tab\ntab\n"
            );
        }
    }

    #[test]
    fn invalid_tab_replies_give_driver_guidance_without_a_press_or_raw_output() {
        for reply in [
            r#"{"labels":["private-label"]}"#,
            r#"{"tab":"unexpected"}"#,
            "private driver detail",
        ] {
            let (_temp, client) = tab_client(reply, CHATS);
            let runner = FakeRunner::new(vec![Ok(String::new()), Ok("0".into())]);
            let error = ensure_chats_tab(&client, &runner, true).unwrap_err();
            assert_eq!(error, INVALID_REPLY);
            assert_eq!(runner.calls.borrow().len(), 2);
        }
    }

    #[test]
    fn close_stray_windows_parses_the_count() {
        let runner = FakeRunner::new(vec![Ok("2".to_string())]);
        assert_eq!(close_stray_windows(&runner, true), Ok(2));
    }

    #[test]
    fn close_stray_windows_runner_error_surfaces_as_guard_failure() {
        let runner = FakeRunner::new(vec![Err("not authorized".to_string())]);
        let err = close_stray_windows(&runner, true).unwrap_err();
        assert!(err.contains("chats-tab guard"), "{err}");
    }

    #[test]
    fn ensure_chats_tab_propagates_close_stray_windows_failure() {
        let runner = FakeRunner::new(vec![
            Ok("main KakaoTalk window ready".to_string()),
            Err("not authorized".to_string()),
        ]);
        let (_temp, client) = tab_client(CHATS, "");
        let err = ensure_chats_tab(&client, &runner, true).unwrap_err();
        assert!(err.contains("chats-tab guard"), "{err}");
        assert_eq!(runner.calls.borrow().len(), 2);
    }

    #[test]
    fn main_window_recovery_happens_before_cleanup() {
        assert!(ENSURE_MAIN_WINDOW_SCRIPT.contains("open -a KakaoTalk"));
        assert!(ENSURE_MAIN_WINDOW_SCRIPT.contains("AXStandardWindow"));
        assert!(CLOSE_STRAY_WINDOWS_SCRIPT.contains("AXStandardWindow"));
        assert!(CLOSE_STRAY_WINDOWS_SCRIPT.contains("AXCloseButton"));
        assert!(!CLOSE_STRAY_WINDOWS_SCRIPT.contains("AXCancel"));
    }

    /// Any KakaoTalk AXDialog window fails the stray-window script
    /// before its close loop and its search clearing, whether strays are
    /// closed or not, and the guard stops there: no tab read, no press.
    #[test]
    fn an_open_dialog_window_fails_the_guard_before_any_close_or_press() {
        for close_strays in [true, false] {
            let script = close_stray_windows_script(close_strays);
            let check = script
                .find(&format!(
                    "if (subrole of w) is \"AXDialog\" then error \"{DIALOG_OPEN}\""
                ))
                .expect("the dialog check");
            assert!(check < script.find(&format!("if {close_strays} then")).unwrap());
            assert!(check < script.find("click b").unwrap());
        }
        let runner = FakeRunner::new(vec![
            Ok("main KakaoTalk window ready".to_string()),
            Err(format!("1:2: execution error: {DIALOG_OPEN} (-2700)")),
        ]);
        let (_temp, client) = tab_client(CHATS, "");
        let err = ensure_chats_tab(&client, &runner, true).unwrap_err();
        assert!(err.contains("[DIALOG_OPEN]"), "{err}");
        assert!(err.contains("close it in KakaoTalk"), "{err}");
        assert_eq!(runner.calls.borrow().len(), 2);
    }

    /// A window with a sheet is never closed, and with `close_strays`
    /// false the close loop does not run at all; the search part stays.
    #[test]
    fn the_stray_close_skips_sheets_and_can_be_turned_off() {
        assert!(CLOSE_STRAY_WINDOWS_SCRIPT.contains("set hasSheet to ((count of sheets of w) > 0)"));
        assert!(CLOSE_STRAY_WINDOWS_SCRIPT.contains("if not hasSheet then"));
        assert!(close_stray_windows_script(true).contains("if true then"));
        assert!(close_stray_windows_script(false).contains("if false then"));
        assert!(!close_stray_windows_script(false).contains("{{"));
        assert!(
            close_stray_windows_script(false).contains("cannot dismiss KakaoTalk search safely")
        );
    }

    #[test]
    fn missing_main_window_stops_before_closing_a_sole_chat_window() {
        let runner = FakeRunner::new(vec![Err(
            "main KakaoTalk window is missing after reopen".to_string()
        )]);
        let (_temp, client) = tab_client(CHATS, "");
        let err = ensure_chats_tab(&client, &runner, true).unwrap_err();
        assert!(err.contains("main KakaoTalk window is missing"), "{err}");
        assert_eq!(
            runner.calls.borrow().as_slice(),
            &[ENSURE_MAIN_WINDOW_SCRIPT.to_string()]
        );
    }
}
