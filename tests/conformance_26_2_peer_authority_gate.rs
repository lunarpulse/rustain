//! W8 (Story 26.2, R8): the structural gate of the one current-authority accessor.
//!
//! Production code learns what a peer may do **only** through `src/adapters/peer_authority/mod.rs`.
//! This scan reads every production module (comments, string literals and `#[cfg(test)]`
//! items masked) and fails for any direct roster-pin, saved-route (relay map source) or
//! reach-store read, for any writer that does not enter through the accessor's transaction
//! functions, and for the journal's joined-authority readers, outside the accessor and the
//! private storage it fronts. It follows aliases (a renamed import), wrappers (a function
//! that calls a raw read) and re-exports, because it matches the **identifier** wherever it
//! appears in production text.
//!
//! The allow-list is explicit and named: the accessor, the three storage files and the path
//! definitions, plus individual test-only files. A test-only entry must exist and must be
//! declared by a `#[cfg(test)] mod` of its parent, so an entry can never hide production
//! code. There is no directory entry and no module-wide exemption.
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The accessor and the private storage it fronts: the only production files that may
/// name the raw reads and writers.
const ACCESSOR: &str = "src/adapters/peer_authority/mod.rs";
const STORAGE: &[&str] = &[
    "src/adapters/peer_authority/migration_plan.rs",
    "src/adapters/peer_authority/p2p_config.rs",
    "src/adapters/peer_authority/p2p_reach.rs",
    "src/adapters/peer_authority/pair_journal.rs",
    // Who owns each pin: its own file, written only under the roster lock the storage takes.
    "src/adapters/peer_authority/pin_provenance.rs",
    // The definition of where the files are, with no read of them.
    "src/infrastructure/paths.rs",
];

/// Test-only files (each one declared by `#[cfg(test)] mod` in its parent) that exercise
/// the raw storage directly, by name. Not a directory, not a production module.
const TEST_ONLY_FILES: &[&str] = &[
    "src/adapters/iroh/route_probe_cases.rs",
    "src/adapters/iroh/route_publication_cases.rs",
    "src/adapters/peer_authority/migration_plan_tests.rs",
    "src/adapters/peer_authority/pair_journal_round4_tests.rs",
    "src/adapters/peer_authority/peer_authority_round6_tests.rs",
    "src/adapters/peer_authority/peer_authority_round8_tests.rs",
    "src/adapters/peer_authority/pin_provenance_tests.rs",
];

/// The storage modules the accessor declares. Outside `cfg(test)` each is a private
/// `mod` of `peer_authority`: no `pub`, no `pub(crate)`, no re-export of the module.
const STORAGE_MODULES: &[&str] = &[
    "migration_plan",
    "p2p_config",
    "p2p_reach",
    "pair_journal",
    "pin_provenance",
];

/// The identifiers only the accessor and storage may name in production: the raw reads of
/// the roster, the saved routes and the reach store, their writers and their locks.
const FORBIDDEN: &[&str] = &[
    "load_workspace_p2p_config",
    "load_workspace_p2p_reach",
    "peer_dial_verdict_from_workspace",
    "peer_dial_map_from_workspace",
    "owner_routing",
    "route_identity",
    "P2pConfigWriteLock",
    "write_config_atomically",
    "pin_peer_in_workspace_config",
    "pin_peer_locked",
    "pin_peer_operator_locked",
    "record_operator",
    "claim_ceremony",
    "drop_operator_covering",
    "forget_alias",
    "settle_revoke",
    "operator_owns",
    "ensure_initialized",
    "remove_peer_from_workspace_config",
    "remove_peer_locked",
    "record_peer_reach",
    "record_peer_reach_locked",
    "stage_paired_reach_locked",
    "clear_peer_reach",
    "clear_peer_reach_if",
    "clear_paired_reach",
    "clear_paired_reach_locked",
    "publish_self_reach",
    "publish_self_reach_on_change",
];

