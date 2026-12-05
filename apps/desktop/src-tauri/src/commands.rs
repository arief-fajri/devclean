//! Tauri commands — the ONLY bridge between the Svelte UI and the Rust
//! core. This layer is intentionally thin: no filesystem logic lives here
//! beyond wiring crates together. See `docs/reference/tauri-contract.md`.

use crate::disk;
use crate::events::*;
use crate::metrics::MemSample;
use crate::state::AppState;
use devclean_core::{
    format_bytes, CachedScan, CleanupPreview, CleanupResult, CleanupRun, DiskFree, HistoryEntry,
    ProviderInfo, Resource, SafetyValidator, ScanRootCandidate, ScanSummary, Settings, UpdatePhase,
    UpdateStatus, PREVIEW_TIMEOUT, UPDATE_CHECK_TIMEOUT, UPDATE_DOWNLOAD_TIMEOUT,
};
use devclean_providers::{all_providers, Provider};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unique id for one cleanup run. Groups every resource entry written by a
/// single `cleanup` call so the history UI can show runs, not a flat sea of
/// per-resource rows. Dependency-free: millis + monotonic counter.
fn new_run_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    format!(
        "{}-{}",
        millis,
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn providers_map() -> HashMap<String, Arc<dyn Provider>> {
    all_providers()
        .into_iter()
        .map(|s| (s.provider().id().to_string(), s.provider_arc()))
        .collect()
}

/// Wave D4: is a browser whose code-sign clones we report confirmed
/// running? Runs the `pgrep` table on the blocking pool. `false` means
/// "not confirmed" — including a failed probe, which never blocks
/// (G-SAFE-07); the scan-time safety floor is the provider's own concern.
async fn browsers_running_now() -> bool {
    match tokio::task::spawn_blocking(devclean_providers::browsers_running).await {
        Ok(state) => state.is_running(),
        Err(e) => {
            tracing::warn!("browser liveness probe task failed: {e}");
            false
        }
    }
}

/// Scan every provider concurrently. Emits `scan_started` → N×
/// `scan_progress` → `scan_completed`. The returned summary is also cached
/// in state for `preview_cleanup` / `cleanup`.
#[tauri::command]
pub async fn scan_all(app: AppHandle, state: State<'_, AppState>) -> Result<ScanSummary, String> {
    run_scan(&app, &state).await
}

/// Shared scan implementation, callable from the `scan_all` command and
/// from the tray menu (M3) without going through the command layer.
pub async fn run_scan(app: &AppHandle, state: &AppState) -> Result<ScanSummary, String> {
    // G-UPD-03: a scan owns the filesystem, so an update install (which
    // restarts the app) must wait until it finishes.
    let _busy = crate::state::BusyGuard::new(&state.op_running);
    let mem_before = MemSample::capture();
    // Wave D4: probe BEFORE the settings lock — a subprocess under a
    // std Mutex held across an await is how deadlocks are born. The probe
    // itself runs on the blocking pool (G-SCAN-04).
    let browser_running = browsers_running_now().await;
    let (roots, excluded, disabled, policy) = {
        let s = state.settings.lock().unwrap();
        (
            s.scan_roots.clone(),
            s.excluded_paths.clone(),
            s.disabled_providers.clone(),
            devclean_core::PolicyInputs {
                // Per-provider flags are filled in by the scanner; these are
                // the user's settings.
                is_user_data: false,
                required_docker_scope: None,
                retention_days: s.retention_days,
                docker_prune_scope: s.docker_prune_scope,
                allow_privileged_operations: s.allow_privileged_operations,
                ai_cleanup_enabled: s.ai_cleanup_enabled,
                protected: false,
                browser_running,
                provider_manages_retention: false,
                opencode: s.provider_context().opencode,
            },
        )
    };
    app.emit(SCAN_STARTED, ()).map_err(|e| e.to_string())?;

    let app2 = app.clone();
    let progress: devclean_scanner::manager::ProgressFn = Box::new(move |provider, done, total| {
        let _ = app2.emit(
            SCAN_PROGRESS,
            ScanProgressPayload {
                provider: provider.to_string(),
                done,
                total,
            },
        );
    });

    let app3 = app.clone();
    let started: devclean_scanner::manager::StartedFn = Box::new(move |provider| {
        let _ = app3.emit(SCAN_PROVIDER_STARTED, provider);
    });

    let summary = state
        .scan
        .scan_all(
            roots,
            &excluded,
            &disabled,
            policy,
            Some(progress),
            Some(started),
        )
        .await;
    state.store_resources(summary.resources.clone());
    // One free-space probe per scan, never per menu open (G-REL-01): the menu
    // bar reads this instead of measuring while the user is looking at it.
    state.store_disk_free(disk_free());
    // Best-effort instant paint for the next startup (M3 scan cache).
    if let Err(e) = devclean_scanner::save_cached_summary(
        &state.scan_cache_path,
        &state.settings.lock().unwrap().scan_roots,
        &summary,
    ) {
        tracing::warn!("could not save scan cache: {e}");
    }
    app.emit(SCAN_COMPLETED, &summary)
        .map_err(|e| e.to_string())?;
    tracing::info!("{}", MemSample::capture().delta_line(&mem_before, "scan"));
    crate::tray::refresh(app, state);
    notify_if_background(
        app,
        "DevClean scan complete",
        &format!(
            "{} reclaimable across {} projects",
            format_bytes(summary.reclaimable_bytes),
            summary.resources.len()
        ),
    );
    Ok(summary)
}

/// Restrained notifications (never adware): only scan/cleanup completion,
/// and only when the main window is not focused.
fn notify_if_background(app: &AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    let focused = app
        .get_webview_window("main")
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(true);
    if focused {
        return;
    }
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        tracing::warn!("could not show notification: {e}");
    }
}

