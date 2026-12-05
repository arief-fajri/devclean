//! Scan orchestration: fan out to providers, aggregate, register ids.

use devclean_core::{
    stamp_blocked_reason, PolicyInputs, ProviderStatus, ProviderStatusKind, ProviderSummary,
    Resource, ScanSummary, PROVIDER_SCAN_TIMEOUT,
};
use devclean_providers::{
    all_providers, walk_tree_rules, Provider, ProviderRegistry, Scannable, TreeRule,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::Semaphore;

/// Progress callback invoked per completed provider (throttle at the caller
/// to ~100-500ms for UI updates).
pub type ProgressFn = Box<dyn Fn(&str, usize, usize) + Send + Sync>;

/// Fired the moment a provider begins scanning, so the UI can show which
/// one is running rather than only which ones are already done (contract
/// v0.5.0). A no-op when not supplied.
pub type StartedFn = Box<dyn Fn(&str) + Send + Sync>;

/// Everything one fan-out needs. Bundled so the internal `run` keeps a
/// readable signature as scan options accumulate.
struct ScanRequest<'a> {
    /// Restrict to a single provider id; `None` runs every enabled one.
    only: Option<&'a str>,
    roots: Vec<PathBuf>,
    excluded: &'a [PathBuf],
    disabled: &'a [String],
    policy: PolicyInputs,
    on_progress: Option<ProgressFn>,
    on_started: Option<StartedFn>,
}

/// How many providers walk the filesystem at the same time by default
/// (G-SCAN-01). A scan is I/O bound, so raising this is not free: it costs
/// page cache and, on spinning disks, head thrash. `bench_scan` measures it.
pub const DEFAULT_SCAN_CONCURRENCY: usize = 4;

pub struct ScanManager {
    providers: Vec<Scannable>,
    semaphore: Arc<Semaphore>,
    cancelled: Arc<AtomicBool>,
    /// Per-provider wall clock limit (G-REL-01). Exceeded → that provider
    /// contributes nothing this round (logged, never fatal).
    timeout: Duration,
}

impl Default for ScanManager {
    fn default() -> Self {
        Self::with_config(all_providers(), PROVIDER_SCAN_TIMEOUT)
    }
}

impl ScanManager {
    pub fn with_config(providers: Vec<Scannable>, timeout: Duration) -> Self {
        Self::with_concurrency(providers, timeout, DEFAULT_SCAN_CONCURRENCY)
    }

    /// Same, with the fan-out width chosen by the caller. Used by the
    /// concurrency benchmark; the app itself always takes the default.
    pub fn with_concurrency(
        providers: Vec<Scannable>,
        timeout: Duration,
        max_concurrent: usize,
    ) -> Self {
        Self {
            providers,
            // Bounded concurrency: at most `max_concurrent` providers scan at
            // once (G-SCAN-01). Zero would deadlock, so it is never allowed.
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
            cancelled: Arc::new(AtomicBool::new(false)),
            timeout,
        }
    }

