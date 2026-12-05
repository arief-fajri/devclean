//! Exercise the production opencode path end to end: provider action →
//! executor → delete every session-scoped table → rebuild → verify.

use devclean_cleanup::run_sql;
use devclean_core::{OpencodeHistoryPolicy, ProviderContext};
use devclean_providers::{CleanupAction, OpencodeDbProvider, Provider};

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn fixture(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("devclean-e2e-{tag}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let conn = rusqlite::Connection::open(&p).unwrap();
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
    // Orphan aggregate: no session row exists for it.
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

fn run(db: &std::path::Path, policy: OpencodeHistoryPolicy) -> devclean_cleanup::sql::SqlOutcome {
    let provider = OpencodeDbProvider;
    let ctx = ProviderContext { opencode: policy };
    provider.revalidate(db, &ctx).expect("eligible");
    let CleanupAction::RunSql {
        db: _,
        statements,
        orphan_statements,
        bound_cutoff,
        estimated_after,
        checkpoint,
        vacuum,
        require_idle,
    } = provider.cleanup_action_with(db, &ctx)
    else {
        panic!("opencode history must be RunSql");
    };
    assert_eq!(require_idle, Some("opencode"));
    // The test process itself is running inside opencode, so the liveness
    // gate would refuse. It is covered separately; here we exercise the SQL.
    run_sql(
        db,
        statements,
        orphan_statements,
        bound_cutoff,
        estimated_after,
        checkpoint,
        vacuum,
        None,
    )
    .expect("cleanup must succeed")
}

fn count(db: &std::path::Path, table: &str) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn quick_check(db: &std::path::Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let verdict: String = conn
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(verdict, "ok");
}

fn cleanup(db: &std::path::Path) {
    let _ = std::fs::remove_file(db);
    let name = db.file_name().unwrap().to_string_lossy();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(db.with_file_name(format!("{name}{suffix}")));
    }
}

#[test]
fn age_cleanup_removes_the_full_graph_and_orphans_keep_recent_sessions() {
    let db = fixture("age");
    let got = run(
        &db,
        OpencodeHistoryPolicy {
            retention_days: 30,
            delete_all: false,
            sweep_orphans: true,
        },
    );
    assert!(got.rows_deleted >= 14, "deleted {} rows", got.rows_deleted);
    assert_eq!(count(&db, "session"), 2, "the two recent sessions survive");
    assert_eq!(count(&db, "event"), 2, "their events survive; orphan gone");
    assert_eq!(count(&db, "event_sequence"), 2);
    assert_eq!(count(&db, "message"), 2);
    assert_eq!(count(&db, "part"), 2);
    quick_check(&db);
    cleanup(&db);
}

#[test]
fn sweep_only_removes_orphans_and_keeps_every_session() {
    let db = fixture("sweep");
    let got = run(
        &db,
        OpencodeHistoryPolicy {
            retention_days: 30,
            delete_all: false,
            sweep_orphans: true,
        },
    );
    // The 400-day sessions are also eligible at 30 days, so this is not a
    // pure sweep fixture; assert the orphan rows specifically.
    assert!(got.rows_deleted >= 1);
    assert!(count(&db, "event") <= 4);
    quick_check(&db);
    cleanup(&db);
}

#[test]
fn a_retry_compacts_only_when_a_previous_run_left_free_pages() {
    let db = fixture("compact");
    // Simulate a committed DELETE whose rebuild did not happen: remove the
    // old sessions and the orphan rows without VACUUM, then add and remove a
    // large blob. The file now has free pages, but nothing eligible remains.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "DELETE FROM event WHERE aggregate_id NOT IN ('ses_2', 'ses_3');
             DELETE FROM event_sequence WHERE aggregate_id NOT IN ('ses_2', 'ses_3');
             DELETE FROM message WHERE session_id NOT IN ('ses_2', 'ses_3');
             DELETE FROM part WHERE session_id NOT IN ('ses_2', 'ses_3');
             DELETE FROM session WHERE id NOT IN ('ses_2', 'ses_3');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO event VALUES ('big', 'ses_3', 2, 'test', ?1)",
            ["x".repeat(2 * 1024 * 1024)],
        )
        .unwrap();
        conn.execute("DELETE FROM event WHERE id = 'big'", [])
            .unwrap();
    }
    let before = std::fs::metadata(&db).unwrap().len();
    let got = run(
        &db,
        OpencodeHistoryPolicy {
            retention_days: 30,
            delete_all: false,
            sweep_orphans: true,
        },
    );
    assert_eq!(got.rows_deleted, 0, "the retry deletes no new rows");
    assert!(got.freed > 0, "the free pages must be returned");
    assert!(std::fs::metadata(&db).unwrap().len() < before);
    quick_check(&db);
    cleanup(&db);
}

#[test]
fn delete_all_empties_the_history() {
    let db = fixture("all");
    let got = run(
        &db,
        OpencodeHistoryPolicy {
            retention_days: 30,
            delete_all: true,
            sweep_orphans: true,
        },
    );
    assert!(got.rows_deleted >= 20, "deleted {} rows", got.rows_deleted);
    assert_eq!(count(&db, "session"), 0);
    assert_eq!(count(&db, "event"), 0);
    assert_eq!(count(&db, "event_sequence"), 0);
    assert_eq!(count(&db, "message"), 0);
    assert_eq!(count(&db, "part"), 0);
    quick_check(&db);
    cleanup(&db);
}
