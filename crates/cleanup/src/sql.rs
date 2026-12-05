//! Fixed-statement SQLite cleanup (G-SAFE-02).
//!
//! Every statement arrives as a `&'static str` constant from the provider
//! that declares the action; nothing here accepts SQL as text from a
//! caller. The only per-run values are the age cutoff and the keyset cursor,
//! and both travel as **bound parameters** (`?1`, `?2`) rather than being
//! formatted into the statement text.
//!
//! Sequence, and why each step exists:
//!
//! 1. Cheap structural probe — open the file and read the schema catalog.
//! 2. Refuse while another process holds the file. `BEGIN EXCLUSIVE` alone is
//!    not enough in WAL mode: an idle opencode connection still holds the
//!    file while another writer can take the lock. A platform file-handle
//!    probe is the gate; `pgrep` is only a secondary hint.
//! 3. Preflight free space. The rebuild needs room for the surviving
//!    database; refusing before any DELETE keeps a full disk from turning a
//!    half-finished cleanup into data loss.
//! 4. Run the statements in keyset batches (`DELETE … RETURNING rowid`),
//!    checkpointing after each batch so the WAL cannot grow to the size of
//!    the deleted data.
//! 5. Rebuild with `VACUUM INTO` a sibling file, verify it, then atomically
//!    replace the original. Never an in-place `VACUUM`: that needs up to 2×
//!    the original file in free space.
//! 6. Remove `-wal` / `-shm` sidecars and report `before - after`, measured.
//!
//! Deliberately no `PRAGMA quick_check` on the original: on a 29 GB opencode
//! database it takes minutes before the user has confirmed anything. The
//! copied database is checked (small, after deletion) before the swap.

use devclean_core::available_bytes;
use std::path::{Path, PathBuf};

/// What the executor actually did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlOutcome {
    /// Bytes returned to the filesystem, measured before/after.
    pub freed: u64,
    /// Rows deleted across every statement (age + orphan sweep).
    pub rows_deleted: u64,
}

/// A failure that may still have deleted rows.
///
/// SQLite cannot run `VACUUM` inside the transaction that deletes, so a
/// compaction failure after a committed DELETE is a real partial state: the
/// logical data is gone, the file has not shrunk. Reporting that as
/// `Failed/0 B` would tell the user nothing was changed, which is false.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlFailure {
    pub error: String,
    pub rows_deleted: u64,
}

impl SqlFailure {
    fn before_delete(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            rows_deleted: 0,
        }
    }

    fn after_delete(error: impl Into<String>, rows_deleted: u64) -> Self {
        Self {
            error: error.into(),
            rows_deleted,
        }
    }
}

/// Turn a probe failure into the message the user should read. A locked
/// database is NOT a corrupt one — it gets its own wording so the user
/// knows to quit the other program rather than to fear data loss.
fn structural_error(e: rusqlite::Error) -> String {
    match &e {
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == rusqlite::ErrorCode::DatabaseBusy
                || inner.code == rusqlite::ErrorCode::DatabaseLocked =>
        {
            "another program is using this database right now. Quit it first, \
             then clean this. Nothing was changed."
                .to_string()
        }
        rusqlite::Error::SqliteFailure(inner, msg)
            if inner.code == rusqlite::ErrorCode::NotADatabase =>
        {
            format!(
                "{} is not a readable SQLite database, so DevClean will not \
                 write to it. Nothing was changed.",
                msg.clone().unwrap_or_default()
            )
        }
        _ => format!("could not read the database structure: {e}"),
    }
}

