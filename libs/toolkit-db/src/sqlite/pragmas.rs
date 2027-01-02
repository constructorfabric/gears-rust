//! `SQLite` PRAGMA parameter handling with typed enums.

use std::collections::HashMap;

/// `SQLite` journal mode options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalMode {
    /// `journal_mode=DELETE`: rollback journal is deleted after each transaction.
    Delete,
    /// `journal_mode=WAL`: write-ahead logging.
    Wal,
    /// `journal_mode=MEMORY`: rollback journal is kept in memory.
    Memory,
    /// `journal_mode=TRUNCATE`: rollback journal is truncated to zero length instead of deleted.
    Truncate,
    /// `journal_mode=PERSIST`: rollback journal header is zeroed instead of deleted.
    Persist,
    /// `journal_mode=OFF`: no rollback journal is kept.
    Off,
}

impl JournalMode {
    /// Parse from string (case-insensitive).
    pub(crate) fn from_str(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "DELETE" => Some(JournalMode::Delete),
            "WAL" => Some(JournalMode::Wal),
            "MEMORY" => Some(JournalMode::Memory),
            "TRUNCATE" => Some(JournalMode::Truncate),
            "PERSIST" => Some(JournalMode::Persist),
            "OFF" => Some(JournalMode::Off),
            _ => None,
        }
    }
}

/// `SQLite` synchronous mode options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncMode {
    /// `synchronous=OFF`: no syncing; fastest but risks corruption on power loss.
    Off,
    /// `synchronous=NORMAL`: sync at the most critical moments only.
    Normal,
    /// `synchronous=FULL`: sync after every critical write for maximum durability.
    Full,
    /// `synchronous=EXTRA`: like `FULL`, additionally syncing the directory after journal removal.
    Extra,
}

impl SyncMode {
    /// Parse from string (case-insensitive).
    fn from_str(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "OFF" => Some(SyncMode::Off),
            "NORMAL" => Some(SyncMode::Normal),
            "FULL" => Some(SyncMode::Full),
            "EXTRA" => Some(SyncMode::Extra),
            _ => None,
        }
    }
}

/// How toolkit-db begins a `SQLite` transaction that may write (`transaction_mode`).
///
/// Not a PRAGMA: toolkit-db reads it from the DSN like one and strips it before connecting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransactionMode {
    /// `transaction_mode=deferred` (the default): a plain `BEGIN`, which takes no lock until the
    /// first statement. A transaction that reads and then writes fails at once with
    /// `SQLITE_BUSY` while another connection holds the write lock; `busy_timeout` does not apply.
    #[default]
    Deferred,
    /// `transaction_mode=immediate`: `BEGIN IMMEDIATE`, which takes the write lock up front and
    /// waits for it under `busy_timeout`, so concurrent writers queue instead of failing.
    Immediate,
}

impl TransactionMode {
    /// Parse from string (case-insensitive); the one parser for the DSN and `params` paths.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "DEFERRED" => Some(TransactionMode::Deferred),
            "IMMEDIATE" => Some(TransactionMode::Immediate),
            _ => None,
        }
    }
}

/// How a `SQLite` database runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteSettings {
    /// Whether the database lives in memory, not in a file.
    pub in_memory: bool,
    /// The journal mode in effect. An in-memory database always reports `Memory`; a file can too.
    pub journal_mode: JournalMode,
    /// How a transaction that may write begins.
    pub transaction_mode: TransactionMode,
}

/// Parsed `SQLite` PRAGMA parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pragmas {
    /// Journal mode requested via the `journal_mode` parameter.
    pub journal_mode: Option<JournalMode>,
    /// Synchronous mode requested via the `synchronous` parameter.
    pub synchronous: Option<SyncMode>,
    /// Busy timeout in milliseconds requested via the `busy_timeout` parameter.
    pub busy_timeout_ms: Option<i64>,
    /// Compatibility: support legacy `wal=true|false|1|0`
    pub wal_toggle: Option<bool>,
}

impl Pragmas {
    /// Parse PRAGMA parameters from a key-value map.
    pub(crate) fn from_pairs(pairs: &HashMap<String, String>) -> Self {
        let mut pragmas = Pragmas::default();

        for (key, value) in pairs {
            match key.to_lowercase().as_str() {
                "journal_mode" => {
                    pragmas.journal_mode = Self::parse_journal_mode(value);
                }
                "synchronous" => {
                    pragmas.synchronous = Self::parse_synchronous(value);
                }
                "busy_timeout" => {
                    pragmas.busy_timeout_ms = Self::parse_busy_timeout(value);
                }
                "wal" => {
                    pragmas.wal_toggle = Self::parse_wal_toggle(value);
                }
                // Not a PRAGMA, and parsed strictly by the caller (`sqlite_pragma::transaction_mode`).
                "transaction_mode" => {}
                _ => {
                    tracing::debug!("Unknown SQLite PRAGMA parameter: {}", key);
                }
            }
        }

        pragmas
    }

    /// Parse `journal_mode` PRAGMA value.
    fn parse_journal_mode(value: &str) -> Option<JournalMode> {
        if let Some(mode) = JournalMode::from_str(value) {
            Some(mode)
        } else {
            tracing::warn!("Invalid 'journal_mode' PRAGMA value '{}', ignoring", value);
            None
        }
    }

    /// Parse synchronous PRAGMA value.
    fn parse_synchronous(value: &str) -> Option<SyncMode> {
        if let Some(mode) = SyncMode::from_str(value) {
            Some(mode)
        } else {
            tracing::warn!("Invalid 'synchronous' PRAGMA value '{}', ignoring", value);
            None
        }
    }

