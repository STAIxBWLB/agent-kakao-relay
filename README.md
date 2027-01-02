# agent-kakao-relay

[한국어](README.ko.md)

A relay for macOS that reads the KakaoTalk rooms you choose and writes their messages to local JSON files. It works through the macOS Accessibility interface of the KakaoTalk app.

> **Unofficial.** This project is not affiliated with, endorsed by or supported by Kakao Corp. KakaoTalk is a trademark of its owner.
>
> **Early development, not ready for general use.** Setup and removal have not been tried in a clean macOS account. Read [Risks](#risks) before you run anything.

The Rust service and CLI are built as `agent-kakao-relay`. The Swift Accessibility driver is `agent-kakao-driver`.

## What it does

- Opens each enabled room once a day, or at an interval, and reads the most recent messages.
- Writes one JSON file per message, and skips messages it has already written.
- Optionally presses `Save` on file messages and records where each file was saved.
- Optionally sends text to rooms on a separate allowlist. This is off by default.
- Shows status and room settings on a local web page.

It does not:

- use a Kakao API, the network protocol or KakaoTalk's own database. It sees only what the app shows on screen.
- fetch the full history. A cycle reads at most 100 recent messages per room (30 by default), and KakaoTalk itself loads about 60 rows when a room opens.
- download photos by default. Experimental, explicitly authorized single-photo capture is described under Files.
- send images or files.
- work without disturbing you. Reading opens the room window and brings KakaoTalk to the front, and **it can mark the chat as read**.

## Risks

**Before setup**

This unofficial tool is intended for personal, non-commercial archiving with your own account. It operates the official Mac app through Accessibility. It can mark chats as read and save other people's names, messages and attachments in plain files. A synced folder can share them with others. Your account may be restricted. Check the rooms, permissions and storage locations before you enable collection.

- **Scope.** The [MIT license](LICENSE) covers the relay code. It gives no permission to use Kakao services or retain other people's data. The relay does not modify the app, read its private database, reverse engineer its protocol or bypass safeguards.
- **Other people.** The messages, names and files belong to other people too. Follow the privacy law that applies to you, collect only the rooms you need, and never publish what you collect.
- **Plain files.** Collected messages are not encrypted. If the data folder is inside a folder that a sync service copies, every device and person with access to that folder can read them.
- **Local web page.** Protect the token like a password. Anyone who can read it and reach the local port can view data and change settings. Keep the profile out of shared folders. See [Local access](#local-access).
- **Room selection.** Starting the daemon without guided setup creates an empty room list. Guided setup enables the one room you confirm. The 12 rooms in the example are invented and enabled. Copying that file into place turns on those entries.
- **Accessibility and Automation permissions.** They let the programs control other apps on the Mac. Grant them only to binaries that you built yourself or trust.

[SECURITY.md](SECURITY.md) lists the known limits and explains how to report a vulnerability in private.

### What the policies say

Reviewed on 2026-12-27, and the abnormal use policy again on 2026-12-30. No legal opinion or answer from Kakao was obtained. These sources leave open whether a private archive of your own conversations may retain identifiable participants.

- [Kakao Integrated Terms, Article 12(1)](https://www.kakao.com/policy/terms?lang=ko&type=ts) restrict copying or distributing service information without consent (item 2) and prohibit collecting, storing or disclosing other users' personal information (item 13). Sender names combined with timestamps and text could identify people even in a local archive.
- [KakaoTalk's abnormal use policy](https://talksafety.kakao.com/policy/stability/abnormalusage) describes restrictions up to permanent suspension for unauthorized use, including improper collection of personal information and protocol abuse. It also lists developing a program that abuses KakaoTalk's protocol, API and the like, such as a bot, macro or website, and distributing it to others, paid or free ("카카오톡의 프로토콜・API 등을 악용한 프로그램(봇, 매크로, 웹사이트 등)을 개발・제작하여 이를 유상 또는 무상으로 타인에게 유포・제공하는 행위"). This tool operates the official app through Accessibility and does not call the protocol or API. The policy does not say whether such a tool is covered. The question affects anyone who publishes this tool or passes it on.
- The [DevTalk response](https://devtalk.kakao.com/t/topic/151892/3) rejects commercial automation that reads the screen and operates Open Chat controls. It does not decide the personal archiving case.
- [Kakao Developers' trademark rules, Articles 17 and 18](https://developers.kakao.com/terms/ko/site-policies) restrict names, icons and implied affiliation for products built with Kakao platform services. How those rules apply to this Accessibility tool and its use of `kakao` in names is unclear. The maintainer decided on 2026-12-30 to keep the current names. No vendor artwork is included.

## Requirements

- macOS 13 or later. CI builds and tests on macOS 15 with Apple silicon. Nothing else is tested automatically.
- KakaoTalk for Mac, signed in, on a logged-in and unlocked desktop. CI does not run KakaoTalk, so a new KakaoTalk version can break reading.
- To build: a Rust toolchain, and Swift 5.9 or later (Xcode or its command line tools). Node.js is needed only for the web page tests.

KakaoTalk 26.11.0 is the latest version tested. With the English interface, guided setup and message collection worked on one Mac (see [the tested setup](#passive-permission-report-and-verification-limits)). File saving during regular collection was verified on one Mac running 26.11.0 in English. In a separate live test, the driver [saved one received photo](https://github.com/STAIxBWLB/agent-kakao-relay/issues/130). Sending on 26.11.0 and the Korean interface remain unverified. Earlier use was on 26.7.0. The automatic answer to one file warning works only in English (see [Files](#files)).

## How data flows

```text
KakaoTalk window
  -> agent-kakao-driver      reads the window as text, frames and labels
  -> agent-kakao-relay       finds sender, time, text and attachments
  -> <sync_root>/messages/  one JSON file per message
```

The relay writes locally. A sync or backup service can copy the data folder, downloads, configuration and diagnostic files independently. Check access to each location. Anyone who can write to a synced outbox can request sends to allowed rooms when sending is enabled.

| Place | Content |
| --- | --- |
| `<sync_root>/messages/<room-slug>/YYYY-MM-DD/` | Messages with room title, sender name, text and attachment names |
| `<sync_root>/messages/<room-slug>/times.jsonl` | Optional time corrections keyed by the original message ID |
| `<sync_root>/messages/<room-slug>/attachments.jsonl` | Optional list of attachment requests and outcomes keyed by message ID |
| `<sync_root>/media/captured.jsonl` | Saved files and later links to their messages |
| `<sync_root>/rooms/rooms.json` | The room list from the last scan: titles, last-message previews, settings. It can include rooms you did not enable. |
| `<sync_root>/status/` | `relay.json` (heartbeat, every 60 seconds) and `last-cycle.json` (result of the last cycle) |
| `<sync_root>/outbox/` | Send requests (`pending/`) and their results (`done/`), with the message text |
| `files.download_dir` | The files that KakaoTalk saved |
| `~/.agent-kakao-relay/` | `config.yaml`, generated credential (`ui.token`), programs (`bin/`) and local state (`state/`) |

Treat `state/` as private. It holds logs, duplicate tracking, read and failure history, diagnostic snapshots and structural dumps. A filename can reveal a room. During recovery, `send-inflight/` can hold outgoing text and `room-rename.json` can include the full config, including a UI token.

Applying a repair moves the original files listed in the plan to `<sync_root>/quarantine/` or a folder selected with `--quarantine`. They no longer exist at their original paths.

### Removing records

Stop the relay on every Mac that uses the folder and disable its automatic restart. Check pending sends, receipts and recovery markers together before removing anything. Losing a receipt while keeping its request can cause a repeat send. Never retry a send with an unknown outcome.

Remove only the relay records you intend to erase. Check messages, room previews, status, outbox, file manifest, downloaded files, quarantine, state and logs separately. Removing a manifest entry leaves the download in place. Keep unrelated files in shared folders. Check synced devices, version history, trash and backups. Local removal leaves KakaoTalk's own history intact. A later collection can recreate visible messages.

## Build and test

```bash
git clone https://github.com/STAIxBWLB/agent-kakao-relay
cd agent-kakao-relay
cargo build --release
helpers/agent-kakao-driver/build.sh --no-install
cp helpers/agent-kakao-driver/target/agent-kakao-driver target/release/
```

The last command places the driver beside `target/release/agent-kakao-relay` so the relay can find it without installing a service. The test commands are in [CONTRIBUTING.md](CONTRIBUTING.md). They do not need KakaoTalk.

## First use on a clean Mac

Read [Risks](#risks) first. Use a new account or a Mac without an existing relay profile. Stop any older relay and its login job first. Never run two relays against one outbox. The installer preserves existing profiles and does no migration.

1. Install the Mac app yourself, sign in and open its Chats tab in English or Korean. Signing in can log out another Mac. Choose the installer for your copy.

   - **Source checkout.** Install Rust and the Xcode command line tools. Clone the repository as shown above and run `./deploy/setup.sh` from its root. Source builds use a reusable signing identity in your login keychain.
   - **Apple silicon release.** Download every file attached to the version on the [Releases page](https://github.com/STAIxBWLB/agent-kakao-relay/releases) into one folder. Run `shasum -a 256 -c SHA256SUMS` there before extracting the archive. Run `./setup.sh` from the extracted `agent-kakao-relay-setup` folder. Both programs are included. The installer verifies the Developer ID team, identifiers and notarization, preserves the signatures and quarantine attributes, and requires no Cargo, Swift or Xcode. Moving from a local signature requires fresh Accessibility and Automation approvals on that Mac.

   Type `yes` to install the programs in `~/.agent-kakao-relay/bin` and link `~/.local/bin/akakao`. Declining leaves the installation unchanged. Neither installer starts a service or installs KakaoTalk. For an existing installation, follow the upgrade steps below. After installation, run these commands.

   ```sh
   export PATH="$HOME/.local/bin:$PATH"
   akakao permissions
   ```

   Use `"$HOME/.local/bin/akakao"` in a new terminal if the command is outside your PATH.

2. Check both grants in the JSON output. For **Accessibility**, open System Settings > Privacy & Security > Accessibility and allow the app starting the command (for example Terminal) and the installed `agent-kakao-driver` when needed. For **Automation**, enable System Events under the invoking app in Privacy & Security > Automation. If the entry is missing or the state is unknown, the following separate, interactive command can start System Events and request consent. Approve only if you choose to continue.

   ```sh
   osascript -e 'tell application "System Events" to count processes'
   akakao permissions
   ```

   Reopen the invoking app after changing grants if necessary. If a grant remains denied or unknown, stop and review the app identity. The full `doctor` can start KakaoTalk, request permission and write diagnostics. Use `permissions` for a passive check.

3. Run `akakao setup --lang en`. Press Enter for `~/Documents/agent-kakao-relay` or type a new absolute path or `~/...` under an existing private folder. Check whether Documents syncs elsewhere. Enter the exact title of a uniquely named room with at least one message shown in full. Check your entry and the printed destination before confirming. Setup does not repeat the room title. A blank title or any answer other than `yes` or `예` at the confirmation stops the read. macOS may ask for folder access during setup.

4. After confirmation, setup brings an already running KakaoTalk forward. It checks for macOS 13 or later, a readable app version and the regular chat list. If the header offers both `Chats` and `OpenChat`, select `Chats` yourself. Setup never starts the app or switches tabs. If the check fails, it opens no room and saves nothing. Follow the reported step and retry. If the regular list is already open, your KakaoTalk version may not be supported yet.

   Once the check passes, setup reads the selected room and saves the latest message shown in full under the printed `messages/` folder. Setup skips long previews so the next collection can expand them. If only previews are visible, setup saves nothing. Choose another room or wait for a shorter message and try again. Opening the room can mark messages as read. An ambiguous title, unavailable transcript or failed permission check stops setup. Sending and downloads stay off. Setup writes a daily 03:00 local schedule for this one room and preserves any existing configuration on repeat.

5. Answer the **separate** startup question. Enter skips automatic startup. Confirming writes a LaunchAgent for the next login. To run now, start `akakao` in the foreground. Stop it with Ctrl+C. After about a minute use `akakao status --lang en` in another terminal. For the local page, follow [Local access](#local-access). Review the service's own status after logging in.

### Passive permission report and verification limits

`akakao permissions` runs only the sibling driver. It checks [Accessibility](https://developer.apple.com/documentation/applicationservices/1460720-axisprocesstrusted) and [Automation](https://developer.apple.com/documentation/coreservices/3025784-aedeterminepermissiontoautomatet) with prompting disabled. It launches no app and writes no files. Both fields can be `granted`, `denied` or `unknown`. Unknown includes a missing driver, an unavailable System Events process and a decision requiring consent. The following example uses invented states.

```json
{"version":"0.4.1","service_id":"com.staix.agent-kakao-relay","driver_identifier":"com.staix.agent-kakao-relay.driver","program":"agent-kakao-driver","scope":"current_invocation","automation_target":"com.apple.systemevents","accessibility":"granted","automation":"unknown"}
```

macOS may attribute access to the app starting the check. The program and identifiers describe the driver and expected installation. A terminal result alone cannot establish the login service's grants.

**Verified support matrix.** Two release candidates and the published 0.3.0 files have been checked, in existing macOS accounts that had already granted both permissions. The 0.3.0 files were installed as an upgrade. Guided setup and removal have not been repeated with them.

| macOS | CPU | KakaoTalk | Interface | Build | Started from |
| --- | --- | --- | --- | --- | --- |
| 27.2.1 | Apple silicon | 26.11.0 | English | 0.3.0-rc.3, signed and notarized | Terminal |
| 27.2.1 | Apple silicon | 26.11.0 | English | 0.3.0-rc.4, signed and notarized | Terminal |
| 27.2.1 | Apple silicon | 26.11.0 | English | 0.3.0, signed and notarized | LaunchAgent |

With rc.3, installation, guided setup, room registration through the local API, manual collection of two rooms and removal passed. A repeated collection stored no duplicates, and removal kept every collected file. Login startup, a run at the scheduled time and the dashboard in a browser were not part of this check. With rc.4 on a second Mac, installation, guided setup with one message from one room, and removal passed. With 0.3.0, a LaunchAgent that was started by hand after the upgrade completed one scheduled 03:00 collection and read every enabled room.

**Terminal and LaunchAgent permissions.** On the Mac running 0.3.0, the installed program ran `permissions` from a temporary launchd job and from a shell in a terminal app, first while System Events was not running and again while it was. The job and the shell reported the same states: Accessibility `granted` with Automation `unknown` while System Events was not running, and both `granted` while it was. The temporary job was not the registered relay service, so this does not establish the service's grants. The service's collection shows that it has Accessibility. Its own Automation state was not observed. This is one Mac and one terminal app with both permissions already allowed. It does not show what happens after a denial or before the first grant.

Automated tests use invented driver replies. A clean-account trial, a service start by a real login and removal while the service is registered are pending. Record OS, CPU, app version, UI language, launch context, grant states and pass/fail only. Leave room titles and collected content out of reports.

### Upgrading an existing installation

Stop the relay and its login job first. Back up `~/.agent-kakao-relay` privately. Run the new `setup.sh` and confirm with `yes`. The installer checks the two installed programs against `bin/installed.sha256`, then prepares the new pair separately. The installer leaves both programs in place when both signed files match byte for byte. Rebuilding the same version with a different signing time can change those bytes and trigger replacement. Only the programs and receipt change. The installer preserves `config.yaml`, `state/` and `ui.token` and never starts or restarts the service. Check permissions before starting it yourself.

- **Missing command link.** After verifying the programs and receipt, setup offers to restore only the missing `akakao` link. Confirm to restore it, then rerun setup to upgrade. A different command at that path stays untouched.
- **Profile left after removal.** If both `bin` and `bin.previous` are absent, confirm a fresh installation to add the programs and link. Existing settings, state, UI token and unrelated files stay in place. Review the settings before starting.
- **No receipt on an older installation with a bin folder.** Keep the stopped profile as a private backup outside the install path. Install into the empty location. Before starting, restore only your trusted configuration, state and UI token. Keep the new `bin` intact. Leave modified programs or unexpected links untouched until you can verify their origin.
- **Interrupted upgrade.** Stop the relay. If `bin` is missing, verify the files in `bin.previous` against its receipt and rename that folder back to `bin`. If both folders exist, verify the new pair and move the backup out of the profile before retrying. Never combine files from the two folders.

### Removal

Stop foreground runs. Review any pending send or rename before proceeding. Run `akakao uninstall --lang en`, read the confirmation and type `yes` only to proceed. Removal checks the installation receipt and login definition, unloads an owned service, then removes the installed programs, matching link, configuration, UI token and known local state. This includes the relay's own `dedupe.json.corrupt-*` and `files.json.corrupt-*` backups, which can contain room titles and pending filenames. An ownership conflict or an uncertain send stops removal. Unrelated files, collected data, downloads, keychain identities and macOS grant settings are retained. For deliberate deletion follow [Removing records](#removing-records).

## Configuration

The file is `~/.agent-kakao-relay/config.yaml`. [config.example.yaml](https://github.com/STAIxBWLB/agent-kakao-relay/blob/main/config.example.yaml) explains every key.
If you already have a config, run `chmod 600 ~/.agent-kakao-relay/config.yaml` to keep the UI token private. Reading a file leaves its permissions unchanged.

| Key | Default | Meaning |
| --- | --- | --- |
| `sync_root` | `~/kakao-relay-data` | Guided setup offers `~/Documents/agent-kakao-relay`. If a sync service copies it, everyone with access to that folder can read the messages. |
| `chats[]` | see [Risks](#risks) | Rooms. `name` must match the KakaoTalk title exactly. |
| `chats[].enabled` | `false` | Read this room |
| `chats[].send_allowed` | `false` | Allow sending to this room |
| `chats[].files_allowed` | `false` | Allow downloads from this room |
| `chats[].priority` | `medium` | `high`, `medium` or `low` |
| `chats[].kind` | not set | `direct` or `group`, to tell apart two rooms with the same title |
| `timezone` | Mac time zone | IANA name such as `Asia/Seoul` or `America/New_York`. Applies to the schedule, message dates and dashboard. |
| `schedule.time` | not set (example: `"03:00"`) | Daily run at local time `HH:MM`. If the Mac was asleep, it runs once later the same day. |
| `poll_interval_seconds` | `300` | Used only without `schedule`. Minimum 60. |
| `read_limit` | `30` | Messages per room and cycle. Maximum 100. |
| `collect.expand_long` | `true` | Open long messages to read their full text |
| `collect.skip_unchanged` | `false` | Experimental. Keep off pending maintainer approval and a fresh observation series. |
| `files.enabled` | `false` | Save files, see [Files](#files) |
| `export.enabled`, `chats[].export_allowed` | `false` | Both must be enabled for [automatic text export](#automatic-text-export) |
| `send.enabled` | `false` | Master switch for sending |
| `send.max_age_seconds` | omitted | Optional lifetime for queued sends in whole positive seconds |
| `kakao.self_chat` | not set | Your chat with yourself, the only target of the send test |
| `kakao.own_name` | not set | Private display name for identifying your messages in a CSV export. Setting it does not start an import. |
| `ui.bind` | `127.0.0.1:8787` | Address of the web page |
| `ui.token` | generated file | A nonblank value in the config overrides the generated credential. All API calls require a bearer token. |

These [defaults](https://github.com/STAIxBWLB/agent-kakao-relay/blob/main/src/config.rs) apply to omitted keys. When the daemon starts without guided setup and the file is missing, `Config::load_or_create` writes a daily schedule at 03:00 with no rooms, no media cache directories, file downloads off and sending off. Source and bundled installs use the same starter.

To keep Korean dates while travelling, set `timezone: Asia/Seoul` at the top level. An unknown zone or a numeric offset fails config validation. Check the setting with `doctor --config-only`. The relay leaves archived messages and existing Korean identifiers intact. The status field `last_claimed_kst_date` keeps its original name and reports a date in `schedule.timezone`.

When clocks advance, the daily run moves forward by the size of the gap (02:30 becomes 03:30 for a one-hour gap). When clocks go back, the first occurrence is due. The date remains claimed after a restart. For repeated message times, the relay uses the first occurrence unless the order of messages shows the clock has gone back.

### Experimental skipping

By default the relay opens every enabled room and logs which reads it could have skipped. After opt-in, it still opens a room for at least seven consecutive qualifying scheduled observations with no unexpected messages or files. The chat list must show one matching room whose activity date precedes its last complete read. A failed scan, interrupted or incomplete cycle, unexpected news in a candidate room, or a change to the room list or schedule restarts the checks. Evidence lives in the private `state/skip-unchanged.json`. Old logs do not count. A due export forces a read but neither adds to nor resets an otherwise qualifying series. Messages filled in from the export still count in collection totals. Only new messages from the read and newly collected files count as unexpected activity.

A skipped room retains its last read, message IDs and failure state. Skips are logged separately and excluded from read counts. New or unclear activity requires a read. Manual collection always opens the selected rooms. Sunday in the configured time zone is a full sweep, with a catch-up after a missed Sunday. Rooms with `files_allowed` always open because a file row can gain a `Save` button without new chat activity. Rooms with both `files.photos_enabled` and `photos_allowed` also always open. Downloads still require all file and photo permissions. The cause of late downloads in actual use remains unverified.

## Local access

1. Start the relay and open `http://127.0.0.1:8787/` on the same Mac, adjusting the address if you changed `ui.bind`. The relay accepts loopback addresses and `localhost` only.
2. Open `~/.agent-kakao-relay/ui.token` locally and paste its contents into the password field. If you set `ui.token` in the config, use that value instead. The daemon creates the private file on first start without an explicit token, including on upgrade, and reuses it after a restart.
3. Apply the token in each page. Reloading clears it. Keep it out of URLs, screenshots and logs. The `rooms` CLI reads the same credential automatically. `doctor --config-only` creates nothing.

Only the static page and its assets are public. Every `/api/*` request needs `Authorization: Bearer <token>`. The Host must match the local listener and port. Mutations also need the matching HTTP Origin.

An embedded view must load the local page directly or in a same-origin frame. If it cannot preserve that origin, use a standalone browser.

Both `doctor --config-only` and daemon startup reject a non-loopback `ui.bind`.

Existing scripts must add authentication headers. This status check uses the default address and the generated token file. The pipe passes the token to curl without displaying it or putting it in process arguments.

```sh
sed 's/^/Authorization: Bearer /' "$HOME/.agent-kakao-relay/ui.token" |
  curl -q --noproxy '*' -fsS -H @- http://127.0.0.1:8787/api/status
```

For writes, add `-H 'Origin: http://127.0.0.1:8787'`. If you changed the address or port, update both the URL and the Origin. For `ui.bind` on port 80, omit the port in the Origin header, as in `-H 'Origin: http://127.0.0.1'`.

The relay creates private directories (0700) and files (0600). It restricts the profile directory when generating or reading the token file. Check older files and synced copies separately. KakaoTalk writes attachments itself, so use a private download folder. The relay restricts new downloads once they arrive and leaves the permissions of pre-existing files it adopts unchanged.

## Commands

| Command | Effect |
| --- | --- |
| `agent-kakao-relay` | Run the service and the web page |
| `permissions` | Show the current invocation's grants as JSON without prompts |
| `setup [--lang en\|ko]` | Confirm one room and a new destination |
| `status --lang en\|ko` | Summarize the saved relay state in English or Korean. If collection is blocked, a photo needs review, KakaoTalk is unavailable or collection fails in a room, suggest a next step and exit with code 1. |
| `uninstall [--lang en\|ko]` | Confirm removal and retain collected files |
| `install` | Write or replace `~/Library/LaunchAgents/com.staix.agent-kakao-relay.plist` and print the next steps. The command does not start the service. |
| `pause`, `resume` | Stop and restart scheduled collection and sending. While paused, manual collection from the web page still runs and can mark messages as read. |
| `status [--json]` | Show whether collection works |
| `status --health` | Summarize the saved heartbeat and local flags as one JSON object |
| `rooms add TITLE [--kind KIND] [--priority LEVEL]` | Register a room by its exact title |
| `rooms disable TITLE` | Stop reading a room, keep its history |
| `rooms rename OLD NEW` | Follow a renamed room, keep its folder |
| `doctor` | Check permissions, config and KakaoTalk |
| `doctor --config-only` | Validate the saved config offline without writing files or launching apps |
| `repair-messages`, `repair-senders`, `repair-engines` | Find duplicate or wrong records from earlier versions |
| `help <command>` | Show details |

Use `rooms add "Room A" --kind group --priority high` to specify a kind (`direct` or `group`) and priority (`high`, `medium` or `low`). Both are optional. Use `rooms add -- --help` for a literal option-like title. Registration can open a chat and mark it read. If the title and kind still match several rooms, registration stops. Adding an existing room preserves its settings and rejects a conflicting kind. Check the room list before resubmitting after a lost reply.

Use `status --health` on its own, without `--json`. It returns only `version` (1), `state`, `heartbeat_age_seconds` (negative for future timestamps, null when unknown) and `reasons` (fixed codes). The clock tolerance is 180 seconds in either direction. In precedence order, missing or invalid evidence or excessive future skew gives `indeterminate`, an old heartbeat gives `stale`, a pending rename, an unwritable sync root or a positive `message_storage_failed` count in the last collection summary gives `blocked`, disagreeing pause flags give `transitioning`, then `paused` or `running`. Exit codes are 0 for running, 1 for attention and 2 for usage errors. This reads saved evidence only. It cannot confirm desktop access or message coverage.

After editing `config.yaml`, run `agent-kakao-relay doctor --config-only`. It shows the number of enabled rooms, schedule mode and effective read limit. It exits 0 if the file loads, 1 if it is missing, unreadable or invalid, and 2 for incorrect arguments. It skips permission prompts, room checks, port checks and pending room renames.

At startup the relay recovers any pending rename and loads or creates the configuration first. If the UI port is occupied, startup stops before creating the data folders or starting collection and sending.

`rooms` needs a running relay. The `repair-*` commands only list what they would do. With `--apply --plan <id>` they move exactly the listed files to a quarantine folder and delete nothing.

An upgrade leaves old records in place. Reading a visible message again can save one corrected copy if an unread label changed its sender or time. Run `repair-senders` to preview affected messages and file manifest lines. Pause the relay before applying a plan.

- Messages with only `Unread 7` as sender stay in place. A joined label such as `3:55 PM, Unread 7` supplies a clock for matching a clean copy in the same room with the same normalized text. Dated messages and older two-line labels also require the same date.
- For an estimated message with a comma label, exactly one copy with a known send time must match that clock and have been sent by capture time. Check the preview carefully. A short message repeated at the same time on another day can match if the original is missing.
- File manifest lines require a clean copy with the same room, filename and size. A joined label also requires the same clock.

## Checking collection results

- A missing `rooms/rooms.json` can be initialized. An unreadable or damaged registry stops discovery, room changes and collection. Check read access and restore the existing file before retrying. Deleting it can reassign folders.
- `POST /api/collect` returns an `operation_id`. Match it to the `id` in `manual_active` or `last_manual` on `GET /api/status`. The dashboard distinguishes queued, running, failed to start, blocked, partial and completed requests and shows selected, attempted and failed room counts. Memory holds the active request and the latest finished one. A restart or lost reply can leave the outcome unknown. There is no automatic resubmission.
- The 60-night history keeps `peak_rooms_truncated`, the largest number of partially read rooms in a single scheduled attempt on that local date. A later retry preserves the warning. Older records and nights with no attempts may lack a value. Zero means an attempt reported no partial reads. This is separate from shortened long-message previews. Compare saved messages with the chat for that date if warned.

## Message format

`kakao-msg/v1`, one file per message, `messages/<room-slug>/YYYY-MM-DD/<hhmmss>-<hash>.json`:

```json
{
  "schema": "kakao-msg/v1",
  "provider": "kakao",
  "kind": "message",
  "message": {
    "id": "sha256:830ec8932d314c967007dc363966da19c2650800d7165497a23fe866f9897514",
    "chat": "Garden Club",
    "room_slug": "garden-club",
    "sender": "Mina Han",
    "is_me": false,
    "text": "Seeds arrive on Friday.",
    "sent_at": "2026-03-02T19:30:00+09:00",
    "sent_at_estimated": false,
    "captured_at": "2026-03-03T03:00:41+09:00",
    "engine": "agent-kakao-driver",
    "attachments": []
  }
}
```

- `sender` is `(me)` for your own messages and `(unknown)` when the screen does not show who wrote it.
- `sent_at` has minute precision. When `sent_at_estimated` is `true`, the date or time was inferred. Do not treat it as observed.
- `attachments` holds `{"type": "photo" | "file", "name": ..., "path": null}`. The saved path of a file is in `media/captured.jsonl`.
- `text_truncated: true` appears only when a long message could not be opened. `text` is then the preview of the first 500 UTF-16 code units followed by `…`.
- New native messages use `agent-kakao-driver`. Existing `maru-kakao-driver` messages remain readable by polling, offline recovery and repair. The rename leaves IDs, `kakao-msg/v1` and `kakao-send/v1` unchanged.
- `id` is made from room, minute, sender and text. Identical messages in one minute get different ids.

If the relay cannot save its duplicate tracking state, the next read checks existing message files before writing. It compares full IDs across date folders for estimated timestamps. If a different message occupies the destination, the relay leaves it intact and logs the conflict.

[docs/native-reader.md](docs/native-reader.md) describes how these values are read from the screen.

### Offline imports and time corrections

Use a CSV saved by the English Mac app. Set `kakao.own_name` in your private configuration to the display name used in that export. The relay maps that name to `(me)`. Check the room slug against `rooms/rooms.json` before you start. The file name does not identify the room.

```sh
akakao import-export --room room-a --file export.csv
```

Review the counts, then repeat the command with `--apply --plan <id>`, replacing `<id>` with the displayed plan ID. The command leaves the CSV unchanged. It runs offline and prints no room names, file names or message text.

- **Language.** Only a record with no date, no user and exactly `The message has been deleted.` establishes English. If there is no such record, add `--english` to both commands only if the app used English for the export. The report shows how the language was established. Any other undated record stops the import, even with `--english`.
- **Range.** The default spans the oldest through newest stored minute in the selected folder. Use `--since YYYY-MM-DD` on both commands to include older messages. If the folder is empty there is no range. Dates use the configured time zone, which defaults to the Mac time zone.
- **Input.** Use a regular file with no symlinks in its path. The limits are 64 MiB, 200,000 records, 32 KiB per physical line, 1,024 bytes per user and 3,999 Unicode code points per message. A message at the last limit may be cut and is never published as complete.
- **Format.** The parser requires UTF-8 with a BOM, NFC text, the exact `Date,User,Message` header and LF record endings. It preserves quoted line breaks and doubled quotes as message data. Local dates must follow `YYYY-MM-DD HH:MM:SS` in nondecreasing order. Invalid or ambiguous times and malformed records stop the entire import before any writes. The error identifies the line without quoting its contents.

The preview returns a plan ID, counts and a monthly breakdown of missing text messages. If a sender or time is absent, the record is counted as incomplete. Possible cuts, uncertain matches, shortened previews and notices are counted as ambiguous. Existing re-saves are reported and left for `repair-messages`.

The CSV names attachments but contains no file data. If the relay read a file message with an estimated time at or after the exported send time, the same sender and filename make the request ambiguous. The preview counts outstanding files and photos separately. A label such as `3 photos` means three photos under one message ID. A photo with a stored message from the same sender in the same minute is ambiguous, even in an older folder with the same room title. A photo is also ambiguous if the relay read a photo from that sender at or after the exported send time and could only estimate when it was sent. Apply records requests in `messages/<room-slug>/attachments.jsonl` without creating placeholder messages or starting a download.

The list is a private snapshot with one JSON object per line. Read it separately from the dated message folders.

| Field | Value |
| --- | --- |
| `message_id` | Full native occurrence ID, even if its message has yet to be collected |
| `sent_at` | RFC 3339 time at minute precision |
| `name` | NFC filename, omitted for photos |
| `count` | One for a file or single photo, the number of photos for a group |
| `status` | `pending`, `linked`, `unlinked`, `expired` or `unavailable` |

A request stays pending until linked or until a complete collection with the relevant [file and photo permissions](#files). A paused, capped or failed pass or a pending save leaves the list unchanged. If the relay cannot read or update the list, the log and `akakao status` identify the room and the error. Collection uses the existing visible range without additional scrolling or button presses. A saved file without a unique match is `unlinked`. Only a past expiry date supports `expired`. An attachment outside the visible range or unsupported by the collector, such as a photo group, is `unavailable`. The relay stops waiting for expired or unavailable attachments. A later import can still link a saved file when new evidence gives a unique match.

The relay checks other folders for stored messages bearing the selected room title. A match in the selected folder takes priority. The relay counts matches found only in other folders separately and writes only in the selected folder. Exact occurrences take priority. Each remaining stored message can account for one conflict with the same text from a different sender or a nearby minute, within two minutes either way. Repeated records, even within one second, keep their occurrence numbers.

Apply rechecks the plan under the repair and collection locks. Only missing messages are published, with `engine` set to `kakao-export` and the ID of the same dated native occurrence. For long text, the ID and occurrence number use the [native preview](docs/native-reader.md#message-identity) and the message keeps the full text. After an interruption, preview again and apply the remaining work with the new plan ID. The preview suggests `--apply` only when there is data to write. This includes saving the attachment list after a link was already recorded.

For an unambiguous match to an estimated time, the relay appends a line to `messages/<room-slug>/times.jsonl`. The original message file and ID stay unchanged. Readers must join each line to that room's message by its full `message_id` and use the supplied `sent_at` with the stated precision. A batch preserves all earlier bytes and publishes the complete suffix atomically.

| Field | Value |
| --- | --- |
| `schema` | `kakao-time/v1` |
| `message_id` | The original `message.id` |
| `sent_at`, `recorded_at` | RFC 3339 times for the message and for recording the correction |
| `precision` | `minute` or `second`, for `sent_at` |
| `source` | `kakao-export` |

### Automatic text export

Automatic export is experimental, uses the English Mac app and is **off by default**. Update the driver and relay together. Try the first export yourself.

**What worked.** With `v0.4.1-rc.3` on KakaoTalk 26.11.0 in English, one export ran in a self-chat and one in a large group. Both runs completed without a retry. Each exported and imported the CSV, wrote the `.completed` marker and removed the CSV.

Both CSVs landed in the configured folder even though the save panel had shown a different folder. This suggests the driver selected it from the list. Finder came to the front at the end of both runs and the settings window closed. The timing suggests Finder came forward first. The driver did not log the selection or background close directly.

**Limits of these runs**

- Recovery of a genuinely missing message remains unverified. The two messages written from the group CSV were duplicates caused by a sender parsing error later corrected in [#119](https://github.com/STAIxBWLB/agent-kakao-relay/pull/119).
- Before each run, the operator saved to the configured folder once by hand. Neither a first run without that step nor a folder missing from the panel's list has been tested.
- Dismissing the room menu with Escape when `Chatroom Settings` is unavailable has only synthetic coverage.
- In the group, about 46 seconds elapsed from the end of file listing to the CSV appearing, including the settings steps. A larger room or a busier Mac may exceed the 60-second completion limit.

**Set up automatic export**

1. Create a local folder with a distinctive name and mode `0700`, owned by your account and outside any synced folder. Use a path without symlinks. In Chatroom Settings, save a text export there once by hand to add the folder to the panel's recent places. This worked in testing, but the entry may disappear. The panel can still open at a different folder.
2. Set `kakao.own_name` in the private configuration. Add `export_allowed: true` to each enabled chat that should export. Keep your other chat entries and permissions. The dashboard preserves this setting when you save a room.

```yaml
export:
  enabled: true
  folder: ~/PrivateRelayExports
chats:
  - name: "Garden Club"
    enabled: true
    export_allowed: true
```

The driver uses the folder already shown if its name matches. Otherwise it opens the folder list once and selects a single available entry with the exact name. It never types a path or changes the app's download preference.

**Use a distinctive folder name.** The panel shows only the last part of the path. If another folder has the same name, the app can save the entire chat there. When no new file appears in the configured folder, the driver stops without pressing OK or closing the window. The export remains in the other folder. The relay never searches for it elsewhere.

After a successful import, the relay waits **seven days** before exporting that room again, even after a restart. When an export is due, a scheduled or manual collection reads and stores the room's messages first. The CSV contains the whole history. Only the default stored range is imported. File and photo permissions stay separate. A slash in a room title appears as `:` in the CSV file name.

For the file just created, the driver verifies the English controls and completion text. The log records `english=driver-labels`. The offline command still requires `--english` in the absence of an undated deletion. Both paths refuse an unexpected undated record. The relay removes only its verified CSV after successful import and preserves earlier files.

**If an export stops**, the relay still counts the messages it read and reports the step when known. A refusal before the first press leaves no marker. The relay checks once for open controls and continues to the next room if the check passes. The driver can repeat a partial read while a dialog changes. It never repeats a press.

The driver looks for `Chatroom Settings` directly in the room menu and ignores matches in submenus. If that item is unavailable, the driver may send one Escape after confirming it still has the menu it opened. After a verified dismissal, the relay clears that room's marker and checks for open controls once. If clear, reads and file collection continue. Exports can resume next cycle. A failed check or uncertain input stops the cycle.

Run `akakao status` to see each room awaiting review. Its marker prevents another export of that room indefinitely, including after a restart.

While any marker exists, collection, queued sends and dashboard actions first check for an open settings window, sheet or menu without pressing anything. If the app is closed, normal startup can proceed. If a background app reports no windows, the relay can bring it forward and checks again before input.

An open control or an incomplete check blocks input and identifies the rooms awaiting review. Close any open controls yourself. For an incomplete check, verify Accessibility access, bring the app to the front and reopen its main window if closed. Collection and queued sends resume automatically once the check passes. You can then retry the dashboard action. The marker can stay in place.

If status cannot check `state/exports`, input stays blocked. Check that the directory is readable and is not a symlink before reviewing any markers.

**To allow another export of one room**

1. Stop the relay before moving a marker. It creates the marker before asking the driver to export, so moving it during a call could allow a second attempt. Inspect the open windows and private folder. If the folder was unavailable, save once by hand in the configured folder to refresh the list. If its name appeared more than once, use a folder with a distinctive name and update `export.folder`. If the file check failed, check for a private export in another folder with the same name. A failed import leaves the CSV for inspection or offline import.
2. Verify the outcome and close any remaining dialog yourself. Do not repeat an uncertain press. Move only the `state/exports/<slug>.pending` file shown by `akakao status` out of `~/.agent-kakao-relay/state/exports/`. Leave the `.completed` file in place. It records the last successful import. A failed import does not restart the seven-day interval.
3. Restart the relay. See the [driver steps](docs/native-reader.md#text-export) for the exact checks.

## Files

Reading an enabled room records photo placeholders. The relay ignores `media.cache_dirs`. Experimental single-photo downloads require both `files.photos_enabled: true` and `photos_allowed: true` on the room in addition to the ordinary file settings below. Both photo settings default to false. Restart after editing the configuration. Use a private download folder with no competing writers. A single unrelated arrival can look like the requested download.

A photo is eligible for download only if it is the sole content of a newly recorded message within the last `read_limit` messages. On the first collection of a room, it skips photos dated outside the collection day and logs the count without recording a failure. The same limit applies when resuming that first collection after a write failure. Undated photos can still qualify. On subsequent collections, a 03:00 run can also download new photos from the previous evening. The relay links each accepted image to its message ID.

The room budget limits when a new download may start. After the driver replies, the relay waits up to 60 seconds for one new file to stay unchanged for 3 seconds. Only the last photo in a room can extend the pass beyond the budget. A single video, unsupported image or oversized file stays in the folder without a manifest link. Collection continues. The relay logs skip counts by room and reason, including unavailable or deferred file capture, an incomplete transcript, photos outside the read window, the per-cycle limit, time budget, pause and an earlier unresolved action. **Skipped photos are never retried automatically.**

At the start of each photo download, including the first, the driver checks which app is in front. If macOS reports a focused process, only that result counts. If the process cannot be read, the driver asks KakaoTalk whether it is in front. Only a definite "no" lets it check Finder directly.

If KakaoTalk is already in front, the driver continues. If it confirms Finder (bundle ID exactly `com.apple.finder`), it activates KakaoTalk once and waits up to two seconds without input. A timeout returns `[REFUSED]` with `Failed check: return from Finder.` The driver refuses without activation if another app is in front or it cannot identify the foreground app.

Before opening the menu, the driver requires the same room to have focus and the fingerprint of all rows to match the original read. The driver never raises or switches room windows to pass these checks. If Finder comes forward later in the same command, the next foreground check blocks input.

The driver opens the photo menu once on the image or its direct cell. The menu must contain exactly one `Download` item, enabled and without a submenu. The driver reads the menu's direct items again and presses `Download` once only if the list is unchanged. A readable menu without `Download` gets a separate skip reason. If the driver refuses to press or cannot confirm closure, the menu error names the first failed check without including any chat data.

Both the accessibility menu and its on-screen popup must disappear. If the verified popup stays open, the driver may send one Escape to KakaoTalk. Before pressing `Download` or sending Escape, the driver checks that KakaoTalk is in front with no dialog and no other popup open. The main window must still be the original room window with the same title. KakaoTalk must report either that window as focused or no focused window. A failed check blocks input.

A missing or ambiguous arrival, a warning, an uncertain press or an unconfirmed menu closure stops collection and holds queued sends, scans, room registration, renames and test sends. Check `akakao status`, the menu, warnings, download folder and `state/photo-pending.json` before continuing. See [the photo input contract](docs/native-reader.md#what-the-driver-may-press) for recovery.

On KakaoTalk 26.11.0 in English, an [earlier diagnostic run](https://github.com/STAIxBWLB/agent-kakao-relay/issues/125) confirmed that the driver could close a received photo's menu with one Escape without pressing `Download`. Later, one `download-photo` call with `v0.4.1-rc.8` saved one received photo. Finder came to the front and the room stayed open.

**Live tests have yet to verify** that the relay links each photo to the right message or saves several photos in one read. The photo warning for people outside the friends list also remains unverified. Before enabling photo saving across rooms, run an approved test in one room with at least two new photos received in separate messages.

The relay presses `Save` only when `files.enabled: true` and the room has both `enabled: true` and `files_allowed: true`. New rooms start with downloads off. In Rooms, grant file access individually to an already enabled, unambiguous registered room and save. You can revoke access even with global downloads off. Saving settings starts no download. Restart after editing the configuration file directly. Set `files.download_dir` to **the same folder** as KakaoTalk's Settings > Chats > "Download to:". The relay looks for new files only there.

Each saved file adds a line to `media/captured.jsonl` (`kakao-file/v1`) with `chat`, `room_slug`, `sender`, `name`, `size_label`, `size_bytes`, `expiry`, `time_raw`, `saved_path`, `captured_at` and, when known, the `message_id`. `adopted: true` means that the link between file and message was inferred. Skip lines that you cannot parse.

A later link appends a line with the original `saved_path`, `captured_at` and all other field values. Only `message_id` changes. Earlier bytes stay intact. For each such pair, **the last valid `kakao-file/v1` line wins**. Count it once at its original position. A new capture time at the same path means a separate file. Legacy entries with an empty room slug remain separate.

A link requires one stored file message in that room with the same NFC filename and, when readable, the same hour and minute. During a live `Save`, the file row has no calendar date. Requests already marked `linked` still count as candidates, as do `unlinked` and `unavailable` requests. A recurring filename at the same clock time can therefore remain unlinked across days. Only confirmed expiry removes an unfiled request from consideration.

When linking a saved file later, the relay first excludes messages sent after the minute of capture. It compares dates and UTC offsets even if the row lacks a readable clock. A message with an estimated send time can still block a link to a file of the same name, since its read time may differ from its send time.

File rows use the [message sender rules](docs/native-reader.md#sender-side). Unknown senders are recorded as `null`. An expiry must occupy a whole label. When a sender is corrected, a previously captured file with an expiry keeps its stable key. A file without an expiry relies on the older sender-based key and may be saved once more.

For same-name pending downloads within the 5% size tolerance, the closest size wins. Ties use the earliest Save request, then its key. A replacement at the same path can have an earlier modification time than the previously recorded file. The local `files.json` tracks each file by inode, size and modification time. Existing path-only claims cover the files in place at upgrade.

A pending `Save` request accepts only a file modified at or after the start of that request. Older versions recorded when the driver returned. For those entries only, if no file qualifies, the relay also checks the preceding 60 seconds.

After three days or past the file's expiry date, the relay logs any request that still has no match. It drops an ordinary request and can reconsider the row if it is still eligible. If a confirmation dialog was declined, closed or left unanswered, save the file manually. The relay will not press `Save` again for that request. If the result of the press is unknown, the request stays pending and protected against another press until a matching file arrives.

Before appending a manifest line, the relay saves its fractional-second `captured_at` and hashes of the path, file identity and request in `state/file-receipts.json`. In either folder layout, a retry checks this record against the manifest. If the relay cannot tell a replacement from a retry, it reports the problem and leaves the request open. Check the file and manifest before retrying. When a download disappears, the relay removes its receipt only if the saved claim matches the latest receipt and no open request needs it. A pending photo review suspends this cleanup.

If the download folder, `state/files.json` or `state/file-receipts.json` cannot be read, the relay reports the reason and continues collecting messages without pressing Save. Restore access or recover a damaged receipt file from backup before retrying. Malformed `files.json` is preserved as `files.json.corrupt-*` before the file ring starts fresh. A failed backup also defers file capture.

- Files above `files.max_mb` (50) are skipped. At most `files.per_cycle_limit` (30) are saved per room and cycle.
- For ordinary files from someone outside your friends list, KakaoTalk displays a warning before saving. While `files.accept_nonfriend_warning` is `true` (the default), the relay answers `OK` once, and only to the exact English text of that warning. Set it to `false` to decide each time yourself. The driver never answers a photo warning.
- Every other dialog is left open for you.

Files come from other people. Check them before you open them.

## Sending

Pause also blocks the web page's send test. A queued request must use the same `id` in its JSON and its filename. A renamed copy fails validation. After editing the configuration on disk, restart the relay before saving room changes in the web page.

Sending requires `send.enabled: true` and both `enabled: true` and `send_allowed: true` for the room. The relay checks again before dispatch. Disabling a room blocks even an already queued send. Put a request in `outbox/pending/<id>.json`.

```json
{
  "schema": "kakao-send/v1",
  "id": "2026-03-03-garden-001",
  "chat": "Garden Club",
  "text": "Thank you, see you on Friday.",
  "attachment": null,
  "requested_by": "example-script",
  "requested_at": "2026-03-03T09:00:00+09:00"
}
```

The relay moves the file to `outbox/done/<id>.json` and adds `"result": {"ok": true, "error": null, "sent_at": "..."}`. The title must match exactly one room. A failed or unverified send is never repeated, because the first try may have arrived. Look at the chat before you send again with a new `id`.

- Omit `send.max_age_seconds` for no age limit. When set, screening and the final check both require an RFC 3339 `requested_at` with an offset. A missing, invalid or future time, or an age at least equal to the limit, causes refusal. Keep producer and relay clocks aligned. File modification time only controls the sync delay.
- The relay rechecks the pending request, receipt and in-flight marker just before sending. Removing or changing the request stops that attempt. A conflicting copy stays pending for inspection. Withdrawal after the final check is not guaranteed. Compare both files and the chat before handling an ID conflict.
- The outbox distinguishes empty, partially readable and inaccessible listings. Only a validated receipt can show success. Interrupted and unverified sends show the original error with guidance to check the chat.

Use regular JSON files up to 1 MiB each. The relay rejects larger requests without copying the body to the failure record. The queue lock only coordinates processes that share a local state directory. Enable sending on just one relay per outbox, even on the same Mac.

Leave `result` out of requests. The relay rejects it even when it is `null`. If the relay records a refusal locally but cannot write to `done/`, it restores the refusal on a later pass without sending. If both locations are unwritable, no refusal can be saved. Pause the relay and inspect the pending request before restoring access. A later pass can evaluate it again.

A final result needs a boolean `ok`, an RFC 3339 timestamp in `sent_at` and an explicit `error` (null on success, a nonempty reason on failure). If a receipt is incomplete or a receipt or recovery marker exceeds 8 MiB, the request stays pending. Check the saved result and the chat before submitting another request.

Anyone who can write to that folder can send in your name to the allowed rooms. Keep it off if you do not need it.

## Troubleshooting

Start with `agent-kakao-relay status` and `agent-kakao-relay doctor`. The log is `~/.agent-kakao-relay/state/relay.log`.

Three limits are fixed across runs, including after a configuration reload.

- Before appending to a log over 1 MiB, the relay rotates it to `relay.log.old`. Keeping one previous log limits diagnostic storage while preserving recent context.
- The relay prunes daily run markers older than 30 days. This bounds the number of files while retaining a month of evidence for missed or repeated runs.
- Three failed scheduled nights in a row trigger one alert per room until the room recovers. Manual retries do not advance the night count.

If the relay cannot write a message or verify an existing file, `status/last-cycle.json` counts the room in `last_ended.rooms_failed` even if earlier messages were saved. Look for `message_storage_failed` in `status/relay.json` under `last_cycle_summary.causes` and in the dashboard's room details. Check the permissions and free space under `<sync_root>/messages/` and inspect any conflicting file before making changes. The next collection retries from the saved position. A successful retry clears the failure.

While the relay waits for a complete transcript, that room adds nothing to the current cycle's `rooms_failed`. A previous storage failure stays in `rooms_failing` with its night count unchanged.

| Symptom | What to do |
| --- | --- |
| Accessibility permission missing after a rebuild | Setup reuses the local signing identity. After an unsigned rebuild, remove the old driver from Accessibility and add the `agent-kakao-driver` beside the relay you run. |
| Nothing is collected | Check that KakaoTalk is signed in, the screen is unlocked and the relay is not paused. |
| `[SEARCH_MISS]` | No room has this exact title. Compare spaces, emoji and punctuation, or use `rooms rename` if the room was renamed. |
| `[AMBIGUOUS]` | Two rooms have the same title. Set `kind`, or rename one in KakaoTalk. |
| `[SEARCH_ACTIVE]` | KakaoTalk is showing a search. Close the search. |
| `[NOT_FRONTMOST]` | Another app was in front. Run collection when nobody uses the Mac. During text export, the driver can close the verified settings window in the background only after it successfully presses `OK`. |
| `[DIALOG_OPEN]`, `[DIALOG_LEFT_OPEN]` | A KakaoTalk dialog is waiting. Answer it yourself. |
| `[SEND_UNVERIFIED]` | The send could not be confirmed. Look at the chat. It is not repeated. |
| Bind error at start | Another relay is running, or `ui.bind` is in use. |
| Wrong senders or missing messages after a KakaoTalk update | The layout may have changed. Open an issue with an **invented** example, see [CONTRIBUTING.md](CONTRIBUTING.md). |

Never attach real dumps, logs, screenshots or names to an issue.

## License

[MIT](LICENSE). Vendored code is listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Planned work is in [#1](https://github.com/STAIxBWLB/agent-kakao-relay/issues/1), changes are in [CHANGELOG.md](CHANGELOG.md).