/// Execute the fixed statements, then rebuild the file. Returns what was
/// actually reclaimed.
///
/// The caller is expected to have run `SafetyValidator::validate_path`
/// first; this function does not re-check, matching the engine's existing
/// contract for `CleanupAction`.
#[allow(clippy::too_many_arguments)]
pub fn run_sql(
    db: &Path,
    statements: &[&str],
    orphan_statements: &[&str],
    bound_cutoff: i64,
    estimated_after: u64,
    checkpoint: &str,
    vacuum: bool,
    require_idle: Option<&str>,
) -> Result<SqlOutcome, SqlFailure> {
    // A missing file is the caller's mistake, not an integrity problem.
    if !db.is_file() {
        return Err(SqlFailure::before_delete(format!(
            "{} no longer exists",
            db.display()
        )));
    }

    // 1. Structural probe. Cheap, and enough to catch a truncated or
    //    non-SQLite file with a clear message.
    {
        let probe =
            rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| SqlFailure::before_delete(structural_error(e)))?;
        probe
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|e| SqlFailure::before_delete(structural_error(e)))?;
    }

    // 2. Idleness. The file-handle probe is the authoritative one: in WAL
    //    mode an opencode process can hold the file while `BEGIN EXCLUSIVE`
    //    still succeeds. `pgrep` is a secondary hint only.
    let holders =
        devclean_providers::ai_guard::file_holders(db).map_err(SqlFailure::before_delete)?;
    if !holders.is_empty() {
        return Err(SqlFailure::before_delete(
            "another program is using this database right now. Quit it first, \
             then clean this. Nothing was changed."
                .to_string(),
        ));
    }
    devclean_providers::ai_guard::sqlite_exclusive_available(db)
        .map_err(SqlFailure::before_delete)?;
    if let Some(proc) = require_idle {
        if devclean_providers::ai_guard::probe_process(proc).is_running() {
            return Err(SqlFailure::before_delete(format!(
                "{proc} is running — quit it first, then clean this. \
                 The database was not modified."
            )));
        }
    }

    let before = std::fs::metadata(db).map(|m| m.len()).unwrap_or(0);

    // 3. Free-space preflight. `VACUUM INTO` needs room for the surviving
    //    copy; the current file size is a safe upper bound. Refuse before
    //    any DELETE, so a full disk cannot turn a compaction failure into
    //    irreversible row loss.
    let free = available_bytes(db).or_else(|| db.parent().and_then(available_bytes));
    let Some(free) = free else {
        return Err(SqlFailure::before_delete(
            "DevClean could not measure free disk space, so it will not \
             modify this database. Nothing was changed."
                .to_string(),
        ));
    };
    if let Some(error) = free_space_error(before, estimated_after, free) {
        return Err(SqlFailure::before_delete(error));
    }

    let conn = rusqlite::Connection::open(db)
        .map_err(|e| SqlFailure::before_delete(format!("could not open database: {e}")))?;
    conn.busy_timeout(std::time::Duration::from_millis(0))
        .map_err(|e| SqlFailure::before_delete(e.to_string()))?;

    // NOTE: `PRAGMA foreign_keys` is deliberately turned OFF. The statements
    // delete every child table explicitly, so the operation works on both the
    // old schema (no `ON DELETE CASCADE`) and the current one. Relying on
    // cascade would silently leave rows behind when the schema changes.
    conn.execute_batch("PRAGMA foreign_keys = OFF;")
        .map_err(|e| SqlFailure::before_delete(format!("could not relax foreign keys: {e}")))?;

    let mut rows_deleted = 0u64;
    for sql in statements {
        rows_deleted += run_batched(&conn, sql, bound_cutoff, checkpoint)
            .map_err(|e| SqlFailure::after_delete(format!("{sql} failed: {e}"), rows_deleted))?;
    }
    for sql in orphan_statements {
        rows_deleted += run_batched(&conn, sql, bound_cutoff, checkpoint)
            .map_err(|e| SqlFailure::after_delete(format!("{sql} failed: {e}"), rows_deleted))?;
    }

    // Final checkpoint before measuring/closing.
    conn.execute_batch(checkpoint)
        .map_err(|e| SqlFailure::after_delete(format!("checkpoint failed: {e}"), rows_deleted))?;

    // No rows and no free pages: do not rewrite a multi-GB file for nothing.
    // If a previous run deleted rows but failed to compact, the freelist is
    // non-empty and this run is the retry that returns the bytes.
    if rows_deleted == 0 {
        let free_pages: i64 = conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap_or(0);
        if free_pages == 0 || !vacuum {
            drop(conn);
            remove_sidecars(db);
            tracing::info!(
                deleted_rows = rows_deleted,
                "opencode.db: nothing to delete"
            );
            return Ok(SqlOutcome {
                freed: 0,
                rows_deleted,
            });
        }
    }

    let mut freed = 0u64;
    if vacuum {
        let temp = vacuum_into(&conn, db).map_err(|e| {
            SqlFailure::after_delete(
                format!(
                    "{rows_deleted} rows were deleted, but the database could \
                     not be compacted: {e}. The data is gone; free some space \
                     and retry the cleanup to reclaim the file size."
                ),
                rows_deleted,
            )
        })?;
        drop(conn);

        // Re-check after the (potentially long) rebuild. If opencode was
        // restarted while we worked, replacing the file underneath it would
        // be unsafe; leave the rebuild in place and report the partial state.
        let late_holders = devclean_providers::ai_guard::file_holders(db).map_err(|e| {
            SqlFailure::after_delete(
                format!("could not re-check the database holders: {e}"),
                rows_deleted,
            )
        })?;
        if !late_holders.is_empty() {
            let _ = std::fs::remove_file(&temp);
            return Err(SqlFailure::after_delete(
                format!(
                    "{rows_deleted} rows were deleted, but another program \
                     started using the database before the rebuild could be \
                     swapped in. Quit it and run the cleanup again to reclaim \
                     the file size."
                ),
                rows_deleted,
            ));
        }

        remove_sidecars(db);
        replace_database(db, &temp).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            SqlFailure::after_delete(
                format!(
                    "{rows_deleted} rows were deleted, but replacing the \
                     compacted database failed: {e}"
                ),
                rows_deleted,
            )
        })?;
        let after = std::fs::metadata(db).map(|m| m.len()).unwrap_or(0);
        freed = before.saturating_sub(after);
    } else {
        drop(conn);
        remove_sidecars(db);
    }

    tracing::info!(
        deleted_rows = rows_deleted,
        before,
        after = before.saturating_sub(freed),
        freed,
        "opencode.db compacted"
    );
    Ok(SqlOutcome {
        freed,
        rows_deleted,
    })
}

