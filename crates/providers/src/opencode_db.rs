//! opencode's SQLite history (`~/.local/share/opencode/opencode.db`).
//!
//! On a long-lived machine this is the single largest reclaimable item. It
//! is **event-sourced**: `event` holds the actual conversation log, while
//! `session` / `message` / `part` are projections over it. A cleanup that
//! deletes only `session` rows therefore frees almost nothing and leaves the
//! event log behind forever.
//!
//! ## The scope this provider owns
//!
//! - Age-scoped deletion: every child row belonging to a session older than
//!   the configured retention window, including `event` and
//!   `event_sequence`.
//! - Optional orphan sweep: event/message/part rows whose session row no
//!   longer exists. These are not listed by opencode and cannot be resumed;
//!   on a long-lived machine they are usually the bulk of the file.
//! - Optional explicit "delete all", regardless of age.
//!
//! ## Safety
//!
//! | Risk | Mitigation |
//! |---|---|
//! | Corrupting a live database | file-handle gate + `BEGIN EXCLUSIVE`; refused while opencode holds the file |
//! | Irreversible history loss | `Dangerous` safety, explicit consequence string, opt-in AI cleanup |
//! | Freeing less than advertised | `reclaimable_bytes` is the eligible payload, never the whole file |
//! | A schema change silently leaving rows | schema probe refuses unknown session-scoped tables |
//! | Running on a full disk | free-space preflight before any DELETE; `VACUUM INTO`, not in-place `VACUUM` |
//!
//! I10 applies: this provider never touches any other file in the opencode
//! directory.

use super::ai_guard;
use super::provider::{home_dir, CleanupAction, OwnScanner, Provider};
use devclean_core::{
    OpencodeHistoryPolicy, ProviderContext, Resource, ResourceImpact, SafetyLevel,
};
use rusqlite::Connection;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const CHECKPOINT: &str = "PRAGMA wal_checkpoint(TRUNCATE)";

/// A cheap structural probe: reads the schema catalog, not the whole file.
const INTEGRITY_CHECK: &str = "SELECT COUNT(*) FROM sqlite_master";

/// Tables that hold a `session_id` and are therefore part of the session
/// graph. A new table with that column means opencode's schema changed;
/// refusing is safer than leaving orphans behind.
const KNOWN_SESSION_ID_TABLES: &[&str] = &[
    "session",
    "message",
    "part",
    "todo",
    "session_share",
    "session_message",
    "session_input",
    "session_context_epoch",
];

/// The five tables present in every opencode schema this provider supports.
const CORE_TABLES: &[&str] = &["session", "message", "part", "event", "event_sequence"];

// ---------------------------------------------------------------------------
// Fixed SQL. Every age statement binds `?1` = cutoff (Unix ms) and `?2` = the
// keyset cursor. Orphan statements bind `?1` only in a tautology so the
// executor can bind the same two parameters to every statement; `?2` is the
// cursor. All end in `RETURNING rowid`, which is how the executor advances
// the cursor without a second `SELECT`.
// ---------------------------------------------------------------------------