/// The joined-authority readers of the pairing journal: a call to one is a read of the
/// pin, the route and the ledger together, so only the accessor makes it. Matched only in
/// a file that names `PairJournal`.
const JOURNAL_READS: &[&str] = &[
    "is_paired",
    "paired_with",
    "promoted_aliases",
    "any_paired",
    "hold_snapshot",
    "snapshot_locked",
    "read_locked",
    "snapshot",
    "saved",
    "legacy_notice",
    "proving_lease",
    "proving_grant",
    "proving_peer",
];

/// The journal's ceremony transactions. Calling one is a write of the pin, the route and
/// the ledger together, so it is allowed only in the files named in [`TRANSACTION_CALLERS`],
/// and only for the transactions listed there. `UNAMBIGUOUS` names are matched on any
/// receiver; the others (`cancel`, `grant`, `promote`, `revoke`, `recover`) are common
/// method names and are matched on a journal-like receiver or a `PairJournal::..(..)` chain.
const TRANSACTIONS_ANY_RECEIVER: &[&str] = &[
    "begin_pending",
    "begin_pending_routed",
    "begin_proving",
    "fence_revoke",
    "fence_ceremonies",
    "pin_after_owed_revokes",
    "finish_revoke",
    "recover_at_start",
    "legacy_unproven_aliases",
];
const TRANSACTIONS_JOURNAL_RECEIVER: &[&str] = &["cancel", "grant", "promote", "revoke", "recover"];

/// Production files that conduct a ceremony, a revoke or start-up recovery through the
/// journal, and exactly the transactions each one may call. A new caller, or a new
/// transaction in an old caller, is a violation until this table is edited in review.
const TRANSACTION_CALLERS: &[(&str, &[&str])] = &[
    (
        "src/adapters/pair_session.rs",
        &[
            "begin_pending_routed",
            "begin_proving",
            "cancel",
            "grant",
            "promote",
        ],
    ),
    (
        "src/infrastructure/runtime/peer_bridge.rs",
        &["pin_after_owed_revokes", "revoke"],
    ),
    (
        "src/adapters/daemon/mod.rs",
        &["recover", "recover_at_start"],
    ),
];