    /// Parse `busy_timeout` PRAGMA value.
    fn parse_busy_timeout(value: &str) -> Option<i64> {
        match value.parse::<i64>() {
            Ok(timeout) if timeout >= 0 => Some(timeout),
            _ => {
                tracing::warn!("Invalid 'busy_timeout' PRAGMA value '{}', ignoring", value);
                None
            }
        }
    }

    /// Parse wal PRAGMA value (legacy compatibility).
    fn parse_wal_toggle(value: &str) -> Option<bool> {
        match value.to_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => {
                tracing::warn!("Invalid 'wal' PRAGMA value '{}', ignoring", value);
                None
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_journal_mode_parsing() {
        assert_eq!(JournalMode::from_str("DELETE"), Some(JournalMode::Delete));
        assert_eq!(JournalMode::from_str("wal"), Some(JournalMode::Wal));
        assert_eq!(JournalMode::from_str("MEMORY"), Some(JournalMode::Memory));
        assert_eq!(JournalMode::from_str("invalid"), None);
    }

    #[test]
    fn test_sync_mode_parsing() {
        assert_eq!(SyncMode::from_str("OFF"), Some(SyncMode::Off));
        assert_eq!(SyncMode::from_str("normal"), Some(SyncMode::Normal));
        assert_eq!(SyncMode::from_str("FULL"), Some(SyncMode::Full));
        assert_eq!(SyncMode::from_str("invalid"), None);
    }

    #[test]
    fn test_pragmas_from_pairs() {
        let mut pairs = HashMap::new();
        pairs.insert("journal_mode".to_owned(), "WAL".to_owned());
        pairs.insert("synchronous".to_owned(), "NORMAL".to_owned());
        pairs.insert("busy_timeout".to_owned(), "5000".to_owned());
        pairs.insert("wal".to_owned(), "true".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);

        assert_eq!(pragmas.journal_mode, Some(JournalMode::Wal));
        assert_eq!(pragmas.synchronous, Some(SyncMode::Normal));
        assert_eq!(pragmas.busy_timeout_ms, Some(5000));
        assert_eq!(pragmas.wal_toggle, Some(true));
    }

    #[test]
    fn test_pragmas_invalid_values() {
        let mut pairs = HashMap::new();
        pairs.insert("journal_mode".to_owned(), "INVALID".to_owned());
        pairs.insert("synchronous".to_owned(), "INVALID".to_owned());
        pairs.insert("busy_timeout".to_owned(), "-1".to_owned());
        pairs.insert("wal".to_owned(), "maybe".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);

        assert_eq!(pragmas.journal_mode, None);
        assert_eq!(pragmas.synchronous, None);
        assert_eq!(pragmas.busy_timeout_ms, None);
        assert_eq!(pragmas.wal_toggle, None);
    }

    #[test]
    fn test_pragmas_case_insensitive() {
        let mut pairs = HashMap::new();
        pairs.insert("JOURNAL_MODE".to_owned(), "delete".to_owned());
        pairs.insert("SYNCHRONOUS".to_owned(), "off".to_owned());
        pairs.insert("WAL".to_owned(), "FALSE".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);

        assert_eq!(pragmas.journal_mode, Some(JournalMode::Delete));
        assert_eq!(pragmas.synchronous, Some(SyncMode::Off));
        assert_eq!(pragmas.wal_toggle, Some(false));
    }

    #[test]
    fn test_pragmas_unknown_keys() {
        let mut pairs = HashMap::new();
        pairs.insert("unknown_param".to_owned(), "value".to_owned());
        pairs.insert("journal_mode".to_owned(), "WAL".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);

        assert_eq!(pragmas.journal_mode, Some(JournalMode::Wal));
        // Unknown params should be ignored without error
    }

    #[test]
    fn test_pragmas_wal_numeric_toggle() {
        let mut pairs = HashMap::new();
        pairs.insert("wal".to_owned(), "1".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);
        assert_eq!(pragmas.wal_toggle, Some(true));

        let mut pairs = HashMap::new();
        pairs.insert("wal".to_owned(), "0".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);
        assert_eq!(pragmas.wal_toggle, Some(false));
    }

    #[test]
    fn test_transaction_mode_parsing() {
        assert_eq!(
            TransactionMode::parse("immediate"),
            Some(TransactionMode::Immediate)
        );
        assert_eq!(
            TransactionMode::parse("DEFERRED"),
            Some(TransactionMode::Deferred)
        );
        assert_eq!(TransactionMode::parse("exclusive"), None);
    }

    #[test]
    fn test_pragmas_busy_timeout_zero() {
        let mut pairs = HashMap::new();
        pairs.insert("busy_timeout".to_owned(), "0".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);
        assert_eq!(pragmas.busy_timeout_ms, Some(0));
    }

    #[test]
    fn test_pragmas_busy_timeout_invalid() {
        let mut pairs = HashMap::new();
        pairs.insert("busy_timeout".to_owned(), "not_a_number".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);
        assert_eq!(pragmas.busy_timeout_ms, None);
    }

    #[test]
    fn test_pragmas_partial_map() {
        let mut pairs = HashMap::new();
        pairs.insert("synchronous".to_owned(), "FULL".to_owned());

        let pragmas = Pragmas::from_pairs(&pairs);
        assert_eq!(pragmas.journal_mode, None);
        assert_eq!(pragmas.synchronous, Some(SyncMode::Full));
        assert_eq!(pragmas.busy_timeout_ms, None);
        assert_eq!(pragmas.wal_toggle, None);
    }

    #[test]
    fn test_pragmas_empty_map() {
        let pairs = HashMap::new();

        let pragmas = Pragmas::from_pairs(&pairs);
        assert_eq!(pragmas.journal_mode, None);
        assert_eq!(pragmas.synchronous, None);
        assert_eq!(pragmas.busy_timeout_ms, None);
        assert_eq!(pragmas.wal_toggle, None);
    }
}
