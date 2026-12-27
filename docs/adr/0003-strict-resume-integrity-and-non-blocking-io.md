# Strict Resume Integrity, Finalization Safety, and Non-Blocking Disk I/O

Resumed **Downloads** enforce strict integrity: segmented HTTP requests validate full `Content-Range` headers (start, end, total size) and send `If-Range` validators (preferring strong `ETag`, falling back to `Last-Modified` and overlap verification), rejecting unverified responses and restarting safely with user notification instead of silently mixing incompatible file versions. Disk writes (`write_at`) must never execute while holding the shared segment-table mutex, HLS **Media Fragments** must stream with bounded memory and identity verification, **Finalization** must expose explicit per-stage progress with a confirmation guard on pause/exit, and removing an incomplete **Download** must clean up its **Partial File** and temporary fragments.

## Considered Options

- **Permissive resume**: Allows resuming when servers omit or alter validators or return loosely checked `206` responses, risking silent corruption or truncated files on multi-gigabyte downloads.
- **Keeping `write_at` under the segment lock**: Simpler synchronization, but serializes concurrent workers and blocks Tokio runtime threads under slow or high-throughput storage.

## Consequences

- Servers that violate HTTP range semantics fall back cleanly to single-connection transfers rather than corrupting partial data.
- High-concurrency segmented downloads avoid mutex contention during disk I/O, and large files no longer appear frozen during post-download verification or leave orphaned `.sgpart` files on deletion.