#[derive(Debug, PartialEq, Eq)]
struct Violation {
    file: String,
    line: usize,
    what: String,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

fn blank(bytes: &mut [u8]) {
    for byte in bytes {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

/// Comments, string literals and char literals masked; offsets and lines preserved.
fn code_only(source: &str) -> String {
    code_only_with(source, false)
}

/// [`code_only`], optionally leaving string literals readable (comments stay masked).
fn code_only_with(source: &str, keep_strings: bool) -> String {
    let mut b = source.as_bytes().to_vec();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let mut literal = false;
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            i += 2;
            let mut depth = 1;
            while i < b.len() && depth > 0 {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if b[i] == b'r' && b.get(i + 1).is_some_and(|c| matches!(*c, b'#' | b'"')) {
            let mut j = i + 1;
            while b.get(j) == Some(&b'#') {
                j += 1;
            }
            if b.get(j) != Some(&b'"') {
                i += 1;
                continue;
            }
            let hashes = j - i - 1;
            literal = true;
            i = j + 1;
            while i < b.len() {
                if b[i] == b'"'
                    && b.get(i + 1..i + 1 + hashes)
                        .is_some_and(|s| s.iter().all(|c| *c == b'#'))
                {
                    i += 1 + hashes;
                    break;
                }
                i += 1;
            }
        } else if b[i] == b'"' {
            literal = true;
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' {
                    i = (i + 2).min(b.len());
                } else if b[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else if b[i] == b'\'' {
            let rest = &source[i + 1..];
            let length = if rest.starts_with('\\') {
                2
            } else {
                rest.chars().next().map_or(0, char::len_utf8)
            };
            if b.get(i + 1 + length) != Some(&b'\'') {
                i += 1;
                continue;
            }
            i += length + 2;
        } else {
            i += 1;
            continue;
        }
        if !(keep_strings && literal) {
            blank(&mut b[start..i]);
        }
    }
    String::from_utf8(b).unwrap()
}

fn item_end(code: &str, start: usize) -> usize {
    let mut depth = 0;
    for (off, c) in code[start..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 && c == '}' {
                    return start + off + 1;
                }
            }
            ';' if depth == 0 => return start + off + 1,
            _ => {}
        }
    }
    panic!("unterminated source item at byte {start}")
}

/// Production text: masked, with every `#[cfg(test)]` item removed.
fn production_part(source: &str) -> String {
    production_with(source, false)
}

fn production_with(source: &str, keep_strings: bool) -> String {
    // Item boundaries are found on the fully masked text (a brace inside a string cannot
    // confuse them); the ranges are then removed from whichever text is asked for.
    let mut code = code_only(source);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    // `#[cfg(test)]` and `#[cfg(all(test, ...))]`: items that exist only in test builds.
    // (`not(test)` and `any(test, ...)` items are production and stay.)
    static CFG: LazyLock<Regex> =
        LazyLock::new(|| re(r"#\s*\[\s*cfg\s*\(\s*(?:all\s*\(\s*)?test\s*[,)][^\]]*\]"));
    let mut cursor = 0;
    while let Some(m) = CFG.find_at(&code, cursor) {
        let (start, mut at) = (m.start(), m.end());
        loop {
            at += code[at..].len() - code[at..].trim_start().len();
            if !code[at..].starts_with("#[") {
                break;
            }
            let mut depth = 0;
            for (off, c) in code[at + 1..].char_indices() {
                if c == '[' {
                    depth += 1;
                }
                if c == ']' {
                    depth -= 1;
                    if depth == 0 {
                        at += off + 2;
                        break;
                    }
                }
            }
        }
        cursor = item_end(&code, at);
        ranges.push((start, cursor));
        let mut bytes = code.into_bytes();
        blank(&mut bytes[start..cursor]);
        code = String::from_utf8(bytes).unwrap();
    }
    if !keep_strings {
        return code;
    }
    let mut bytes = code_only_with(source, true).into_bytes();
    for (start, end) in ranges {
        blank(&mut bytes[start..end]);
    }
    String::from_utf8(bytes).unwrap()
}

fn line_of(code: &str, at: usize) -> usize {
    code[..at].bytes().filter(|byte| *byte == b'\n').count() + 1
}

static IDENT: LazyLock<Regex> = LazyLock::new(|| re(&format!(r"\b(?:{})\b", FORBIDDEN.join("|"))));
static JOURNAL_CALL: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"\.\s*(?:{})\s*\(", JOURNAL_READS.join("|"))));
static TX_ANY: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"\.\s*({})\s*\(",
        TRANSACTIONS_ANY_RECEIVER.join("|")
    ))
});
static TX_JOURNAL: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?:\b\w*[jJ]ournal\w*|\bpairing|\bPairJournal\s*::\s*\w+\s*\([^;{{}}]*\))\s*\.\s*({})\s*\(",
        TRANSACTIONS_JOURNAL_RECEIVER.join("|")
    ))
});
static JOURNAL_TYPE: LazyLock<Regex> = LazyLock::new(|| re(r"\bPairJournal\b"));
static GLOB_IMPORT: LazyLock<Regex> = LazyLock::new(|| {
    re(r"\buse\s+[\w:]*(?:p2p_config|p2p_reach|pair_journal|pin_provenance|raw)::\*")
});
static FILE_JOIN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?:join|push|with_file_name|set_file_name)\s*\(\s*"[^"]*p2p(?:-reach|-pairing|-provenance)?\.json(?:\.lock)?""#,
    )
});
/// A path to the storage or its test seam spelled outside the accessor, in any form:
/// through `raw` (which exists only under `cfg(test)`), or through one of the storage
/// modules by name.
static RAW_PATH: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"\bpeer_authority\s*::\s*(?:raw\b|(?:{})\b)",
        STORAGE_MODULES.join("|")
    ))
});
/// A textual inclusion of a source file: `include!`, `include_str!`, `include_bytes!`.
static INCLUDE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\binclude(?:_str|_bytes)?\s*!\s*\(\s*([^)]*)\)"));
/// A `#[path = "..."]` attribute.
static PATH_ATTR: LazyLock<Regex> =
    LazyLock::new(|| re(r#"#\s*!?\s*\[\s*path\s*=\s*"([^"]*)"\s*\]"#));
/// What a production `#[path]` or an `include*!` may never name: the storage, the accessor
/// or a test-only file.
static PROTECTED_FILE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"p2p_config|p2p_reach|pair_journal|pin_provenance|peer_authority|route_probe_cases|route_publication_cases",
    )
});