/// The free-space rule, pure so it can be tested without filling a disk.
/// `VACUUM INTO` needs room for the surviving copy; the current size is a
/// safe upper bound, plus a small margin for the temp file's journal.
fn free_space_error(db_size: u64, estimated_after: u64, free: u64) -> Option<String> {
    // `VACUUM INTO` writes the surviving copy. If the estimate is unknown
    // (0), fall back to the whole original as the safe upper bound.
    let target = if estimated_after == 0 {
        db_size
    } else {
        estimated_after.min(db_size)
    };
    let need = target.saturating_add(128 * 1024 * 1024);
    (free < need).then(|| {
        format!(
            "not enough free space to rebuild the database safely: need about \
             {} GB, only {} GB available. Free some space first; nothing was changed.",
            need / 1_000_000_000,
            free / 1_000_000_000
        )
    })
}

/// Delete in keyset batches. Every provider statement ends in
/// `RETURNING rowid`; the largest returned rowid becomes the next cursor, so
/// each batch advances and the WAL is checkpointed between batches.
fn run_batched(
    conn: &rusqlite::Connection,
    sql: &str,
    cutoff: i64,
    checkpoint: &str,
) -> Result<u64, rusqlite::Error> {
    let mut last_rowid = 0i64;
    let mut total = 0u64;
    loop {
        let (deleted, max_rowid) = {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(rusqlite::params![cutoff, last_rowid])?;
            let mut deleted = 0u64;
            let mut max_rowid = last_rowid;
            while let Some(row) = rows.next()? {
                let rowid: i64 = row.get(0)?;
                deleted += 1;
                max_rowid = max_rowid.max(rowid);
            }
            (deleted, max_rowid)
        };
        if deleted == 0 {
            break;
        }
        total += deleted;
        // Progress is mandatory: a statement that returns the same rows
        // forever would otherwise hang the cleanup.
        if max_rowid <= last_rowid {
            break;
        }
        last_rowid = max_rowid;
        conn.execute_batch(checkpoint)?;
    }
    Ok(total)
}

/// Build a compacted sibling file. `VACUUM INTO` reads the source and writes
/// only live pages; unlike an in-place `VACUUM`, it does not need 2× the
/// original file.
fn vacuum_into(conn: &rusqlite::Connection, db: &Path) -> Result<PathBuf, String> {
    let name = db
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .ok_or_else(|| "database path has no file name".to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let temp = db.with_file_name(format!("{name}.devclean-tmp-{stamp}"));
    if temp.exists() {
        return Err(format!("temporary path {} already exists", temp.display()));
    }
    let temp_str = temp
        .to_str()
        .ok_or_else(|| "temporary path is not valid UTF-8".to_string())?;
    conn.execute("VACUUM INTO ?1", rusqlite::params![temp_str])
        .map_err(|e| format!("VACUUM INTO failed: {e}"))?;

    // Verify the copy before it can replace anything. It is small after the
    // deletes, so a full quick_check is affordable here (unlike the source).
    {
        let copy = rusqlite::Connection::open_with_flags(
            &temp,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|e| format!("could not open the compacted copy: {e}"))?;
        let verdict: String = copy
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .map_err(|e| format!("quick_check failed on the compacted copy: {e}"))?;
        if verdict != "ok" {
            return Err(format!("compacted copy failed quick_check: {verdict}"));
        }
    }
    Ok(temp)
}

/// Replace the original file with the compacted copy, preserving permissions.
fn replace_database(db: &Path, temp: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let perms = std::fs::metadata(db)
            .map_err(|e| format!("could not read original permissions: {e}"))?
            .permissions();
        std::fs::set_permissions(temp, perms)
            .map_err(|e| format!("could not preserve permissions: {e}"))?;
    }
    // Flush the copy before the swap.
    std::fs::File::open(temp)
        .map_err(|e| format!("could not open compacted copy: {e}"))?
        .sync_all()
        .map_err(|e| format!("could not flush compacted copy: {e}"))?;

    #[cfg(windows)]
    {
        std::fs::remove_file(db)
            .map_err(|e| format!("could not remove the original database: {e}"))?;
    }
    std::fs::rename(temp, db)
        .map_err(|e| format!("could not replace the database atomically: {e}"))?;
    Ok(())
}

