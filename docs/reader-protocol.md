# Reader protocol v1

This is the agreement between a read-only KakaoTalk helper and a consumer that runs it, such as agent-channels. It answers [issue 79](https://github.com/STAIxBWLB/agent-kakao-relay/issues/79).

**Nothing here was tried on a real KakaoTalk.** The helper exists as source only, as `agent-kakao-reader`: its order of checks and its answers are in the library [`ReaderCore`](../helpers/agent-kakao-driver/Sources/ReaderCore) and tested against an invented KakaoTalk, and its [shell](../helpers/agent-kakao-driver/Sources/agent-kakao-reader/main.swift), which reads the real one, is only compiled. It is not signed, not in any release and not installed by anything. [Issue 97](https://github.com/STAIxBWLB/agent-kakao-relay/issues/97) tracks it. The current driver, its commands and its output stay as [native-reader.md](native-reader.md) describes them, and the relay keeps using them.

Samples for every action and every error tag are in [`cases.json`](../helpers/agent-kakao-driver/Tests/Fixtures/reader-v1/cases.json). All of them are invented. Each case has the arguments, the exit code, the exact output and what the consumer does with it. `helper_version` at the top is the version in the consumer's pin. `received_at`, at the top or in a case, is when the consumer got a read. `previous_scan_id` is the last `scan_id` of the cycle, and `after` names the case that came just before:

| `consumer` | Meaning |
| --- | --- |
| `accept` | Uses the answer |
| `gap` | Uses the messages. In a room with earlier messages it also records a gap |
| `retry-room` | Closes the room, opens it and reads once more. A second failure skips the room |
| `skip-room` | Skips the room for this cycle |
| `restart-once` | Closes the room if one is open, then starts again with `check`, once per cycle. If the close is refused, the cycle ends |
| `end-cycle` | Ends the cycle |

## Program and version

- The protocol name is `agent-kakao-reader/v1`.
- The helper is a separate executable, `agent-kakao-reader`. It has the six actions below and no code path for sending, saving files, pressing Expand or editing. The existing driver has commands with the same names and other output, so the two are never mixed.
- A separate executable has a cost: it needs its own Accessibility permission, signature and notarization. The permission of the existing driver does not carry over.
- One executable speaks one protocol version. There is no negotiation. The consumer compares the name exactly and ends the cycle on any difference, before it opens a room.
- `check` returns the helper's own version, which the consumer compares with its pin. A different version ends the cycle.
- Any change to an argument, a field, a type or the meaning of a value needs a new protocol name. A new error tag does not, because the consumer treats a tag it does not know as an environment failure.

## Framing

The helper gets one action and its arguments, reads nothing from standard input and needs no environment variables. It prints exactly one line and exits.

| Result | Exit code | Line |
| --- | --- | --- |
| Success | 0 | `{"protocol":"agent-kakao-reader/v1","action":"<action>","result":{...}}` |
| Refusal | 1 | `{"error":"[TAG] <text>"}` |
| Unknown action, unknown, repeated or missing argument, or a value outside the limits below | 64 | `{"error":"[USAGE] <text>"}` |

The error text never contains a room title, a name or message text. Extra output, a second line, an unknown field or a missing field makes the answer invalid for the consumer. This also applies inside `dump`.

| Limit | Value |
| --- | --- |
| `--title` | 1 to 256 bytes of UTF-8, not blank, no control characters |
| `--window` | 1 to 128 characters from `A-Z a-z 0-9 . _ -` |
| Line of `check`, `status`, `open`, `close` and of any error | 4096 bytes |
| Line of `chats` | 256 KiB, at most 200 rows |
| `dump` after decoding | 1 MiB |
| Line of `read` | 2 MiB + 4096 bytes |
| Helper's own deadline | 8 s for `check`, `status` and `close`, 45 s for `read`, 75 s for `open` and `chats` |
| Consumer's limit before it kills the helper | 10 s, 60 s, 90 s in the same order |

A read that is over the limit is refused with `[DUMP_TOO_LARGE]`. It is never cut short.

## Actions

| Action | Arguments | Result |
| --- | --- | --- |
| `check` | none | `version`, `accessibility` |
| `status` | none | `running`, `locked`, `protected_dialog` |
| `chats` | none | `fetched_at`, `complete`, `rows` of `index` and `title` |
| `open` | `--title=` | `window_id` |
| `read` | `--title=`, `--window=` | `window_id`, `scan_id`, `dump` |
| `close` | `--title=`, `--window=` | `window_id`, `scan_id`, `closed` |

**check** and **status** are passive. They do not start KakaoTalk, bring it forward or show a permission prompt. macOS 27.3 can allow Accessibility for single apps. Whether it shows a prompt of its own when the helper asks KakaoTalk is not known, because the helper has not run there.

`accessibility` is `false` when macOS does not allow the helper, and also when KakaoTalk is running and macOS refuses to let the helper read it. While KakaoTalk is not running, or several copies of it are, `true` means only that macOS allows the helper in general. The other actions then answer `[ACCESSIBILITY_DENIED]` in both cases, also when the permission goes away during an action. Only `[WINDOW_LEFT_OPEN]` comes before it.

KakaoTalk is the app with the bundle identifier `com.kakao.KakaoTalkMac`. `running` is also `true` when several copies of it are running. The helper does not choose one and reads none of them: `protected_dialog` is then `null`, and all but `check` and `status` answer `[APP_NOT_READY]`. That comes before every other check, also before `[ACCESSIBILITY_DENIED]`.

`check` has no `automation` field. That permission is for System Events, which reading does not use. Its state is also unknown while System Events is not running, so requiring it would block a working helper.

In `status`, `locked` and `protected_dialog` are `true`, `false` or `null`. `null` means the helper cannot tell without bringing KakaoTalk forward.

- `locked` is about the screen lock of macOS only. The helper sends `null` until a trial shows a signal that also works from a login service.
- KakaoTalk's own lock screen is not covered. None has been captured, so the helper cannot recognise one.
- `protected_dialog` is `null` whenever KakaoTalk is not in front, because its windows can read as empty in the background.

The consumer stops when `running` is `false` or one of the other two is `true`. It goes on after `null`. `open` then checks with KakaoTalk in front, and refuses unless it sees the normal chat window without a dialog.

**chats** lists the exact strings that `open` accepts. `complete` is `false` when the list was longer than 200 rows or a title could not be read or is one that `open` does not accept; such a row is left out. No consumer needs this action yet, so it can be built last.

## Room titles

`--title` is the title in the chat list. `open` compares it with every row of the whole list, in Unicode NFC and without KakaoTalk's room-kind label. Several spaces in a row count as one, and spaces at the ends do not count. Exactly one row must match.

The list counts only once two passes in a row gave the same rows and titles, one downwards and one upwards, because a room that moves during a pass can be missed by it. The rows must also be the same at the start and the end of each pass. This does not cover a room that moves again and again in step with the reads, or one that takes over an existing row after the last pass.

KakaoTalk puts the room kind before some titles, in a text that Accessibility gives but the list does not show. A title counts as read only when the shown text confirms where it starts. If that text cannot be read, or is only a number or a date, the title is not known.

The title is the first text of a row. If that text is only a number or a date, or the row has no text, the title is not known either. The helper does not go on to a later text, which can be a member count, a date or a badge. So one room that is named only with a number or a date makes `open` answer `[LIST_UNREADABLE]` for every room, also for one whose title appears twice. Only a text that is a number or a date as a whole counts: `Sep 16` is not known, `Marketing 2` is a title. A date has a month from 1 to 12 and a day from 1 to 31, and a time an hour up to 23 and a minute up to 59, so `2.0.0` and `25:61` are titles too.

- Two or more matches, and every title is known: `[AMBIGUOUS]`.
- No match after a complete pass: `[NOT_FOUND]`.
- The list could not be read to its end, a title in it is not known, it kept changing or may be in a search: `[LIST_UNREADABLE]`. A search counts even while its field is empty. This is not evidence that the room is missing.

Right before it opens the row, `open` checks again that KakaoTalk is in front, its chat window has the focus, exactly that row is selected and the list has the same rows as in the last pass. If one of these has changed, it answers `[REFUSED]` or `[NOT_FRONTMOST]`. If it cannot read which windows exist, it answers `[WINDOW_NOT_READY]`, because it could not tell afterwards which one it opened. In all these cases nothing was opened. It waits one second each for the list to take the focus and the selection. The driver uses the same two waits every day, and a KakaoTalk that answers later only costs the room for this cycle: `open` then answers `[REFUSED]`. Before it returns, the room's window must have the focus, also when it was already open.

The title of the room's own window is not compared with `--title`, because group windows can show another name. The helper identifies the window by the selection that opened it. `chat` in the dump repeats the bytes of `--title`.

## Window identity

`window_id` is an opaque string. The consumer returns it unchanged and does not parse it. It stands for one window of one KakaoTalk process, the title used to open it, and whether this helper opened it. It is a guard against mistakes, not a secret.

A bare window number would not be enough. macOS can reuse a number, and each call is a new process that remembers nothing.

`read` and `close` refuse with `[WINDOW_CHANGED]` when the window is gone, KakaoTalk was restarted, the window's own title is not the one seen by `open`, or the token belongs to another title. So a successful `close` confirms that the dump before it came from the same window. After a refusal the consumer discards that dump and skips the room for this cycle.

## Scan identity

`scan_id` is a positive integer below 2^53: the microseconds since the Mac started, sleep included. Every later call gets a greater number, also after KakaoTalk or the consumer restarts. `read` and `close` both use one. It has no meaning across a restart of the Mac.

## Open, failure and close

- A refused `open` closes the window only if that same call opened it. It does so only when exactly one window was added, hidden ones and the small ones that KakaoTalk keeps above the others included. If it cannot, because a sheet is in the way for example, it answers `[WINDOW_LEFT_OPEN]`.
- This cannot hold when the helper is killed. The helper's deadline is shorter than the consumer's limit so that this stays rare.
- A later `open` of the room takes over a window that is still open. It promises the same window, but not the same `window_id`.
- **A window that was already open is never closed.** The helper cannot tell a window left by a killed call from one the user opened. For both, `close` checks the window, leaves it alone and answers `closed: false`. At most one window per room stays behind.
- `closed` is `true` only after the window has disappeared, also from the list of hidden windows. If KakaoTalk only hides a window that is closed, `close` answers `[WINDOW_LEFT_OPEN]`. That has not been tried yet.
- If an ordinary window was added and another one has the focus, `open` refuses. The small windows above the others do not count here, only when a window is closed.
- If the Return adds no ordinary window and another room's window that was already open gets the focus, `open` takes it for the room's window. It cannot tell the two apart.

## Read

`read` checks before and after the capture that KakaoTalk is in front, the window is the one in the token, that window has the focus and no dialog covers it. `close` makes the same checks before it acts. If KakaoTalk is not in front, another of its windows has the focus or the focus cannot be read, the answer is `[NOT_FRONTMOST]`.

`read` waits up to 4 seconds for the rows to be drawn. It does not start another capture after that. `fetched_at` is the time when the capture ended, in UTC with milliseconds. The helper prints the line right after it, because the consumer checks its age. It treats a dump that is more than 5 seconds old like `ready: false`, and ends the cycle if the time is in the future.

`dump` is a string that holds a JSON document, so its bytes can be stored and checked unchanged. The document has exactly these fields:

| Field | Type |
| --- | --- |
| `chat`, `window_id`, `scan_id` | the same values as the request and the envelope |
| `fetched_at` | string |
| `ready` | boolean |
| `first_minute_complete` | `true`, `false` or `null` |
| `transcript` | frame of the message area: `x`, `y`, `w`, `h` |
| `rows` | list of `index`, `frame` and `items` |

An item has `role`, `frame` and any of `value`, `title`, `description`, `help` and `file_field`. Text and roles are passed on as KakaoTalk exposes them. Only the containers `AXRow` and `AXCell` are left out, and their contents are listed. What is inside a button, a link or an image is not listed. The consumer decides about a role it does not know.

KakaoTalk can list an element before it is drawn. In that case:

- `role` is an empty string when it is not known. It is never left out.
- `frame` of a row or an item is left out when it is not known. It is never `null`.
- `items` is an empty list when the contents of a row have not appeared, for any row.
- `ready` is `false`. The consumer treats a dump with such a row or item like `ready: false`, whatever `ready` says. A frame without a width or a height counts as not known.

`transcript` is always there. If the message area cannot be read, the answer is `[WINDOW_NOT_READY]`.

With `ready: true`, only the last row can have no items, and its frame is then the frame of `transcript`. The consumer also needs at least two rows, consecutive `index` values and at least one message with text. It treats any other dump like `ready: false`.

**Quality fields are not sent.** `ready_wait_ms`, `polls`, `framed_rows`, `populated_rows`, `dead_items`, `viewport_rows`, `viewport_readable` and `rows_sha256` stay inside the helper. It sets `ready` to `true` only when the rows in view have frames and text, none of their elements disappeared during the read, and the message area could be read. The consumer must not use a dump with `ready: false`. It may close the room, open it again and read once more.

## What a read can establish

The helper sees roles, text and frames. In every capture so far, KakaoTalk marks neither the filename nor the start of a message run. The current relay finds the filename in `src/native.rs` by its extension and by the order of the labels. That is a guess, so the helper does not send its result as evidence.

| Question | v1 answer | Consumer |
| --- | --- | --- |
| Which label is the filename, the sender or the metadata? | `file_field` is left out | Must not treat any label as the filename. It refuses the read |
| Is the whole first minute in view? | `first_minute_complete` is `null` | Keeps a gap when the room has earlier messages |
| Who sent a message whose run began above the view? | The sender label is missing from the row | Stores the sender as unknown, and keeps a gap when the room has earlier messages |

`null` or a missing field always means "not known". Consecutive row indices do not show that the first of several identical messages is in view, and a complete first minute does not show that the sender's label is.

**This has a cost for the consumer.** Its current rules in `crates/achan-relay-kakao/src/dump.rs`, read but not run for this agreement, have these effects:

- Every read of a room with earlier messages records a gap.
- One row with a Save button (`AXButton` with the text `Save`, `Save As`, `저장` or `다른 이름으로 저장`) makes the whole read unusable, unless a label has `file_field`.
- So does one row without a message text, such as a photo or a date line.
- So does a message run without a time label. KakaoTalk can show the time only at the last message of a run.
- So do more than 100 messages in one read, or more than 64 items in one row. The helper does not check these two limits.

These rules are safe but strict. The consumer can look for overlap with messages it has already stored, or skip only the affected row. The helper has no better evidence to send.

`file_field` with `filename`, `sender` or `metadata`, and `true` or `false` for `first_minute_complete`, are reserved. A helper may send them only after captures from a real app show a reliable signal. That does not need a new protocol name.

## Errors

| Tag | Actions | Scope |
| --- | --- | --- |
| `[AMBIGUOUS]`, `[NOT_FOUND]`, `[REFUSED]` | `open` | Room. Final for this cycle |
| `[WINDOW_CHANGED]` | `read`, `close` | Room. Skip it for this cycle |
| `[DUMP_TOO_LARGE]` | `read` | Room. Close it and skip it for this cycle |
| `[NOT_FRONTMOST]` | `chats`, `open`, `read`, `close` | Environment. The consumer may start again with `check` once per cycle, but only if this helper left no room open |
| `[ACCESSIBILITY_DENIED]` | all but `check` and `status` | Environment |
| `[APP_NOT_RUNNING]`, `[APP_NOT_READY]`, `[WINDOW_NOT_READY]`, `[LIST_UNREADABLE]` | `chats`, `open`, `read`, `close` | Environment |
| `[WINDOW_LEFT_OPEN]` | `open`, `close` | Environment |
| `[TIMEOUT]`, `[USAGE]` and any other tag | all | Environment |

After `[NOT_FRONTMOST]` from `read`, the consumer closes the room first. If that `close` is refused with any tag, or a `close` itself answers `[NOT_FRONTMOST]`, the window may still be open and the cycle ends without a restart. An answer with `closed: false` allows the restart: the window was already open before `open`, was just confirmed and stays.

A room failure skips that room. An environment failure ends the cycle. An answer that breaks the framing, names another window or has a `scan_id` that is out of range or not greater than the previous one also ends it. `[REFUSED]` from `open` means that the one matching row could not be opened safely, for example because the window that appeared could not be tied to the selection.

## Pin and signature

The consumer keeps the pin in its own configuration: the path, the helper version, the SHA-256 of the executable and a code-signing requirement with the identifier and Team ID. It checks the file itself before the cycle and does not rely on what `check` says. This repository builds, signs and releases the helper. A release would have to publish those values. No such release exists.

## Differences from the draft

These points need a change in agent-channels, whose draft is `achan-kakao-helper/v0-draft`:

1. The protocol name is `agent-kakao-reader/v1`.
2. `check` has no `automation`.
3. `locked` and `protected_dialog` can be `null`.
4. `window_id` is a string, in the envelope and in the dump.
5. `read` and `close` also take `--title=`.
6. `close` returns `closed`, which is `false` for a window that this helper did not open. Such an answer still confirms the window.
7. A later `open` can return another `window_id` for the same window.
8. `[WINDOW_CHANGED]` and `[DUMP_TOO_LARGE]` skip the room. In the draft these two end the cycle.
9. A dump that is from the future, or whose title, `window_id` or `scan_id` differs from the request or the envelope, ends the cycle. In the draft it fails only that room, and the next room is read.
10. An unknown or missing field inside the dump ends the cycle. In the draft the room is read again, but a missing `first_minute_complete` is accepted there as not known. A row or an item that is not drawn yet is not such a case and still leads to a new read.
11. `chats` has its own line limit.