/// Scan `(path, source)` pairs; `allowed` names every file the scan skips.
fn scan(files: &[(String, String)], allowed: &[&str]) -> Vec<Violation> {
    let mut found = Vec::new();
    for (path, source) in files {
        if allowed.contains(&path.as_str()) {
            continue;
        }
        let code = std::panic::catch_unwind(|| production_part(source))
            .unwrap_or_else(|_| panic!("could not mask the source of {path}"));
        for hit in IDENT.find_iter(&code) {
            found.push(Violation {
                file: path.clone(),
                line: line_of(&code, hit.start()),
                what: format!("`{}` outside the accessor", hit.as_str()),
            });
        }
        for hit in GLOB_IMPORT.find_iter(&code) {
            found.push(Violation {
                file: path.clone(),
                line: line_of(&code, hit.start()),
                what: "a glob import from the storage modules".to_owned(),
            });
        }
        // The path definitions are the only place a roster or route file name is built.
        let with_strings = production_with(source, true);
        for hit in FILE_JOIN.find_iter(&with_strings) {
            found.push(Violation {
                file: path.clone(),
                line: line_of(&with_strings, hit.start()),
                what: "a roster, route or ledger file name built outside paths.rs".to_owned(),
            });
        }
        for hit in RAW_PATH.find_iter(&code) {
            found.push(Violation {
                file: path.clone(),
                line: line_of(&code, hit.start()),
                what: format!(
                    "`{}`: a path to the raw storage outside the accessor",
                    hit.as_str().split_whitespace().collect::<String>()
                ),
            });
        }
        // A production-capable inclusion of the storage or of a test-only file: a `#[path]`
        // module or an `include*!` that production compiles (an item under `cfg(test)` was
        // already removed). `include*!` takes a string literal, so the strings are read.
        for (regex, what) in [(&*PATH_ATTR, "`#[path]`"), (&*INCLUDE, "an `include*!`")] {
            for hit in regex.captures_iter(&with_strings) {
                let target = hit.get(1).unwrap().as_str();
                if PROTECTED_FILE.is_match(target) {
                    found.push(Violation {
                        file: path.clone(),
                        line: line_of(&with_strings, hit.get(0).unwrap().start()),
                        what: format!("{what} of `{}` in production code", target.trim()),
                    });
                }
            }
        }
        if JOURNAL_TYPE.is_match(&code) {
            let permitted: &[&str] = TRANSACTION_CALLERS
                .iter()
                .find(|(file, _)| file == path)
                .map_or(&[], |(_, names)| names);
            for hit in TX_ANY
                .captures_iter(&code)
                .chain(TX_JOURNAL.captures_iter(&code))
            {
                let name = hit.get(1).unwrap().as_str();
                if !permitted.contains(&name) {
                    found.push(Violation {
                        file: path.clone(),
                        line: line_of(&code, hit.get(0).unwrap().start()),
                        what: format!("journal transaction `{name}` outside its named callers"),
                    });
                }
            }
            for hit in JOURNAL_CALL.find_iter(&code) {
                found.push(Violation {
                    file: path.clone(),
                    line: line_of(&code, hit.start()),
                    what: format!(
                        "journal read `{}` outside the accessor",
                        hit.as_str().trim()
                    ),
                });
            }
        }
    }
    found
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn sources_under(dir: &Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            sources_under(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let relative = path
                .strip_prefix(root())
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push((relative, fs::read_to_string(&path).unwrap()));
        }
    }
}

fn production_tree() -> Vec<(String, String)> {
    let mut out = Vec::new();
    sources_under(&root().join("src"), &mut out);
    out
}

