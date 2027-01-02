# Native reader

How the relay turns a KakaoTalk window into messages. This page holds the contracts that must stay stable and the KakaoTalk behaviour they rest on. KakaoTalk documents none of that behaviour: it was observed, and an update can change it.

## Two parts

| Part | Task |
| --- | --- |
| `agent-kakao-driver` (Swift, `helpers/agent-kakao-driver/`) | Operates KakaoTalk through macOS Accessibility and prints what it sees as JSON. It does not decide who wrote a message. |
| `src/native.rs` (Rust) | Holds all rules that find sender, side, time, text and attachments. |

The split keeps the rules testable without KakaoTalk: each rule has invented dumps in `fixtures/native/`. New native messages use `agent-kakao-driver` in the `engine` field. Offline recovery uses the earliest capture from `maru-kakao-driver`, `agent-kakao-driver` or `kakao-export`. The engine is excluded from message IDs. To see the result for one invented dump, run:

```bash
cargo run --example native_extract -- fixtures/native/korean-times.json
```

## Driver contract

This is the contract between the relay and its own driver. It has no version. [reader-protocol.md](https://github.com/STAIxBWLB/agent-kakao-relay/blob/main/docs/reader-protocol.md) is a separate, versioned agreement for other consumers. The source of its helper is in this repository. The helper is not released and has not been tried on a real KakaoTalk.

- Each command prints one JSON object on one line. A failure prints `{"error": "..."}` and exits with a non-zero status.
- A known failure starts with a tag such as `[AMBIGUOUS]` or `[NOT_FRONTMOST]`. The relay does not repeat a refused input. A refusal normally ends the room's turn in that cycle. A `download-photo` refusal with no menu left open skips only that photo.
- A room is addressed by its exact title, compared in Unicode NFC. If two rows have the title, the driver refuses with `[AMBIGUOUS]` unless `--kind direct` or `--kind group` leaves one.
- KakaoTalk can title a room's window differently from its chat-list row. The window of a two-person group can show only one of the names. When the title does not single out the window, `open` returns its number as `window`. The relay passes that number to the room's later commands as `--window N` until the next `open` that succeeds. `close` refuses when more than one window matches the room. The room keeps its chat-list title everywhere else.
- `open` accepts such a window only as the result of its own Return on the one matching row. The window is the single chat window that appears, or else the one that becomes the key window. Its title must be the row's title, or one comma-separated part of it, and must stay the same for one second. Any other result is `[REFUSED]`. That includes a window without a title: KakaoTalk opens an open chat that has no conversation yet as a start screen with no title and no messages.
- Opening a group that has not been opened for a long time can make KakaoTalk rename its chat-list row. `open` then refuses and names the new title when the row and the window show it at once, even if the new title is a part of the old one. When the rename comes later, the next command reports a missing window or row. Configure the room again under its new title.
- An open window whose title is also part of another row's title is not trusted by title alone. `open` then selects the row.
- `send` still requires a window with the exact room title and refuses these rooms with `[REFUSED]`.

A read is `open <title>`, then `read <title> --limit N`, which closes the window afterwards unless `--keep-window` is given. The relay limits `open` to 90 seconds and `read` to 60 seconds.

### Read dump

```json
{
  "chat": "Garden Club",
  "fetched_at": "...",
  "transcript": {"x": 24, "y": 90, "w": 760, "h": 800},
  "rows": [
    {
      "index": 0,
      "frame": {"x": 24, "y": 100, "w": 760, "h": 40},
      "items": [
        {"role": "AXStaticText", "value": "Mina Han", "frame": {"x": 84, "y": 100, "w": 60, "h": 14}},
        {"role": "AXTextArea", "value": "Seeds arrive on Friday.", "frame": {"x": 84, "y": 118, "w": 160, "h": 16}},
        {"role": "AXStaticText", "value": "7:30 PM", "frame": {"x": 260, "y": 118, "w": 44, "h": 12}}
      ]
    }
  ]
}
```

An item has a `role` and, when present, `value`, `title`, `description`, `help` and `frame`. The dump also has fields about its own quality (`ready`, `ready_wait_ms`, `polls`, `framed_rows`, `populated_rows`, `dead_items`, `viewport_rows`, `viewport_readable`) and `rows_sha256`, a hash of the rows that `expand` checks later.

The `chats` command returns the chat list in the same row form, without `chat` and `transcript`. Titles come without the room-kind label that KakaoTalk 26.11 adds. A row whose title cannot be confirmed has no items, so it counts as unnamed.

## Stale dumps

KakaoTalk builds the rows of a room only when it draws them. A read that comes too early sees a table that is partly empty. Such a dump must never be taken as "no new messages".

A dump is **stale** when any of these is true:

- an item has no role
- some rows have a frame and others do not
- a row before the last one has no items
- all of several rows have a frame, but no row before the last holds any text or label
- in every other shape (no frames at all, or at most one row), no frameless row has a text body or a `Save` button

The driver waits up to 4 seconds for a complete table. If the dump is still stale, the relay opens the room again once after 2 seconds. If that fails too, the room counts as failed for this cycle.

## Sender side

The sender name is shown only on the first of several messages in a row, and never for your own messages. So the side of the bubble matters. The first signal that decides wins:

1. An image left of the text is an avatar: other side. An image right of the text: own side.
2. A `Profile` button left of the bubble: other side.
3. The time label is left of the bubble: own side. Right of it: other side.
4. The bubble ends within 40 points of the right edge and starts at least 77 points from the left edge: own side.
5. The middle of the bubble is at 56 percent of the width or less: other side. At 62 percent or more: own side. Between the two: unknown.

A row without text, such as a file or a photo, uses the frame of its file name or its largest photo in place of the text.

The sender is then:

- the name on the row, if there is one
- otherwise, on the other side, the last name seen above, as long as the time does not go backwards and neither a message of yours nor a date separator lies between
- otherwise `(me)`, **only** for a row on the own side
- otherwise `(unknown)`

File capture follows the same sender chain across text and date rows. It excludes the filename even when it has no extension and uses its position to determine the side. The manifest stores an unknown author as `null`. Older drivers without row geometry can carry a name across consecutive files, but an intervening conversation row breaks the chain.

Message extraction keeps the historical interpretation of extensionless names to preserve published IDs. The file parser accepts only a complete expiry label, so a filename can contain an expiry word or a date range.

A wrong `(me)` is worse than `(unknown)`. Never guess the user.

The reader excludes times, dates, unread counts, `Edited`, `수정됨`, file sizes and expiry labels when looking for a sender. A standalone bubble count can be digits alone or `Unread 7`. Neither form names the sender or sets the time. The room list still uses digits alone for counts.

The title of the profile button is known only for the English interface. In the Korean interface such rows are decided by the later signals.

## Time and date

- A time label is `오전 9:05`, `오후 9:05`, `9:05`, `9:05 AM` or `9:05 PM`. KakaoTalk puts a narrow no-break space (U+202F) before `AM` and `PM`. Whitespace is normalised before every comparison.
- A joined label supplies the row's own time. KakaoTalk can put a numeric count on the line above the clock or append `, Unread 7` to the clock. The comma form requires a recognized time, a comma and space, the exact word `Unread`, one space and ASCII digits. The whole trimmed label must match. The native reader and file parser keep the same message ID and file capture key as for the clock alone. Message bodies are unchanged.
- Several messages in one minute share one label, on the last bubble of the run. A bubble without a label takes the next label below it on the same side in its run. If there is none, it takes the last label above.
- The date comes from the tooltip of a label (`2026. 3. 2.` or `3/2/26`) or from a separator row (`2026-3-2`, `2026.3.2`, `2026/3/2`, `3월 2일`). A separator without a year means this year, or last year if the date would lie in the future.
- A message without a readable date gets one from the time of the read, and `sent_at_estimated` is `true`. If a text row has a separator date but cannot borrow a missing clock, the relay checks for a stored copy as described below. An unmatched row still gets the read time and `sent_at_estimated: true`.
- For each room read with text rows still missing a clock, one log line counts those rows and how many have a date. It reports each unnamed label's length, size and whether the reader recognizes it. It omits the room, sender, message text, dates and filenames.

Some rows contain only a centred button. If its value, title and help are blank, the reader checks its accessibility description.

- A complete date such as `Wednesday, September 9, 2026` or `2026년 9월 9일 수요일` starts a new day. The date must exist and the weekday must match. The Korean form has only been tested with synthetic data. These long dates in ordinary text bubbles remain messages.
- An empty button, or a button narrower than its row with an unrecognised description, ends the run without supplying a date. Both kinds of separator clear the previous sender and clock labels.
- A button at least as wide as its row with a nonempty, unrecognised description is a marker. The reader skips it without changing the date, sender, clock labels or pending day boundary.

The relay interprets dates and clock labels in the Mac time zone unless the top-level `timezone` setting names an IANA zone. Set `timezone: Asia/Seoul` to keep the previous calendar. At a daylight saving transition, a missing time moves forward by the size of the gap. A repeated time uses the first occurrence unless transcript order shows that the clock went back.

## Photos and files

- An image is a photo when both sides are at least 48 points long. An image of up to 72 by 72 points left of the text is an avatar. A row with images only counts as a photo message when one of them is larger than 72 points in one direction.
- An image that encloses the text is the background of the bubble, not a photo.
- A row is a file when it has a `Save` button (`Save`, `Save As`, `저장`, `다른 이름으로 저장`) or a size or expiry label.

## Long messages

KakaoTalk shows the first 500 UTF-16 code units of a long message, then `…`, with a button below it. The button has no title and no description. The reader recognises it by its place: directly below the text, at least as wide, 30 to 40 points high. An `…` alone is not enough, because people type it too.

`expand` presses that button, reads the full text from the dialog that opens, checks that it begins with the preview, and closes the dialog. It refuses if the rows changed since the read (`rows_sha256`). If it fails, the relay keeps the preview and sets `text_truncated: true`.

## Notices

A single text in the middle, 15 points high and without sender or time (links are allowed), is a notice, such as someone joining. Notices are not written as messages.

## Message identity

The ID is `sha256:` followed by the lowercase hexadecimal SHA-256 digest of four fields in order: `chat`, `time`, `sender`, `text`. For a renamed room, `chat` keeps its original value. The relay removes zero-width characters from sender and text, trims whitespace, collapses each whitespace run to one space and normalizes to NFC. For a long message, it uses the visible preview even if it later saves the full text.

- `time` is `YYYY-MM-DDTHH:MM` when the date is known, and `HH:MM` when it is estimated.
- The second and later identical messages in the same minute add `#2`, `#3` and so on to `time`.
- A message that holds only photos puts `photo:<count>:` in front of `time`.

If neither sender nor text contains `|`, the input is still the UTF-8 bytes of `chat|time|sender|text`. A pipe in the room name alone does not change this rule.

If sender or text contains `|`, start the input with the single byte `0xff`. For each of the four fields, append its UTF-8 byte length as an unsigned 64-bit big-endian integer, then its UTF-8 bytes. There are no separators or trailing newline. For example, `("Orchard", "2026-09-11T09:25", "A|B", "C")` gives `sha256:984299ecfd61fdda3834b7972e1dd5f51f1c262767637f9f182cf9042b45e752`. Moving the boundary to `"A", "B|C"` gives a different ID.

Collection and offline recovery also check the older pipe-separated ID. Since that ID can represent either message, the stored sender and text must agree after normalization. A marked preview can match the beginning of its saved expansion. Existing files keep their bytes and IDs, including the IDs used to link attachments.

The relay writes the message file before it saves the room's recent IDs. If that save fails or the local state becomes unreadable, a later read can reconstruct the recent IDs from published messages. For a dated message the relay checks its destination. For an estimate the same ID may appear under an earlier date, so it searches the room's date folders. The short hash in the filename narrows the search. Only a matching full ID restores the entry, using the original timestamp without counting a new message.

When a text row has a separator date but no usable clock and its undated ID is absent from the recent IDs, the relay checks that room's folder for the day. A time correction can point to an original in another folder, so it also checks those IDs for the day. The sender must match after normalization and the text must match exactly. A marked preview can match the start of a saved expansion. A stored message needs `sent_at_estimated: false` or an explicit estimate with a time correction. A missing flag is insufficient. If the lookup fails, the room follows the usual storage retry path.

Each stored message covers at most one row per read. A row with a clock has first claim. The relay matches the remaining rows in transcript order, including earlier rows already in the recent IDs or above the filing window. Those rows alone never trigger a lookup. A matching row without a clock reuses the stored ID for file links without recording the undated ID or advancing the mark. The relay checks again on the next read so the same text can be saved on a later day. If the same sender repeats the same text on the same day without a clock while the original is outside the read, the relay can mistake the repeat for the original. Rows without a date keep the usual estimate rules.

Offline imports use this same numbering, even for records with identical seconds. For text longer than 500 UTF-16 code units, the importer takes the first 500 units and appends `…` before normalization. Both the ID and the occurrence number use that preview. Two messages from the same sender in the same minute with identical previews get separate numbers even if their endings differ. The envelope keeps the full text. A cut through a surrogate pair makes the record ambiguous, so the importer skips it.

An estimated message that holds only the preview can also make a record ambiguous, even if the estimate falls in a different minute or lacks `text_truncated`. A record with no sender or time, or with a possible cut in its text, never supplies a new message. After matching exact occurrences, the importer treats an unused same-text message within two minutes as a conflict if the sender or minute differs. It checks other folders for that room title without changing the selected destination.

A [time correction](../README.md#offline-imports-and-time-corrections) identifies the original estimate by full ID. Collection checks its sender and text against the dated occurrence in the corrected minute. A preview with an expand button can match the beginning of a saved expansion only when the match is unique in both directions. Only a unique occurrence can receive a correction, so the next identical message in that minute retains its own ID. The original file and the correction together let a later read recover the dated ID after a failed save of the recent IDs.

A change to the rules for time, sender or text can therefore give an old message a new id, and the relay writes it again. Test such a change over several cycles, with failed writes, estimated times and a full read window.

## Export attachments

A file placeholder uses the native filename as its body. Photo placeholders use the empty body and the native photo count, so one grouped message retains a single occurrence ID. A stored row from the same sender in the same minute makes the photo ambiguous. Applying an import updates the room's attachment list without publishing placeholder messages.

The [existing file pass](../README.md#files) keeps its permission checks and visible range. No extra driver call is made. For files, `MessageIndex::link` compares NFC names and canonical clocks across visible messages, stored file messages and unfiled requests. Only a single filed candidate can receive a link. Live `Save` rows have no calendar date. Already linked requests still compete, so a recurring filename at the same clock time can remain unlinked even on different days.

For a late link, compare absolute UTC minutes before checking uniqueness. A known send minute later than the capture minute rules out the candidate, even when the capture lacks a readable clock. An undated live row can block a late link but cannot receive one. A stored estimate can block any capture with that filename because the read clock does not establish the send clock. Readers count a later link for the same saved path and capture time once. Photo links come only from the existing experimental capture path. The room list changes only after an eligible, complete pass with no pending save and a successful file state write.

A file is `expired` only when its matching row shows a past expiry date. Older attachments beyond the range shown when the room opens are `unavailable`. The relay stops waiting in either case. An unavailable request can still account for a later save, so it continues to block an ambiguous link. Only a confirmed expiry removes an unfiled request from consideration.

## Room list

- The title is the first label of a row that is neither a count nor a date.
- In a group row, the label after the title is the number of members, digits only. In a direct chat it is the date.
- `chat_id` is `chat_` and the first 12 hex digits of the SHA-256 of the title, in NFC, letters and digits only, in lower case. Two rooms with the same title have the same `chat_id`.

## Text export

Automatic text export is experimental and off by default. Try the first export yourself.

**Observed results and limits**

- [Both runs](https://github.com/STAIxBWLB/agent-kakao-relay/issues/110#issuecomment-8278285414) used `v0.4.1-rc.3` on KakaoTalk 26.11.0 in English, once in a self-chat and once in a large group. Each completed export and import, wrote `.completed` and removed its CSV without a retry. No settings window, sheet or `.pending` marker remained.
- Before each run the operator had saved once by hand to the configured folder. The panel showed a different folder before the run. Both CSVs [landed in the intended folder](https://github.com/STAIxBWLB/agent-kakao-relay/issues/113#issuecomment-8278285726), suggesting the driver selected it from the list. The selection was not logged. A first export without that manual save and a folder absent from the list remain untested.
- [Finder came to the front](https://github.com/STAIxBWLB/agent-kakao-relay/issues/115#issuecomment-8278286057) at the end of each run and the settings window closed. Comparing the foreground recording with the relay log suggests Finder came forward first. The driver did not log the background close itself.
- Neither run demonstrated recovery of a genuinely missing message. Both messages imported from the group CSV were duplicates caused by a sender parsing error later corrected in [#119](https://github.com/STAIxBWLB/agent-kakao-relay/pull/119).
- In the group, the CSV appeared about 46 seconds after file listing ended, including the settings steps. The driver allows 60 seconds for the completion sheet alone. A larger room or a busier Mac may exceed that limit.
- Closing the room menu with Escape when `Chatroom Settings` is unavailable has only synthetic coverage. The earlier observation used a separate tool that targeted the room window.

**Driver steps**

The relay runs `export-text TITLE --folder DIR [--window N]` once after a complete read with `--keep-window` and any enabled file pass. It requires `export.enabled`, `chats[].enabled`, `chats[].export_allowed` and `kakao.own_name`. Before any export press, the relay checks these settings and the private folder. It waits at least 168 hours between completed exports of the same room, including across restarts, manual runs and daylight saving changes. The private folder must already belong to the current account, have mode `0700` and use an absolute path with no symlinks after home expansion.

Each press below is one `AXPress`. The only key the export command may send is one Escape to dismiss its own room menu as described below. KakaoTalk must stay in front through the successful `OK` press in step 6. Only step 7 allows another app in front. The driver reads the window again, selects exactly one enabled target and rechecks the element immediately before pressing it. It waits for the result without repeating the press. It refuses an existing settings window, dialog or sheet. It never presses `Restore`, `Chat Storage` or `Manage`. Only the save panel's own folder list permits `AXCancel`. The driver never types a path, browses the sidebar or file list, expands the panel or changes app preferences.

During an ordinary wait, the driver can repeat an incomplete read while focus changes, a sheet disappears or an expected button loads or becomes enabled. During folder selection an incomplete read or loss of focus stops all input. It keeps the original deadline of three seconds per UI step or 60 seconds for the completion sheet. A different window, changed menu button, unexpected sheet, mismatched save-panel filename, or duplicate button stops the export immediately. Losing the foreground also stops the export during steps 1 through 6, including the completion wait, file check and `OK` press. The final read before each press must succeed on its first attempt. An unreadable list of windows cannot confirm closure. A timeout after a press leaves the marker in place.

1. Press `Menu` on the selected room. Only this press may return `-25204`. For either selection or dismissal the same button must have had no menu before the press. Require exactly one direct `AXMenu` child of that same button. Every other `AXMenu` in the window must be a descendant of that menu.
2. Press `Chatroom Settings` only if exactly one direct menu item has that label and it is enabled and has no children. A matching item in a submenu is never selected and does not compete with a direct match. Require exactly one new settings dialog. Wait up to three seconds for that same dialog to gain focus and show both `Chatroom Information` and the exact room title. Other labels can appear first. If the title never appears or is missing on the fresh check, stop without pressing the pane button.
3. Require exactly two unlabelled buttons besides the window close button. Both must be nonempty, in the left half and in the same column. Allow up to 4 pt of overhang at the window edge and up to 4 pt of vertical overlap. Each vertical centre must be strictly above or below the other button's full height. Press the lower button only if enabled. Require `Save Messages as Documents` in the scroll area.
4. Press `Save as a text file` under that heading. Require the attached `save-panel` sheet. Check the `saveAsNameTextField` value against `KakaoTalk_Chat_<title>_YYYY-MM-DD-HH-MM-SS`. For a title containing `/`, the first pane must match the original title. The name field can show the original title or replace every `/` with `:`. The on-disk name and receipt must use `:`. Both the driver and relay reject a path separator in a basename.
5. Compare the `where popup` value with the final component of the configured folder. If they match, leave the list shut. Otherwise follow the folder selection steps below. Take the directory listing only after confirming the folder. Require the proposed CSV to be absent. Before pressing `Save` (`OKButton`), recheck the same sheet, filename, folder name and directory listing with no menu open.
6. Require `100%` and `Successfully exported your chat history.` on the completion sheet. If the sheet reaches `100%` before the success text and a single enabled `OK` appear, keep waiting within the same deadline. Two buttons stop the export immediately. The configured folder must contain exactly one new entry, the expected nonempty regular file, with stable identity, size and modification time for one second. Check both again before pressing the sheet's only button, `OK`. The panel reveals no full path. A missing file can mean another folder with the same name. The driver never searches elsewhere.
7. After this run's `OK` press returns status 0, another app may be in front during the window reads, close press and confirmation. Require the original windows plus the same settings window. Neither the room nor the settings window may have a sheet. KakaoTalk must still report that settings window as focused. Find exactly one enabled direct `AXButton` with subrole `AXCloseButton` and confirm the same button on a fresh read. Press it once without activating the app or sending a key. Within three seconds a complete window list must match the original list. An empty or unreadable list cannot confirm closure. Recheck the file before reporting success.

If the driver cannot confirm that the settings window has focus within three seconds after `OK`, it stops at `close` with `[TIMEOUT]` and the marker stays in place.

**Folder selection at step 5**

- Recheck the popup and press it once. Wait up to three seconds for one direct `AXMenu` under it and for its items to appear. An empty list cannot authorize cancellation. Submenus may occur inside this list. Any menu elsewhere in the window stops the export.
- Count only direct `AXMenuItem` children with an exact `AXTitle` match. Count disabled matches and submenu parents. If exactly one matches and it is enabled and childless, recheck the item and press it once. Allow up to three seconds for both the list to disappear and the configured folder to appear with the same filename. If the list disappears first, keep reading within that same deadline. At the deadline, press `Cancel` only if the list is gone and a fresh read confirms the folder mismatch seen on the final observation.
- With no single eligible item, use `AXCancel` once on the same menu. Wait up to three seconds for a complete read showing the menu gone and the panel unchanged. Only then press `Cancel` and stop. A missing or unusable entry calls for saving once by hand to refresh the list. A repeated name calls for a more distinctive folder name. No list title appears in diagnostics.
- Only status 0 counts for each of these actions. An unexpected status, incomplete read, change of filename or window, loss of focus or foreground, or a wait ending without a verified panel state leaves the marker in place and ends input. The driver never tries a second selection. The collapsed panel requires no expansion. The expanded panel may exceed the bounded read and be refused. The list was observed separately in the expanded panel. Its contents and focus while open in the collapsed panel remain unverified.
- The popup cannot prove a full path. If a different folder has the same name, a private export may remain there. Only the file check in step 6 confirms the intended destination.

The relay allows 96 seconds for the driver. The longest path has ten three-second waits and a 60-second completion wait, leaving six seconds for reads and presses. The private success reply carries `file` (basename), `device`, `inode` and `size`. The relay checks the one new file against that receipt, parses the opened file and runs the offline planner and apply under the collection and store locks. It uses the default stored range and rechecks identity before removing the file. The driver's verified English controls and completion text establish the language only for this file (`english=driver-labels`). The parser still rejects any undated row other than an unnamed English deletion. The offline command's language checks are unchanged.

Before the driver call, the relay writes and syncs the marker in a temporary file, then publishes it as `state/exports/<slug>.pending` without replacing an existing marker. A failed write stops the export before input. A driver that rejects the unknown command `export-text` needs an update and leaves no marker.

A refusal proven to precede the first `AXPress` returns exit code 0 with `pressed: false` and an `error` starting with `[REFUSED]` or `[NOT_FRONTMOST]`. The relay removes this room's marker and runs `export-check` once without activation. If clear, the relay logs the refusal and continues to later rooms. Otherwise it ends the cycle without closing the chat.

Between steps 1 and 2 only, a complete read can establish that this call opened the room menu but it has no eligible settings item. The driver checks for other menus and sheets across the app. Immediately before sending Escape, it must confirm the same menu on the same button, the same window list without sheets, the pinned room still key with its original title and KakaoTalk still in front. An incomplete read, an expired wait or lost focus rules out Escape. The driver sends one key down and up to the process. It never tries a second key or a fallback. Within three seconds a complete read must show the same button without a menu, no other menu or sheet and the same windows and room title.

Only a verified dismissal returns exit code 0 with exactly `{"menu_closed":true}`. The relay removes only that room's marker and runs `export-check` once without activation. If clear, reads and file collection continue but further exports wait until the next collection. Otherwise the cycle stops. No completion time is recorded. Older relays treat the reply as uncertain.

An uncertain press or key always ends the cycle and preserves the marker. The room's completed read stands in all cases. The relay translates exact driver step codes into its own messages. An unknown step gets a general error.

After a successful import the relay records its time in `state/exports/<slug>.completed`, then removes the verified CSV and clears the marker. A failed import retains the CSV and leaves the previous completion time intact. Each marker prevents another export of that room until reviewed. If `state/exports` is a symlink or cannot be listed, status reports a storage error and the relay refuses input until it can check the directory. See [recovery and setup](../README.md#automatic-text-export) to clear a single room safely.

While any marker exists, collection, idle recovery, the send queue and dashboard scan, registration, rename and send test run the same read-only `export-check` before input. This command never launches or activates the app. It checks for settings windows, sheets and menus, including an `AXMenu` under a room button. It reads each `AXTable` role and shown-menu attribute but skips the rows of chat lists and transcripts. App focus, window controls and siblings after each table remain in the check. Without markers these paths skip the check.

When the app is running and that walk reports clear, the standalone command also checks on-screen windows by owner PID, layer and window number only. A KakaoTalk popup on layer 101 blocks input even if its menu sits below a skipped transcript row. Other apps' popups do not count. A readable list with no KakaoTalk windows is clear, as can happen when windows are minimized. An unreadable list or a KakaoTalk entry without a readable layer or number makes the check incomplete. The driver skips this extra check for a stopped app, a background app with an empty AX window list and the checks inside `export-text`.

- `{"clear":true}` allows the ordinary readiness checks to proceed. This includes a confirmed stopped app. A missing focus value is allowed. If a focused element is present it must be readable.
- `{"clear":false}` reports an open control. Close it manually. An incomplete read is reported separately. It includes a changed window list, a failed read, exceeding 12,000 elements or 32 levels, or the relay's 10-second timeout. Both outcomes block input and identify the rooms awaiting review. If the app is running with its main window closed, reopen that window for the next check.
- `{"background_empty":true}` requires an empty window list and a confirmed background app. It permits a passive `probe` and at most one `probe --activate` of the running app if that probe confirms the same condition. Only a ready result and a fresh clear `export-check` allow input. Idle recovery still requires an eligible pending send, current settings and no dispatch hold before activation. It can release the queue before the next collection.

## What the driver may press

File saving during regular collection worked on one Mac with KakaoTalk 26.11.0 in English. In a separate live test, one `download-photo` call [saved one received photo](https://github.com/STAIxBWLB/agent-kakao-relay/issues/130). Sending on that version and the Korean interface remain unverified.

- `rows` reports whether it found an exact `Save` button in `has_save`. The separate `complete` flag is false if the driver could not inspect a required part of the row. Empty labels from a successful read are harmless. An incomplete row, multiple exact `Save` buttons, a missing filename or a missing or ambiguous size leave the pass incomplete. The relay reports the affected row and continues with the other files.
  - For each element below the row, the driver reads `AXRole`, `AXValue`, `AXTitle`, `AXDescription` and `AXChildren` in one request. Only `AXStaticText` and `AXButton` supply labels. For any other readable role, the driver ignores the exact AX error `failure` on value, title or description and continues into the children. Texts and buttons there count in tree order. A nested row still owns its own contents.
  - Other errors, including `cannot complete` and `invalid element`, still make the row incomplete. So do a failed request, a missing role, unreadable or malformed children and exceeding the depth limit. If an unused label and `AXChildren` both fail with `failure`, the diagnostic names `AXChildren`.
  - Only an incomplete row includes an `incomplete` object. Its `reason` records the first failure that still counts. `request_failed` means the whole read failed. `attribute_failed` identifies a failed attribute. The other checks are `missing_role`, `invalid_children` and `depth_limit`. For the row's own `AXChildren` read the corresponding reasons are `row_children_request_failed`, `row_children_attribute_failed` and `row_children_invalid`.
  - The skip line includes the reason and, when available, the AX `role`, `attribute` and `error`. Only known values reach the log. Older drivers can omit the diagnostic. If the driver did not mark the row incomplete but returned one exact `Save` label with `has_save` false or missing, the relay reports `save_flag_mismatch`.
  - `save=yes` means the readable part contained an exact `Save` button. `file_details=yes` means it had both a readable `Size:` or `크기:` label and an expiry label, using the same check as `no_save`. A `no` says nothing about the unread part. These fields contain no filenames, labels or message text. If a refresh changes the diagnostic for the same skip, the relay keeps the first observation.
- `press-save TITLE v2:INDEX [--snapshot-dir DIR] [--accept-nonfriend-warning]` reads `{"name":"sample.pdf","size_label":"4 KB"}` on stdin. `INDEX` is the flattened index from `rows`. The driver requires a complete row with exactly one `Save` button. It compares the name and size in NFC. Both sides use the last label left after removing separators, clocks, unread counts, expiry dates and sizes. A size can appear alone or after `Size:` or `크기:`. The sender may look like a filename or have the same name.
- A missing, unreadable or changed target returns `[SAVE_ROW_CHANGED]` before input. The relay refreshes the listing at most twice per room and checks only outstanding files from the original list. If the same file is still at the same index with the same size, the relay reports it and moves on. Repeated movement can end the pass. A refusal leaves no pending request, receipt or claim. A timeout during the press keeps the request pending and prevents a second press.
- An older driver requires an integer and rejects `v2:INDEX` before accessing KakaoTalk. Update both binaries together. There is no fallback to a numeric index alone.
- After `Save`, if the exact English warning about people who are not on the friends list appears, the driver presses `OK` once, unless `files.accept_nonfriend_warning` is `false`. Every other dialog stays open for the user.
- Photo downloads are experimental and disabled by default. They require `files.enabled` and `files.photos_enabled` globally, plus `enabled`, `files_allowed` and `photos_allowed` on the room. Only an opted-in `read TITLE --keep-window --pin-photos --limit N` returns `photo_sha256` when ready. It hashes the full ordered row JSON, including frames and labels, with sorted keys. The text-only fingerprint used by `expand` cannot distinguish adjacent images. The photo check stays strict. A read receipt that changes an unread label or a new message that changes the snapshot between the read and a later photo causes the relay to skip that photo without pressing Download. Live unread-label behavior has not been observed.
- `download-photo TITLE INDEX PHOTO_SHA256 --limit N` checks the foreground app at the start of every call, including the first photo of a read.
  - Read the system-wide `AXFocusedApplication` first. A readable process ID decides the result on its own. The running KakaoTalk process may proceed. For any other process, require the exact bundle ID `com.apple.finder` to allow activation. A missing bundle ID blocks activation.
  - Only if the focused process ID is unavailable, read KakaoTalk's own `AXFrontmost`. True lets the command proceed. Only an explicit false permits checking the running Finder app with that exact bundle ID. Its `AXFrontmost` must be true to allow activation. Missing apps, failed flag reads and non-Boolean values block activation. The driver never uses the cached foreground app from `NSWorkspace`.
  - If Finder is in front, activate KakaoTalk once and wait up to two seconds without input. A timeout returns `[REFUSED]` with `Failed check: return from Finder.` If another app is in front or neither method identifies the foreground app, refuse without activation using `[REFUSED]` with `Failed check: foreground app.`
  - The driver never raises a window, chooses another room or activates a second time. Losing the foreground later in the command, even to Finder, still blocks input at the next check. The driver requires the original row index, a matching fresh transcript, one focused standard room window and one large standalone image. It checks the row and the focused element for menus and requires no existing KakaoTalk popup. The on-screen check reads only owner PID, layer and window number. It identifies KakaoTalk popups by layer 101.
  - Before `AXShowMenu`, `AXFocusedWindow` must still be the verified room window. Send `AXShowMenu` once to the verified image if it offers that action. Otherwise only its direct parent `AXCell` in the verified row may receive it, and only if the cell offers it. A caption or second photo rules out both targets.
  - Require one new menu under the row or in focus and one new on-screen popup. The same menu found both ways counts once. A focused `AXMenuItem` belongs to the menu under the row if it is a direct child. Otherwise its `AXParent` counts as a separate menu. A second menu makes the choice ambiguous. A failed read leaves the menu state unknown. Both block input.
  - Require a single item titled exactly `Download`. It must be an enabled leaf. Empty titles on separators and headings are allowed. A missing, disabled, non-leaf or duplicate target blocks the press. Immediately before pressing, recheck the room, the menu element and the popup number. The same cell in the same row must still contain the photo. Read the menu's `AXChildren` again. The list must contain the same elements in the same order, with unchanged titles, enabled states and leaf status. A failed read or any change blocks the press. Take the `Download` element from this fresh list for one `AXPress`. Membership in that list proves the item belongs to the menu without comparing its `AXParent`.
  - With the menu open, recheck the room immediately before both Download and Escape. KakaoTalk must be in front with no dialog or sheet. The title must match and `AXMainWindow` must be the same window element verified before the menu opened. `AXFocusedWindow` may return no value or that same window. A different window, a failed read, an unsupported attribute or a value of the wrong type blocks input. The original popup must still be the only KakaoTalk popup on screen.
  - After a short wait, the menu must be absent from the row and focus and the on-screen popup gone. A redraw can remove the image after Download. An incomplete observation during a wait is read again until the deadline. A different menu or popup stops input immediately. If the same popup remains, even after its AX menu disappears, the driver may post one Escape to the KakaoTalk process. A remaining AX menu alone cannot authorize Escape. The driver uses no global key, coordinate click or `AXCancel` here. It verifies both views again after Escape.
  - With closure proven and nothing pressed, `[REFUSED]` distinguishes a readable menu with no `Download` from a menu or item that could not be verified. If no menu appeared, only an explicit unsupported action with both views clear allows a skip after the attempt. An uncertain press or unconfirmed closure returns `[PHOTO_UNKNOWN]` and stops collection. The driver never answers a photo warning.
  - For failures while opening the menu, reading its items, choosing `Download` or checking before the press, the driver appends `Failed check: <name>.` to the existing refusal. An unconfirmed closure also gets this suffix after the existing `[PHOTO_UNKNOWN]` message. If both the operation and cleanup fail, the first failure stays in `Failed check` and `Closure check` names the cleanup failure. Names come from a fixed list and contain no values read from KakaoTalk.
  - On KakaoTalk 26.11.0 in English, a received photo's menu showed one enabled `Download` leaf. The room remained the main window with no focused window. A [live diagnostic run](https://github.com/STAIxBWLB/agent-kakao-relay/issues/125) with pressing disabled found that the item's `AXParent` differed from the menu element under the cell even though the direct items were stable. The driver sent one Escape and confirmed that both the menu and popup disappeared. Focus on a menu item remains unverified.
  - In a later test, `v0.4.1-rc.8` saved one received photo. Finder was in front after the photo arrived and the room window was still open. No second download was attempted. It is unknown whether saving the first photo changes a row. A change to any row in the fingerprint can still cause `Failed check: transcript fingerprint.` Linking a photo to its message, saving several photos in one read and the photo warning for non-friends remain unverified in live use.
- The relay processes one standalone photo at a time after publishing a new envelope within the last `read_limit` messages. It skips captions and albums. If the room had no high-water mark before this batch (including a retry with an empty original mark), the relay skips photos dated outside the read day in the configured time zone. It logs that count without adding to `files_failed`. A missing date can make an older message appear current. With a prior mark, newly filed photos from earlier days are eligible, including yesterday's photos at the 03:00 run. Separate messages in one minute retain separate occurrence IDs.
- The relay starts a photo download only when more than 3 seconds of room time remain or the budget is disabled. Once pressed, the driver has up to 30 seconds to reply and the relay then allows up to 60 seconds for a single new regular file with unchanged identity, size and modification time for 3 seconds. The pre-press folder snapshot identifies new paths, so a photo can retain an older modification time. The experimental timeout is fixed at 60 seconds to bound the wait for a slow download. Live observations in #15 will guide any change. Only one photo per room can run past the budget. A transfer stalled for 3 seconds or more can still look complete. The relay checks the signature, extension and `files.max_mb` before linking the photo. A video, unsupported type or oversize file stays unlinked, counts against the press limit and allows collection to continue. Photos stay in the download folder even when ordinary files use room folders.
- For rooms with photo capture enabled, the relay counts skipped photos once per room and reason. Reasons include unavailable or deferred file capture, an incomplete transcript, a row outside the read window, a pause, the press limit, an insufficient room budget or a previous unresolved action. A skipped photo has a published message and is never downloaded automatically on a later read.
- The private `state/photo-pending.json` records intent before input. Recovery can finish a verified manifest write without pressing again. A pending file or a refusal before Download skips that photo and reports the reason. The file pass and later rooms continue when the driver closed any menu it opened. A failed recheck before the press is safe to skip only after verified menu closure. An uncertain press, warning, unconfirmed closure, absent or unstable file or multiple arrivals stop collection and hold queued sends, scans, room registration, renames and test sends for review, even after a restart. The dashboard and human-readable `status` show the local hold even before a heartbeat. Each new heartbeat in `status/relay.json` includes `kakao.block`. The dashboard and heartbeat both give priority to a pending photo review, then a logged relay block, then a collection state error. It is null when clear and can be absent in older heartbeats. Localized status uses this field. The version 1 `status --health` report ignores it and retains its existing fields, reasons and exit codes. Inspect the chat, any dialog and the download folder before moving an unresolved journal aside. Never retry an uncertain download. No live menu layout or warning behavior is certified by the synthetic tests.
- A window that shows a dialog, or whose last press is uncertain, is never closed by the relay.
- Input goes only to the expected KakaoTalk window. A foreground check normally stops the driver with `[NOT_FRONTMOST]` when another app is in front. At startup, `download-photo` can return from Finder once and uses `[REFUSED]` if it cannot proceed. During text export, the driver can close the verified settings window in the background only after this export's successful `OK` press.
- `send` checks the room and the result. An uncertain result is `[SEND_UNVERIFIED]` and is never repeated.

## Limits

- KakaoTalk loads about 60 rows when a room opens. Older messages are not read.
- Reading can mark the chat as read.
- A layout change in KakaoTalk can break any rule on this page. Fix it with an invented fixture, as described in [CONTRIBUTING.md](../CONTRIBUTING.md).
