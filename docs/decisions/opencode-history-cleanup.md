# ADR: opencode history cleanup deletes the event log (contract v1.3.0)

**Status:** accepted. Changes a destructive scope, so it is recorded here and
in `docs/security.md`.

## Context

`opencode.db` is event-sourced. The `event` table holds the conversation log;
`session`, `message` and `part` are projections. The provider used to run only
`DELETE FROM session`. On a measured 29 GB database that left:

- ~25.9 GB of `event` rows, including an orphaned aggregate for every session
  opencode had already removed (1,251 aggregates in 1.04M rows);
- `message`/`part` rows orphaned because `PRAGMA foreign_keys` was turned off
  based on an outdated schema assumption;
- a VACUUM that cannot delete orphan rows, only compact free pages.

The advertised figure was the whole file, so a cleanup that deleted almost
nothing could still promise 29 GB. When the disk was also tight, the in-place
`VACUUM` needed up to 2× the file (≈58 GB) and failed with
`database or disk is full` — after the DELETE had already committed.

## Decision

1. **Delete the full session graph explicitly** — `event`, `event_sequence`,
   `message`, `part`, `session_message`, `session_input`,
   `session_context_epoch`, `todo`, `session_share`, then `session`. Explicit
   deletes work on both the old no-cascade schema and the current cascade
   schema; the provider refuses an unknown session-scoped table.
2. **Add an opt-in orphan sweep** for event/message/part rows whose session no
   longer exists. These are not listed by opencode and cannot be resumed; they
   are usually the bulk of a long-lived file.
3. **Make retention a setting, not a constant.** Default 30 days; an explicit
   `delete_all` escape hatch; the two are separate so a migrated `0` cannot
   silently become an all-history wipe.
4. **Advertise only the eligible payload.** `reclaimable_bytes` is a
   conservative lower bound (payload, not index overhead). `freed_bytes` stays
   the measured before/after difference.
5. **Rebuild safely.** Preflight free space before any DELETE, delete in
   keyset batches with a checkpoint after each, then `VACUUM INTO` a sibling
   file, `quick_check` it, and atomically replace the original. A committed
   DELETE whose rebuild fails is `partial`, not `failed / 0 B`.
6. **Revalidate a stale resource** immediately before writing, and refuse
   while any other process holds the file (`lsof`/`/proc`; `pgrep` is only a
   hint).

## Consequences

- A 7-day + orphan sweep on the measured database is expected to free
  ~23–26 GB and leave ~2–4 GB (the 40 most recent sessions).
- Deleting event rows is irreversible; the `Dangerous` safety and the
  consequence copy stay mandatory. The optional backup remains a full copy.
- The scan can take ~90–130 s on a multi-gigabyte database when the orphan
  sweep is enabled. The result is cached by file metadata; the normal
  age-only path stays cheap.
- The rebuild needs free space for the surviving copy, not 2× the original.
  The preflight uses the survey's estimated final size and refuses before any
  write when even that does not fit.
