//! The learned effort store (Story 22.1b, D11): what a provider taught rustain
//! about one model's effort, kept apart from the discovery snapshot (which every
//! refresh overwrites).
//!
//! - **Scoped.** An entry is keyed by the SHA-256 of the whole tuple (provider,
//!   wire model, dialect and the opaque endpoint-and-credential scope digest of
//!   `model_catalog_cache::request_scope`); another account, key or base URL
//!   never sees it, and no clipping or separator can make two tuples collide.
//! - **Expiring.** 30 days (D11), then dropped. Retired at once when the discovery
//!   fact of the model changed since it was learned.
//! - **Bounded.** At most [`MAX_ENTRIES`] entries (oldest evicted); at most
//!   [`MAX_FILE_BYTES`] + 1 bytes of the file are ever read; nothing but numbers,
//!   enum ids and short fixed strings is written: never a rejection body, a
//!   prompt or a secret.
//! - **Operator-owned.** One file in the data directory (outside any workspace).
//!   It is opened once with `O_NOFOLLOW` and verified as a regular file by its
//!   descriptor; it is written through an exclusively created, private (0600),
//!   randomly named sibling and renamed over; mutations hold an exclusive lock on
//!   a stable sibling, reload the file and apply only the requested change, so a
//!   concurrent process's facts and clears are never undone.
//!
//! Lookups are in memory. The file is not opened until a store is first used,
//! and nothing uses it while no effort is requested.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use parking_lot::{Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::models::reasoning::{
    CapabilitySource, Effort, EffortSet, ReasoningCapability, ReasoningFact, ReasoningSupport,
};