/// True when a `cfg` predicate holds only in a test build: `test`, or `all(..)` with `test`
/// as one direct argument. `not(..)`, `any(..)`, a feature or an empty predicate never do,
/// so a declaration under them cannot exempt a module that production compiles.
fn predicate_excludes_production(predicate: &str) -> bool {
    let p: String = predicate.chars().filter(|c| !c.is_whitespace()).collect();
    if p == "test" {
        return true;
    }
    let Some(inner) = p
        .strip_prefix("all(")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    let (mut depth, mut start, mut args) = (0_i32, 0, Vec::new());
    for (at, c) in inner.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                args.push(&inner[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    args.push(&inner[start..]);
    depth == 0 && args.contains(&"test")
}

/// Every `#[cfg(P)] [#[path = "<file>"]] mod <stem>;` declaration in `text` has a
/// test-only predicate `P`, and there is at least one. `path_file` selects the
/// `#[path]` form; `stem` is a regex for the module name.
fn declared_test_only(text: &str, stem: &str, path_file: Option<&str>) -> bool {
    let path_attr = path_file.map_or(String::new(), |file| {
        format!(r#"#\s*\[\s*path\s*=\s*"{}"\s*\]\s*"#, regex::escape(file))
    });
    let pattern = re(&format!(
        r"#\s*\[\s*cfg\s*\(([^\]]*)\)\s*\]\s*{path_attr}(?:pub(?:\([^)]*\))?\s+)?mod\s+{stem}\s*;"
    ));
    let masked = code_only_with(text, true);
    let mut seen = false;
    for found in pattern.captures_iter(&masked) {
        seen = true;
        if !predicate_excludes_production(&found[1]) {
            return false;
        }
    }
    seen
}

fn allowed() -> Vec<&'static str> {
    let mut all = vec![ACCESSOR];
    all.extend_from_slice(STORAGE);
    all.extend_from_slice(TEST_ONLY_FILES);
    all
}

/// Production code outside the accessor and its storage reads no roster pin, saved route
/// or reach store, and writes none except through the accessor's transactions.
#[test]
fn conformance_26_2_w8_production_reads_authority_only_through_the_accessor() {
    let tree = production_tree();
    let violations = scan(&tree, &allowed());
    assert!(
        violations.is_empty(),
        "direct reads or writers of roster pins, saved routes or the reach store outside \
         `{ACCESSOR}` (R8): {violations:#?}"
    );
}

/// The allow-list names files that exist, and every test-only entry is declared by a
/// `#[cfg(test)] mod` of its parent: it cannot be a production module in disguise.
#[test]
fn conformance_26_2_w8_allow_list_names_real_test_only_files() {
    let tree = production_tree();
    let paths: Vec<&str> = tree.iter().map(|(path, _)| path.as_str()).collect();
    for entry in std::iter::once(&ACCESSOR)
        .chain(STORAGE)
        .chain(TEST_ONLY_FILES)
    {
        assert!(
            paths.contains(entry),
            "allow-list entry {entry} does not exist"
        );
    }
    for entry in TEST_ONLY_FILES {
        let path = Path::new(entry);
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let parent = path.parent().unwrap().to_string_lossy().replace('\\', "/");
        let declaring = [format!("{parent}/mod.rs"), format!("{parent}.rs")];
        let source = tree
            .iter()
            .find(|(candidate, _)| declaring.contains(candidate))
            .map(|(_, source)| source.as_str())
            .unwrap_or_else(|| panic!("no parent module declares {entry}"));
        // Or declared by `#[cfg(..)] #[path = "<file>"] mod x;` in the sibling module that owns it.
        let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
        let declared = declared_test_only(source, &stem, None);
        let sibling = tree
            .iter()
            .filter(|(candidate, _)| {
                Path::new(candidate).parent() == path.parent() && candidate.as_str() != *entry
            })
            .any(|(_, text)| declared_test_only(text, r"\w+", Some(&file_name)));
        assert!(
            declared || sibling,
            "{entry} is on the test-only allow-list but its parent does not declare it under \
             #[cfg(test)]: a production module cannot be exempted"
        );
    }
    // No directory or wildcard entry can exist: every entry is a single .rs file.
    for entry in allowed() {
        assert!(
            Path::new(entry).extension().is_some_and(|ext| ext == "rs") && !entry.contains('*'),
            "allow-list entry {entry} must name one file"
        );
    }
}

/// The accessor itself is accepted, and the gate catches a deliberately introduced direct
/// read, a renamed import, a wrapper, a re-export, a glob import and a journal read, while
/// ignoring the same text in comments, strings and `#[cfg(test)]` items.
#[test]
fn conformance_26_2_w8_the_gate_catches_direct_reads_and_accepts_the_boundary() {
    let file = |path: &str, text: &str| (path.to_owned(), text.to_owned());
    let boundary = file(
        "src/adapters/iroh/ingress.rs",
        "use crate::adapters::peer_authority;\n\
         fn admit() { let _ = peer_authority::admission(w, p); }\n",
    );
    assert!(
        scan(&[boundary], &allowed()).is_empty(),
        "the authorized boundary passes"
    );

    let direct = file(
        "src/adapters/iroh/ingress.rs",
        "fn admit() { let c = load_workspace_p2p_config(&path); }\n",
    );
    assert_eq!(
        scan(&[direct], &allowed()).len(),
        1,
        "a direct read is caught"
    );

    let alias = file(
        "src/adapters/foo.rs",
        "use crate::adapters::p2p_config::load_workspace_p2p_config as read;\n",
    );
    assert_eq!(
        scan(&[alias], &allowed()).len(),
        1,
        "a renamed import is caught"
    );

    let wrapper = file(
        "src/adapters/foo.rs",
        "fn roster() -> X { crate::adapters::p2p_reach::load_workspace_p2p_reach(p) }\n",
    );
    assert_eq!(scan(&[wrapper], &allowed()).len(), 1, "a wrapper is caught");

    let reexport = file(
        "src/adapters/foo.rs",
        "pub use crate::adapters::p2p_config::pin_peer_in_workspace_config;\n",
    );
    assert_eq!(
        scan(&[reexport], &allowed()).len(),
        1,
        "a re-export is caught"
    );

    let glob = file(
        "src/adapters/foo.rs",
        "use crate::adapters::p2p_reach::*;\n",
    );
    assert_eq!(
        scan(&[glob], &allowed()).len(),
        1,
        "a glob import is caught"
    );

    let lock = file(
        "src/adapters/foo.rs",
        "fn w() { let _g = P2pConfigWriteLock::acquire(p); }\n",
    );
    assert_eq!(
        scan(&[lock], &allowed()).len(),
        1,
        "a raw writer lock is caught"
    );

    let journal = file(
        "src/adapters/foo.rs",
        "fn j(w: &Path) { let _ = PairJournal::for_workspace(w).is_paired(\"a\"); }\n",
    );
    assert_eq!(
        scan(&[journal], &allowed()).len(),
        1,
        "a joined journal read is caught"
    );

    let journal_free = file(
        "src/adapters/foo.rs",
        "fn j(v: &Vec<u8>) { let _ = v.snapshot(); }\n",
    );
    assert!(
        scan(&[journal_free], &allowed()).is_empty(),
        "positive control: a `.snapshot()` of another type in a file without PairJournal"
    );

    let join = file(
        "src/adapters/foo.rs",
        "fn p(d: &Path) -> PathBuf { d.join(\"p2p.json\") }\n",
    );
    assert_eq!(
        scan(&[join], &allowed()).len(),
        1,
        "a hand-built roster path is caught"
    );

    let masked = file(
        "src/adapters/foo.rs",
        "// load_workspace_p2p_config is the raw read\n\
         const M: &str = \"load_workspace_p2p_config\";\n\
         #[cfg(test)]\n\
         mod tests { fn t() { load_workspace_p2p_config(p); } }\n",
    );
    assert!(
        scan(&[masked], &allowed()).is_empty(),
        "comments, strings and cfg(test) items are not production reads"
    );

    // An entry on the allow-list hides nothing it should not: a production module named
    // as an exemption is rejected by the declaration check, not accepted by name.
    for text in [
        "mod ingress_cases;\n",
        "#[cfg(not(test))]\nmod ingress_cases;\n",
        "#[cfg(any(test, feature = \"x\"))]\nmod ingress_cases;\n",
        "#[cfg(feature = \"test\")]\nmod ingress_cases;\n",
        "#[cfg(all(any(test, unix), unix))]\nmod ingress_cases;\n",
        "#[cfg(test)]\nmod ingress_cases;\nmod ingress_cases;\n#[cfg(not(test))]\nmod ingress_cases;\n",
    ] {
        assert!(
            !declared_test_only(text, "ingress_cases", None),
            "a declaration production can compile must not exempt a module: {text}"
        );
    }
    for text in [
        "#[cfg(test)]\nmod ingress_cases;\n",
        "#[cfg(all(test, unix))]\nmod ingress_cases;\n",
        "#[cfg( all( unix , test ) )]\npub(crate) mod ingress_cases;\n",
    ] {
        assert!(
            declared_test_only(text, "ingress_cases", None),
            "a test-only declaration is accepted: {text}"
        );
    }
    assert!(!declared_test_only(
        "#[cfg(not(test))]\n#[path = \"cases.rs\"]\nmod x;\n",
        r"\w+",
        Some("cases.rs")
    ));
    assert!(declared_test_only(
        "#[cfg(test)]\n#[path = \"cases.rs\"]\nmod x;\n",
        r"\w+",
        Some("cases.rs")
    ));
}

/// A direct journal transaction (a write of the pin, route and ledger together) is caught
/// in any file that is not a named caller, and a named caller cannot call one it is not
/// listed for.
#[test]
fn conformance_26_2_w8_the_gate_catches_direct_journal_transactions() {
    let file = |path: &str, text: &str| (path.to_owned(), text.to_owned());
    for (path, text) in [
        (
            "src/adapters/foo.rs",
            "fn f(j: &PairJournal) { let _ = j.begin_proving(&c); }\n",
        ),
        (
            "src/adapters/foo.rs",
            "fn f(w: &Path) { let _ = PairJournal::for_workspace(w).promote(&proof); }\n",
        ),
        (
            "src/adapters/foo.rs",
            "fn f(journal: &PairJournal) { let _ = journal\n    .revoke(\"a\"); }\n",
        ),
        (
            "src/adapters/iroh/ingress.rs",
            "fn f(j: &PairJournal) { let _ = j.begin_pending_routed(c, \"a\", k, None); }\n",
        ),
        (
            "src/adapters/pair_session.rs",
            "fn f(j: &PairJournal) { let _ = j.fence_revoke(1); }\n",
        ),
        (
            "src/adapters/pair_session.rs",
            "fn f(journal: &PairJournal) { let _ = journal.revoke(\"a\"); }\n",
        ),
    ] {
        assert_eq!(
            scan(&[file(path, text)], &allowed()).len(),
            1,
            "caught: {path}: {text}"
        );
    }
    for (path, text) in [
        (
            "src/adapters/pair_session.rs",
            "fn f(journal: &PairJournal) { let _ = journal.begin_proving(&c); let _ = journal.promote(&p); }\n",
        ),
        (
            "src/adapters/daemon/mod.rs",
            "fn f(pairing: &PairJournal, shutdown: &Token) { let _ = pairing.recover(); shutdown.cancel(); }\n",
        ),
        (
            "src/adapters/foo.rs",
            "fn f(t: &Token, j: &PairJournal) { t.cancel(); }\n",
        ),
        (
            "src/adapters/foo.rs",
            "#[cfg(test)]\nmod tests { fn t(j: &PairJournal) { let _ = j.begin_proving(&c); } }\n",
        ),
    ] {
        assert!(
            scan(&[file(path, text)], &allowed()).is_empty(),
            "accepted: {path}: {text}"
        );
    }
}

/// The storage modules are private to `peer_authority` in every build that is not
/// `cfg(test)`: declared `mod x;` with no visibility, and never named by a `pub` re-export.
/// (The `cfg(test)` declarations make them crate-visible for unit tests only; the compile-fail
/// walls in `tests/trybuild/peer_authority/` check the same from outside the crate.)
#[test]
fn conformance_26_2_w8_storage_modules_are_private_outside_cfg_test() {
    let tree = production_tree();
    let (_, source) = tree
        .iter()
        .find(|(path, _)| path == ACCESSOR)
        .expect("the accessor exists");
    let code = production_part(source);
    for module in STORAGE_MODULES {
        let private = re(&format!(r"(?m)^\s*mod\s+{module}\s*;"));
        assert!(
            private.is_match(&code),
            "positive control: `{module}` is declared as a private `mod` in production"
        );
        let visible = re(&format!(r"\bpub(?:\s*\([^)]*\))?\s+mod\s+{module}\b"));
        assert!(
            !visible.is_match(&code),
            "`{module}` must not be declared `pub` or `pub(..)` in production"
        );
        let re_exported = re(&format!(
            r"\bpub(?:\s*\([^)]*\))?\s+use\s+[^;]*\b{module}\b\s*(?:[,;}}]|as\b)"
        ));
        assert!(
            !re_exported.is_match(&code),
            "`{module}` must not be re-exported as a module in production"
        );
    }
    // Every file in the module directory is a named, scanned-for exception: a new file
    // there cannot silently join the exempt set.
    for (path, _) in &tree {
        if path.starts_with("src/adapters/peer_authority/") {
            assert!(
                allowed().contains(&path.as_str()),
                "{path} is in the authority module but not on the named allow-list"
            );
        }
    }
    // No module of the old public paths is left behind.
    for module in STORAGE_MODULES {
        assert!(
            !tree
                .iter()
                .any(|(path, _)| path == &format!("src/adapters/{module}.rs")),
            "src/adapters/{module}.rs must not exist: the storage lives under peer_authority/"
        );
    }
}

/// The scan catches the bypasses a compiler cannot: a path to the raw storage, a renamed
/// alias of it, an inclusion of a storage or test-only file that production compiles, and a
/// roster path built by hand; and it accepts the same text under `cfg(test)`.
#[test]
fn conformance_26_2_w8_the_gate_catches_raw_paths_inclusions_and_hand_built_paths() {
    let file = |path: &str, text: &str| (path.to_owned(), text.to_owned());
    for (text, why) in [
        (
            "use crate::adapters::peer_authority::raw::p2p_config as cfg;\n",
            "the test seam named from production",
        ),
        (
            "use crate::adapters::peer_authority::pair_journal as journal;\n",
            "an aliased storage module",
        ),
        (
            "fn f() { crate::adapters::peer_authority::p2p_reach::some_function(p); }\n",
            "a transaction through the module path",
        ),
        (
            "#[path = \"peer_authority/pair_journal.rs\"]\nmod journal;\n",
            "a production `#[path]` module of the storage",
        ),
        (
            "#[cfg(not(test))]\n#[path = \"peer_authority_round8_tests.rs\"]\nmod cases;\n",
            "a production-capable inclusion of a test-only file",
        ),
        (
            "const S: &str = include_str!(\"peer_authority/pair_journal.rs\");\n",
            "an `include_str!` of the storage",
        ),
        (
            "include!(\"peer_authority/p2p_reach.rs\");\n",
            "an `include!` of the storage",
        ),
        (
            "fn p(d: &Path) -> PathBuf { d.join(\".rustain\").join(\"p2p-reach.json\") }\n",
            "a hand-built reach path",
        ),
        (
            "fn p(d: &Path) -> PathBuf { d.join(\"p2p.json.lock\") }\n",
            "a hand-built lock path",
        ),
    ] {
        assert_eq!(
            scan(&[file("src/adapters/foo.rs", text)], &allowed()).len(),
            1,
            "caught ({why}): {text}"
        );
    }
    for text in [
        "#[cfg(test)]\nmod t { use crate::adapters::peer_authority::raw::p2p_config as c; }\n",
        "#[cfg(test)]\n#[path = \"peer_authority/pair_journal_round4_tests.rs\"]\nmod cases;\n",
        "fn f() { let _ = \"peer_authority::pair_journal\"; } // peer_authority::raw\n",
        "fn f() -> &'static str { include_str!(\"../README.md\") }\n",
    ] {
        assert!(
            scan(&[file("src/adapters/foo.rs", text)], &allowed()).is_empty(),
            "accepted: {text}"
        );
    }
}