    /// The fan-out width this manager was built with.
    pub fn max_concurrent(&self) -> usize {
        self.semaphore.available_permits().max(1)
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Run all enabled providers concurrently and return the aggregated
    /// summary. Blocking filesystem walks run on `spawn_blocking` so the
    /// async runtime stays responsive. Each provider is bounded by
    /// [`PROVIDER_SCAN_TIMEOUT`] (G-REL-01); starting a scan clears any
    /// previous cancellation so a stale flag can never poison a new run.
    ///
    /// Providers listed in `disabled` are skipped before fan-out (they
    /// never occupy a semaphore slot and never appear in progress totals).
    /// Resources at or under any `excluded` path are dropped (project
    /// ignore list). Exclusion only skips reporting — the safety validator
    /// still governs every deletion.
    pub async fn scan_all(
        &self,
        roots: Vec<PathBuf>,
        excluded: &[PathBuf],
        disabled: &[String],
        policy: PolicyInputs,
        on_progress: Option<ProgressFn>,
        on_started: Option<StartedFn>,
    ) -> ScanSummary {
        self.run(ScanRequest {
            only: None,
            roots,
            excluded,
            disabled,
            policy,
            on_progress,
            on_started,
        })
        .await
    }

    /// Scan exactly one provider. The others are never walked, never occupy
    /// a semaphore slot, and never appear in progress totals — so refreshing
    /// a single card after a cleanup costs that provider's scan, not a full
    /// sweep. `progress` totals are `1/1`.
    pub async fn scan_one(
        &self,
        provider: &str,
        roots: Vec<PathBuf>,
        excluded: &[PathBuf],
        policy: PolicyInputs,
        on_progress: Option<ProgressFn>,
        on_started: Option<StartedFn>,
    ) -> ScanSummary {
        self.run(ScanRequest {
            only: Some(provider),
            roots,
            excluded,
            disabled: &[],
            policy,
            on_progress,
            on_started,
        })
        .await
    }

    /// Shared fan-out. `only` restricts the run to a single provider id;
    /// `None` runs every provider that is not in `disabled`.
    async fn run(&self, req: ScanRequest<'_>) -> ScanSummary {
        let ScanRequest {
            only,
            roots,
            excluded,
            disabled,
            policy,
            on_progress,
            on_started,
        } = req;
        self.cancelled.store(false, Ordering::SeqCst);
        let on_progress: Option<Arc<ProgressFn>> = on_progress.map(Arc::new);
        let on_started: Option<Arc<StartedFn>> = on_started.map(Arc::new);
        let mut handles: Vec<tokio::task::JoinHandle<ScanTaskOutput>> = Vec::new();

        let active: Vec<&Scannable> = self
            .providers
            .iter()
            .filter(|p| !disabled.contains(&p.provider().id().to_string()))
            .filter(|p| only.is_none_or(|id| p.provider().id() == id))
            .collect();
        let total = active.len();
        // Bucket once: self-walking providers fan out one task apiece, the
        // tree rules ride ONE shared traversal (they used to re-walk the
        // same dev tree apiece — Wave C). The buckets are disjoint, so
        // `total` still counts every active provider exactly once.
        let mut own_scanners: Vec<std::sync::Arc<dyn devclean_providers::OwnScanner>> = Vec::new();
        let mut tree_rules: Vec<Arc<dyn TreeRule>> = Vec::new();
        for p in active {
            match p {
                Scannable::Own(o) => own_scanners.push(Arc::clone(o)),
                Scannable::Tree(t) => tree_rules.push(Arc::clone(t)),
            }
        }
        // Monotonic completion counter for THIS run. `scan_progress.done`
        // must count providers that FINISHED, never their static position
        // in the list — otherwise a fast provider at index 5 reports
        // `done=6` before provider 0 reports `done=1`, the bar runs
        // backwards and can read 9/9 with 4 still pending. Local (not a
        // struct field) so two concurrent runs never share it.
        let completed = Arc::new(AtomicUsize::new(0));
        let provider_ctx = devclean_core::ProviderContext {
            opencode: policy.opencode,
        };
        for p in own_scanners {
            let roots = roots.clone();
            let sem = Arc::clone(&self.semaphore);
            let cancelled = Arc::clone(&self.cancelled);
            let cb = on_progress.clone();
            let started = on_started.clone();
            let timeout = p.scan_budget().unwrap_or(self.timeout);
            let completed = Arc::clone(&completed);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.unwrap();
                let pid = p.id().to_string();
                if let Some(started) = &started {
                    started(&pid);
                }
                let report = |cb: &Option<Arc<ProgressFn>>, pid: &str| {
                    // Fires exactly once per provider, on every exit path
                    // (cancel, panic, timeout, success) so the UI bar can
                    // never stall below its true total.
                    let done = completed.fetch_add(1, Ordering::SeqCst) + 1;
                    if let Some(cb) = cb {
                        cb(pid, done, total);
                    }
                };
                if cancelled.load(Ordering::SeqCst) {
                    report(&cb, &pid);
                    return vec![ProviderScanOutput {
                        provider: pid,
                        resources: Vec::new(),
                        status: ProviderStatusKind::Cancelled,
                        detail: None,
                    }];
                }
                let roots = roots.clone();
                let scanner = Arc::clone(&p);
                let cancel_after = Arc::clone(&cancelled);
                let scan = tokio::task::spawn_blocking(move || {
                    scanner.scan_with(&roots, &cancelled, &provider_ctx)
                });
                let (found, status, detail) = match tokio::time::timeout(timeout, scan).await {
                    Ok(Ok(found)) => (found, None, None),
                    Ok(Err(e)) => {
                        tracing::warn!(provider = %pid, "scan task panicked: {e}; skipping");
                        (
                            Vec::new(),
                            Some(ProviderStatusKind::Failed),
                            Some(format!("scan task panicked: {e}")),
                        )
                    }
                    Err(_) => {
                        tracing::warn!(provider = %pid, "scan timed out after {timeout:?}; skipping");
                        (
                            Vec::new(),
                            Some(ProviderStatusKind::TimedOut),
                            Some(format!("timed out after {timeout:?}")),
                        )
                    }
                };
                // A cancel that lands mid-scan still yields partial rows;
                // report it as cancelled rather than "empty" or "ok".
                let (status, detail) = if cancel_after.load(Ordering::SeqCst) {
                    (ProviderStatusKind::Cancelled, None)
                } else if let Some(status) = status {
                    (status, detail)
                } else if found.is_empty() {
                    match p.unavailable_reason() {
                        Some(reason) => (ProviderStatusKind::Unavailable, Some(reason)),
                        None => (ProviderStatusKind::Empty, None),
                    }
                } else {
                    (ProviderStatusKind::Ok, None)
                };
                report(&cb, &pid);
                vec![ProviderScanOutput {
                    provider: pid,
                    resources: found,
                    status,
                    detail,
                }]
            }));
        }

        if !tree_rules.is_empty() {
            let rules = tree_rules;
            let roots = roots.clone();
            let sem = Arc::clone(&self.semaphore);
            let cancelled = Arc::clone(&self.cancelled);
            let cb = on_progress.clone();
            let started = on_started.clone();
            let timeout = self.timeout;
            let completed = Arc::clone(&completed);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.unwrap();
                let n = rules.len();
                let ids: Vec<String> = rules.iter().map(|r| r.id().to_string()).collect();
                // The whole group enters the walk together: one
                // `scan_provider_started` per rule, then one progress tick
                // per rule when the group settles — on every exit path, so
                // the bar can never stall below its total (G-SCAN-05).
                if let Some(started) = &started {
                    for id in &ids {
                        started(id);
                    }
                }
                let report_all = |cb: &Option<Arc<ProgressFn>>| {
                    for id in &ids {
                        let done = completed.fetch_add(1, Ordering::SeqCst) + 1;
                        if let Some(cb) = cb {
                            cb(id, done, total);
                        }
                    }
                };
                if cancelled.load(Ordering::SeqCst) {
                    report_all(&cb);
                    return ids
                        .into_iter()
                        .map(|id| ProviderScanOutput {
                            provider: id,
                            resources: Vec::new(),
                            status: ProviderStatusKind::Cancelled,
                            detail: None,
                        })
                        .collect();
                }
                let rules_for_walk = rules.clone();
                let roots_for_walk = roots.clone();
                let cancel_after = Arc::clone(&cancelled);
                let walk = tokio::task::spawn_blocking(move || {
                    walk_tree_rules(&roots_for_walk, &rules_for_walk, &cancelled)
                });
                // One group per rule, in input order — the registry
                // assigns ids per provider, so rows must stay grouped.
                let (groups, status, detail) = match tokio::time::timeout(timeout, walk).await {
                    Ok(Ok(groups)) => (groups, None, None),
                    Ok(Err(e)) => {
                        tracing::warn!(group = "tree", "shared walk panicked: {e}; skipping");
                        (
                            vec![Vec::new(); n],
                            Some(ProviderStatusKind::Failed),
                            Some(format!("shared walk panicked: {e}")),
                        )
                    }
                    Err(_) => {
                        tracing::warn!(
                            group = "tree",
                            "shared walk timed out after {timeout:?}; skipping"
                        );
                        (
                            vec![Vec::new(); n],
                            Some(ProviderStatusKind::TimedOut),
                            Some(format!("shared walk timed out after {timeout:?}")),
                        )
                    }
                };
                let cancelled_now = cancel_after.load(Ordering::SeqCst);
                report_all(&cb);
                ids.into_iter()
                    .zip(groups)
                    .map(|(id, found)| {
                        let (status, detail) = if cancelled_now {
                            (ProviderStatusKind::Cancelled, None)
                        } else if let Some(status) = status {
                            (status, detail.clone())
                        } else if found.is_empty() {
                            (ProviderStatusKind::Empty, None)
                        } else {
                            (ProviderStatusKind::Ok, None)
                        };
                        ProviderScanOutput {
                            provider: id,
                            resources: found,
                            status,
                            detail,
                        }
                    })
                    .collect()
            }));
        }

        let mut registry = ProviderRegistry::default();
        let mut resources: Vec<Resource> = Vec::new();
        let mut provider_status: Vec<ProviderStatus> = Vec::new();
        for h in handles {
            for out in h.await.unwrap_or_default() {
                let prefix = short_prefix(&out.provider);
                resources.extend(registry.register(&out.provider, prefix, out.resources));
                provider_status.push(ProviderStatus {
                    provider: out.provider,
                    status: out.status,
                    detail: out.detail,
                });
            }
        }
        resources.retain(|r| !is_excluded(&r.path, excluded));

        // Git-aware classification (Wave B). Subprocess work runs on the
        // blocking pool so the async runtime stays responsive (G-SCAN-04);
        // the resources are moved in and returned so the closure owns them.
        let git_providers = self.providers.clone();
        let git_cancel = Arc::clone(&self.cancelled);
        let (mut resources, protected) = tokio::task::spawn_blocking(move || {
            let by_id: HashMap<&str, &dyn Provider> = git_providers
                .iter()
                .map(|s| (s.provider().id(), s.provider()))
                .collect();
            let protected =
                crate::git_classify::classify_repositories(&mut resources, &by_id, &git_cancel);
            (resources, protected)
        })
        .await
        .unwrap_or_default();

        // Stamp WHY anything is held back, here at scan time, so the UI can
        // explain a resource before the user tries to select it. The engine
        // re-derives the same verdict from the same function, so the
        // explanation and the enforcement cannot drift apart (I11).
        let by_id: HashMap<&str, &dyn Provider> = self
            .providers
            .iter()
            .map(|s| (s.provider().id(), s.provider()))
            .collect();
        for r in &mut resources {
            let provider = by_id.get(r.provider.as_str());
            stamp_blocked_reason(
                r,
                PolicyInputs {
                    is_user_data: provider.is_some_and(|p| p.is_user_data()),
                    required_docker_scope: provider.and_then(|p| p.required_docker_scope()),
                    protected: protected.contains(&r.id),
                    // Wave D4: the raw probe only ever reaches
                    // `block_reason_for` for providers that declare
                    // `held_while_browsers_run` — otherwise a running
                    // Chrome would block node_modules too.
                    browser_running: policy.browser_running
                        && provider.is_some_and(|p| p.held_while_browsers_run()),
                    provider_manages_retention: provider.is_some_and(|p| p.manages_retention()),
                    ..policy
                },
            );
        }

        let mut summary = aggregate(resources, provider_status);
        // Wave D6 invalidation: a TARGETED rescan holds one provider's
        // rows, so a whole-scan figure cannot be measured from it. `None`
        // is the honest answer — never a stale `Some` from before.
        if only.is_some() {
            summary.unique_bytes = None;
        }
        summary
    }
}