const AGE_SESSION: &str = "DELETE FROM session WHERE rowid IN (SELECT rowid FROM session WHERE rowid > ?2 AND time_updated < ?1 ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_MESSAGE: &str = "DELETE FROM message WHERE rowid IN (SELECT rowid FROM message WHERE rowid > ?2 AND session_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_PART: &str = "DELETE FROM part WHERE rowid IN (SELECT rowid FROM part WHERE rowid > ?2 AND session_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_EVENT: &str = "DELETE FROM event WHERE rowid IN (SELECT rowid FROM event WHERE rowid > ?2 AND aggregate_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_EVENT_SEQUENCE: &str = "DELETE FROM event_sequence WHERE rowid IN (SELECT rowid FROM event_sequence WHERE rowid > ?2 AND aggregate_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_SESSION_MESSAGE: &str = "DELETE FROM session_message WHERE rowid IN (SELECT rowid FROM session_message WHERE rowid > ?2 AND session_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_SESSION_INPUT: &str = "DELETE FROM session_input WHERE rowid IN (SELECT rowid FROM session_input WHERE rowid > ?2 AND session_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_SESSION_CONTEXT_EPOCH: &str = "DELETE FROM session_context_epoch WHERE rowid IN (SELECT rowid FROM session_context_epoch WHERE rowid > ?2 AND session_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_TODO: &str = "DELETE FROM todo WHERE rowid IN (SELECT rowid FROM todo WHERE rowid > ?2 AND session_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const AGE_SESSION_SHARE: &str = "DELETE FROM session_share WHERE rowid IN (SELECT rowid FROM session_share WHERE rowid > ?2 AND session_id IN (SELECT id FROM session WHERE time_updated < ?1) ORDER BY rowid LIMIT 10000) RETURNING rowid";

const ORPHAN_MESSAGE: &str = "DELETE FROM message WHERE rowid IN (SELECT rowid FROM message WHERE ?1 IS NOT NULL AND rowid > ?2 AND session_id NOT IN (SELECT id FROM session) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_PART: &str = "DELETE FROM part WHERE rowid IN (SELECT rowid FROM part WHERE ?1 IS NOT NULL AND rowid > ?2 AND session_id NOT IN (SELECT id FROM session) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_EVENT: &str = "DELETE FROM event WHERE rowid IN (SELECT rowid FROM event WHERE ?1 IS NOT NULL AND rowid > ?2 AND aggregate_id NOT IN (SELECT id FROM session) AND aggregate_id LIKE 'ses_%' ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_EVENT_SEQUENCE: &str = "DELETE FROM event_sequence WHERE rowid IN (SELECT rowid FROM event_sequence WHERE ?1 IS NOT NULL AND rowid > ?2 AND aggregate_id NOT IN (SELECT id FROM session) AND aggregate_id LIKE 'ses_%' ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_SESSION_MESSAGE: &str = "DELETE FROM session_message WHERE rowid IN (SELECT rowid FROM session_message WHERE ?1 IS NOT NULL AND rowid > ?2 AND session_id NOT IN (SELECT id FROM session) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_SESSION_INPUT: &str = "DELETE FROM session_input WHERE rowid IN (SELECT rowid FROM session_input WHERE ?1 IS NOT NULL AND rowid > ?2 AND session_id NOT IN (SELECT id FROM session) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_SESSION_CONTEXT_EPOCH: &str = "DELETE FROM session_context_epoch WHERE rowid IN (SELECT rowid FROM session_context_epoch WHERE ?1 IS NOT NULL AND rowid > ?2 AND session_id NOT IN (SELECT id FROM session) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_TODO: &str = "DELETE FROM todo WHERE rowid IN (SELECT rowid FROM todo WHERE ?1 IS NOT NULL AND rowid > ?2 AND session_id NOT IN (SELECT id FROM session) ORDER BY rowid LIMIT 10000) RETURNING rowid";
const ORPHAN_SESSION_SHARE: &str = "DELETE FROM session_share WHERE rowid IN (SELECT rowid FROM session_share WHERE ?1 IS NOT NULL AND rowid > ?2 AND session_id NOT IN (SELECT id FROM session) ORDER BY rowid LIMIT 10000) RETURNING rowid";

static AGE_FULL: &[&str] = &[
    AGE_EVENT,
    AGE_EVENT_SEQUENCE,
    AGE_PART,
    AGE_MESSAGE,
    AGE_SESSION_MESSAGE,
    AGE_SESSION_INPUT,
    AGE_SESSION_CONTEXT_EPOCH,
    AGE_TODO,
    AGE_SESSION_SHARE,
    AGE_SESSION,
];

static AGE_CORE: &[&str] = &[
    AGE_EVENT,
    AGE_EVENT_SEQUENCE,
    AGE_PART,
    AGE_MESSAGE,
    AGE_SESSION,
];

static ORPHAN_FULL: &[&str] = &[
    ORPHAN_EVENT,
    ORPHAN_EVENT_SEQUENCE,
    ORPHAN_PART,
    ORPHAN_MESSAGE,
    ORPHAN_SESSION_MESSAGE,
    ORPHAN_SESSION_INPUT,
    ORPHAN_SESSION_CONTEXT_EPOCH,
    ORPHAN_TODO,
    ORPHAN_SESSION_SHARE,
];

static ORPHAN_CORE: &[&str] = &[
    ORPHAN_EVENT,
    ORPHAN_EVENT_SEQUENCE,
    ORPHAN_PART,
    ORPHAN_MESSAGE,
];

/// The eligible work found by a survey. All byte figures are payload lengths
/// (a conservative lower bound on the file shrinkage: indexes and page
/// overhead only add to it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Survey {
    pub total_sessions: u64,
    pub old_sessions: u64,
    pub orphan_aggregates: u64,
    pub orphan_events: u64,
    pub orphan_messages: u64,
    pub orphan_parts: u64,
    pub eligible_bytes: u64,
    pub physical_bytes: u64,
}

impl Survey {
    pub fn has_eligible(&self, policy: &OpencodeHistoryPolicy) -> bool {
        self.old_sessions > 0
            || (policy.sweep_orphans
                && (self.orphan_events > 0 || self.orphan_messages > 0 || self.orphan_parts > 0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    len: u64,
    modified: Option<std::time::SystemTime>,
    policy: OpencodeHistoryPolicy,
}

/// The scan, preview and cleanup each construct a fresh provider instance.
/// They must share the survey: the orphan sweep reads a multi-gigabyte event
/// log, and paying that cost three times per cleanup is unacceptable. The
/// cache is process-global, keyed by path + file metadata + policy.
static SURVEY_CACHE: Mutex<Option<(PathBuf, CacheKey, Survey)>> = Mutex::new(None);

/// opencode history provider.
#[derive(Default)]
pub struct OpencodeDbProvider;

pub fn db_path() -> Option<PathBuf> {
    let p = home_dir()?.join(".local/share/opencode/opencode.db");
    p.is_file().then_some(p)
}

/// Cheap structural probe: can the file be opened and its schema read?
pub fn readable(db: &Path) -> bool {
    let Ok(conn) = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    conn.query_row(INTEGRITY_CHECK, [], |r| r.get::<_, i64>(0))
        .is_ok()
}

/// Schema capability: which fixed statement set to use, or why the schema is
/// not safe to touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaKind {
    Core,
    Full,
}

fn schema_kind(db: &Path) -> Result<SchemaKind, String> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("could not open the database schema: {e}"))?;

    let probe = || -> rusqlite::Result<Vec<(String, HashSet<String>)>> {
        let mut tables = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                tables.push(row.get::<_, String>(0)?);
            }
        }
        let mut out = Vec::new();
        for table in tables {
            let mut columns = HashSet::new();
            let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
            let mut rows = stmt.query([&table])?;
            while let Some(row) = rows.next()? {
                columns.insert(row.get::<_, String>(0)?);
            }
            out.push((table, columns));
        }
        Ok(out)
    };
    let table_columns = probe().map_err(|e| e.to_string())?;
    let tables: HashSet<&str> = table_columns.iter().map(|(t, _)| t.as_str()).collect();

    for required in CORE_TABLES {
        if !tables.contains(*required) {
            return Err(format!(
                "opencode's schema is missing `{required}`; DevClean will not \
                 guess what to delete. Nothing was changed."
            ));
        }
    }
    // The fixed statements depend on these columns. Refuse a schema we do
    // not understand rather than trying a DELETE that fails halfway.
    for (table, column) in [
        ("session", "time_updated"),
        ("message", "session_id"),
        ("part", "session_id"),
        ("event", "aggregate_id"),
        ("event", "data"),
        ("event_sequence", "aggregate_id"),
    ] {
        let has = table_columns
            .iter()
            .find(|(t, _)| t == table)
            .is_some_and(|(_, cols)| cols.contains(column));
        if !has {
            return Err(format!(
                "opencode's schema no longer has `{table}.{column}`; DevClean \
                 will not guess what to delete. Nothing was changed."
            ));
        }
    }
    // Any table that carries a session_id and is not in the known graph is a
    // schema change we do not understand.
    for (table, columns) in &table_columns {
        if columns.contains("session_id") && !KNOWN_SESSION_ID_TABLES.contains(&table.as_str()) {
            return Err(format!(
                "opencode added a session table DevClean does not know (`{table}`). \
                 Update DevClean before cleaning; nothing was changed."
            ));
        }
    }
    let full = tables.contains("session_message")
        && tables.contains("session_input")
        && tables.contains("session_context_epoch")
        && tables.contains("todo")
        && tables.contains("session_share");
    Ok(if full {
        SchemaKind::Full
    } else {
        SchemaKind::Core
    })
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn u64_of(v: i64) -> u64 {
    v.max(0) as u64
}

/// Cheap existence check used by [`Provider::revalidate`] immediately before
/// a destructive action. Deliberately does not read payload bytes.
fn has_eligible_rows(db: &Path, policy: &OpencodeHistoryPolicy) -> Result<bool, String> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("could not re-read the database: {e}"))?;
    let cutoff = policy.cutoff_millis(now_millis());
    let old: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session WHERE time_updated < ?1)",
            [cutoff],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if old != 0 {
        return Ok(true);
    }
    if !policy.sweep_orphans {
        return Ok(false);
    }
    // The first orphan is usually found quickly; `LIMIT 1` keeps this from
    // turning into another full-log scan.
    let orphan: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE aggregate_id NOT IN (SELECT id FROM session) AND aggregate_id LIKE 'ses_%' LIMIT 1)",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(orphan != 0)
}

fn open_read(db: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("could not read the database: {e}"))
}

