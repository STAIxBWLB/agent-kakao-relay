# Rehearse a relay migration

The new relay has its own profile. It does not import another installation. **Only one service may ever write to the shared data folder or send from its outbox.** Each profile has its own `send-queue.lock`. These locks cannot exclude the other version.

## Run the disposable check

From a source checkout with the [build prerequisites](../CONTRIBUTING.md#build-and-test), run

```bash
bash tests/driver-isolation.sh migration_
```

The [rehearsal](../tests/e2e_poll/migration.rs) uses a [synthetic snapshot](../tests/fixtures/migration.json), temporary profiles, a fake driver and simulated ownership, jobs and grants. It loads the older formats, checks missing and damaged files, claims two distinct calendar dates, reopens the profile and runs the poller twice. The poller uses its current clock in the configured time zone, which defaults to the Mac time zone. The two dates exercise persisted claims without waiting for real nights.

The first read must leave every older envelope byte-for-byte intact, including a repeated message, a photo and text containing `|`. The second adds one new ID. A failed restart exercises rollback. A separate interruption leaves an uncertain receipt. Replaying the old snapshot twice through the queue must retain both outcomes with zero calls to the fake sender. Conflicting requests remain pending for review. These checks exercise the current build and fake controls only. They cannot verify the old binary, a real service manager, permissions, delivery or a downstream reader.

## Prepare a private copy

To retain the previous calendar during migration, set `timezone: Asia/Seoul` explicitly before the first run. With no override, the relay uses the Mac time zone. Check the local date, schedule and daily markers together before enabling collection. Existing archive IDs are never rewritten.

Rehearse with synthetic data first. Keep any later private inventory, backups and consumer checks outside this repository, issue tracker, shared folders and CI. Get separate approval for each integration change, any deployment or live cutover, and archival. A release decision alone does not authorize moving an account or starting services.

1. Record the previous version, configuration, resolved data folder, private state location, service definition, restart policy and scheduled helper jobs. Keep each job's definition, enabled state, trigger and last completed run. Identify every outbox producer, sync peer and writer.
2. Pause producers and let outstanding work settle with the current owner. Reconcile each operation using the request ID, full request content, private marker and `outbox/done/` result. If any pending request, in-flight send, conflicting ID, uncertain outcome or unfinished collection remains, stop the handoff. Never retry or issue a replacement ID to resolve uncertainty.
3. Switch sending off in both configurations. Disable the previous service's automatic restart, stop it, then disable each previous helper at its scheduler and wait for running jobs to exit. Keep the definitions for rollback. Keep the candidate disabled and stopped. Check both service managers, processes, other hosts and sync peers. Recheck `outbox/pending/` and both `state/send-inflight/` directories. **Stop here if either service or any helper could still write or send.**
4. With both versions stopped, snapshot the private profiles and shared records together. Keep an untouched backup. Record file sizes, checksums, room settings, message IDs and operation IDs privately. For a trial use an isolated copy of the data folder with no live producers or sync. Never point a rehearsal at the live folder.
5. Stage the candidate binaries without starting a service. Inspect the installer's start behavior before using it. Preserve the YAML keys, room order, permissions, schedule or interval, and limits in the candidate profile. Set `sync_root` explicitly to the same data folder for that trial. For an approved cutover it must resolve to the existing data folder. Defaults can vary across installations, and matching defaults can also cause an accidental shared outbox. Keep sending and file saving off during comparison. Keep credentials, locks and service definitions specific to each installation.
6. Copy the stopped state files below into the candidate's private `state/` under their original names. Verify every expected file against the snapshot before the first cycle and compare the parsed room settings and history. If an expected file is missing, altered, unreadable or malformed, keep both versions stopped and recover a verified copy. The normal loaders can fall back to empty state. That fallback is unsafe evidence of a successful transfer.

| File | What is lost if absent |
| --- | --- |
| `last-read.json` | Last successful read date per room in the relay's time zone. Rooms can appear unread. |
| `dedupe.json` | Known IDs, high-water marks and resume points. Previously published messages may be reconsidered. |
| `files.json` | Saved file identities, pending saves and claimed paths. A file may be downloaded again. Resolve pending saves before transfer. |
| `file-receipts.json` when present | Evidence that a manifest entry belongs to a particular file and request. Preserve it with `files.json` so a retry can recognize a replacement. Older versions have no receipt file. |
| `rooms-failing.json` | Failure streaks and escalation history. |
| `daily-claimed-kst-date` and retained `daily-claimed-YYYY-MM-DD` markers | A claimed day can run again if its only claim is lost. Preserve the markers present in the source, including older formats. |

Treat `dedupe.json.corrupt-*` and `files.json.corrupt-*` as private recovery copies. They can contain room titles and pending filenames. Confirmed uninstall removes backups with the relay's generated names. Keep any copies needed for investigation in the private snapshot and restore active state only from verified files.

## Compare two clean nightly cycles

Renew Accessibility permissions for the new identities before enabling the candidate. Grants depend on the signing identity and identifier. Do not assume the old grants transfer. Verify candidate and driver access separately. Recheck exclusive ownership, then start only the candidate. Keep the previous service and its helpers disabled, and retain the backup and old binaries through at least two clean nightly cycles.

For each cycle, compare every configured room, including disabled ones, enabled reads, failure counts, claims, message IDs, attachment links, pending requests and final receipts. Check for a completed cycle and no unexpected additions, replacements or omissions. Confirm that existing consumers can read both engine values. Use the [message identity rules and pipe example](native-reader.md#message-identity) for downstream checks. Preserve old IDs, including old pipe-separated IDs. Check photo counts, repeated identical messages in one minute and new framed IDs separately. Keep sending off until separately authorized.

## Roll back safely

1. On a failed start, missing room, duplicate, unexpected writer or uncertain operation, stop the trial. Disable restart and stop the candidate and its helpers. Keep the previous owner stopped until all writers are accounted for.
2. Retain the candidate's newer private state, messages, media, manifests, operation markers and receipts. Snapshot them before restoring the previous profile. Never replace the current shared folder with an older backup. Reconcile all newer records and daily claims against the saved profiles. A matching pending copy of a completed request is never a new send. Preserve conflicting copies and uncertain outcomes for private review. A failed receipt after interruption can still mean delivery occurred. Keep both versions stopped while the outcome is unknown.
3. Verify the previous private configuration and state against the saved copy. Confirm it can safely resume with the retained data and current claims. The previous version's offline recovery selects only its own engine value and can miss newer envelopes. Do not rewrite engine tags or rely on that recovery to reconstruct mixed history. If compatibility is uncertain, keep both versions stopped.
4. Recheck the empty pending queue and both marker directories. With sending off, restore the previous service as the sole owner. Verify its data folder, permissions and read behavior. Restore only previously enabled helper jobs from their saved definitions, with their original schedules. Check for missed triggers before resuming them so a completed task cannot run twice. Leave the candidate disabled and preserve both snapshots for review.