/// One provider's contribution to a run: the rows it produced, plus why it
/// produced none when that is not simply "nothing to clean". Own tasks
/// return exactly one entry; the shared-walk task returns one per tree
/// rule, all registered under their own id.
struct ProviderScanOutput {
    provider: String,
    resources: Vec<Resource>,
    status: ProviderStatusKind,
    detail: Option<String>,
}

type ScanTaskOutput = Vec<ProviderScanOutput>;

/// True when `path` is the excluded dir itself or lives under it.
fn is_excluded(path: &std::path::Path, excluded: &[PathBuf]) -> bool {
    excluded.iter().any(|x| path == *x || path.starts_with(x))
}

/// Two-letter prefix per provider for the opaque id (`nm:0000`). Every
/// registered provider needs its OWN prefix: counters are per-provider, so
/// a shared prefix silently hands two providers the same id, and the
/// id-keyed state map then resolves one of them to the other's path.
/// `every_provider_prefix_is_unique` fails until a new provider is added
/// here.
fn short_prefix(provider_id: &str) -> &str {
    match provider_id {
        "node_modules" => "nm",
        "rust_target" => "rs",
        "go_cache" => "go",
        "docker" => "dk",
        "docker_pruned" => "dp",
        "npm_cache" => "np",
        "python_cache" => "py",
        "cargo_registry" => "cg",
        "gradle_cache" => "gr",
        "xcode_data" => "xc",
        "global_cache" => "gl",
        "opencode_fs" => "of",
        "claude" => "cl",
        "opencode_db" => "od",
        // Wave D3/D4/D5.
        "go_vendor" => "gv",
        "flutter" => "fl",
        "android" => "ad",
        "pods" => "pd",
        "browser_temp" => "bt",
        "llm_models" => "lm",
        "ruby" => "rb",
        "wails" => "wa",
        // Stubs and future providers share one prefix on purpose: the
        // uniqueness test turns this into a failure instead of two
        // providers quietly sharing `xx:0000`.
        _ => "xx",
    }
}