fn count_sessions(
    db: &Path,
    policy: &OpencodeHistoryPolicy,
) -> Result<(u64, u64, u64, u64, u64, u64), String> {
    let conn = open_read(db)?;
    let cutoff = policy.cutoff_millis(now_millis());
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM session", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let old: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session WHERE time_updated < ?1",
            [cutoff],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let (aggregates, events, messages, parts) = if policy.sweep_orphans {
        (
            conn.query_row(
                "SELECT COUNT(DISTINCT aggregate_id) FROM event WHERE aggregate_id NOT IN (SELECT id FROM session) AND aggregate_id LIKE 'ses_%'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| e.to_string())?,
            conn.query_row(
                "SELECT COUNT(*) FROM event WHERE aggregate_id NOT IN (SELECT id FROM session) AND aggregate_id LIKE 'ses_%'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?,
            conn.query_row(
                "SELECT COUNT(*) FROM message WHERE session_id NOT IN (SELECT id FROM session)",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?,
            conn.query_row(
                "SELECT COUNT(*) FROM part WHERE session_id NOT IN (SELECT id FROM session)",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?,
        )
    } else {
        (0, 0, 0, 0)
    };
    Ok((
        u64_of(total),
        u64_of(old),
        u64_of(aggregates),
        u64_of(events),
        u64_of(messages),
        u64_of(parts),
    ))
}

fn event_bytes(db: &Path, policy: &OpencodeHistoryPolicy) -> Result<(u64, u64), String> {
    let conn = open_read(db)?;
    let cutoff = policy.cutoff_millis(now_millis());
    if policy.sweep_orphans {
        let (old, orphan) = conn
            .query_row(
                "SELECT
                   COALESCE(SUM(CASE WHEN s.id IS NOT NULL AND s.time_updated < ?1 THEN LENGTH(e.data) ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.id IS NULL THEN LENGTH(e.data) ELSE 0 END), 0)
                 FROM event e LEFT JOIN session s ON s.id = e.aggregate_id
                 WHERE e.aggregate_id LIKE 'ses_%'",
                [cutoff],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .map_err(|e| e.to_string())?;
        Ok((u64_of(old), u64_of(orphan)))
    } else {
        let old = conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(data)), 0) FROM event WHERE aggregate_id IN (SELECT id FROM session WHERE time_updated < ?1)",
                [cutoff],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| e.to_string())?;
        Ok((u64_of(old), 0))
    }
}

fn message_bytes(db: &Path, policy: &OpencodeHistoryPolicy) -> Result<(u64, u64), String> {
    let conn = open_read(db)?;
    let cutoff = policy.cutoff_millis(now_millis());
    if policy.sweep_orphans {
        let (old, orphan) = conn
            .query_row(
                "SELECT
                   COALESCE(SUM(CASE WHEN s.id IS NOT NULL AND s.time_updated < ?1 THEN LENGTH(m.data) ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.id IS NULL THEN LENGTH(m.data) ELSE 0 END), 0)
                 FROM message m LEFT JOIN session s ON s.id = m.session_id",
                [cutoff],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .map_err(|e| e.to_string())?;
        Ok((u64_of(old), u64_of(orphan)))
    } else {
        let old = conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(data)), 0) FROM message WHERE session_id IN (SELECT id FROM session WHERE time_updated < ?1)",
                [cutoff],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| e.to_string())?;
        Ok((u64_of(old), 0))
    }
}

