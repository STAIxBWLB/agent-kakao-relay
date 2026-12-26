# Changelog

## Unreleased

- Rename the executables to `agent-kakao-relay` and `agent-kakao-driver`. New messages use the new driver name. Polling, recovery and repair still read both engine names without changing message IDs or schemas.
- Keep configuration and state in `~/.agent-kakao-relay/`. Stop the previous relay or set a separate `sync_root` before starting. Both versions default to the same outbox with separate locks.
- Use `com.staix.agent-kakao-relay` for the LaunchAgent and local signing identity, and `com.staix.agent-kakao-relay.driver` for the driver. Setup checks for conflicting `akakao` commands before installing. Supply your own config first to avoid starting with all 12 sample rooms enabled.
- Imported the source of the relay and the driver from a private predecessor. The history before this point is not published.
- Add `doctor --config-only` for offline checks. Bind the UI port before preparing the data store and starting the poller.
- Check existing message IDs after a failed state save. Allow only one relay per local state directory to process the outbox at a time and reject requests over 1 MiB.
- Preserve option-like room titles and repeated messages at the read limit. Stop sending while paused and reject renamed outbox copies and stale settings.
- Restrict new and rewritten configuration files to the owner. Explain that manual collection can mark messages as read even while scheduled collection is paused.
- Refuse incomplete repair scans, escape launch paths and limit signing-key access to the imported item.
- Check private values across history, escaped JSON strings, Git addresses and symlink text without exposing matching paths in reports.
- Preserve send refusals across an outbox write failure and reject requests that already contain a result.
- Keep pending requests for inspection when receipts are incomplete or recovery records exceed 8 MiB.
