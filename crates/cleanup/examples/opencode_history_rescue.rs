//! One-shot opencode history rescue for a machine whose disk is nearly full.
//!
//! This is the same code path the app uses (provider action → `run_sql`), so
//! it inherits the schema probe, the file-handle idle gate, the free-space
//! preflight, keyset-batched deletes, and `VACUUM INTO` + atomic swap.
//!
//! It is a *developer tool*, not a new app surface: it refuses to write
//! without `--yes`, validates the path with the real `SafetyValidator`, and
//! refuses while any process (opencode included) holds the database.
//!
//! Quit opencode first, then:
//!
//! ```text
//! cargo run -p devclean-cleanup --example opencode_history_rescue -- \
//!   --retention-days 7 --sweep-orphans --yes
//! ```
//!
//! Without `--yes` it only prints what it would do.

use devclean_cleanup::run_sql;
use devclean_core::{OpencodeHistoryPolicy, ProviderContext, SafetyValidator};
use devclean_providers::{CleanupAction, OpencodeDbProvider, Provider};
use std::path::PathBuf;

fn main() {
    let mut db = devclean_core::home_dir()
        .map(|h| h.join(".local/share/opencode/opencode.db"))
        .unwrap_or_default();
    let mut policy = OpencodeHistoryPolicy::default();
    let mut yes = false;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                i += 1;
                db = PathBuf::from(args.get(i).expect("--db needs a path"));
            }
            "--retention-days" => {
                i += 1;
                policy.retention_days = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .expect("--retention-days needs a number");
            }
            "--sweep-orphans" => policy.sweep_orphans = true,
            "--delete-all" => policy.delete_all = true,
            "--yes" => yes = true,
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if !db.is_file() {
        eprintln!("not a file: {}", db.display());
        std::process::exit(2);
    }

    let provider = OpencodeDbProvider;
    let ctx = ProviderContext { opencode: policy };

    // Build the validator the same way the app does: no scan roots, but the
    // provider's own declared root. This is the I2 gate, not a shortcut.
    let validator =
        SafetyValidator::new_with_extra_roots(Vec::new(), provider.extra_allowed_roots());
    if let Err(e) = validator.validate_path(&db) {
        eprintln!("refused by the safety validator: {e}");
        std::process::exit(1);
    }
    if let Err(e) = provider.revalidate(&db, &ctx) {
        eprintln!("nothing to do: {e}");
        std::process::exit(1);
    }

    let estimated = provider.reclaimable_bytes_with(&db, &ctx).unwrap_or(0);
    println!(
        "database: {}\n  physical: {} GB\n  eligible estimate: {} GB\n  policy: {}{}{}",
        db.display(),
        std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0) / 1_000_000_000,
        estimated / 1_000_000_000,
        if policy.delete_all {
            "delete ALL sessions".to_string()
        } else {
            format!("retention {} days", policy.retention_days)
        },
        if policy.sweep_orphans {
            " + orphan sweep"
        } else {
            ""
        },
        if yes {
            ""
        } else {
            "  (dry run; pass --yes to execute)"
        }
    );

    if !yes {
        return;
    }

    let CleanupAction::RunSql {
        db: _,
        statements,
        orphan_statements,
        bound_cutoff,
        estimated_after,
        checkpoint,
        vacuum,
        require_idle,
    } = provider.cleanup_action_with(&db, &ctx)
    else {
        eprintln!("opencode history is not a RunSql action");
        std::process::exit(1);
    };

    match run_sql(
        &db,
        statements,
        orphan_statements,
        bound_cutoff,
        estimated_after,
        checkpoint,
        vacuum,
        require_idle,
    ) {
        Ok(outcome) => {
            println!(
                "done: deleted {} rows, freed {} GB",
                outcome.rows_deleted,
                outcome.freed / 1_000_000_000
            );
            let conn = rusqlite::Connection::open_with_flags(
                &db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .expect("open the rebuilt database");
            let check: String = conn
                .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
                .expect("quick_check");
            println!("quick_check: {check}");
        }
        Err(failure) => {
            eprintln!(
                "failed after deleting {} rows: {}",
                failure.rows_deleted, failure.error
            );
            std::process::exit(1);
        }
    }
}