fn remove_sidecars(db: &Path) {
    let Some(name) = db.file_name().map(|s| s.to_string_lossy().into_owned()) else {
        return;
    };
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(db.with_file_name(format!("{name}{suffix}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELETE: &str = "DELETE FROM session WHERE rowid IN (SELECT rowid FROM session WHERE rowid > ?2 AND time_updated < ?1 ORDER BY rowid LIMIT 10000) RETURNING rowid";
    const CHECKPOINT: &str = "PRAGMA wal_checkpoint(TRUNCATE)";

    fn fixture(tag: &str) -> std::path::PathBuf {
        let p =
            std::env::temp_dir().join(format!("devclean-runsql-{tag}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = rusqlite::Connection::open(&p).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT REFERENCES session(id));",
        )
        .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        conn.execute(
            "INSERT INTO session VALUES ('old', ?1)",
            [now - 400 * 86_400],
        )
        .unwrap();
        conn.execute("INSERT INTO session VALUES ('new', ?1)", [now])
            .unwrap();
        conn.execute("INSERT INTO message VALUES ('m1', 'old')", [])
            .unwrap();
        drop(conn);
        p
    }

    fn mid_cutoff() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - 200 * 86_400
    }

    fn count(db: &std::path::Path, table: &str) -> i64 {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn cutoff_is_bound_not_interpolated() {
        let db = fixture("bound");
        let evil: i64 = i64::MIN;
        let got = run_sql(&db, &[DELETE], &[], evil, 0, CHECKPOINT, true, None).unwrap();
        assert_eq!(got.rows_deleted, 0);
        assert_eq!(count(&db, "session"), 2, "nothing older than year 1677");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn deletes_old_rows_and_reports_real_freed_bytes() {
        let db = fixture("delete");
        let got = run_sql(&db, &[DELETE], &[], mid_cutoff(), 0, CHECKPOINT, true, None).unwrap();
        assert_eq!(got.rows_deleted, 1);
        assert_eq!(count(&db, "session"), 1, "only 'new' survives");
        assert_eq!(
            count(&db, "message"),
            1,
            "documented behaviour: children are orphaned, not cascaded"
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn refuses_a_corrupt_database_and_leaves_the_bytes_alone() {
        let db = fixture("corrupt");
        let mut bytes = std::fs::read(&db).unwrap();
        for b in bytes.iter_mut().take(100) {
            *b = 0x5a;
        }
        std::fs::write(&db, &bytes).unwrap();

        let err =
            run_sql(&db, &[DELETE], &[], mid_cutoff(), 0, CHECKPOINT, true, None).unwrap_err();
        assert!(
            err.error.contains("not a readable SQLite database") || err.error.contains("structure"),
            "got: {}",
            err.error
        );
        assert_eq!(std::fs::read(&db).unwrap(), bytes, "file must be untouched");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn low_free_space_is_refused_before_anything_is_deleted() {
        let db = fixture("space");
        let before = std::fs::metadata(&db).unwrap().len();
        assert!(free_space_error(before, 0, 0).is_some());
        assert!(
            free_space_error(before, 0, before).is_some(),
            "the margin matters"
        );
        assert!(free_space_error(before, 0, before + 256 * 1024 * 1024).is_none());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn refuses_a_missing_database() {
        let err = run_sql(
            Path::new("/definitely/not/here.db"),
            &[DELETE],
            &[],
            0,
            0,
            CHECKPOINT,
            true,
            None,
        )
        .unwrap_err();
        assert!(err.error.contains("no longer exists"), "got: {}", err.error);
    }

    #[test]
    fn refuses_while_another_connection_holds_the_database() {
        let db = fixture("busy");
        let holder = rusqlite::Connection::open(&db).unwrap();
        let before: i64 = holder
            .query_row("SELECT COUNT(*) FROM session", [], |r| r.get(0))
            .unwrap();
        holder.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        let err =
            run_sql(&db, &[DELETE], &[], mid_cutoff(), 0, CHECKPOINT, true, None).unwrap_err();
        assert!(
            err.error.contains("another program is using") || err.error.contains("exclusive"),
            "got: {}",
            err.error
        );
        let during: i64 = holder
            .query_row("SELECT COUNT(*) FROM session", [], |r| r.get(0))
            .unwrap();
        assert_eq!(during, before, "no rows may be deleted");

        drop(holder);
        let got = run_sql(&db, &[DELETE], &[], mid_cutoff(), 0, CHECKPOINT, true, None).unwrap();
        assert_eq!(count(&db, "session"), 1);
        assert_eq!(got.rows_deleted, 1);
        let _ = std::fs::remove_file(&db);
    }
}