fn part_bytes(db: &Path, policy: &OpencodeHistoryPolicy) -> Result<(u64, u64), String> {
    let conn = open_read(db)?;
    let cutoff = policy.cutoff_millis(now_millis());
    if policy.sweep_orphans {
        let (old, orphan) = conn
            .query_row(
                "SELECT
                   COALESCE(SUM(CASE WHEN s.id IS NOT NULL AND s.time_updated < ?1 THEN LENGTH(p.data) ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN s.id IS NULL THEN LENGTH(p.data) ELSE 0 END), 0)
                 FROM part p LEFT JOIN session s ON s.id = p.session_id",
                [cutoff],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .map_err(|e| e.to_string())?;
        Ok((u64_of(old), u64_of(orphan)))
    } else {
        let old = conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(data)), 0) FROM part WHERE session_id IN (SELECT id FROM session WHERE time_updated < ?1)",
                [cutoff],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| e.to_string())?;
        Ok((u64_of(old), 0))
    }
}

fn joined<T>(r: std::thread::Result<Result<T, String>>) -> Result<T, String> {
    r.map_err(|_| "a database probe thread panicked".to_string())?
}

/// `(page_count, freelist_count, page_size)`. Used to estimate the size of a
/// database that has already had rows deleted but whose file was not yet
/// compacted (a retry after a failed `VACUUM INTO`).
fn page_stats(db: &Path) -> Result<(u64, u64, u64), String> {
    let conn = open_read(db)?;
    let pages: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let free: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok((u64_of(pages), u64_of(free), u64_of(size)))
}

