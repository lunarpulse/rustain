//! The learned effort store (Story 22.1b, D11): what a provider taught rustain
//! about one model's effort, kept apart from the discovery snapshot (which every
//! refresh overwrites).
//!
//! - **Scoped.** An entry is keyed by provider, wire model, dialect and the opaque
//!   endpoint-and-credential scope digest (`model_catalog_cache::request_scope`);
//!   another account, key or base URL never sees it.
//! - **Expiring.** 30 days (D11), then dropped. Retired at once when the discovery
//!   fact of the model changed since it was learned.
//! - **Bounded.** At most [`MAX_ENTRIES`] entries (oldest evicted), a file larger
//!   than [`MAX_FILE_BYTES`] is ignored, and nothing but numbers, enum ids and
//!   short fixed strings is written: never a rejection body, a prompt or a secret.
//! - **Operator-owned.** One file in the data directory (outside any workspace),
//!   written atomically with mode 0600.
//!
//! Lookups are in memory; the file is read once and merged back on every write so
//! a second process's facts are not dropped.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use parking_lot::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::domain::models::reasoning::{
    CapabilitySource, Effort, EffortSet, ReasoningCapability, ReasoningFact, ReasoningSupport,
};

pub const STORE_VERSION: u32 = 1;
pub const MAX_ENTRIES: usize = 256;
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// D11: learned facts expire after 30 days.
pub const EXPIRY_SECS: u64 = 30 * 24 * 60 * 60;
const FILE_NAME: &str = "effort_learned.json";
/// Longest provider/model/matcher text stored (names, never bodies).
const MAX_TEXT: usize = 128;

/// What identifies one learned fact.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LearnKey {
    pub provider: String,
    /// Opaque endpoint + credential digest.
    pub scope: String,
    /// The model id the request sent.
    pub model: String,
    /// `chat` or `responses`.
    pub dialect: &'static str,
}

impl LearnKey {
    fn id(&self) -> String {
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.scope, self.provider, self.model, self.dialect
        )
    }
}

/// The stored shape of a learned capability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LearnedFact {
    Levels {
        efforts: Vec<Effort>,
        can_disable: bool,
    },
    ControlUnsupported,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    scope: String,
    provider: String,
    model: String,
    dialect: String,
    fact: LearnedFact,
    /// Provenance: the matcher that produced it and how it was established.
    matcher: String,
    inferred: bool,
    learned_at: u64,
    expires_at: u64,
    /// The catalogue fact of the model when this was learned; a later change
    /// retires the entry.
    catalogue: Option<ReasoningFact>,
}

#[derive(Debug, Serialize, Deserialize)]
struct File {
    version: u32,
    entries: Vec<Entry>,
}

