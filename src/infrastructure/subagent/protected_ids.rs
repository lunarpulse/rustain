//! Protected task identifiers for owned background children.
//!
//! An owned child gets three names at creation, none derivable from another:
//! a public handle the model sees, an alias for the registry, and the spool
//! file id. All three carry a reserved prefix, so any code that sees a task id
//! can classify it *before* it joins, looks up, stats or reads anything. A
//! reserved id is never an ordinary foreground id, whether or not the owner
//! still exists: after expiry or a restart an unknown reserved id stays
//! reserved and is denied, never read as a raw file.

const HANDLE_PREFIX: &str = "owned-h-";
const ALIAS_PREFIX: &str = "owned-a-";
const SPOOL_PREFIX: &str = "owned-s-";

/// The only name of an owned child that is shown to a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopedTaskId(String);

impl ScopedTaskId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The names of one owned child.
#[derive(Clone)]
pub struct ProtectedNamespace {
    handle: ScopedTaskId,
    alias: String,
    spool_id: String,
}

impl std::fmt::Debug for ProtectedNamespace {
    /// Only the public handle is ever printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProtectedNamespace")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}

fn named(prefix: &str) -> String {
    let mut nonce = [0_u8; 16];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut nonce);
    format!("{prefix}{}", hex::encode(nonce))
}

impl ProtectedNamespace {
    /// Three independent random names; knowing one reveals no other.
    pub fn fresh() -> Self {
        Self {
            handle: ScopedTaskId(named(HANDLE_PREFIX)),
            alias: named(ALIAS_PREFIX),
            spool_id: named(SPOOL_PREFIX),
        }
    }

    /// The names of the next attempt of the same logical child: the public handle stays,
    /// so the owner keeps one handle however many attempts there are; the output file and
    /// the alias are new and unrelated to the old ones.
    #[must_use]
    pub fn renewed(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            alias: named(ALIAS_PREFIX),
            spool_id: named(SPOOL_PREFIX),
        }
    }

    pub fn handle(&self) -> &ScopedTaskId {
        &self.handle
    }

    pub fn alias(&self) -> &str {
        &self.alias
    }

    pub fn spool_id(&self) -> &str {
        &self.spool_id
    }

    /// Whether `id` lies in the protected space. ASCII case is ignored because
    /// a case-insensitive file system would open the same spool file.
    pub fn is_reserved(id: &str) -> bool {
        [HANDLE_PREFIX, ALIAS_PREFIX, SPOOL_PREFIX]
            .iter()
            .any(|prefix| {
                id.get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
            })
    }
}

/// Whether `id` could address anything but a file directly inside the spool.
pub fn names_a_path(id: &str) -> bool {
    id.is_empty()
        || id == "."
        || id.contains("..")
        || id.contains(['/', '\\', '\0'])
        || id.contains(':')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_namespaces_are_reserved_distinct_and_unrelated() {
        let a = ProtectedNamespace::fresh();
        let b = ProtectedNamespace::fresh();
        for id in [a.handle().as_str(), a.alias(), a.spool_id()] {
            assert!(ProtectedNamespace::is_reserved(id));
        }
        assert_ne!(a.handle(), b.handle());
        assert_ne!(a.alias(), b.alias());
        assert_ne!(a.spool_id(), b.spool_id());
        let nonce = |id: &str| id[HANDLE_PREFIX.len()..].to_owned();
        assert_ne!(nonce(a.handle().as_str()), nonce(a.alias()));
        assert_ne!(nonce(a.alias()), nonce(a.spool_id()));
        assert!(a.handle().as_str().starts_with(HANDLE_PREFIX));
        assert!(a.alias().starts_with(ALIAS_PREFIX));
        assert!(a.spool_id().starts_with(SPOOL_PREFIX));
    }

    #[test]
    fn a_renewed_namespace_keeps_the_handle_and_nothing_else() {
        let first = ProtectedNamespace::fresh();
        let next = first.renewed();
        assert_eq!(next.handle(), first.handle());
        assert_ne!(next.alias(), first.alias());
        assert_ne!(next.spool_id(), first.spool_id());
        assert!(ProtectedNamespace::is_reserved(next.spool_id()));
    }

    #[test]
    fn classification_ignores_ascii_case_and_leaves_ordinary_ids_alone() {
        assert!(ProtectedNamespace::is_reserved("OWNED-S-abc"));
        assert!(ProtectedNamespace::is_reserved("Owned-h-"));
        assert!(!ProtectedNamespace::is_reserved("owned"));
        assert!(!ProtectedNamespace::is_reserved("owned-x-1"));
        assert!(!ProtectedNamespace::is_reserved("my-owned-s-1"));
        assert!(!ProtectedNamespace::is_reserved("V1StGXR8_Z5j"));
        assert!(!ProtectedNamespace::is_reserved(""));
        // A multibyte id shorter in chars than the prefix must not panic.
        assert!(!ProtectedNamespace::is_reserved("éé"));
    }

    #[test]
    fn path_syntax_is_recognised() {
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "a/b",
            "a\\b",
            "a\0b",
            "x..y",
            "/etc/passwd",
            "C:x",
        ] {
            assert!(names_a_path(bad), "{bad:?}");
        }
        for fine in ["V1StGXR8_Z5j", "a-b_c", "task.1"] {
            assert!(!names_a_path(fine), "{fine:?}");
        }
    }

    #[test]
    fn debug_never_prints_the_alias_or_spool_id() {
        let ns = ProtectedNamespace::fresh();
        let shown = format!("{ns:?}");
        assert!(shown.contains(ns.handle().as_str()));
        assert!(!shown.contains(ns.alias()));
        assert!(!shown.contains(ns.spool_id()));
    }
}