pub const STORE_VERSION: u32 = 2;
pub const MAX_ENTRIES: usize = 256;
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// D11: learned facts expire after 30 days.
pub const EXPIRY_SECS: u64 = 30 * 24 * 60 * 60;
const FILE_NAME: &str = "effort_learned.json";
/// Longest provider/model/matcher text stored (names, never bodies).
const MAX_TEXT: usize = 128;
/// Bounded wait for the file lock (20 × 50 ms).
const LOCK_TRIES: u32 = 20;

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
    /// A digest of the full, unclipped tuple (length-prefixed fields).
    fn id(&self) -> String {
        let mut hash = Sha256::new();
        for part in [&self.scope, &self.provider, &self.model, self.dialect] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        hex::encode(hash.finalize())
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
    /// The server said the model does not think (Ollama, Story 22.4). A file
    /// holding one reads as empty to a build that predates it.
    NonReasoning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    /// [`LearnKey::id`].
    key: String,
    /// Names for a human reading the file; never used to look anything up.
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

/// The file. Entries are read one by one, so an entry that does not parse (or fails
/// its validation) is dropped alone. Facts of the kinds the first version of the
/// store knew live in `entries`; later kinds (`non_reasoning`) live in `extended`,
/// a section a reader that predates them ignores, so such a reader neither fails on
/// the file nor overwrites an unrelated fact it could read.
#[derive(Debug, Serialize, Deserialize)]
struct File {
    version: u32,
    entries: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extended: Vec<serde_json::Value>,
}

impl LearnedFact {
    /// Whether a reader of the first store version can hold this kind.
    fn is_base_kind(&self) -> bool {
        !matches!(self, LearnedFact::NonReasoning)
    }
}

/// What the reader sees of a file: the optional `extended` section is decoded on its
/// own, so a malformed one never discards the base facts beside it.
#[derive(Deserialize)]
struct Loaded {
    version: u32,
    entries: Vec<serde_json::Value>,
    #[serde(default)]
    extended: serde_json::Value,
}

/// Whether a loaded entry is well formed: a digest key, bounded text, a lifetime
/// no longer than the expiry D11 allows, and one that has begun (`learned_at` is
/// never in the future, so a hand-edited date cannot outlive the expiry).
fn valid(entry: &Entry, now: u64) -> bool {
    entry.learned_at <= now
        && entry.key.len() == 64
        && entry.key.bytes().all(|b| b.is_ascii_hexdigit())
        && [
            &entry.provider,
            &entry.model,
            &entry.dialect,
            &entry.matcher,
        ]
        .iter()
        .all(|text| text.chars().count() <= MAX_TEXT)
        && entry.learned_at <= entry.expires_at
        && entry.expires_at - entry.learned_at <= EXPIRY_SECS
        && match &entry.fact {
            LearnedFact::Levels { efforts, .. } => efforts.len() <= Effort::ALL.len(),
            LearnedFact::ControlUnsupported | LearnedFact::NonReasoning => true,
        }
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
    /// directory that cannot be resolved leaves it memory-only. The file is read
    /// when this is first called, which callers do only once an effort is in use.
    pub fn global() -> Arc<LearnedStore> {
        static GLOBAL: LazyLock<Arc<LearnedStore>> = LazyLock::new(|| {
            let path = crate::infrastructure::paths::data_dir_path()
                .ok()
                .map(|dir| dir.join(FILE_NAME));
            Arc::new(LearnedStore::open(path))
        });
        GLOBAL.clone()
    }

    /// A store over `path` (`None` = memory only). A missing, oversized, corrupt,
    /// linked or wrong-version file reads as empty.
    pub fn open(path: Option<PathBuf>) -> Self {
        let entries = path
            .as_deref()
            .map(load_file)
            .unwrap_or_default()
            .into_iter()
            .map(|entry| (entry.key.clone(), entry))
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
        if entry.expires_at <= now
            || entry.learned_at > now
            || entry.catalogue.as_ref() != catalogue
        {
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
                LearnedFact::NonReasoning => ReasoningCapability::NonReasoning,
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
        let id = key.id();
        let entry = Entry {
            key: id.clone(),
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
        self.mutate(Some(now), move |entries| {
            entries.insert(id, entry);
        });
    }

    /// Forget one model's fact (the "clear learned" action of the effort panel).
    pub fn clear(&self, key: &LearnKey) -> bool {
        let id = key.id();
        let had = self.lock().contains_key(&id);
        self.mutate(None, move |entries| {
            entries.remove(&id);
        });
        had
    }

    /// Forget everything learned.
    pub fn clear_all(&self) {
        self.mutate(None, BTreeMap::clear);
    }

    /// Apply exactly `change` to the file's current contents (under the file
    /// lock, after reloading it), bound the result, write it, and adopt it.
    /// `expire_at` (a recording's own time) also drops what has expired by then.
    fn mutate(&self, expire_at: Option<u64>, change: impl FnOnce(&mut BTreeMap<String, Entry>)) {
        let Some(path) = &self.path else {
            let mut entries = self.lock();
            change(&mut entries);
            bound(&mut entries, expire_at);
            return;
        };
        let _file_lock = lock_file(path);
        let mut fresh: BTreeMap<String, Entry> = load_file(path)
            .into_iter()
            .map(|entry| (entry.key.clone(), entry))
            .collect();
        change(&mut fresh);
        bound(&mut fresh, expire_at);
        let (base, extended): (Vec<&Entry>, Vec<&Entry>) =
            fresh.values().partition(|entry| entry.fact.is_base_kind());
        let encode = |entries: Vec<&Entry>| {
            entries
                .into_iter()
                .filter_map(|entry| serde_json::to_value(entry).ok())
                .collect::<Vec<_>>()
        };
        let file = File {
            version: STORE_VERSION,
            entries: encode(base),
            extended: encode(extended),
        };
        if let Ok(json) = serde_json::to_vec(&file)
            && let Err(error) = write_private(path, &json)
        {
            // The fact stays in memory for this process; never fatal to a turn.
            tracing::warn!(kind = ?error.kind(), "could not persist the learned effort store");
        }
        *self.lock() = fresh;
    }
}

/// Drop what expired, then the oldest beyond the bound.
fn bound(entries: &mut BTreeMap<String, Entry>, expire_at: Option<u64>) {
    if let Some(now) = expire_at {
        entries.retain(|_, e| e.expires_at > now);
    }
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
}

/// The sibling lock file survives the atomic replacements of the data file.
/// The wait is bounded; without the lock a mutation still proceeds (reloading
/// narrows, not removes, the race).
fn lock_file(path: &Path) -> Option<std::fs::File> {
    let lock = path.with_extension("json.lock");
    if let Some(parent) = lock.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(lock).ok()?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        for _ in 0..LOCK_TRIES {
            // SAFETY: `file` owns a valid descriptor throughout the call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Some(file);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = LOCK_TRIES;
        Some(file)
    }
}

/// Open once without following a link, verify the descriptor is a regular file
/// within the bound, and read at most the bound plus one byte.
fn load_file(path: &Path) -> Vec<Entry> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let Ok(file) = options.open(path) else {
        return Vec::new();
    };
    match file.metadata() {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_FILE_BYTES => {}
        _ => return Vec::new(),
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_FILE_BYTES
    {
        return Vec::new();
    }
    let now = now_unix();
    match serde_json::from_slice::<Loaded>(&bytes) {
        Ok(file) if file.version == STORE_VERSION => {
            let extended = match file.extended {
                serde_json::Value::Array(values) => values,
                _ => Vec::new(),
            };
            file.entries
                .into_iter()
                .chain(extended)
                .take(MAX_ENTRIES * 2)
                .filter_map(|value| serde_json::from_value::<Entry>(value).ok())
                .filter(|entry| valid(entry, now))
                .take(MAX_ENTRIES)
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Exclusively create a private, randomly named sibling and rename it over `path`.
fn write_private(path: &Path, json: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!("{FILE_NAME}.{}.tmp", nanoid::nanoid!(16)));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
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

    #[test]
    fn story22_1b_the_key_is_a_digest_of_the_whole_tuple() {
        // Two models that agree on their first MAX_TEXT characters stay two facts,
        // and a separator inside a field cannot forge another tuple.
        let store = LearnedStore::open(None);
        let long = "m".repeat(MAX_TEXT + 40);
        let mut a = key("s");
        a.model = format!("{long}-a");
        let mut b = key("s");
        b.model = format!("{long}-b");
        store.record_at(&a, levels(), "m", false, None, 1);
        assert!(
            store.lookup_at(&a, None, 2).is_some(),
            "an over-long model still finds its fact"
        );
        assert!(store.lookup_at(&b, None, 2).is_none());
        let forged = LearnKey {
            provider: "a\u{1f}b".into(),
            scope: "c".into(),
            model: "d".into(),
            dialect: "chat",
        };
        let other = LearnKey {
            provider: "a".into(),
            scope: "c".into(),
            model: "b\u{1f}d".into(),
            dialect: "chat",
        };
        store.record_at(&forged, levels(), "m", false, None, 1);
        assert!(store.lookup_at(&other, None, 2).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn story22_1b_a_linked_store_file_is_never_followed_or_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.json");
        std::fs::write(
            &target,
            serde_json::to_vec(&File {
                version: STORE_VERSION,
                entries: vec![],
                extended: vec![],
            })
            .unwrap(),
        )
        .unwrap();
        let path = dir.path().join(FILE_NAME);
        std::os::unix::fs::symlink(&target, &path).unwrap();
        // Reading a link yields nothing (O_NOFOLLOW), so a link cannot feed facts.
        let store = LearnedStore::open(Some(path.clone()));
        assert!(store.is_empty());
        let before = std::fs::read(&target).unwrap();
        store.record_at(&key("a"), levels(), "m", false, None, 1);
        // The write replaces the link itself (rename), never the file it pointed at.
        assert_eq!(std::fs::read(&target).unwrap(), before);
        assert!(
            !std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // A pre-planted link at a guessable temp name is never used.
        let planted = dir
            .path()
            .join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        store.record_at(&key("b"), levels(), "m", false, None, 2);
        assert_eq!(std::fs::read(&target).unwrap(), before);
    }

    #[test]
    fn story22_1b_at_most_the_bound_plus_one_byte_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        // Valid JSON padded past the bound: refused, not parsed.
        let mut text = serde_json::to_string(&File {
            version: STORE_VERSION,
            entries: vec![],
            extended: vec![],
        })
        .unwrap();
        text.push_str(&" ".repeat(MAX_FILE_BYTES as usize));
        std::fs::write(&path, text).unwrap();
        assert!(load_file(&path).is_empty());
        // A directory or other non-regular file is refused by its descriptor.
        let sub = dir.path().join("dir.json");
        std::fs::create_dir(&sub).unwrap();
        assert!(load_file(&sub).is_empty());
    }

    #[test]
    fn story22_1b_a_mutation_applies_only_its_own_change_to_the_current_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let first = LearnedStore::open(Some(path.clone()));
        first.record_at(&key("a"), levels(), "m", false, None, 1);
        let second = LearnedStore::open(Some(path.clone()));
        // The first process clears `a` ...
        assert!(first.clear(&key("a")));
        // ... and the second, whose memory still holds `a`, records `b`: `a` stays cleared.
        second.record_at(&key("b"), levels(), "m", false, None, 2);
        let merged = LearnedStore::open(Some(path));
        assert!(
            merged.lookup_at(&key("a"), None, 3).is_none(),
            "a clear is not undone"
        );
        assert!(merged.lookup_at(&key("b"), None, 3).is_some());
        assert!(
            second.lookup_at(&key("a"), None, 3).is_none(),
            "and the second adopts the file"
        );
    }

    #[test]
    fn story22_1b_concurrent_writers_lose_no_fact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let store = LearnedStore::open(Some(path));
                    store.record_at(&key(&format!("w{i}")), levels(), "m", false, None, 10 + i);
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let merged = LearnedStore::open(Some(path));
        assert_eq!(merged.len(), 6);
    }

    #[test]
    fn story22_4_a_non_reasoning_fact_survives_a_restart_and_expires_like_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("effort_learned.json");
        let store = LearnedStore::open(Some(file.clone()));
        store.record_at(
            &key("a"),
            LearnedFact::NonReasoning,
            "ollama-no-thinking",
            false,
            None,
            10,
        );
        let fact = LearnedStore::open(Some(file))
            .lookup_at(&key("a"), None, 11)
            .expect("read back");
        assert_eq!(fact.capability, ReasoningCapability::NonReasoning);
        assert_eq!(fact.source, CapabilitySource::Learned);
        assert!(
            store.lookup_at(&key("a"), None, 10 + EXPIRY_SECS).is_none(),
            "expired"
        );
    }

    #[test]
    fn story22_4_a_reader_of_the_first_version_keeps_unrelated_facts_beside_a_non_reasoning_one() {
        // What the first store version's file struct looked like: no `extended`.
        #[derive(Deserialize)]
        struct First {
            version: u32,
            entries: Vec<Entry>,
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let store = LearnedStore::open(Some(path.clone()));
        store.record_at(&key("a"), levels(), "m", false, None, 1);
        store.record_at(&key("b"), LearnedFact::NonReasoning, "l1", false, None, 2);
        let first: First = serde_json::from_slice(&std::fs::read(&path).unwrap())
            .expect("an older reader parses the file");
        assert_eq!(first.version, STORE_VERSION);
        assert_eq!(
            first.entries.len(),
            1,
            "only the fact it knows is in `entries`"
        );
        assert_eq!(first.entries[0].fact, levels());
        // This build reads both sections back.
        let reopened = LearnedStore::open(Some(path));
        assert!(reopened.lookup_at(&key("a"), None, 3).is_some());
        assert_eq!(
            reopened.lookup_at(&key("b"), None, 3).map(|f| f.capability),
            Some(ReasoningCapability::NonReasoning)
        );
    }

    #[test]
    fn story22_4_an_invalid_entry_is_dropped_alone_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let store = LearnedStore::open(Some(path.clone()));
        store.record_at(&key("a"), levels(), "m", false, None, 100);
        let good: serde_json::Value = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(&path).unwrap(),
        )
        .unwrap()["entries"][0]
            .clone();
        let mutate = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut entry = good.clone();
            f(&mut entry);
            entry
        };
        let entries = vec![
            good.clone(),
            // A lifetime longer than the expiry, a bad key, over-long text, an unknown kind.
            mutate(&|e| e["expires_at"] = serde_json::json!(100 + EXPIRY_SECS + 1)),
            mutate(&|e| e["key"] = serde_json::json!("not-a-digest")),
            mutate(&|e| e["matcher"] = serde_json::json!("x".repeat(MAX_TEXT + 1))),
            mutate(&|e| e["fact"] = serde_json::json!({"kind": "from_the_future"})),
            mutate(&|e| e["learned_at"] = serde_json::json!(e["expires_at"].as_u64().unwrap() + 1)),
        ];
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({"version": STORE_VERSION, "entries": entries}))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_file(&path).len(),
            1,
            "only the well-formed entry survives"
        );
    }

    #[test]
    fn story22_4r_a_future_dated_fact_is_refused_on_load_and_on_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let now = now_unix();
        let store = LearnedStore::open(Some(path.clone()));
        store.record_at(&key("a"), levels(), "m", false, None, now + 1_000_000);
        // Valid shape, but it begins in the future: never loaded.
        assert!(load_file(&path).is_empty());
        // And a lookup before its own start finds nothing (and drops it).
        assert!(store.lookup_at(&key("a"), None, now).is_none());
        // One that has begun is served.
        store.record_at(&key("b"), levels(), "m", false, None, now - 10);
        assert_eq!(load_file(&path).len(), 1);
        assert!(store.lookup_at(&key("b"), None, now).is_some());
    }

    #[test]
    fn story22_4r_a_malformed_extended_section_keeps_the_base_facts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let store = LearnedStore::open(Some(path.clone()));
        let now = now_unix();
        store.record_at(&key("a"), levels(), "m", false, None, now - 10);
        let mut file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for broken in [
            serde_json::json!("nope"),
            serde_json::json!({"x": 1}),
            serde_json::json!([1, 2]),
        ] {
            file["extended"] = broken;
            std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
            assert_eq!(load_file(&path).len(), 1, "the base fact survives");
        }
    }
}