fn aggregate(
    mut resources: Vec<Resource>,
    mut provider_status: Vec<ProviderStatus>,
) -> ScanSummary {
    // Wave D6: fold the per-inode maps first-wins into the whole-scan
    // figure, then CLEAR them — the keys are internal, must never be
    // retained in `AppState`, the scan cache or any wire payload, and the
    // maps for a large scan are only affordable while the fold runs.
    // `BTreeMap` iterates in key order, so the fold is deterministic.
    let mut seen: std::collections::BTreeSet<(u64, u64)> = std::collections::BTreeSet::new();
    let mut unique = 0u64;
    for r in &mut resources {
        for (key, bytes) in std::mem::take(&mut r.inode_bytes) {
            if seen.insert(key) {
                unique = unique.saturating_add(bytes);
            }
        }
    }
    let mut by_provider: HashMap<String, Vec<&Resource>> = HashMap::new();
    for r in &resources {
        by_provider.entry(r.provider.clone()).or_default().push(r);
    }
    let providers = all_providers();
    let mut summaries: Vec<ProviderSummary> = by_provider
        .into_iter()
        .map(|(provider, rs)| {
            let name = providers
                .iter()
                .find(|s| s.provider().id() == provider)
                .map(|s| s.provider().name().to_string())
                .unwrap_or_else(|| provider.clone());
            ProviderSummary {
                provider,
                name,
                total_bytes: rs.iter().map(|r| r.size_bytes).sum(),
                reclaimable_bytes: rs.iter().map(|r| r.reclaimable_bytes).sum(),
                resource_count: rs.len() as u32,
            }
        })
        .collect();
    summaries.sort_by_key(|a| std::cmp::Reverse(a.reclaimable_bytes));
    // Deterministic order regardless of which task finished first.
    provider_status.sort_by(|a, b| a.provider.cmp(&b.provider));

    ScanSummary {
        total_bytes: resources.iter().map(|r| r.size_bytes).sum(),
        reclaimable_bytes: resources.iter().map(|r| r.reclaimable_bytes).sum(),
        blocked_bytes: resources
            .iter()
            .filter(|r| r.blocked_reason.is_some())
            .map(|r| r.reclaimable_bytes)
            .sum(),
        // `Some` here; a TARGETED scan overrides it to `None` in `run()` —
        // one provider's rows cannot measure a whole-scan figure.
        unique_bytes: Some(unique),
        providers: summaries,
        provider_status,
        resources,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devclean_core::SafetyLevel;
    use devclean_providers::{
        NodeModulesProvider, OwnScanner, PythonCacheProvider, RustTargetProvider,
    };
    use std::path::Path;

    /// Stub provider that works in small cooperative slices so cancellation
    /// is observable, like the real filesystem providers. `tag` makes each
    /// instance distinguishable so multi-provider tests can disable one.
    struct SlowProvider {
        tag: &'static str,
        slices: usize,
    }

    impl Provider for SlowProvider {
        fn id(&self) -> &'static str {
            self.tag
        }
        fn name(&self) -> &'static str {
            "Slow stub"
        }
        fn default_safety(&self) -> SafetyLevel {
            SafetyLevel::Safe
        }

        fn measure(&self, _path: &Path) -> Option<u64> {
            None
        }
        fn cleanup_action(&self, path: &Path) -> devclean_providers::CleanupAction {
            devclean_providers::CleanupAction::RemoveDir(path.to_path_buf())
        }
    }
    impl OwnScanner for SlowProvider {
        fn scan(&self, _roots: &[PathBuf], cancel: &AtomicBool) -> Vec<Resource> {
            let mut out = Vec::new();
            for i in 0..self.slices {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                out.push(Resource {
                    id: String::new(),
                    provider: self.id().to_string(),
                    name: format!("{}-{i}", self.tag),
                    path: Path::new("/tmp").to_path_buf(),
                    size_bytes: 1,
                    reclaimable_bytes: 1,
                    apparent_bytes: None,
                    safety: SafetyLevel::Safe,
                    detail: None,
                    impact: None,
                    age_days: None,
                    activity: None,
                    last_commit_unix: None,
                    blocked_reason: None,
                    blocked_detail: None,
                    inode_bytes: Default::default(),
                });
            }
            out
        }
    }

    /// A provider that finds nothing. `detail` decides whether the scan
    /// reports `Empty` (normal) or `Unavailable` (tool/daemon missing).
    struct EmptyProvider {
        tag: &'static str,
        unavailable: Option<&'static str>,
    }

    impl Provider for EmptyProvider {
        fn id(&self) -> &'static str {
            self.tag
        }
        fn name(&self) -> &'static str {
            "Empty stub"
        }
        fn default_safety(&self) -> SafetyLevel {
            SafetyLevel::Safe
        }
        fn measure(&self, _path: &Path) -> Option<u64> {
            None
        }
        fn cleanup_action(&self, path: &Path) -> devclean_providers::CleanupAction {
            devclean_providers::CleanupAction::RemoveDir(path.to_path_buf())
        }
        fn unavailable_reason(&self) -> Option<String> {
            self.unavailable.map(str::to_string)
        }
    }
    impl OwnScanner for EmptyProvider {
        fn scan(&self, _roots: &[PathBuf], _cancel: &AtomicBool) -> Vec<Resource> {
            Vec::new()
        }
    }

    /// Nothing blocked: tests exercise discovery, not policy.
    fn permissive() -> devclean_core::PolicyInputs {
        devclean_core::PolicyInputs {
            is_user_data: false,
            required_docker_scope: None,
            retention_days: None,
            docker_prune_scope: devclean_core::DockerPruneScope::BuildCache,
            allow_privileged_operations: true,
            ai_cleanup_enabled: true,
            protected: false,
            browser_running: false,
            provider_manages_retention: false,
            opencode: Default::default(),
        }
    }

    fn manager_with(provider: Arc<dyn OwnScanner>, timeout: Duration) -> ScanManager {
        ScanManager::with_config(vec![Scannable::Own(provider)], timeout)
    }

    #[tokio::test]
    async fn cancel_settles_in_under_one_second() {
        // 100 slices × 20ms = ~2s of work, which is still running when the
        // cancel arrives 100ms in. 500 slices made this test cost 10s of wall
        // clock for the same assertion.
        let slow = Arc::new(SlowProvider {
            tag: "slow",
            slices: 100,
        });
        let mgr = manager_with(slow, Duration::from_secs(60));
        let mgr = Arc::new(mgr);
        let mgr2 = Arc::clone(&mgr);
        let handle = tokio::spawn(async move {
            mgr2.scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                None,
                None,
            )
            .await
        });
        // Let the scan start, then cancel and measure the settle time.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t0 = std::time::Instant::now();
        mgr.cancel();
        let summary = handle.await.unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "cancel must settle in <1s (G-SCAN-02), took {:?}",
            t0.elapsed()
        );
        // Partial results are fine; the point is it stopped early.
        assert!(summary.resources.len() < 100);
    }

    #[tokio::test]
    async fn provider_timeout_yields_empty_without_hanging() {
        // 100 slices × 20ms = ~2s of work, timeout 100ms: the timeout must
        // fire long before the work would finish.
        let slow = Arc::new(SlowProvider {
            tag: "slow",
            slices: 100,
        });
        let mgr = manager_with(slow, Duration::from_millis(100));
        let t0 = std::time::Instant::now();
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                None,
                None,
            )
            .await;
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert!(summary.resources.is_empty());
        let status = summary
            .provider_status
            .iter()
            .find(|s| s.provider == "slow")
            .expect("timed-out provider still has a status");
        assert_eq!(status.status, ProviderStatusKind::TimedOut);
        assert!(status.detail.is_some());
    }

    #[tokio::test]
    async fn an_empty_scan_is_reported_as_empty_not_unavailable() {
        let provider = Arc::new(EmptyProvider {
            tag: "quiet",
            unavailable: None,
        });
        let mgr = manager_with(provider, Duration::from_secs(10));
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                None,
                None,
            )
            .await;
        let status = summary
            .provider_status
            .iter()
            .find(|s| s.provider == "quiet")
            .expect("empty provider still has a status");
        assert_eq!(status.status, ProviderStatusKind::Empty);
        assert!(status.detail.is_none());
    }

    #[tokio::test]
    async fn a_missing_tool_is_reported_as_unavailable_with_its_reason() {
        let provider = Arc::new(EmptyProvider {
            tag: "ghost",
            unavailable: Some("Docker daemon is not running"),
        });
        let mgr = manager_with(provider, Duration::from_secs(10));
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                None,
                None,
            )
            .await;
        let status = summary
            .provider_status
            .iter()
            .find(|s| s.provider == "ghost")
            .expect("unavailable provider still has a status");
        assert_eq!(status.status, ProviderStatusKind::Unavailable);
        assert_eq!(
            status.detail.as_deref(),
            Some("Docker daemon is not running")
        );
    }

    #[tokio::test]
    async fn new_scan_clears_previous_cancel() {
        let slow = Arc::new(SlowProvider {
            tag: "slow",
            slices: 5,
        });
        let mgr = manager_with(slow, Duration::from_secs(60));
        mgr.cancel();
        // A fresh scan_all must not inherit the stale cancel flag.
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                None,
                None,
            )
            .await;
        assert_eq!(summary.resources.len(), 5);
    }

    #[tokio::test]
    async fn excluded_paths_are_dropped() {
        let slow = Arc::new(SlowProvider {
            tag: "slow",
            slices: 3,
        });
        let mgr = manager_with(slow, Duration::from_secs(60));
        // The stub reports paths under /tmp: excluding /tmp drops all.
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[PathBuf::from("/tmp")],
                &[],
                permissive(),
                None,
                None,
            )
            .await;
        assert!(summary.resources.is_empty());
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                None,
                None,
            )
            .await;
        assert_eq!(summary.resources.len(), 3);
    }

    #[tokio::test]
    async fn disabled_providers_are_skipped_entirely() {
        let fast = Arc::new(SlowProvider {
            tag: "fast",
            slices: 3,
        });
        // The expensive stub is disabled, so its slice count only matters if
        // the filter is wrong and it runs anyway — which the elapsed check
        // below catches. 100 is enough to be unmistakable without costing 10s.
        let slow = Arc::new(SlowProvider {
            tag: "slow",
            slices: 100,
        });
        let mgr = ScanManager::with_config(
            vec![Scannable::Own(fast), Scannable::Own(slow)],
            Duration::from_secs(60),
        );
        // Disabling the expensive stub must both drop its rows and make
        // the run finish immediately (it never occupies a semaphore slot).
        let t0 = std::time::Instant::now();
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &["slow".to_string()],
                permissive(),
                None,
                None,
            )
            .await;
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "disabled scan must not block"
        );
        assert_eq!(
            summary.resources.len(),
            3,
            "only the enabled provider contributes"
        );
        assert!(summary.providers.iter().all(|p| p.provider != "slow"));
    }

    #[tokio::test]
    async fn disabling_every_provider_yields_an_empty_summary() {
        let slow = Arc::new(SlowProvider {
            tag: "slow",
            slices: 3,
        });
        let mgr = manager_with(slow, Duration::from_secs(60));
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &["slow".to_string()],
                permissive(),
                None,
                None,
            )
            .await;
        assert!(summary.resources.is_empty());
        assert!(summary.providers.is_empty());
        assert!(summary.provider_status.is_empty());
    }

    /// Stub whose scan time DECREASES with its index, so a fast provider
    /// finishes before a slow one listed earlier. This is the shape that
    /// made the old `idx + 1` counter report out-of-order progress.
    struct ReverseSpeedProvider {
        tag: &'static str,
        slices: usize,
        delay_ms: u64,
    }

    impl Provider for ReverseSpeedProvider {
        fn id(&self) -> &'static str {
            self.tag
        }
        fn name(&self) -> &'static str {
            "Reverse-speed stub"
        }
        fn default_safety(&self) -> SafetyLevel {
            SafetyLevel::Safe
        }

        fn measure(&self, _path: &Path) -> Option<u64> {
            None
        }
        fn cleanup_action(&self, path: &Path) -> devclean_providers::CleanupAction {
            devclean_providers::CleanupAction::RemoveDir(path.to_path_buf())
        }
    }
    impl OwnScanner for ReverseSpeedProvider {
        fn scan(&self, _roots: &[PathBuf], _cancel: &AtomicBool) -> Vec<Resource> {
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            (0..self.slices)
                .map(|i| Resource {
                    id: String::new(),
                    provider: self.id().to_string(),
                    name: format!("{}-{i}", self.tag),
                    path: Path::new("/tmp").to_path_buf(),
                    size_bytes: 1,
                    reclaimable_bytes: 1,
                    apparent_bytes: None,
                    safety: SafetyLevel::Safe,
                    detail: None,
                    impact: None,
                    age_days: None,
                    activity: None,
                    last_commit_unix: None,
                    blocked_reason: None,
                    blocked_detail: None,
                    inode_bytes: Default::default(),
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn progress_done_counts_completions_and_is_monotonic() {
        // Listed slowest-first; the last one finishes first. The old
        // `idx + 1` counter would have emitted done=5 before done=1.
        let providers: Vec<Scannable> = vec![
            Scannable::Own(Arc::new(ReverseSpeedProvider {
                tag: "p0",
                slices: 1,
                delay_ms: 120,
            })),
            Scannable::Own(Arc::new(ReverseSpeedProvider {
                tag: "p1",
                slices: 1,
                delay_ms: 90,
            })),
            Scannable::Own(Arc::new(ReverseSpeedProvider {
                tag: "p2",
                slices: 1,
                delay_ms: 60,
            })),
            Scannable::Own(Arc::new(ReverseSpeedProvider {
                tag: "p3",
                slices: 1,
                delay_ms: 30,
            })),
            Scannable::Own(Arc::new(ReverseSpeedProvider {
                tag: "p4",
                slices: 1,
                delay_ms: 5,
            })),
        ];
        let mgr = ScanManager::with_config(providers, Duration::from_secs(60));

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        let cb: ProgressFn = Box::new(move |_p, done, total| {
            sink.lock().unwrap().push((done, total));
        });
        mgr.scan_all(
            vec![PathBuf::from("/tmp")],
            &[],
            &[],
            permissive(),
            Some(cb),
            None,
        )
        .await;

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 5, "one callback per provider, got {seen:?}");
        assert!(
            seen.iter().all(|(_, total)| *total == 5),
            "total must stay constant, got {seen:?}"
        );
        let dones: Vec<usize> = seen.iter().map(|(d, _)| *d).collect();
        assert_eq!(
            dones,
            vec![1, 2, 3, 4, 5],
            "done must count completions in order, got {dones:?}"
        );
    }

    /// v0.5.0: the UI needs to show WHICH provider is running, not only
    /// which ones finished. One `started` event per provider, and never
    /// for a provider that was disabled.
    #[tokio::test]
    async fn provider_started_fires_once_per_enabled_provider() {
        let providers: Vec<Scannable> = vec![
            Scannable::Own(Arc::new(SlowProvider {
                tag: "s0",
                slices: 1,
            })),
            Scannable::Own(Arc::new(SlowProvider {
                tag: "s1",
                slices: 1,
            })),
            Scannable::Own(Arc::new(SlowProvider {
                tag: "s2",
                slices: 1,
            })),
        ];
        let mgr = ScanManager::with_config(providers, Duration::from_secs(60));

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        let cb: StartedFn = Box::new(move |p| sink.lock().unwrap().push(p.to_string()));
        mgr.scan_all(
            vec![PathBuf::from("/tmp")],
            &[],
            &["s1".to_string()],
            permissive(),
            None,
            Some(cb),
        )
        .await;

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "only the enabled providers: {seen:?}");
        assert!(seen.contains(&"s0".to_string()));
        assert!(seen.contains(&"s2".to_string()));
        assert!(
            !seen.contains(&"s1".to_string()),
            "a disabled provider is silent"
        );
    }

    #[tokio::test]
    async fn cancelled_providers_still_emit_progress() {
        // A cancel before the fan-out runs: every provider takes the early
        // exit, and each must still tick the bar or it stalls forever.
        let providers: Vec<Scannable> = (0..3)
            .map(|i| {
                Scannable::Own(Arc::new(SlowProvider {
                    tag: if i == 0 { "s0" } else { "s1" },
                    slices: 50,
                }) as Arc<dyn OwnScanner>)
            })
            .collect();
        let mgr = Arc::new(ScanManager::with_config(providers, Duration::from_secs(60)));
        mgr.cancel();
        let runner = Arc::clone(&mgr);

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        let cb: ProgressFn = Box::new(move |_p, done, total| {
            sink.lock().unwrap().push((done, total));
        });
        runner
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                Some(cb),
                None,
            )
            .await;

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3, "cancel must not swallow callbacks: {seen:?}");
        assert_eq!(
            seen.iter().map(|(d, _)| *d).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn every_provider_prefix_is_unique() {
        // Counters are per-provider, so two providers sharing a prefix
        // hand out the SAME id. The id-keyed state map then resolves one
        // provider's row to the other provider's path — a cleanup started
        // from what the user saw would delete something else. Every
        // registered provider must therefore own its prefix, and no
        // registered provider may sit on the stub fallback.
        let providers = all_providers();
        let mut seen: HashMap<&str, &str> = HashMap::new();
        for p in &providers {
            let id = p.provider().id();
            let prefix = short_prefix(id);
            assert_ne!(
                prefix, "xx",
                "provider {} has no prefix in short_prefix",
                id
            );
            if let Some(previous) = seen.insert(prefix, id) {
                panic!("prefix {prefix} is shared by {previous} and {}", id);
            }
        }
        assert_eq!(seen.len(), providers.len());
    }

    #[tokio::test]
    async fn providers_that_once_shared_a_prefix_never_share_an_id() {
        // Five real provider ids all used to map to `xx`, so each of their
        // first resources was `xx:0000`. Scanned together, the state map
        // kept only the last one and the UI's selection resolved ids across
        // providers. Every id must be unique within one scan.
        let ids = [
            "global_cache",
            "docker_pruned",
            "opencode_fs",
            "claude",
            "opencode_db",
        ];
        let providers: Vec<Scannable> = ids
            .iter()
            .map(|id| {
                Scannable::Own(Arc::new(SlowProvider { tag: id, slices: 2 }) as Arc<dyn OwnScanner>)
            })
            .collect();
        let mgr = ScanManager::with_config(providers, Duration::from_secs(60));
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/tmp")],
                &[],
                &[],
                permissive(),
                None,
                None,
            )
            .await;
        let unique: std::collections::HashSet<&str> =
            summary.resources.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            unique.len(),
            summary.resources.len(),
            "duplicate ids in one scan: {:?}",
            summary.resources.iter().map(|r| &r.id).collect::<Vec<_>>()
        );
        assert_eq!(summary.resources.len(), 10, "2 resources × 5 providers");
    }

    /// Wave D6: two resources sharing an inode are counted ONCE in
    /// `unique_bytes` (first-wins), while per-artifact figures stay as they
    /// were; a TARGETED rescan reports `None`, because one provider's rows
    /// cannot measure a whole-scan figure.
    #[tokio::test]
    async fn unique_bytes_counts_a_shared_inode_once_and_a_targeted_scan_reports_none() {
        struct SharedInodeStub;
        impl Provider for SharedInodeStub {
            fn id(&self) -> &'static str {
                "shared_inode_stub"
            }
            fn name(&self) -> &'static str {
                "Shared-inode stub"
            }
            fn default_safety(&self) -> SafetyLevel {
                SafetyLevel::Safe
            }
            fn measure(&self, _path: &Path) -> Option<u64> {
                None
            }
            fn cleanup_action(&self, path: &Path) -> devclean_providers::CleanupAction {
                devclean_providers::CleanupAction::RemoveDir(path.to_path_buf())
            }
        }
        impl OwnScanner for SharedInodeStub {
            fn scan(&self, _roots: &[PathBuf], _cancel: &AtomicBool) -> Vec<Resource> {
                let row = |name: &str, size: u64, map: &[((u64, u64), u64)]| Resource {
                    id: String::new(),
                    provider: "shared_inode_stub".to_string(),
                    name: name.to_string(),
                    path: PathBuf::from(format!("/nonexistent/{name}")),
                    size_bytes: size,
                    reclaimable_bytes: size,
                    apparent_bytes: None,
                    safety: SafetyLevel::Safe,
                    detail: None,
                    impact: None,
                    age_days: None,
                    activity: None,
                    last_commit_unix: None,
                    blocked_reason: None,
                    blocked_detail: None,
                    inode_bytes: map.iter().copied().collect(),
                };
                vec![
                    // Inode (7,7) appears in BOTH rows: 1000 bytes, counted
                    // once by the fold. Row sizes are unchanged.
                    row("a", 1000, &[((7, 7), 1000)]),
                    row("b", 1500, &[((7, 7), 1000), ((8, 8), 500)]),
                ]
            }
        }

        let mgr = ScanManager::with_config(
            vec![Scannable::Own(Arc::new(SharedInodeStub))],
            Duration::from_secs(60),
        );
        let full = mgr
            .scan_all(vec![], &[], &[], permissive(), None, None)
            .await;
        assert_eq!(full.total_bytes, 2500, "per-artifact figures unchanged");
        assert_eq!(
            full.unique_bytes,
            Some(1500),
            "1000 (shared, once) + 500 (distinct)"
        );
        assert!(full.unique_bytes.unwrap() <= full.total_bytes);
        // The keys are cleared once folded: they never reach the cache or
        // any payload derived from this summary.
        assert!(full.resources.iter().all(|r| r.inode_bytes.is_empty()));

        // Targeted: not measurable, honestly `None`.
        let one = mgr
            .scan_one("shared_inode_stub", vec![], &[], permissive(), None, None)
            .await;
        assert_eq!(one.unique_bytes, None, "a partial scan cannot measure it");
    }

    /// G-SCAN-05 for the SHARED walk: the three tree rules ride one
    /// traversal, but the UI must still see one `scan_provider_started`
    /// and one `scan_progress` per provider, with `total` counting each of
    /// them exactly once.
    #[tokio::test]
    async fn the_shared_walk_reports_once_per_tree_provider() {
        let providers: Vec<Scannable> = vec![
            Scannable::Tree(Arc::new(NodeModulesProvider)),
            Scannable::Tree(Arc::new(RustTargetProvider)),
            Scannable::Tree(Arc::new(PythonCacheProvider)),
        ];
        let mgr = ScanManager::with_config(providers, Duration::from_secs(60));

        let started_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = std::sync::Arc::clone(&started_sink);
        let p2 = std::sync::Arc::clone(&progress_sink);
        let on_started: StartedFn = Box::new(move |id| s2.lock().unwrap().push(id.to_string()));
        let on_progress: ProgressFn = Box::new(move |id, done, total| {
            p2.lock().unwrap().push((id.to_string(), done, total));
        });
        let root = std::env::temp_dir().join(format!("devclean-tree-prog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        mgr.scan_all(
            vec![root.clone()],
            &[],
            &[],
            permissive(),
            Some(on_progress),
            Some(on_started),
        )
        .await;
        let _ = std::fs::remove_dir_all(&root);

        let mut started = started_sink.lock().unwrap().clone();
        started.sort();
        assert_eq!(
            started,
            vec![
                "node_modules".to_string(),
                "python_cache".to_string(),
                "rust_target".to_string()
            ],
            "one started per tree provider, got {started:?}"
        );

        let progress = progress_sink.lock().unwrap().clone();
        assert_eq!(
            progress.len(),
            3,
            "one progress tick per rule: {progress:?}"
        );
        let mut ids: Vec<&str> = progress.iter().map(|(id, ..)| id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            vec!["node_modules", "python_cache", "rust_target"],
            "ticks must be attributed to their own provider"
        );
        assert!(
            progress.iter().all(|(_, _, total)| *total == 3),
            "total must count every active provider once: {progress:?}"
        );
        let mut dones: Vec<usize> = progress.iter().map(|(_, done, _)| *done).collect();
        dones.sort();
        assert_eq!(
            dones,
            vec![1, 2, 3],
            "done counts completions: {progress:?}"
        );
    }

    /// The shared walk must tick the bar even when the run is cancelled
    /// before it starts — the UI would otherwise stall below 3/3 forever.
    #[tokio::test]
    async fn a_cancelled_shared_walk_still_ticks_every_tree_provider() {
        let providers: Vec<Scannable> = vec![
            Scannable::Tree(Arc::new(NodeModulesProvider)),
            Scannable::Tree(Arc::new(RustTargetProvider)),
            Scannable::Tree(Arc::new(PythonCacheProvider)),
        ];
        let mgr = ScanManager::with_config(providers, Duration::from_secs(60));
        mgr.cancel();

        let started_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = std::sync::Arc::clone(&started_sink);
        let p2 = std::sync::Arc::clone(&progress_sink);
        let on_started: StartedFn = Box::new(move |id| s2.lock().unwrap().push(id.to_string()));
        let on_progress: ProgressFn = Box::new(move |id, done, total| {
            p2.lock().unwrap().push((id.to_string(), done, total));
        });
        let summary = mgr
            .scan_all(
                vec![PathBuf::from("/definitely/not/a/real/root")],
                &[],
                &[],
                permissive(),
                Some(on_progress),
                Some(on_started),
            )
            .await;
        assert!(
            summary.resources.is_empty(),
            "a cancelled walk reports nothing"
        );
        assert_eq!(
            started_sink.lock().unwrap().len(),
            3,
            "started fires for every tree provider even when cancelled"
        );
        let progress = progress_sink.lock().unwrap().clone();
        assert_eq!(progress.len(), 3, "bar must not stall: {progress:?}");
        assert!(progress.iter().all(|(_, _, t)| *t == 3));
        let mut dones: Vec<usize> = progress.iter().map(|(_, d, _)| *d).collect();
        dones.sort();
        assert_eq!(dones, vec![1, 2, 3]);
    }

    /// Own and tree providers share ONE progress bar: a run with both kinds
    /// counts every provider exactly once across the two task shapes.
    #[tokio::test]
    async fn own_and_tree_providers_share_one_progress_total() {
        let providers: Vec<Scannable> = vec![
            Scannable::Own(Arc::new(SlowProvider {
                tag: "own0",
                slices: 1,
            })),
            Scannable::Tree(Arc::new(NodeModulesProvider)),
            Scannable::Tree(Arc::new(PythonCacheProvider)),
        ];
        let mgr = ScanManager::with_config(providers, Duration::from_secs(60));

        let progress_sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let p2 = std::sync::Arc::clone(&progress_sink);
        let on_progress: ProgressFn = Box::new(move |id, done, total| {
            p2.lock().unwrap().push((id.to_string(), done, total));
        });
        let root = std::env::temp_dir().join(format!("devclean-mixed-prog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        mgr.scan_all(
            vec![root.clone()],
            &[],
            &[],
            permissive(),
            Some(on_progress),
            None,
        )
        .await;
        let _ = std::fs::remove_dir_all(&root);

        let progress = progress_sink.lock().unwrap().clone();
        assert_eq!(progress.len(), 3, "1 own + 2 tree ticks: {progress:?}");
        assert!(
            progress.iter().all(|(_, _, total)| *total == 3),
            "both task shapes count into the same total: {progress:?}"
        );
        let mut dones: Vec<usize> = progress.iter().map(|(_, done, _)| *done).collect();
        dones.sort();
        assert_eq!(dones, vec![1, 2, 3]);
    }
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;

    /// The fan-out width is a measured decision, not a preference: changing it
    /// silently would trade disk behaviour nobody asked for. This pins the
    /// default so a change has to be deliberate (and benchmarked).
    #[test]
    fn the_default_fan_out_is_four() {
        assert_eq!(DEFAULT_SCAN_CONCURRENCY, 4);
        assert_eq!(ScanManager::default().max_concurrent(), 4);
    }

    #[test]
    fn a_zero_width_would_deadlock_and_is_clamped_away() {
        let m = ScanManager::with_concurrency(all_providers(), Duration::from_secs(1), 0);
        assert!(
            m.max_concurrent() >= 1,
            "a semaphore of 0 would never let a provider scan"
        );
    }

    #[test]
    fn the_width_is_whatever_the_caller_asked_for() {
        let m = ScanManager::with_concurrency(all_providers(), Duration::from_secs(1), 8);
        assert_eq!(m.max_concurrent(), 8);
    }
}