fn survey(db: &Path, policy: &OpencodeHistoryPolicy) -> Result<Survey, String> {
    let physical_bytes = std::fs::metadata(db).map(|m| m.len()).unwrap_or(0);

    // The three payload queries are independent reads in WAL mode. Running
    // them together keeps a 29 GB survey under the preview deadline; the
    // event log dominates (≈90s), while message/part finish alongside it.
    let (counts, events, messages, parts) = std::thread::scope(|scope| {
        let counts = scope.spawn(|| count_sessions(db, policy));
        let events = scope.spawn(|| event_bytes(db, policy));
        let messages = scope.spawn(|| message_bytes(db, policy));
        let parts = scope.spawn(|| part_bytes(db, policy));
        (counts.join(), events.join(), messages.join(), parts.join())
    });

    let (
        total_sessions,
        old_sessions,
        orphan_aggregates,
        orphan_events,
        orphan_messages,
        orphan_parts,
    ) = joined(counts)?;
    let (old_event_bytes, orphan_event_bytes) = joined(events)?;
    let (old_message_bytes, orphan_message_bytes) = joined(messages)?;
    let (old_part_bytes, orphan_part_bytes) = joined(parts)?;

    let eligible_bytes = old_event_bytes
        + old_message_bytes
        + old_part_bytes
        + orphan_event_bytes
        + orphan_message_bytes
        + orphan_part_bytes;

    Ok(Survey {
        total_sessions,
        old_sessions,
        orphan_aggregates,
        orphan_events,
        orphan_messages,
        orphan_parts,
        eligible_bytes,
        physical_bytes,
    })
}