/// Last scan, instantly, if the cache matches the current scan roots. Carries
/// `saved_at_unix` so the UI can report the scan's real age. The UI paints
/// this and rests; a fresh scan runs on launch only when `scan_automatically`
/// is on (or when the user asks).
#[tauri::command]
pub fn get_cached_scan(state: State<'_, AppState>) -> Result<Option<CachedScan>, String> {
    cached_scan(&state)
}

/// Shared body of [`get_cached_scan`], separable so it can be tested without a
/// Tauri `State` (which only exists inside a running app).
fn cached_scan(state: &AppState) -> Result<Option<CachedScan>, String> {
    let roots = state.settings.lock().unwrap().scan_roots.clone();
    let cached = devclean_scanner::load_cached_scan(&state.scan_cache_path, &roots);
    if let Some(cached) = &cached {
        // Seed the id registry from the cache too. Without this the window can
        // show resources (from the cache) while the backend still knows none of
        // them, and a cleanup started in that window re-measures to an empty
        // preview — "Clean 0 B from 0 resources?". A full scan replaces all of
        // this anyway; this only closes the window between launch and scan.
        state.store_resources(cached.summary.resources.clone());
    }
    Ok(cached)
}

/// Re-scan a single provider and merge the result into the stored state.
///
/// Since v0.6.0 this walks **only** that provider (it used to run a full
/// scan and filter the result, which made a per-card refresh as expensive
/// as a whole sweep). The other providers' resources are kept in state so
/// `preview_cleanup` / `cleanup` keep resolving their ids.
#[tauri::command]
pub async fn scan_provider(
    app: AppHandle,
    state: State<'_, AppState>,
    provider: String,
) -> Result<ScanSummary, String> {
    // Wave D4: a targeted rescan stamps the same verdict a full scan
    // would — the probe rides the same policy path (off-lock, off-thread).
    let browser_running = browsers_running_now().await;
    let (roots, excluded, policy) = {
        let s = state.settings.lock().unwrap();
        (
            s.scan_roots.clone(),
            s.excluded_paths.clone(),
            devclean_core::PolicyInputs {
                is_user_data: false,
                required_docker_scope: None,
                retention_days: s.retention_days,
                docker_prune_scope: s.docker_prune_scope,
                allow_privileged_operations: s.allow_privileged_operations,
                ai_cleanup_enabled: s.ai_cleanup_enabled,
                protected: false,
                browser_running,
                provider_manages_retention: false,
                opencode: s.provider_context().opencode,
            },
        )
    };
    app.emit(SCAN_STARTED, ()).map_err(|e| e.to_string())?;

    let progress_app = app.clone();
    let progress: devclean_scanner::manager::ProgressFn = Box::new(move |provider, done, total| {
        let _ = progress_app.emit(
            SCAN_PROGRESS,
            ScanProgressPayload {
                provider: provider.to_string(),
                done,
                total,
            },
        );
    });
    let started_app = app.clone();
    let started: devclean_scanner::manager::StartedFn = Box::new(move |provider| {
        let _ = started_app.emit(SCAN_PROVIDER_STARTED, provider);
    });

    let one = state
        .scan
        .scan_one(
            &provider,
            roots.clone(),
            &excluded,
            policy,
            Some(progress),
            Some(started),
        )
        .await;

    // Merge into the existing registry instead of replacing it: a targeted
    // scan must not drop the other providers' id→path entries, or a
    // preview/cleanup for them would fail to resolve.
    {
        let mut map = state.resources.lock().unwrap();
        map.retain(|_, r| r.provider != provider);
        for r in &one.resources {
            map.insert(r.id.clone(), r.clone());
        }
    }

    // Keep the on-disk cache honest too, so a restart does not resurrect
    // resources this provider no longer has. Best-effort: the scan itself
    // succeeded regardless.
    if let Err(e) =
        devclean_scanner::merge_cached_provider(&state.scan_cache_path, &roots, &provider, &one)
    {
        tracing::warn!("could not update scan cache after targeted scan: {e}");
    }

    app.emit(SCAN_COMPLETED, &one).map_err(|e| e.to_string())?;
    Ok(one)
}

