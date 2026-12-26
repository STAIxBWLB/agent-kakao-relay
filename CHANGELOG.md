# Changelog

## Unreleased

- Imported the source of the relay and the driver from a private predecessor. The history before this point is not published.
- Preserve option-like room titles and repeated messages at the read limit. Stop sending while paused and reject renamed outbox copies and stale settings.
- Refuse incomplete repair scans, escape launch paths and limit signing-key access to the imported item.
- Check private values across history, escaped JSON strings, Git addresses and symlink text without exposing matching paths in reports.
