# Changelog

## Unreleased

- Imported the source of the relay and the driver from a private predecessor. The history before this point is not published.
- Add `doctor --config-only` for offline checks. Bind the UI port before preparing the data store and starting the poller.
- Check existing message IDs after a failed state save. Allow only one relay per local state directory to process the outbox at a time and reject requests over 1 MiB.
- Preserve option-like room titles and repeated messages at the read limit. Stop sending while paused and reject renamed outbox copies and stale settings.
- Restrict new and rewritten configuration files to the owner. Explain that manual collection can mark messages as read even while scheduled collection is paused.
- Refuse incomplete repair scans, escape launch paths and limit signing-key access to the imported item.
- Check private values across history, escaped JSON strings, Git addresses and symlink text without exposing matching paths in reports.
- Preserve send refusals across an outbox write failure and reject requests that already contain a result.
- Keep pending requests for inspection when receipts are incomplete or recovery records exceed 8 MiB.
