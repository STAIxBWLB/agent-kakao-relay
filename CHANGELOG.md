# Changelog

## Unreleased

- If Finder is in front when a photo download starts, the driver activates KakaoTalk once and waits up to two seconds. If the system-wide focus read fails, the driver checks KakaoTalk directly and checks Finder only when KakaoTalk reports it is in the background. A timeout reports `[REFUSED]` with `Failed check: return from Finder.` The room, transcript fingerprint and later foreground checks still apply.
- On KakaoTalk 26.11.0 in English, one `download-photo` call with `v0.4.1-rc.8` saved one received photo. Finder came to the front afterwards (#130). Message linking, several photo downloads in one read and the photo warning for non-friends remain unverified in live use.

- Verify `Download` and focused photo menu items by direct membership in the menu. KakaoTalk can report a different parent for the same item. Photo menu refusals and unconfirmed closures now name the first failed check. The driver closed a received photo's menu in a live diagnostic run.

- While a photo menu is open, allow Download or one Escape when KakaoTalk reports no focused window but the verified room remains its main window. Opening the menu still requires the focused room. The standalone `export-check` now detects on-screen KakaoTalk popups even when the menu is below a transcript row.

- Experimental photo downloads can open the menu from the photo's cell. The driver distinguishes a missing `Download` item from an unreadable menu and checks both the accessibility tree and the on-screen popup before reporting closure. Photo saving stays off by default.

- File collection now continues through a text area when only an unused label returns `failure`. Unreadable children still block Save for that row. Check pending attachments before upgrading. A newly completed pass can advance the last-read date and mark requests outside the loaded range `unavailable`.

- Skip a duplicate when a text row has a date separator but no clock and matches a stored message with a known time that day. Unmatched rows still use the read time.

- Treat `3:55 PM, Unread 7` as the message time and `Unread 7` as a count. Both stay out of sender names. Preview older records with `repair-senders`. Messages with a count alone stay in place.

- Report the first failed accessibility check for an incomplete file row and whether the readable part showed a Save button and file details. The relay still skips the row and leaves the pass incomplete.

- Allow text export to close the verified Chatroom Settings window while another app is in front, only after this export's `OK` press succeeds. KakaoTalk must still report that window as focused.

- Accept the observed positions of the two Chatroom Settings buttons. During optional text export, select a single matching folder from the save panel's list when needed. Report missing and repeated folder names separately without logging the names.

- On KakaoTalk 26.11.0 in English, `v0.4.1-rc.3` completed one automatic export in a self-chat and one in a large group. Both CSVs reached the configured folder. After each import the relay wrote `.completed` and removed the CSV. Finder came forward and the settings window closed both times. The file locations suggest selection from the list, and the timing suggests Finder came forward first.

- Automatic export remains experimental and off by default. Try the first export yourself. Both runs followed a manual save to the folder. A first run without that step, a folder missing from the list and recovery of a genuinely missing message remain unverified. The group import wrote two duplicates due to a sender parsing error later corrected in #119. In the group, the CSV appeared about 46 seconds after file listing ended, including the settings steps. Larger rooms may exceed the 60-second completion limit.

- File saving during regular collection worked on one Mac with KakaoTalk 26.11.0 in English. Sending on that version and the Korean interface remain unverified.

## 0.4.1

- Accept room menus with submenus during optional text export. Report the step where an export stopped. If Chatroom Settings is unavailable and the driver verifies that it dismissed its own menu, a clear screen check lets reads and file collection continue. Further exports wait until the next cycle. Closing the room menu with Escape when Chatroom Settings is unavailable has only synthetic coverage.

## 0.4.0

- Retry incomplete observations during text export without repeating a press. Preserve the experimental skip history when a due export fills older messages. Report an unreadable export state directory separately from rooms awaiting review.

- Add optional text export through Chatroom Settings in the English Mac app. Enable it globally and on individual rooms after saving once by hand in a private folder. A successful import starts a seven-day wait for that room. A failed import keeps the CSV and preserves the room's read. After an interruption, `akakao status` identifies rooms awaiting review. Collection, queued sends and dashboard actions check for open controls before input. A refusal before the first press lets later rooms proceed when the window check passes. A room title can contain `/`. Update the relay and driver together. Only synthetic tests have run.
- Collection errors for the attachment list now explain when the relay retries. The offline import command retains its preview instructions.

- Preview outstanding files and photos per room with `import-export`. Apply records one request per message and can append a link for a uniquely matched saved file. The existing collection pass reports expired and unavailable attachments under the same permission settings. Manifest readers count a capture and its later link once.

- Add `akakao import-export --room <slug> --file <path>` to preview missing text messages and time corrections from an English Mac CSV. It uses the private `kakao.own_name` setting, preserves native IDs and records time corrections in `times.jsonl`. The preview counts gaps by month and flags conflicts and matches in earlier room folders. Use `--english` on both runs when no undated deletion confirms the language. The command checks the entire file before writing and requires `--apply --plan <id>` to save changes.

## 0.3.0

- The installer and guided setup now say that the tool is unofficial and that using it may get your account restricted. Guided setup adds that it is unclear whether you may keep other people's messages. Neither asks an extra question. Both READMEs quote the clause in KakaoTalk's abnormal use policy about distributing programs.
- Collect rooms that KakaoTalk 26.11.0 marks as team or open chats. Its Accessibility text puts a label such as `Team Chat, ` before the title, so these rooms were reported as missing. The driver now matches the title shown in the list, and room lists leave the label out.
- Read rooms whose KakaoTalk window title differs from the chat list, such as a two-person group that shows only one name. Setup, dashboard registration and collection previously refused these rooms. The driver now identifies the window that its own selection opened, and later commands use that window. Sending to these rooms is still refused. A window without a title, such as the start screen of an open chat, is refused with that reason. When KakaoTalk renames a room as it opens, the driver's refusal gives the new title. The driver no longer closes a window when several match the room. Update both the driver and relay.
- Read full English and Korean dates from centred separator buttons so messages after a day change no longer inherit the previous day's date or time. Full-width markers leave message runs intact.
- Setup and the relay now use the driver's regular chat list check. On a two-button header, select Chats manually if OpenChat is active. An uncertain selection blocks room access. A successful `tab` command returns only `chats`, `open_chat`, `other` or `unknown` in the `tab` field. Collection retries failed inspections without pressing the tab again. For each of the six tab errors, the dashboard suggests a next step in Korean above the original message. Update the relay and driver together.

- Guided setup now distinguishes a stopped app, missing main window, missing Chats label, unsupported macOS, driver failure and timeout. It suggests a next step in English or Korean without repeating room titles or driver output.
- Confirmed uninstall removes the relay's backups of damaged `dedupe.json` and `files.json` snapshots, which can contain room titles and pending filenames. Declining guided setup exits successfully.
- The saved heartbeat includes `kakao.block` so localized status reports collection blocks. The version 1 health report is unchanged.
- Save otherwise identical files separately when their known expiry dates differ. Existing date-free records still prevent repeat saves.
- Retire receipts for missing downloads with confirmed file claims and no open request. An outdated driver that rejects Save before input no longer prevents room cleanup.
- Keep the first collection's photo cutoff when retrying a failed message write.

- Add experimental `collect.skip_unchanged`, off by default. After seven qualifying scheduled observations, the relay can skip quiet rooms. Manual runs, Sunday sweeps and rooms with file or photo access still get a read.
- Daily collection and message dates now follow the Mac time zone by default. Set `timezone: Asia/Seoul` to keep the previous calendar, or choose another IANA zone. A skipped run time moves forward by the clock change. A repeated time runs once, at its first occurrence. Existing messages and IDs stay in place.
- Match same-name downloads by size, then request time and key. A file stays claimed across remounts, and a replacement at the same path can be saved. File rows use the conversation sender and recognize expiry dates only in complete labels.
- When the download folder or file state is unreadable, the relay reports the problem and continues collecting messages without pressing Save. Retrying a capture checks the existing manifest in both folder layouts.

- Provide an Apple silicon archive with a prebuilt relay and driver. Source installs keep their local signing identity. Setup from the archive verifies both Developer ID signatures and notarization before installation.
- Add experimental single-photo downloads with separate global and room permissions, both off by default. Downloads are linked to the newly filed message. An uncertain action stops collection for review and is never repeated automatically.
- Use `akakao permissions` for a passive report of the current invocation's grants, `akakao setup` to confirm one room and its destination, `akakao status --lang en|ko` for a localized status summary and `akakao uninstall` to remove an owned installation while keeping collected files.
- `setup.sh` installs the programs and command link only. It no longer installs KakaoTalk, registers a LaunchAgent, runs `doctor` or accepts `--with-pmset`. Guided setup asks separately about login startup.
- After confirmation, setup can upgrade a verified relay and driver together while preserving configuration, state and UI credentials. Stop the relay first. Setup leaves the service stopped.

- File saves now check the filename and size at the selected row. The relay refreshes shifted rows at most twice per room. Update both the driver and relay before collecting files.
- Resuming immediately after a pause lets the relay retry a daily run that stopped early. A day stays claimed once every enabled room has been attempted. If the relay cannot record a daily claim, it logs the error once and retries after one minute, doubling the delay up to 15 minutes. A schedule refresh preserves queued manual requests.
- Collection and offline recovery now distinguish messages whose sender or text contains `|` even when the old IDs were identical. Existing files keep their IDs. Messages without a pipe in either field keep the same ID rule.

- The relay now dates messages with no visible date using the time it read each room. This prevents messages that arrived during collection from being filed a day early or skipped. Existing message files stay unchanged.
- A stale file with the original name no longer hides a recent numbered copy. The relay checks modification times before choosing a download or pressing Save again. New Save requests reject files older than the recorded start time. For pending requests from older versions, the relay checks the minute before the recorded return time only if it finds no later download.
- If the relay cannot write a message or verify an existing file, it reports `message_storage_failed` for that room. Check the message folder's permissions, free space and any conflicting file. Waiting for a complete transcript leaves the previous failure and night count unchanged. A successful retry clears the failure.
- Only one collector can use a state folder at a time, even on different UI ports. A read error on `dedupe.json` stops collection for that cycle. If the contents are damaged, the relay keeps the original under a new name and logs that name before rebuilding the file.
- A daily schedule can resume queued sends after KakaoTalk becomes ready between runs. The first check is passive. If the running app is in the background and its window list reads empty, an eligible queued text can bring it forward once per retry. These checks never launch the app, press controls, open rooms or collect messages. Update the driver alongside the relay.
- Collection rechecks the rename journal and saved settings under the lock. A busy lock now suggests waiting, and the dashboard clears that warning once the lock is free.
- Room renames and rename recovery use the same lock as collection. If another relay holds the lock, wait for it to finish before retrying.
- Collection state errors leave the send queue on its own schedule. When the queue is busy, the relay logs the reason once until it can acquire the queue lock again.
- Only one repair can run per store. A second repair stops immediately, even if the messages path ends in `..`. Repairs recheck the copies they keep. If you saved an older `--plan` command, repeat the dry run and use the new command it prints.
- When nothing needs to move, repairs create no quarantine folder or report. If a quarantine path would exceed the system limit, the repair stops before writing and names the longest target. Choose a shorter `--quarantine` folder and run the preview again.
- Starting the daemon without guided setup creates a profile with no rooms, downloads or sends. Existing room lists are preserved. Downloads now require `files_allowed: true` for each enabled room as well as `files.enabled: true`, including after upgrade.
- **Breaking change for local API clients.** All `/api/*` calls require a bearer token and a local Host. Writes also require the matching HTTP Origin. Update existing scripts using the [local access example](README.md#local-access). The daemon generates a private credential when none was configured.
- Both startup and `doctor --config-only` reject non-loopback UI addresses.
- Recheck room consent before dispatching queued sends. Restrict permissions on newly created relay data and new downloads.
- Rename the executables to `agent-kakao-relay` and `agent-kakao-driver`. New messages use the new driver name. Polling, recovery and repair still read both engine names without changing message IDs or schemas.
- Keep configuration and state in `~/.agent-kakao-relay/`. Stop the previous relay or set a separate `sync_root` before starting. Both versions default to the same outbox with separate locks.
- Use `com.staix.agent-kakao-relay` for the LaunchAgent and local signing identity, and `com.staix.agent-kakao-relay.driver` for the driver. Setup checks for conflicting `akakao` commands before installing. The sample room list is for documentation only.
- Imported the source of the relay and the driver from a private predecessor. The history before this point is not published.
- Add `doctor --config-only` for offline checks. Bind the UI port before preparing the data store and starting the poller.
- Check existing message IDs after a failed state save. Allow only one relay per local state directory to process the outbox at a time and reject requests over 1 MiB.
- Preserve option-like room titles and repeated messages at the read limit. Stop sending while paused and reject renamed outbox copies and stale settings.
- Restrict new and rewritten configuration files to the owner. Explain that manual collection can mark messages as read even while scheduled collection is paused.
- Refuse incomplete repair scans, escape launch paths and limit signing-key access to the imported item.
- Check private values across history, escaped JSON strings, Git addresses and symlink text without exposing matching paths in reports.
- Preserve send refusals across an outbox write failure and reject requests that already contain a result.
- Keep pending requests for inspection when receipts are incomplete or recovery records exceed 8 MiB.
- Stop room changes and collection on an unreadable registry to preserve folder assignments.
- Recheck queued requests and receipts before sending, preserve conflicting copies and optionally limit request age with `send.max_age_seconds`. The outbox marks uncertain delivery and unreadable records.
- Track each manual collection through completion and keep nightly warnings about partially read rooms across retries.
- Choose a room kind and priority with `rooms add`, manage file access per room in the dashboard and check saved relay health with `status --health`.