/// The process's view of the store plus its file.
#[derive(Debug)]
pub struct LearnedStore {
    path: Option<PathBuf>,
    entries: Mutex<BTreeMap<String, Entry>>,
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl LearnedStore {
    /// The process-wide store at `<data dir>/effort_learned.json`. A data
    /// directory that cannot be resolved leaves it memory-only.
    pub fn global() -> Arc<LearnedStore> {
        static GLOBAL: LazyLock<Arc<LearnedStore>> = LazyLock::new(|| {
            let path = crate::infrastructure::paths::data_dir_path()
                .ok()
                .map(|dir| dir.join(FILE_NAME));
            Arc::new(LearnedStore::open(path))
        });
        GLOBAL.clone()
    }

    /// A store over `path` (`None` = memory only). A missing, oversized, corrupt
    /// or wrong-version file reads as empty.
    pub fn open(path: Option<PathBuf>) -> Self {
        let entries = path
            .as_deref()
            .map(load_file)
            .unwrap_or_default()
            .into_iter()
            .map(|entry| (entry_id(&entry), entry))
            .collect();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        self.entries.lock()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The learned fact for `key`, if one is unexpired and the model's catalogue
    /// fact (`catalogue`, as the layers below this one say it now) is the one it
    /// was learned against. An expired or retired entry is dropped.
    pub fn lookup(
        &self,
        key: &LearnKey,
        catalogue: Option<&ReasoningFact>,
    ) -> Option<ReasoningFact> {
        self.lookup_at(key, catalogue, now_unix())
    }

    pub fn lookup_at(
        &self,
        key: &LearnKey,
        catalogue: Option<&ReasoningFact>,
        now: u64,
    ) -> Option<ReasoningFact> {
        let id = key.id();
        let mut entries = self.lock();
        let entry = entries.get(&id)?;
        if entry.expires_at <= now || entry.catalogue.as_ref() != catalogue {
            entries.remove(&id);
            return None;
        }
        Some(ReasoningFact::new(
            match &entry.fact {
                LearnedFact::Levels {
                    efforts,
                    can_disable,
                } => ReasoningCapability::Reasoning(ReasoningSupport {
                    efforts: EffortSet::of(efforts.iter().copied()),
                    default: None,
                    mechanism: None,
                    can_disable: *can_disable,
                }),
                // No tier is selectable: the resolver publishes it as such.
                LearnedFact::ControlUnsupported => {
                    ReasoningCapability::Reasoning(ReasoningSupport {
                        efforts: EffortSet::default(),
                        default: None,
                        mechanism: None,
                        can_disable: false,
                    })
                }
            },
            CapabilitySource::Learned,
        ))
    }

    /// Record a fact learned after an accepted corrected send, and persist it.
    pub fn record(
        &self,
        key: &LearnKey,
        fact: LearnedFact,
        matcher: &str,
        inferred: bool,
        catalogue: Option<ReasoningFact>,
    ) {
        self.record_at(key, fact, matcher, inferred, catalogue, now_unix());
    }

    pub fn record_at(
        &self,
        key: &LearnKey,
        fact: LearnedFact,
        matcher: &str,
        inferred: bool,
        catalogue: Option<ReasoningFact>,
        now: u64,
    ) {
        let entry = Entry {
            scope: clip(&key.scope),
            provider: clip(&key.provider),
            model: clip(&key.model),
            dialect: key.dialect.to_owned(),
            fact,
            matcher: clip(matcher),
            inferred,
            learned_at: now,
            expires_at: now.saturating_add(EXPIRY_SECS),
            catalogue,
        };
        let mut entries = self.lock();
        entries.insert(key.id(), entry);
        // Merge another process's facts before bounding and writing.
        if let Some(path) = &self.path {
            for other in load_file(path) {
                entries.entry(entry_id(&other)).or_insert(other);
            }
        }
        entries.retain(|_, e| e.expires_at > now);
        while entries.len() > MAX_ENTRIES {
            let oldest = entries
                .iter()
                .min_by_key(|(_, e)| e.learned_at)
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => entries.remove(&id),
                None => break,
            };
        }
        self.persist(&entries);
    }

    /// Forget one model's fact (the "clear learned" action of the effort panel).
    pub fn clear(&self, key: &LearnKey) -> bool {
        let mut entries = self.lock();
        let had = entries.remove(&key.id()).is_some();
        if had {
            self.persist(&entries);
        }
        had
    }

    /// Forget everything learned.
    pub fn clear_all(&self) {
        let mut entries = self.lock();
        entries.clear();
        self.persist(&entries);
    }

    fn persist(&self, entries: &BTreeMap<String, Entry>) {
        let Some(path) = &self.path else { return };
        let file = File {
            version: STORE_VERSION,
            entries: entries.values().cloned().collect(),
        };
        let Ok(json) = serde_json::to_vec(&file) else {
            return;
        };
        if let Err(error) = write_private(path, &json) {
            // The fact stays in memory for this process; never fatal to a turn.
            tracing::warn!(kind = ?error.kind(), "could not persist the learned effort store");
        }
    }
}

fn entry_id(entry: &Entry) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}",
        entry.scope, entry.provider, entry.model, entry.dialect
    )
}

fn load_file(path: &std::path::Path) -> Vec<Entry> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    match serde_json::from_str::<File>(&text) {
        Ok(file) if file.version == STORE_VERSION => {
            file.entries.into_iter().take(MAX_ENTRIES).collect()
        }
        _ => Vec::new(),
    }
}

