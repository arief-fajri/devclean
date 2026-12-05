//! DevClean core: shared types, safety gate, and system helpers.
//!
//! This crate must stay dependency-light and must NOT depend on any other
//! DevClean crate. The dependency direction is:
//!
//! ```text
//! core <- providers <- scanner / cleanup <- src-tauri <- UI
//! ```

pub mod format;
pub mod limits;
pub mod policy;
pub mod preview_token;
pub mod provider_context;
pub mod safety;
pub mod settings;
pub mod system;
pub mod types;

pub use format::{format_age, format_bytes};
pub use limits::{
    CLEANUP_COMMAND_TIMEOUT, DOCKER_PROBE_TIMEOUT, PREVIEW_TIMEOUT, PROVIDER_COMMAND_TIMEOUT,
    PROVIDER_SCAN_TIMEOUT, UPDATE_CHECK_TIMEOUT, UPDATE_DOWNLOAD_TIMEOUT,
};
pub use policy::{block_reason_for, stamp_blocked_reason, PolicyInputs};
pub use preview_token::{authorize, GateError, PreviewToken, PREVIEW_TTL_SECS};
pub use provider_context::{OpencodeHistoryPolicy, ProviderContext};

pub use safety::{SafetyError, SafetyValidator};
pub use settings::{DockerPruneScope, Settings, ThemeMode};
pub use system::{
    app_data_dir, available_bytes, default_scan_roots, detect_scan_roots, home_dir, platform_name,
    ScanRootCandidate,
};
pub use types::{
    composite_age_days, Activity, BlockReason, CachedScan, CleanupPreview, CleanupPreviewItem,
    CleanupResult, CleanupRun, CleanupStatus, DiskFree, HistoryEntry, ProviderInfo, ProviderStatus,
    ProviderStatusKind, ProviderSummary, Resource, ResourceImpact, SafetyLevel, ScanSummary,
    Sizing, UpdatePhase, UpdateStatus,
};