fn impact_for(survey: &Survey, policy: &OpencodeHistoryPolicy) -> ResourceImpact {
    let old = if policy.delete_all {
        format!("ALL {} sessions (retention ignored)", survey.total_sessions)
    } else {
        format!(
            "{} of {} sessions older than {} days",
            survey.old_sessions, survey.total_sessions, policy.retention_days
        )
    };
    let orphans = if policy.sweep_orphans {
        format!(
            " and {} orphaned session logs (sessions opencode has already removed)",
            survey.orphan_aggregates
        )
    } else {
        String::new()
    };
    let newer = survey.total_sessions.saturating_sub(survey.old_sessions);
    let keep = if policy.delete_all {
        "No session is kept.".to_string()
    } else if newer == 1 {
        "1 newer session stays.".to_string()
    } else {
        format!("{newer} newer sessions stay.")
    };
    ResourceImpact {
        consequence: format!("Deletes {old}{orphans}. {keep}"),
        cost: Some(format!(
            "The {} GB database is rebuilt after the delete; this can take minutes and needs free space",
            survey.physical_bytes / 1_000_000_000
        )),
        command: None,
    }
}

impl OpencodeDbProvider {
    fn cached_survey(&self, db: &Path, policy: &OpencodeHistoryPolicy) -> Option<Survey> {
        let meta = std::fs::metadata(db).ok()?;
        let key = CacheKey {
            len: meta.len(),
            modified: meta.modified().ok(),
            policy: *policy,
        };
        if let Ok(guard) = SURVEY_CACHE.lock() {
            if let Some((cached_path, cached_key, survey)) = guard.as_ref() {
                if cached_path == db && *cached_key == key {
                    return Some(*survey);
                }
            }
        }
        let survey = survey(db, policy).ok()?;
        if let Ok(mut guard) = SURVEY_CACHE.lock() {
            *guard = Some((db.to_path_buf(), key, survey));
        }
        Some(survey)
    }
}

impl Provider for OpencodeDbProvider {
    fn id(&self) -> &'static str {
        "opencode_db"
    }
    fn name(&self) -> &'static str {
        "opencode history"
    }
    fn default_safety(&self) -> SafetyLevel {
        SafetyLevel::Dangerous
    }

    fn cleanup_action(&self, path: &Path) -> CleanupAction {
        self.cleanup_action_with(path, &ProviderContext::default())
    }

    fn cleanup_action_with(&self, path: &Path, ctx: &ProviderContext) -> CleanupAction {
        let policy = ctx.opencode;
        let kind = schema_kind(path).unwrap_or(SchemaKind::Full);
        let (statements, orphan_statements) = match kind {
            SchemaKind::Full => (AGE_FULL, ORPHAN_FULL),
            SchemaKind::Core => (AGE_CORE, ORPHAN_CORE),
        };
        let estimated_after = self
            .cached_survey(path, &policy)
            .and_then(|s| {
                let (pages, free_pages, page_size) = page_stats(path).ok()?;
                let live = pages.saturating_sub(free_pages).saturating_mul(page_size);
                Some(s.physical_bytes.saturating_sub(s.eligible_bytes).min(live))
            })
            .unwrap_or(0);
        CleanupAction::RunSql {
            db: path.to_path_buf(),
            statements,
            orphan_statements: if policy.sweep_orphans {
                orphan_statements
            } else {
                &[]
            },
            bound_cutoff: policy.cutoff_millis(now_millis()),
            estimated_after,
            checkpoint: CHECKPOINT,
            vacuum: true,
            require_idle: Some("opencode"),
        }
    }

    fn measure(&self, path: &Path) -> Option<u64> {
        std::fs::metadata(path).ok().map(|m| m.len())
    }

    fn reclaimable_bytes_with(&self, path: &Path, ctx: &ProviderContext) -> Option<u64> {
        self.cached_survey(path, &ctx.opencode)
            .map(|s| s.eligible_bytes)
    }

    fn revalidate(&self, path: &Path, ctx: &ProviderContext) -> Result<(), String> {
        // First, prove we understand the schema. Then a cheap existence
        // check: a stale cached resource must not spend minutes deleting
        // nothing.
        schema_kind(path)?;
        let eligible = has_eligible_rows(path, &ctx.opencode)?;
        let (_, free_pages, _) = page_stats(path)?;
        if eligible || free_pages > 0 {
            Ok(())
        } else {
            Err(
                "nothing in this database matches the current opencode retention \
                 settings. The selection was stale; rescan and try again. \
                 Nothing was changed."
                    .to_string(),
            )
        }
    }

    fn manages_retention(&self) -> bool {
        true
    }

    fn scan_budget(&self) -> Option<Duration> {
        // The orphan sweep reads a multi-gigabyte event log once; 60s is not
        // enough on a 29 GB database. The result is cached by file metadata,
        // so this cost is paid once per database state, not on every scan.
        Some(Duration::from_secs(300))
    }

    fn is_user_data(&self) -> bool {
        true
    }

    fn retention_days(&self) -> Option<u32> {
        // The window is a setting (`ProviderContext::opencode`), not a
        // provider constant. `manages_retention` keeps the generic age gate
        // from applying a second, unrelated policy.
        None
    }

    fn extra_allowed_roots(&self) -> Vec<PathBuf> {
        home_dir()
            .map(|h| vec![h.join(".local/share/opencode")])
            .unwrap_or_default()
    }
}