fn write_private(path: &std::path::Path, json: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!("{FILE_NAME}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(json)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(scope: &str) -> LearnKey {
        LearnKey {
            provider: "openai".into(),
            scope: scope.into(),
            model: "gpt-x".into(),
            dialect: "chat",
        }
    }

    fn levels() -> LearnedFact {
        LearnedFact::Levels {
            efforts: vec![Effort::Low, Effort::High],
            can_disable: false,
        }
    }

    fn support(fact: ReasoningFact) -> ReasoningSupport {
        match fact.capability {
            ReasoningCapability::Reasoning(support) => support,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn story22_1b_a_learned_fact_is_reused_survives_a_restart_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let store = LearnedStore::open(Some(path.clone()));
        assert!(store.lookup_at(&key("s"), None, 100).is_none());
        store.record_at(&key("s"), levels(), "m", false, None, 100);
        let got = store.lookup_at(&key("s"), None, 101).unwrap();
        assert_eq!(got.source, CapabilitySource::Learned);
        assert_eq!(
            support(got).efforts,
            EffortSet::of([Effort::Low, Effort::High])
        );
        // A restart reads it back from the file.
        let again = LearnedStore::open(Some(path));
        assert!(again.lookup_at(&key("s"), None, 200).is_some());
        // 30 days on, it is gone — and stays gone.
        assert!(
            again
                .lookup_at(&key("s"), None, 100 + EXPIRY_SECS)
                .is_none()
        );
        assert!(again.is_empty());
    }

    #[test]
    fn story22_1b_scope_provider_model_and_dialect_all_separate_facts() {
        let store = LearnedStore::open(None);
        store.record_at(&key("a"), levels(), "m", false, None, 1);
        assert!(
            store.lookup_at(&key("b"), None, 2).is_none(),
            "another credential scope"
        );
        let mut other = key("a");
        other.model = "gpt-y".into();
        assert!(store.lookup_at(&other, None, 2).is_none());
        let mut other = key("a");
        other.dialect = "responses";
        assert!(store.lookup_at(&other, None, 2).is_none());
        let mut other = key("a");
        other.provider = "xai".into();
        assert!(store.lookup_at(&other, None, 2).is_none());
        assert!(store.lookup_at(&key("a"), None, 2).is_some());
    }

    #[test]
    fn story22_1b_a_discovery_change_retires_the_fact() {
        let store = LearnedStore::open(None);
        let before = ReasoningFact::new(
            ReasoningCapability::NonReasoning,
            CapabilitySource::Discovered,
        );
        store.record_at(&key("a"), levels(), "m", false, Some(before), 1);
        assert!(store.lookup_at(&key("a"), Some(&before), 2).is_some());
        let after = ReasoningFact::new(
            ReasoningCapability::Reasoning(ReasoningSupport {
                efforts: EffortSet::of([Effort::Low]),
                default: None,
                mechanism: None,
                can_disable: true,
            }),
            CapabilitySource::Discovered,
        );
        assert!(store.lookup_at(&key("a"), Some(&after), 3).is_none());
        assert!(store.is_empty(), "retired, not merely hidden");
    }

    #[test]
    fn story22_1b_the_store_is_size_bounded_and_evicts_the_oldest() {
        let store = LearnedStore::open(None);
        for i in 0..(MAX_ENTRIES as u64 + 10) {
            store.record_at(&key(&format!("s{i}")), levels(), "m", false, None, 10 + i);
        }
        assert_eq!(store.len(), MAX_ENTRIES);
        assert!(
            store.lookup_at(&key("s0"), None, 1000).is_none(),
            "the oldest went first"
        );
        assert!(
            store
                .lookup_at(&key(&format!("s{}", MAX_ENTRIES + 9)), None, 1000)
                .is_some()
        );
    }

    #[test]
    fn story22_1b_an_oversized_corrupt_or_foreign_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, vec![b' '; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        assert!(LearnedStore::open(Some(path.clone())).is_empty());
        std::fs::write(&path, "{not json").unwrap();
        assert!(LearnedStore::open(Some(path.clone())).is_empty());
        std::fs::write(&path, r#"{"version":99,"entries":[]}"#).unwrap();
        assert!(LearnedStore::open(Some(path)).is_empty());
    }

    #[test]
    fn story22_1b_the_file_is_private_and_holds_no_provider_text_or_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(FILE_NAME);
        let store = LearnedStore::open(Some(path.clone()));
        let long = "x".repeat(10 * MAX_TEXT);
        store.record_at(
            &LearnKey {
                provider: long.clone(),
                scope: "0123456789abcdef".into(),
                model: "m".into(),
                dialect: "chat",
            },
            LearnedFact::ControlUnsupported,
            &long,
            true,
            None,
            5,
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.len() < 2048, "stored text is clipped: {}", text.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn story22_1b_clear_forgets_one_or_all() {
        let store = LearnedStore::open(None);
        store.record_at(&key("a"), levels(), "m", false, None, 1);
        store.record_at(&key("b"), levels(), "m", false, None, 1);
        assert!(store.clear(&key("a")));
        assert!(!store.clear(&key("a")));
        assert_eq!(store.len(), 1);
        store.clear_all();
        assert!(store.is_empty());
    }

    #[test]
    fn story22_1b_a_write_keeps_another_process_facts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let first = LearnedStore::open(Some(path.clone()));
        let second = LearnedStore::open(Some(path.clone()));
        first.record_at(&key("a"), levels(), "m", false, None, 1);
        second.record_at(&key("b"), levels(), "m", false, None, 2);
        let merged = LearnedStore::open(Some(path));
        assert!(merged.lookup_at(&key("a"), None, 3).is_some());
        assert!(merged.lookup_at(&key("b"), None, 3).is_some());
    }
}