/// Details for one resource id (drill-down view).
#[tauri::command]
pub fn get_resource_details(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<Resource>, String> {
    Ok(state.resources.lock().unwrap().get(&id).cloned())
}

/// Re-measure the selected ids NOW and return what would be cleaned.
/// The UI must show this in the confirmation dialog (G-UI-01).
/// Async + `spawn_blocking`: re-measuring walks the filesystem and must
/// never freeze the UI before the dialog appears.
#[tauri::command]
pub async fn preview_cleanup(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<CleanupPreview, String> {
    let started = std::time::Instant::now();
    let before = MemSample::capture();
    let requested = ids.len();
    let engine = state.cleanup.clone();
    let resources = state.snapshot_resources();
    let provider_ctx = state.settings.lock().unwrap().provider_context();
    let result = bounded_preview(engine, ids, resources, provider_ctx, PREVIEW_TIMEOUT).await;

    match &result {
        Ok(preview) => tracing::info!(
            "preview_cleanup: {requested} ids -> {} resolved in {:?} · {}",
            preview.items.len(),
            started.elapsed(),
            MemSample::capture().delta_line(&before, "preview")
        ),
        Err(e) => tracing::warn!(
            "preview_cleanup: {requested} ids failed after {:?}: {e}",
            started.elapsed()
        ),
    }
    result
}

/// The re-measure, under a deadline (G-REL-01).
///
/// `preview_cleanup` walks every selected path; without the bound a large
/// selection could leave the dialog waiting forever with nothing to show the
/// user.
async fn bounded_preview(
    engine: devclean_cleanup::CleanupEngine,
    ids: Vec<String>,
    resources: HashMap<String, Resource>,
    provider_ctx: devclean_core::ProviderContext,
    limit: std::time::Duration,
) -> Result<CleanupPreview, String> {
    let work = tokio::task::spawn_blocking(move || {
        engine.preview(&ids, &resources, &providers_map(), &provider_ctx)
    });
    bounded(work, limit).await
}

/// Run `work` under a deadline, turning an overrun into an explanation.
///
/// Split out from [`bounded_preview`] so the deadline itself can be tested
/// with a deliberately slow future — testing it through a real preview would
/// be a race against the machine's speed.
async fn bounded<F, T, E>(work: F, limit: std::time::Duration) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(limit, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(format!("preview failed to complete: {e}")),
        Err(_) => Err(format!(
            "Re-measuring took longer than {}s — try selecting fewer items.",
            limit.as_secs()
        )),
    }
}

/// Execute cleanup behind the safety validator. Emits `cleanup_started` →
/// N×`cleanup_progress` (one per finished item) → `cleanup_completed`.
/// Each resource reports its own status so partial failure is transparent
/// (G-REL-02).
///
/// ## Gates enforced HERE, not in the UI (v0.5.0)
///
/// 1. `preview_token` — when `require_confirmation` is on, the caller must
///    present a token issued by `preview_cleanup` for exactly this id set,
///    still unexpired (G-UI-01). Previously the backend only logged
///    `tracing::debug!` and trusted the frontend to call preview first.
/// 2. `allow_privileged_operations` + `docker_prune_scope` — anything past
///    build-cache pruning is refused unless the user unlocked it (G-SAFE-03).
/// 3. Retention — resources the age policy keeps are refused even if their
///    ids are sent directly (I9).
///
/// Async + `spawn_blocking`: deletion + re-measurement walk the
/// filesystem and previously froze the UI for the whole run (sync
/// commands execute on the Tauri main thread).
#[tauri::command]
pub async fn cleanup(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<String>,
    preview_token: Option<String>,
) -> Result<Vec<CleanupResult>, String> {
    // G-UPD-03: a restart mid-cleanup would interrupt a deletion. The flag is
    // cleared by the guard on every exit path, including a panic.
    let _busy = crate::state::BusyGuard::new(&state.op_running);
    let mem_before = MemSample::capture();
    let settings = state.settings.lock().unwrap().clone();

    // Gate 1 — backend-enforced confirmation (G-UI-01).
    devclean_core::authorize(
        settings.require_confirmation,
        preview_token.as_deref(),
        &ids,
    )
    .map_err(|e| e.to_string())?;

    app.emit(CLEANUP_STARTED, &ids).map_err(|e| e.to_string())?;

    // Everything the blocking task needs is owned up front so the async
    // handler never holds a lock across the filesystem work.
    let engine = state.cleanup.clone();
    let resources = state.snapshot_resources();
    let roots = settings.scan_roots.clone();
    let privileged = settings.allow_privileged_operations;
    let scope = settings.docker_prune_scope;
    let ai_cleanup_enabled = settings.ai_cleanup_enabled;
    let retention_days = settings.retention_days;
    let provider_ctx = settings.provider_context();
    let progress_app = app.clone();
    let total_ids = ids.len();
    let results = tokio::task::spawn_blocking(move || {
        // Global cache dirs declared by providers (e.g. cargo registry)
        // widen the roots check only; protected-path rules still apply (I7).
        let providers = providers_map();
        // Wave D4, the RE-PROBE: the scan-time stamp catches the browser
        // that was running then; this catches one that started since —
        // inside the blocking task, so the subprocess never touches the
        // async runtime (G-SCAN-04). A failed probe never refuses
        // (G-SAFE-07): only a confirmed Running does.
        let browser_running = devclean_providers::browsers_running().is_running();
        let extra_roots: Vec<std::path::PathBuf> = providers
            .values()
            .flat_map(|p| p.extra_allowed_roots())
            .collect();
        let validator = SafetyValidator::new_with_extra_roots(roots, extra_roots);
        let lookup = |id: &str| resources.get(id).map(|r| r.path.clone());
        let on_progress: devclean_cleanup::CleanupProgressFn =
            Box::new(move |done, total, _result| {
                let _ = progress_app.emit(CLEANUP_PROGRESS, CleanupProgressPayload { done, total });
            });
        engine.execute_gated(
            &ids,
            &resources,
            &providers,
            &validator,
            lookup,
            Some(on_progress),
            &devclean_cleanup::CleanupPolicy {
                allow_privileged_operations: privileged,
                docker_prune_scope: scope,
                ai_cleanup_enabled,
                retention_days,
                browser_running,
                provider: provider_ctx,
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?;

    // Durable per-resource history (M3, JSONL). Best-effort: a failed
    // append is logged, never fatal to the cleanup itself.
    {
        let finished = now_unix();
        let run_id = new_run_id();
        for r in &results {
            let src = state.resources.lock().unwrap().get(&r.resource_id).cloned();
            let entry = HistoryEntry {
                run_id: run_id.clone(),
                finished_at_unix: finished,
                resource_id: r.resource_id.clone(),
                provider: src.as_ref().map(|s| s.provider.clone()).unwrap_or_default(),
                name: src.as_ref().map(|s| s.name.clone()).unwrap_or_default(),
                requested_bytes: r.requested_bytes,
                freed_bytes: r.freed_bytes,
                // New cleanups are always permanent; the legacy flag stays
                // `false` here and is skipped on write (pre-1.0 read-only).
                moved_to_trash: false,
                sizing: devclean_core::Sizing::Allocated,
                status: r.status,
                error: r.error.clone(),
            };
            if let Err(e) = devclean_cleanup::append_history_entry(&state.history_path, &entry) {
                tracing::warn!("could not append cleanup history: {e}");
                break;
            }
        }
    }

    // The child's peak is the interesting half here: `docker builder prune`
    // and friends are where the memory actually goes, not this process.
    tracing::info!(
        "{}",
        MemSample::capture().delta_line(&mem_before, "cleanup")
    );

    // Drop cleaned resources from state so the dashboard refreshes.
    {
        let mut map = state.resources.lock().unwrap();
        for r in &results {
            if matches!(
                r.status,
                devclean_core::CleanupStatus::Success | devclean_core::CleanupStatus::Partial
            ) {
                map.remove(&r.resource_id);
            }
        }
    }

    // Cleanup is the one event that moves free space. Re-measure here so the
    // dashboard card and the menu bar agree with the disk again, instead of
    // both quoting the number from before the deletion (contract v0.7.3).
    let freed_now = disk_free();
    state.store_disk_free(freed_now);
    crate::tray::refresh(&app, &state);

    // Progress already streamed per item; this final tick keeps the UI in
    // sync when ids were skipped (unknown ids report nothing).
    app.emit(
        CLEANUP_PROGRESS,
        CleanupProgressPayload {
            done: results.len(),
            total: total_ids,
        },
    )
    .map_err(|e| e.to_string())?;
    app.emit(CLEANUP_COMPLETED, &results)
        .map_err(|e| e.to_string())?;
    let freed: u64 = results.iter().map(|r| r.freed_bytes).sum();
    notify_if_background(
        &app,
        "DevClean cleanup complete",
        &format!("{} freed", format_bytes(freed)),
    );
    Ok(results)
}

#[tauri::command]
pub fn cancel_scan(state: State<'_, AppState>) -> Result<(), String> {
    state.scan.cancel();
    Ok(())
}

#[tauri::command]
pub fn cancel_cleanup(state: State<'_, AppState>) -> Result<(), String> {
    state.cleanup.cancel();
    Ok(())
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Result<Settings, String> {
    Ok(state.settings.lock().unwrap().clone())
}

#[tauri::command]
pub fn update_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<Settings, String> {
    // Guardrail G-SAFE-03: privileged operations stay off unless the user
    // explicitly opts in — which this assignment already represents.
    *state.settings.lock().unwrap() = settings.clone();
    state.persist_settings(&settings);
    // Theme changes flow through here, so re-paint the title bar to match.
    crate::state::apply_window_background(&app, settings.theme);
    Ok(settings)
}

/// Every registered provider with its current enabled state. The source of
/// truth for the Settings UI — the frontend never hardcodes the list, so a
/// provider with zero scan results is still discoverable.
#[tauri::command]
pub fn get_providers(state: State<'_, AppState>) -> Result<Vec<ProviderInfo>, String> {
    let disabled = state.settings.lock().unwrap().disabled_providers.clone();
    Ok(all_providers()
        .iter()
        .map(|s| ProviderInfo {
            id: s.provider().id().to_string(),
            name: s.provider().name().to_string(),
            enabled: !disabled.contains(&s.provider().id().to_string()),
        })
        .collect())
}

/// Newest cleanup runs, newest first, with their per-resource entries
/// attached (contract v0.6.0). `limit` counts **runs**, not entries, so one
/// large cleanup cannot hide the runs before it. Defaults to 20, capped at
/// 200. Reads the tail of the log, so cost tracks `limit`, not log size.
#[tauri::command]
pub fn get_history_runs(
    state: State<'_, AppState>,
    limit: Option<u32>,
) -> Result<Vec<CleanupRun>, String> {
    let limit = limit.unwrap_or(20).clamp(1, 200) as usize;
    Ok(devclean_cleanup::read_history_runs(
        &state.history_path,
        limit,
    ))
}

/// Newest cleanup history entries, oldest first (M3). `limit` defaults
/// to 100 and is capped at 1000.
///
/// Superseded by `get_history_runs` for any UI: this entry-level limit lets
/// a single large cleanup push every earlier run out of view. Kept for
/// contract stability.
#[tauri::command]
pub fn get_history(
    state: State<'_, AppState>,
    limit: Option<u32>,
) -> Result<Vec<HistoryEntry>, String> {
    let limit = limit.unwrap_or(100).clamp(1, 1000) as usize;
    Ok(devclean_cleanup::read_history(&state.history_path, limit))
}

/// Candidate scan roots discovered under `$HOME`, largest cache first.
/// Backs the Settings "Detect folders" button: a machine whose work lives
/// in a dev folder outside the well-known names must never have to have that
/// path typed by hand.
/// Read-only and bounded — it never walks into a cache marker.
#[tauri::command]
pub async fn detect_scan_roots(
    state: State<'_, AppState>,
) -> Result<Vec<ScanRootCandidate>, String> {
    let configured = state.settings.lock().unwrap().scan_roots.clone();
    tokio::task::spawn_blocking(move || devclean_core::detect_scan_roots(&configured))
        .await
        .map_err(|e| e.to_string())
}

/// Free and total bytes of the volume holding `$HOME`, plus that volume's mount
/// name. Lets the UI say "not enough space to back up the 13 GB database"
/// BEFORE the user confirms a destructive SQLite cleanup.
///
/// Measured with `statvfs`, not a subprocess: this is awaited while the window
/// loads its settings (contract v0.7.3).
#[tauri::command]
pub fn get_disk_free() -> Result<DiskFree, String> {
    Ok(disk_free())
}

/// The reported volume, or `known: false` — never a silent zero.
fn disk_free() -> DiskFree {
    disk::report()
}

// ----------------------------------------------------------------- updater
//
// In-app updates (contract v0.12.0). The payload is verified by the Tauri
// updater against the minisign public key in `tauri.conf.json` BEFORE it is
// installed (G-UPD-01) — the frontend never sees a byte of it. Check and
// download are bounded (G-UPD-02), and every failure becomes a visible
// `UpdatePhase::Error` (G-UPD-04), never a silent no-op.

/// The running build's version, from `tauri.conf.json` — the value the
/// updater compares against the release channel.
fn app_version(app: &AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Store + broadcast the updater state. Every phase change goes through here,
/// so `get_update_status` and the `update_status` event cannot disagree.
fn publish_update_status(app: &AppHandle, status: UpdateStatus) {
    if let Some(state) = app.try_state::<AppState>() {
        *state.update_status.lock().unwrap() = status.clone();
    }
    let _ = app.emit(UPDATE_STATUS, &status);
}

/// A deadline for updater work, with messages that name the update.
///
/// Separate from [`bounded`] because that one's text is written for
/// re-measuring a cleanup selection; a user reading "Re-measuring took longer
/// than 15s" after clicking Check for updates would learn nothing.
async fn bounded_update<F, T, E>(
    work: F,
    limit: std::time::Duration,
    what: &str,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(limit, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(format!("{what} failed: {e}")),
        Err(_) => Err(format!(
            "{what} did not answer within {}s — check your connection and try again.",
            limit.as_secs()
        )),
    }
}

/// Check the release channel for a newer version.
///
/// Shared by the `check_for_update` command and the opt-in startup check, so
/// the two can never behave differently.
pub async fn run_update_check(app: &AppHandle, state: &AppState) -> UpdateStatus {
    let current = app_version(app);
    publish_update_status(
        app,
        UpdateStatus {
            phase: UpdatePhase::Checking,
            ..UpdateStatus::idle(current.clone())
        },
    );

    let checked_at_unix = now_unix();
    let outcome = match app.updater() {
        Ok(updater) => {
            bounded_update(updater.check(), UPDATE_CHECK_TIMEOUT, "The update check").await
        }
        Err(e) => Err(format!("The updater is not configured: {e}")),
    };

    let status = match outcome {
        Ok(Some(update)) => {
            let status = UpdateStatus {
                current_version: current,
                phase: UpdatePhase::Available,
                available_version: Some(update.version.clone()),
                notes: update.body.clone(),
                checked_at_unix: Some(checked_at_unix),
                progress_percent: None,
                error: None,
            };
            // Keep the handle: install must verify the signature that came
            // with THIS manifest, not one fetched later.
            *state.update.lock().unwrap() = Some(update);
            status
        }
        Ok(None) => UpdateStatus {
            phase: UpdatePhase::UpToDate,
            checked_at_unix: Some(checked_at_unix),
            ..UpdateStatus::idle(current)
        },
        Err(error) => UpdateStatus {
            phase: UpdatePhase::Error,
            checked_at_unix: Some(checked_at_unix),
            error: Some(error),
            ..UpdateStatus::idle(current)
        },
    };
    publish_update_status(app, status.clone());
    status
}

/// The last updater state, without touching the network. Lets the Settings
/// page render on mount, including a check that ran at startup.
#[tauri::command]
pub fn get_update_status(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<UpdateStatus, String> {
    let mut status = state.update_status.lock().unwrap().clone();
    // The running build's version is authoritative and cheap to stamp.
    status.current_version = app_version(&app);
    Ok(status)
}

/// Ask the release channel whether a newer version exists.
#[tauri::command]
pub async fn check_for_update(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<UpdateStatus, String> {
    Ok(run_update_check(&app, &state).await)
}

/// Download and install the pending update.
///
/// The app is NOT restarted here — the caller shows the result and then calls
/// `restart_app`, so the user sees that the install succeeded before the
/// window disappears. Refused while a scan or cleanup is running (G-UPD-03).
#[tauri::command]
pub async fn install_update(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<UpdateStatus, String> {
    if state.op_running.load(Ordering::SeqCst) {
        return Err(
            "A scan or cleanup is running — let it finish before installing the update."
                .to_string(),
        );
    }
    let current = app_version(&app);
    let Some(update) = state.update.lock().unwrap().take() else {
        return Err("No update is pending — check for updates first.".to_string());
    };
    let version = update.version.clone();

    publish_update_status(
        &app,
        UpdateStatus {
            phase: UpdatePhase::Downloading,
            available_version: Some(version.clone()),
            ..UpdateStatus::idle(current.clone())
        },
    );

    // Progress is emitted only when the whole-number percent moves, so a fast
    // download does not flood the IPC channel with hundreds of events.
    let mut downloaded: u64 = 0;
    let mut last_percent: Option<u8> = None;
    let progress_app = app.clone();
    let progress_current = current.clone();
    let progress_version = version.clone();
    let finish_app = app.clone();
    let finish_current = current.clone();
    let finish_version = version.clone();

    let result = tokio::time::timeout(
        UPDATE_DOWNLOAD_TIMEOUT,
        update.download_and_install(
            move |chunk_len, content_len| {
                downloaded += chunk_len as u64;
                let percent = content_len
                    .filter(|total| *total > 0)
                    .map(|total| (downloaded.saturating_mul(100) / total).min(100) as u8);
                if percent != last_percent {
                    last_percent = percent;
                    publish_update_status(
                        &progress_app,
                        UpdateStatus {
                            phase: UpdatePhase::Downloading,
                            available_version: Some(progress_version.clone()),
                            progress_percent: percent,
                            ..UpdateStatus::idle(progress_current.clone())
                        },
                    );
                }
            },
            move || {
                publish_update_status(
                    &finish_app,
                    UpdateStatus {
                        phase: UpdatePhase::Installing,
                        available_version: Some(finish_version.clone()),
                        ..UpdateStatus::idle(finish_current.clone())
                    },
                );
            },
        ),
    )
    .await;

    let status = match result {
        Ok(Ok(())) => UpdateStatus {
            phase: UpdatePhase::ReadyToRestart,
            available_version: Some(version),
            ..UpdateStatus::idle(current)
        },
        Ok(Err(error)) => UpdateStatus {
            phase: UpdatePhase::Error,
            available_version: Some(version),
            error: Some(format!("The update could not be installed: {error}")),
            ..UpdateStatus::idle(current)
        },
        Err(_) => UpdateStatus {
            phase: UpdatePhase::Error,
            available_version: Some(version),
            error: Some(format!(
                "The download did not finish within {}s — check your connection and try again.",
                UPDATE_DOWNLOAD_TIMEOUT.as_secs()
            )),
            ..UpdateStatus::idle(current)
        },
    };
    publish_update_status(&app, status.clone());
    Ok(status)
}

/// Relaunch into the freshly installed version.
///
/// macOS and Linux only run the new build after a restart, which is why
/// install and restart are separate commands: the user gets to see that the
/// install succeeded first.
#[tauri::command]
pub fn restart_app(app: AppHandle) {
    app.restart();
}

#[cfg(test)]
mod preview_deadline_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn work_that_overruns_its_budget_fails_instead_of_hanging() {
        let slow = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok::<u8, String>(1)
        };
        let err = bounded(slow, Duration::from_millis(20))
            .await
            .expect_err("an overrun must not succeed");
        assert!(err.contains("longer than"), "unhelpful message: {err}");
        assert!(err.contains("fewer items"), "should say what to do: {err}");
    }

    #[tokio::test]
    async fn work_that_finishes_in_time_is_returned_untouched() {
        let quick = async { Ok::<u8, String>(7) };
        assert_eq!(bounded(quick, Duration::from_secs(30)).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_failed_preview_reports_its_own_error() {
        let broken = async { Err::<u8, String>("disk went away".into()) };
        let err = bounded(broken, Duration::from_secs(30))
            .await
            .expect_err("the worker's error must surface");
        assert!(err.contains("disk went away"), "{err}");
    }

    /// G-UPD-02: the update check is bounded, and an overrun names the update
    /// — not a cleanup preview — so the message actually helps.
    #[tokio::test]
    async fn an_update_check_that_overruns_is_bounded_and_says_so() {
        let slow = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok::<u8, String>(1)
        };
        let err = bounded_update(slow, Duration::from_millis(20), "The update check")
            .await
            .expect_err("an overrun must not succeed");
        assert!(err.contains("The update check"), "{err}");
        assert!(
            err.contains("longer than") || err.contains("within"),
            "{err}"
        );
    }

    /// G-UPD-04: a failed check surfaces its reason instead of a silent no-op.
    #[tokio::test]
    async fn a_failed_update_check_reports_its_reason() {
        let broken = async { Err::<u8, String>("no route to host".into()) };
        let err = bounded_update(broken, Duration::from_secs(30), "The update check")
            .await
            .expect_err("the network error must surface");
        assert!(err.contains("no route to host"), "{err}");
    }

    #[tokio::test]
    async fn a_preview_within_budget_returns_a_preview() {
        // The real call path, with a generous budget so timing is irrelevant.
        let engine = devclean_cleanup::CleanupEngine::default();
        let ids = vec!["nm:does-not-matter".to_string()];
        let resources: HashMap<String, Resource> = HashMap::new();
        let preview = bounded_preview(
            engine,
            ids,
            resources,
            devclean_core::ProviderContext::default(),
            Duration::from_secs(30),
        )
        .await
        .expect("an empty selection must preview fine");
        assert!(preview.items.is_empty(), "unknown ids resolve to nothing");
        assert!(
            !preview.preview_token.is_empty(),
            "a token is still issued for the requested id set"
        );
    }

    #[test]
    fn the_preview_budget_is_named_in_the_contract() {
        // v0.7.2: the deadline is caller-visible behaviour, so it is asserted
        // here rather than only documented.
        assert_eq!(PREVIEW_TIMEOUT, Duration::from_secs(120));
    }

    #[test]
    fn the_cached_summary_seeds_the_id_registry() {
        // Reproduces the launch window: the window paints from the cache
        // before the first scan fills `AppState::resources`. If the cache did
        // not seed it, a cleanup started in that window resolves nothing.
        let dir = std::env::temp_dir().join(format!("devclean-cache-seed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let cache_path = dir.join("scan-cache.json");
        let settings_path = dir.join("settings.json");
        let history_path = dir.join("history.jsonl");

        let summary = ScanSummary {
            total_bytes: 10,
            reclaimable_bytes: 10,
            blocked_bytes: 0,
            unique_bytes: None,
            provider_status: vec![],
            providers: vec![devclean_core::ProviderSummary {
                provider: "node_modules".into(),
                name: "node_modules".into(),
                total_bytes: 10,
                reclaimable_bytes: 10,
                resource_count: 1,
            }],
            resources: vec![Resource {
                id: "nm:1".into(),
                provider: "node_modules".into(),
                name: "app/node_modules".into(),
                path: "/tmp/app/node_modules".into(),
                size_bytes: 10,
                reclaimable_bytes: 10,
                apparent_bytes: None,
                safety: devclean_core::SafetyLevel::Safe,
                detail: None,
                impact: None,
                age_days: None,
                activity: None,
                last_commit_unix: None,
                blocked_reason: None,
                blocked_detail: None,
                inode_bytes: Default::default(),
            }],
        };
        devclean_scanner::save_cached_summary(&cache_path, &["/tmp".into()], &summary)
            .expect("cache");

        let state = AppState {
            scan: std::sync::Arc::new(devclean_scanner::ScanManager::default()),
            cleanup: devclean_cleanup::CleanupEngine::default(),
            resources: std::sync::Mutex::new(HashMap::new()),
            settings: std::sync::Mutex::new(devclean_core::Settings {
                scan_roots: vec!["/tmp".into()],
                ..Default::default()
            }),
            settings_path,
            scan_cache_path: cache_path,
            history_path,
            disk_free: std::sync::Mutex::new(DiskFree {
                available_bytes: 0,
                total_bytes: 0,
                known: false,
                mount: None,
            }),
            update: std::sync::Mutex::new(None),
            update_status: std::sync::Mutex::new(devclean_core::UpdateStatus::idle("0.0.0-test")),
            op_running: std::sync::atomic::AtomicBool::new(false),
        };

        let cached = cached_scan(&state).expect("cached scan");
        let cached = cached.expect("the cache should have loaded");
        assert!(
            cached.saved_at_unix > 0,
            "the UI shows the scan's real age, so the command must carry it"
        );
        assert_eq!(cached.summary.resources.len(), 1);
        assert_eq!(
            state.snapshot_resources().len(),
            1,
            "the cached ids must be resolvable before the first scan finishes"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