impl OwnScanner for OpencodeDbProvider {
    fn scan(&self, roots: &[PathBuf], cancel: &AtomicBool) -> Vec<Resource> {
        self.scan_with(roots, cancel, &ProviderContext::default())
    }

    fn scan_with(
        &self,
        _roots: &[PathBuf],
        cancel: &AtomicBool,
        ctx: &ProviderContext,
    ) -> Vec<Resource> {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Some(db) = db_path() else {
            return Vec::new();
        };
        // Refuse an unknown schema before spending 90s reading it.
        if schema_kind(&db).is_err() {
            return Vec::new();
        }
        let Some(found) = self.cached_survey(&db, &ctx.opencode) else {
            return Vec::new();
        };
        if !found.has_eligible(&ctx.opencode) || found.physical_bytes == 0 {
            return Vec::new();
        }
        let running = ai_guard::probe_process("opencode").is_running();
        let mut impact = impact_for(&found, &ctx.opencode);
        if running {
            impact.consequence = "opencode is running right now, so this is SKIPPED. Quit opencode and clean it then.".to_string();
        }
        let sessions = if ctx.opencode.delete_all {
            format!("ALL {} sessions (retention ignored)", found.total_sessions)
        } else {
            format!(
                "{} of {} sessions older than {} days",
                found.old_sessions, found.total_sessions, ctx.opencode.retention_days
            )
        };
        let detail = if ctx.opencode.sweep_orphans {
            format!(
                "{sessions} · {} orphaned session logs",
                found.orphan_aggregates
            )
        } else {
            sessions
        };
        vec![Resource {
            id: String::new(),
            provider: self.id().to_string(),
            name: "opencode conversation history".to_string(),
            path: db,
            size_bytes: found.physical_bytes,
            reclaimable_bytes: found.eligible_bytes,
            apparent_bytes: None,
            inode_bytes: Default::default(),
            safety: SafetyLevel::Dangerous,
            detail: Some(detail),
            age_days: None,
            activity: None,
            last_commit_unix: None,
            blocked_reason: None,
            blocked_detail: None,
            impact: Some(impact),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("devclean-ocdb-{tag}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
             CREATE TABLE event (id TEXT PRIMARY KEY, aggregate_id TEXT, seq INTEGER, type TEXT, data TEXT);
             CREATE TABLE event_sequence (aggregate_id TEXT PRIMARY KEY, seq INTEGER, owner_id TEXT);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
             CREATE TABLE session_input (id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
             CREATE TABLE session_context_epoch (session_id TEXT PRIMARY KEY, data TEXT);
             CREATE TABLE todo (session_id TEXT, position INTEGER, content TEXT);
             CREATE TABLE session_share (session_id TEXT PRIMARY KEY, data TEXT);",
        )
        .unwrap();
        let now = now_millis();
        for (i, age_days) in [(0, 400i64), (1, 400), (2, 5), (3, 5)] {
            let sid = format!("ses_{i}");
            let ts = now - age_days * 86_400_000;
            conn.execute(
                "INSERT INTO session VALUES (?1, ?2)",
                rusqlite::params![sid, ts],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES (?1, ?2, ?3)",
                rusqlite::params![format!("m{i}"), sid, "message-data"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO part VALUES (?1, ?2, ?3)",
                rusqlite::params![format!("p{i}"), sid, "part-data"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO event VALUES (?1, ?2, 1, 'test', ?3)",
                rusqlite::params![format!("e{i}"), sid, "event-data"],
            )
            .unwrap();
            conn.execute("INSERT INTO event_sequence VALUES (?1, 1, NULL)", [&sid])
                .unwrap();
        }
        // One orphan aggregate: the session row was removed by opencode.
        conn.execute(
            "INSERT INTO event VALUES ('orphan-e', 'ses_orphan', 1, 'test', ?1)",
            ["orphan-event-data"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO event_sequence VALUES ('ses_orphan', 1, NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('orphan-m', 'ses_orphan', 'orphan-message-data')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part VALUES ('orphan-p', 'ses_orphan', 'orphan-part-data')",
            [],
        )
        .unwrap();
        drop(conn);
        p
    }

    fn policy(sweep: bool) -> OpencodeHistoryPolicy {
        OpencodeHistoryPolicy {
            retention_days: 30,
            delete_all: false,
            sweep_orphans: sweep,
        }
    }

    #[test]
    fn survey_counts_only_sessions_past_the_cutoff_and_finds_the_orphan() {
        let db = fixture("survey");
        let found = survey(&db, &policy(true)).unwrap();
        assert_eq!(found.total_sessions, 4);
        assert_eq!(found.old_sessions, 2);
        assert_eq!(found.orphan_aggregates, 1);
        assert_eq!(found.orphan_events, 1);
        assert!(found.eligible_bytes > 0);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn the_action_covers_the_event_log_and_the_orphan_sweep() {
        let db = fixture("full");
        let provider = OpencodeDbProvider;
        let ctx = ProviderContext {
            opencode: policy(true),
        };
        let CleanupAction::RunSql {
            statements,
            orphan_statements,
            ..
        } = provider.cleanup_action_with(&db, &ctx)
        else {
            panic!("expected RunSql");
        };
        assert!(statements.contains(&AGE_EVENT));
        assert!(statements.contains(&AGE_EVENT_SEQUENCE));
        assert!(statements.contains(&AGE_SESSION));
        assert!(orphan_statements.contains(&ORPHAN_EVENT));
        assert!(orphan_statements.contains(&ORPHAN_EVENT_SEQUENCE));
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn delete_all_matches_every_session() {
        let db = fixture("all");
        let found = survey(
            &db,
            &OpencodeHistoryPolicy {
                delete_all: true,
                ..policy(false)
            },
        )
        .unwrap();
        assert_eq!(found.old_sessions, 4);
        assert!(found.eligible_bytes > 0);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn unknown_session_tables_are_refused() {
        let db = fixture("schema");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE mystery (session_id TEXT, data TEXT);")
            .unwrap();
        drop(conn);
        let err = schema_kind(&db).unwrap_err();
        assert!(err.contains("does not know"), "got: {err}");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn revalidate_refuses_a_stale_selection() {
        let p = std::env::temp_dir().join(format!("devclean-ocdb-stale-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        {
            let conn = Connection::open(&p).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, time_updated INTEGER);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
                 CREATE TABLE part (id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
                 CREATE TABLE event (id TEXT PRIMARY KEY, aggregate_id TEXT, seq INTEGER, type TEXT, data TEXT);
                 CREATE TABLE event_sequence (aggregate_id TEXT PRIMARY KEY, seq INTEGER, owner_id TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_recent', ?1)",
                [now_millis()],
            )
            .unwrap();
        }
        let provider = OpencodeDbProvider;
        let ctx = ProviderContext {
            opencode: OpencodeHistoryPolicy {
                retention_days: 30,
                delete_all: false,
                sweep_orphans: false,
            },
        };
        let err = provider.revalidate(&p, &ctx).unwrap_err();
        assert!(err.contains("nothing"), "got: {err}");
        let _ = std::fs::remove_file(&p);
    }
}
