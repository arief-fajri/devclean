//! Per-provider policy that providers need but [`crate::Settings`] owns.
//!
//! A provider is a stateless unit constructed once (the scanner keeps its
//! `Arc`s), while settings change at runtime. Passing this context into the
//! scan/cleanup calls — rather than baking it into the provider at
//! construction — keeps one provider instance correct for every settings
//! value.
//!
//! Only `opencode_db` needs it today. Keeping it as a distinct, `Copy`
//! struct means the rest of the provider surface stays unchanged: the trait
//! methods that take it have defaults which ignore it.

/// How much opencode conversation history `opencode_db` may delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpencodeHistoryPolicy {
    /// Delete sessions whose `time_updated` is older than this many days.
    /// Ignored when `delete_all` is set.
    pub retention_days: u32,
    /// Delete every session, regardless of age. Dangerous and explicit; the
    /// provider's consequence string says so.
    pub delete_all: bool,
    /// Also delete event/message/part rows whose session no longer exists
    /// (orphans). These are not listed by opencode and cannot be resumed,
    /// but they are the bulk of a long-lived database.
    pub sweep_orphans: bool,
}

impl Default for OpencodeHistoryPolicy {
    fn default() -> Self {
        Self {
            retention_days: 30,
            delete_all: false,
            sweep_orphans: false,
        }
    }
}

impl OpencodeHistoryPolicy {
    /// Cutoff in Unix milliseconds matching opencode's schema.
    pub fn cutoff_millis(&self, now_millis: i64) -> i64 {
        if self.delete_all {
            // `time_updated < i64::MAX` matches every real row, including
            // sessions updated in the same millisecond as the cleanup.
            i64::MAX
        } else {
            // Retention 0 would mean "delete everything"; that is what
            // `delete_all` is for. Clamp so a zero in a settings file cannot
            // silently become an all-history wipe.
            let days = self.retention_days.max(1);
            now_millis.saturating_sub(i64::from(days).saturating_mul(86_400_000))
        }
    }
}

/// Everything a configured provider needs at call time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProviderContext {
    pub opencode: OpencodeHistoryPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_retention_is_thirty_days() {
        let p = OpencodeHistoryPolicy::default();
        assert_eq!(p.retention_days, 30);
        assert!(!p.delete_all);
        assert!(!p.sweep_orphans);
    }

    #[test]
    fn cutoff_is_milliseconds_and_delete_all_matches_everything() {
        let p = OpencodeHistoryPolicy {
            retention_days: 7,
            ..OpencodeHistoryPolicy::default()
        };
        assert_eq!(
            p.cutoff_millis(10_000_000_000),
            10_000_000_000 - 7 * 86_400_000
        );

        let zero = OpencodeHistoryPolicy {
            retention_days: 0,
            ..OpencodeHistoryPolicy::default()
        };
        assert_eq!(
            zero.cutoff_millis(10_000_000_000),
            10_000_000_000 - 86_400_000,
            "zero retention must not become an all-history wipe"
        );

        let all = OpencodeHistoryPolicy {
            delete_all: true,
            ..OpencodeHistoryPolicy::default()
        };
        assert_eq!(all.cutoff_millis(10_000_000_000), i64::MAX);
    }
}
