//! Dependency-direction guard (epic "source dependencies point inward", story 1).
//!
//! Reads the Rust tokens of every file under `src/` (comments, strings and raw
//! strings are not code), resolves each path to the deepest module it names, and
//! enforces four rules plus one carried over from the older line-based tests:
//!
//! - `DOMAIN`:  `src/domain/**` refers to nothing outside `domain` (`adapters`,
//!   `infrastructure`, or an item at the crate root).
//! - `FILES`:   `src/domain/**` production code does not read, write, create, look up or
//!   resolve files: no path or import beginning with `std::fs`, `tokio::fs` or
//!   `std::os::<platform>::fs`, nothing from `tempfile` but `tempfile::TempDir`, and none of
//!   the calls `.exists()`, `.try_exists()`, `.is_file()`, `.is_dir()`, `.is_symlink()`,
//!   `.canonicalize()`, `.symlink_metadata()`, `.read_dir()`, `.read_link()`. Code that only
//!   a test build compiles is exempt, decided as `production_edges` decides it.
//! - `STARTUP`: only `src/main.rs` and `infrastructure/startup` refer to `infrastructure::startup`.
//! - `CLI`:     only `adapters/cli/**` and those two refer to `adapters::cli`.
//! - `CLI-TUI`: `adapters/cli/**` does not import `adapters::tui` (`use` leaves only; inline
//!   CLI-to-TUI paths are not covered yet and belong to the epic
//!   `epic-engine-and-protocol-stand-alone`).
//!
//! Every rule counts code under `#[cfg(test)]`, behind features and behind
//! `target_os`: the scan ignores attributes. Files in `tests/` are outside the
//! rules. A `mod` declaration is not a reference. `use` leaves, glob imports,
//! inline paths, `super::`/`self::` paths, `$crate::` paths and paths inside macro
//! calls all count, one per path or per leaf of a grouped import.
//!
//! Violations that exist today are held in `exceptions.rs` as a list that can only
//! shrink: see `tests/CONFORMANCE_README.md`.
//!
//! The same scan reports the size of the largest group of production files that
//! depend on each other in a cycle (no limit is enforced; it is the number the
//! next stories bring down). `production_edges` says what counts as a dependency.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock, Mutex};

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};

#[path = "conformance_dependency_direction/exceptions.rs"]
mod exceptions;

const DOMAIN: &str = "DOMAIN";
const STARTUP: &str = "STARTUP";
const CLI: &str = "CLI";
const CLI_TUI: &str = "CLI-TUI";
const FILES: &str = "FILES";
const RULES: [&str; 5] = [DOMAIN, FILES, STARTUP, CLI, CLI_TUI];

/// Keywords after which a `::` is a leading one, and which never start a path themselves.
const KEYWORDS_BEFORE_PATH: [&str; 15] = [
    "return", "in", "as", "if", "match", "else", "while", "let", "mut", "where", "dyn", "impl",
    "for", "move", "break",
];

/// Calls that look a file up or resolve it on disk. `.metadata()` is left out: skill
/// catalogues have a method of that name.
const FILE_CALLS: [&str; 9] = [
    "exists",
    "try_exists",
    "is_file",
    "is_dir",
    "is_symlink",
    "canonicalize",
    "symlink_metadata",
    "read_dir",
    "read_link",
];

/// A module path below the crate root; the root itself is empty.
type Module = Vec<String>;

// ---------------------------------------------------------------------------
// Tokens -> per-file facts (independent of where the file sits in the tree)
// ---------------------------------------------------------------------------

/// A path as written, with its position inside the file.
struct RelRef {
    /// Names of inline `mod x { .. }` blocks the path sits in.
    inline: Vec<String>,
    segments: Vec<String>,
    /// `use a::b as c` binds `c`; a plain leaf binds its last name.
    alias: Option<String>,
    is_use: bool,
    glob: bool,
    /// Written with a leading `::`: the first segment names a crate, never a local name.
    rooted: bool,
    line: usize,
    /// Under `#[cfg(test)]` (or a `cfg` that names `test`) inside this file.
    test: bool,
}

/// A file pulled in by `include!`, `include_str!` or `include_bytes!`.
struct IncludeUse {
    line: usize,
    path: String,
}

/// One place that reads, writes, creates, looks up or resolves a file.
struct FileUse {
    line: usize,
    /// What the `FILES` rule names: `std::fs`, `tempfile`, `.exists()`.
    target: String,
    test: bool,
}

struct ModDecl {
    inline: Vec<String>,
    name: String,
    path_attr: Option<String>,
    test: bool,
}

struct Include {
    inline: Vec<String>,
    path: String,
    test: bool,
}

#[derive(Default)]
struct ParsedFile {
    refs: Vec<RelRef>,
    file_uses: Vec<FileUse>,
    mods: Vec<ModDecl>,
    inline_mods: Vec<Vec<String>>,
    includes: Vec<Include>,
    /// `#![cfg(test)]` at the top of the file.
    file_test: bool,
    /// Lines of `extern crate self`.
    extern_self: Vec<usize>,
    /// `include!`, `include_str!` and `include_bytes!` with a literal path.
    include_uses: Vec<IncludeUse>,
}

fn parse_file(path: &str, source: &str) -> ParsedFile {
    let stream = TokenStream::from_str(source)
        .unwrap_or_else(|error| panic!("{path}: cannot tokenise the file: {error}"));
    let mut parsed = ParsedFile::default();
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut scope = Scope {
        inline: Vec::new(),
        test: false,
    };
    walk(&trees, &mut scope, &mut parsed);
    if let Some(line) = parsed.extern_self.first() {
        panic!(
            "{path}:{line}: `extern crate self` gives the crate a second name the guard does not \
             follow; nothing in src/ uses it, so it is refused"
        );
    }
    parsed
}

/// The `FILES` rule's name for a path (leading `::` already dropped), if it is file access.
/// Only naming the type `tempfile::TempDir` is exempt: any path that goes on after it, with
/// or without the `tempfile::` prefix, is not.
fn banned_file_path(segments: &[String]) -> Option<&'static str> {
    let second = segments.get(1).map(String::as_str);
    match segments.first()?.as_str() {
        "std" if second == Some("fs") => Some("std::fs"),
        "std" if second == Some("os") && segments.get(3).is_some_and(|s| s == "fs") => {
            Some("std::os::fs")
        }
        "tokio" if second == Some("fs") => Some("tokio::fs"),
        "tempfile" if segments != ["tempfile", "TempDir"] => Some("tempfile"),
        "TempDir" if segments.len() >= 2 => Some("tempfile"),
        _ => None,
    }
}

/// Platform modules of `std::os`, other than the file-descriptor and C-type ones.
const OS_PLATFORMS: [&str; 22] = [
    "unix",
    "windows",
    "linux",
    "macos",
    "wasi",
    "android",
    "freebsd",
    "netbsd",
    "openbsd",
    "illumos",
    "solaris",
    "redox",
    "hermit",
    "ios",
    "haiku",
    "vxworks",
    "fuchsia",
    "emscripten",
    "nto",
    "horizon",
    "aix",
    "dragonfly",
];

/// What the `FILES` rule names for an import leaf. Beyond `banned_file_path`: a leaf that is
/// itself `std`, `tokio`, `std::os` or `std::os::<platform>`, or a glob of one of them, brings
/// in a parent of the file modules, which the guard does not follow under another name.
/// `std::os::fd` is not one of them.
fn banned_import(segments: &[String], glob: bool) -> Option<String> {
    if let Some(target) = banned_file_path(segments) {
        return Some(target.to_owned());
    }
    let names: Vec<&str> = segments.iter().map(String::as_str).collect();
    let parent = match names.as_slice() {
        ["std"] | ["tokio"] | ["std", "os"] => true,
        ["std", "os", platform] => OS_PLATFORMS.contains(platform),
        _ => false,
    };
    parent.then(|| {
        let mut target = segments.join("::");
        if glob {
            target.push_str("::*");
        }
        target
    })
}

struct Scope {
    inline: Vec<String>,
    test: bool,
}

fn is_punct(tree: Option<&TokenTree>, ch: char) -> bool {
    matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == ch)
}

/// The name an identifier stands for: `r#cli` is `cli`.
fn ident_name(ident: &proc_macro2::Ident) -> String {
    let text = ident.to_string();
    text.strip_prefix("r#").map(str::to_owned).unwrap_or(text)
}

fn ident_of(tree: Option<&TokenTree>) -> Option<String> {
    match tree {
        Some(TokenTree::Ident(ident)) => Some(ident_name(ident)),
        _ => None,
    }
}

fn line_of(tree: &TokenTree) -> usize {
    tree.span().start().line
}

/// Whether a `cfg` attribute holds only when `test` is set: `test` itself, an `all(..)`
/// with such a part, an `any(..)` whose every part is such. `not(..)` and every other
/// condition can hold in a production build.
fn mentions_test_cfg(attribute: &[TokenTree]) -> bool {
    fn only_with_test(predicate: &[TokenTree]) -> bool {
        let Some(name) = ident_of(predicate.first()) else {
            return false;
        };
        match (name.as_str(), predicate.get(1)) {
            ("test", None) => true,
            ("all" | "any", Some(TokenTree::Group(group))) => {
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                let parts: Vec<&[TokenTree]> = inner
                    .split(|tree| is_punct(Some(tree), ','))
                    .filter(|part| !part.is_empty())
                    .collect();
                if name == "all" {
                    parts.iter().any(|part| only_with_test(part))
                } else {
                    !parts.is_empty() && parts.iter().all(|part| only_with_test(part))
                }
            }
            _ => false,
        }
    }
    if ident_of(attribute.first()).as_deref() != Some("cfg") {
        return false;
    }
    match attribute.get(1) {
        Some(TokenTree::Group(group)) => {
            let inner: Vec<TokenTree> = group.stream().into_iter().collect();
            only_with_test(&inner)
        }
        _ => false,
    }
}

fn path_attribute(attribute: &[TokenTree]) -> Option<String> {
    if ident_of(attribute.first()).as_deref() != Some("path") || !is_punct(attribute.get(1), '=') {
        return None;
    }
    match attribute.get(2) {
        Some(TokenTree::Literal(literal)) => {
            let text = literal.to_string();
            text.strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned)
        }
        _ => None,
    }
}

fn string_literal(tree: Option<&TokenTree>) -> Option<String> {
    match tree {
        Some(TokenTree::Literal(literal)) => {
            let text = literal.to_string();
            text.strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned)
        }
        _ => None,
    }
}

fn walk(trees: &[TokenTree], scope: &mut Scope, out: &mut ParsedFile) {
    let mut pending_test = false;
    let mut pending_path: Option<String> = None;
    // Depth of `<..>` since the attribute: a `,` inside generics does not end the item.
    let mut angle = 0i32;
    let mut sticky_test = scope.test;
    let mut i = 0;
    while i < trees.len() {
        let test_now = sticky_test || pending_test;
        match &trees[i] {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                let inner = is_punct(trees.get(i + 1), '!');
                let at = if inner { i + 2 } else { i + 1 };
                if let Some(TokenTree::Group(group)) = trees.get(at)
                    && group.delimiter() == Delimiter::Bracket
                {
                    let attribute: Vec<TokenTree> = group.stream().into_iter().collect();
                    if mentions_test_cfg(&attribute) {
                        if inner {
                            sticky_test = true;
                            if scope.inline.is_empty() {
                                out.file_test = true;
                            }
                        } else {
                            pending_test = true;
                        }
                    }
                    if let Some(path) = path_attribute(&attribute) {
                        pending_path = Some(path);
                    }
                    // Attribute arguments may name paths (`#[derive(a::B)]`).
                    let mut inner_scope = Scope {
                        inline: scope.inline.clone(),
                        test: test_now,
                    };
                    walk(&attribute, &mut inner_scope, out);
                    i = at + 1;
                    continue;
                }
                i += 1;
            }
            // `use<'a>` is precise capturing in a return type, not an import.
            TokenTree::Ident(ident) if ident == "use" && !is_punct(trees.get(i + 1), '<') => {
                let end = (i + 1..trees.len())
                    .find(|&j| is_punct(trees.get(j), ';'))
                    .unwrap_or(trees.len());
                let mut leaves = Vec::new();
                if use_tree(&trees[i + 1..end], Vec::new(), false, &mut leaves) {
                    for leaf in leaves {
                        if let Some(target) = banned_import(&leaf.segments, leaf.glob) {
                            out.file_uses.push(FileUse {
                                line: leaf.line,
                                target,
                                test: test_now,
                            });
                        }
                        out.refs.push(RelRef {
                            inline: scope.inline.clone(),
                            segments: leaf.segments,
                            alias: leaf.alias,
                            is_use: true,
                            glob: leaf.glob,
                            rooted: leaf.rooted,
                            line: leaf.line,
                            test: test_now,
                        });
                    }
                    pending_test = false;
                    pending_path = None;
                    i = end + 1;
                } else {
                    // Not an import (`use` inside macro arguments): scan the tokens as
                    // ordinary ones, so no path after it is lost.
                    i += 1;
                }
            }
            TokenTree::Ident(ident)
                if ident == "extern"
                    && ident_of(trees.get(i + 1)).as_deref() == Some("crate")
                    && ident_of(trees.get(i + 2)).as_deref() == Some("self") =>
            {
                out.extern_self.push(line_of(&trees[i]));
                i += 3;
            }
            TokenTree::Ident(ident)
                if ident == "mod"
                    && ident_of(trees.get(i + 1)).is_some()
                    && !is_punct(i.checked_sub(1).and_then(|j| trees.get(j)), ':') =>
            {
                let name = ident_of(trees.get(i + 1)).unwrap_or_default();
                match trees.get(i + 2) {
                    Some(TokenTree::Punct(p)) if p.as_char() == ';' => {
                        out.mods.push(ModDecl {
                            inline: scope.inline.clone(),
                            name,
                            path_attr: pending_path.take(),
                            test: test_now,
                        });
                        pending_test = false;
                        i += 3;
                    }
                    Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace => {
                        let mut inline = scope.inline.clone();
                        inline.push(name);
                        out.inline_mods.push(inline.clone());
                        let body: Vec<TokenTree> = group.stream().into_iter().collect();
                        let mut inner = Scope {
                            inline,
                            test: test_now,
                        };
                        walk(&body, &mut inner, out);
                        pending_test = false;
                        pending_path = None;
                        i += 3;
                    }
                    _ => i += 1,
                }
            }
            TokenTree::Ident(ident)
                if (ident == "include_str" || ident == "include_bytes")
                    && is_punct(trees.get(i + 1), '!')
                    && matches!(trees.get(i + 2), Some(TokenTree::Group(_))) =>
            {
                if let Some(TokenTree::Group(group)) = trees.get(i + 2) {
                    let body: Vec<TokenTree> = group.stream().into_iter().collect();
                    if let Some(path) = string_literal(body.first()) {
                        out.include_uses.push(IncludeUse {
                            line: line_of(&trees[i]),
                            path,
                        });
                    }
                }
                i += 3;
            }
            TokenTree::Ident(ident)
                if ident == "include"
                    && is_punct(trees.get(i + 1), '!')
                    && matches!(trees.get(i + 2), Some(TokenTree::Group(_))) =>
            {
                if let Some(TokenTree::Group(group)) = trees.get(i + 2) {
                    let body: Vec<TokenTree> = group.stream().into_iter().collect();
                    if let Some(path) = string_literal(body.first()) {
                        out.include_uses.push(IncludeUse {
                            line: line_of(&trees[i]),
                            path: path.clone(),
                        });
                        out.includes.push(Include {
                            inline: scope.inline.clone(),
                            path,
                            test: test_now,
                        });
                    }
                }
                i += 3;
            }
            TokenTree::Group(group) => {
                let body: Vec<TokenTree> = group.stream().into_iter().collect();
                let mut inner = Scope {
                    inline: scope.inline.clone(),
                    test: test_now,
                };
                walk(&body, &mut inner, out);
                if group.delimiter() == Delimiter::Brace {
                    pending_test = false;
                    pending_path = None;
                    angle = 0;
                }
                i += 1;
            }
            TokenTree::Punct(p) if p.as_char() == ';' => {
                pending_test = false;
                pending_path = None;
                angle = 0;
                i += 1;
            }
            // `#[cfg(test)]` on a field or a match arm ends at its `,`.
            TokenTree::Punct(p) if p.as_char() == ',' && angle <= 0 => {
                pending_test = false;
                pending_path = None;
                i += 1;
            }
            TokenTree::Punct(p) if p.as_char() == '<' => {
                angle += 1;
                i += 1;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                let arrow = matches!(
                    i.checked_sub(1).and_then(|j| trees.get(j)),
                    Some(TokenTree::Punct(prev)) if matches!(prev.as_char(), '-' | '=')
                );
                if !arrow {
                    angle -= 1;
                }
                i += 1;
            }
            _ => {
                // A call that looks a file up: `.exists()`, `.canonicalize()`, ...
                if let Some(name) = ident_of(trees.get(i))
                    && FILE_CALLS.contains(&name.as_str())
                    && is_punct(i.checked_sub(1).and_then(|j| trees.get(j)), '.')
                    && !is_punct(i.checked_sub(2).and_then(|j| trees.get(j)), '.')
                    && matches!(
                        trees.get(i + 1),
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis
                    )
                {
                    out.file_uses.push(FileUse {
                        line: line_of(&trees[i]),
                        target: format!(".{name}()"),
                        test: test_now,
                    });
                }
                if let Some((segments, rooted, next)) = path_at(trees, i) {
                    if segments.len() >= 2 {
                        let banned = banned_file_path(&segments).map(str::to_owned).or_else(|| {
                            let last = segments.last()?;
                            let owner = segments.get(segments.len() - 2)?;
                            (FILE_CALLS.contains(&last.as_str())
                                && (owner == "Path" || owner == "PathBuf"))
                                .then(|| format!(".{last}()"))
                        });
                        if let Some(target) = banned {
                            out.file_uses.push(FileUse {
                                line: line_of(&trees[i]),
                                target,
                                test: test_now,
                            });
                        }
                        out.refs.push(RelRef {
                            inline: scope.inline.clone(),
                            segments,
                            alias: None,
                            is_use: false,
                            glob: false,
                            rooted,
                            line: line_of(&trees[i]),
                            test: test_now,
                        });
                    }
                    i = next;
                } else {
                    i += 1;
                }
            }
        }
    }
}

/// A path starting at `i`: `a::b::c`, `::a::b` (rooted: the first segment is a crate) or
/// `$crate::a`. A path that continues one already started (`x::<T>::y`, `a::b`'s `b`) or
/// follows `.` or a lifetime tick is not a start. Returns the segments, whether the path
/// has a leading `::`, and the index after it.
fn path_at(trees: &[TokenTree], i: usize) -> Option<(Vec<String>, bool, usize)> {
    let previous = i.checked_sub(1).and_then(|j| trees.get(j));
    let after_colons =
        is_punct(previous, ':') && is_punct(i.checked_sub(2).and_then(|j| trees.get(j)), ':');
    // `::` that follows a name or a generic argument list continues a path; any other `::`
    // (after `(`, `=`, `->`, `:` or a keyword such as `return`) is a leading one.
    let continues = match i.checked_sub(3).and_then(|j| trees.get(j)) {
        Some(TokenTree::Ident(ident)) => {
            !KEYWORDS_BEFORE_PATH.contains(&ident_name(ident).as_str())
        }
        Some(TokenTree::Punct(p)) if p.as_char() == '>' => !matches!(
            i.checked_sub(4).and_then(|j| trees.get(j)),
            Some(TokenTree::Punct(arrow)) if matches!(arrow.as_char(), '-' | '=')
        ),
        _ => false,
    };
    let rooted = after_colons && !continues;
    // A single `.` is a field or method access; `..` is a range, and a path may follow it.
    let after_dot =
        is_punct(previous, '.') && !is_punct(i.checked_sub(2).and_then(|j| trees.get(j)), '.');
    if after_dot || is_punct(previous, '\'') || (after_colons && !rooted) {
        return None;
    }
    let (first, mut j) = if is_punct(trees.get(i), '$') {
        match ident_of(trees.get(i + 1)) {
            Some(name) if name == "crate" => (name, i + 2),
            _ => return None,
        }
    } else {
        (ident_of(trees.get(i))?, i + 1)
    };
    if KEYWORDS_BEFORE_PATH.contains(&first.as_str()) {
        return None;
    }
    let mut segments = vec![first];
    while is_punct(trees.get(j), ':')
        && matches!(trees.get(j), Some(TokenTree::Punct(p)) if p.spacing() == Spacing::Joint)
        && is_punct(trees.get(j + 1), ':')
    {
        match ident_of(trees.get(j + 2)) {
            Some(name) => {
                segments.push(name);
                j += 3;
            }
            None => break,
        }
    }
    Some((segments, rooted, j))
}

/// Flattens one `use` tree into its leaves. `false` when the tokens are not an import tree
/// (a `use` inside macro arguments may be anything); the leaves are then not to be used.
fn use_tree(
    trees: &[TokenTree],
    mut prefix: Vec<String>,
    mut rooted: bool,
    out: &mut Vec<LeafRef>,
) -> bool {
    let mut i = 0;
    if prefix.is_empty() && is_punct(trees.first(), ':') && is_punct(trees.get(1), ':') {
        rooted = true;
        i = 2;
    }
    loop {
        match trees.get(i) {
            // `$crate` inside a `macro_rules!` body.
            Some(TokenTree::Punct(p)) if p.as_char() == '$' => i += 1,
            // An attribute on a leaf of a grouped import.
            Some(TokenTree::Punct(p))
                if p.as_char() == '#'
                    && matches!(
                        trees.get(i + 1),
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket
                    ) =>
            {
                i += 2
            }
            Some(TokenTree::Ident(ident)) => {
                let name = ident_name(ident);
                let line = line_of(&trees[i]);
                i += 1;
                if ident_of(trees.get(i)).as_deref() == Some("as") {
                    let Some(alias) = ident_of(trees.get(i + 1)) else {
                        return false;
                    };
                    if i + 2 != trees.len() {
                        return false;
                    }
                    prefix.push(name);
                    out.push(LeafRef::new(prefix, Some(alias), false, rooted, line));
                    return true;
                }
                prefix.push(name);
                if i >= trees.len() {
                    out.push(LeafRef::new(prefix, None, false, rooted, line));
                    return true;
                }
                if is_punct(trees.get(i), ':') && is_punct(trees.get(i + 1), ':') {
                    i += 2;
                } else {
                    return false;
                }
            }
            Some(TokenTree::Punct(p)) if p.as_char() == '*' => {
                if i + 1 != trees.len() {
                    return false;
                }
                out.push(LeafRef::new(prefix, None, true, rooted, line_of(&trees[i])));
                return true;
            }
            Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace => {
                if i + 1 != trees.len() {
                    return false;
                }
                let body: Vec<TokenTree> = group.stream().into_iter().collect();
                let mut ok = true;
                for part in body.split(|tree| is_punct(Some(tree), ',')) {
                    if !part.is_empty() {
                        ok &= use_tree(part, prefix.clone(), rooted, out);
                    }
                }
                return ok;
            }
            _ => return false,
        }
    }
}

/// One leaf of a `use` tree: a reference plus the name it binds.
struct LeafRef {
    segments: Vec<String>,
    alias: Option<String>,
    glob: bool,
    rooted: bool,
    line: usize,
}

impl LeafRef {
    fn new(
        mut segments: Vec<String>,
        alias: Option<String>,
        glob: bool,
        rooted: bool,
        line: usize,
    ) -> Self {
        // `use a::b::{self}` names `a::b`.
        let name_from = if segments.len() > 1 && segments.last().is_some_and(|last| last == "self")
        {
            segments.pop();
            segments.last().cloned()
        } else {
            segments.last().cloned()
        };
        let alias = if glob {
            None
        } else {
            alias.or(name_from).filter(|name| name != "_")
        };
        Self {
            segments,
            alias,
            glob,
            rooted,
            line,
        }
    }
}

// ---------------------------------------------------------------------------
// Module tree
// ---------------------------------------------------------------------------

/// File contents replacing the files on disk, keyed by `src/...` path. Lets a test
/// change one file in memory and scan the real tree around it.
type Overlay = HashMap<String, String>;

/// Parsed real files, shared by every test in the binary: the tree is read once.
static PARSED_CACHE: LazyLock<Mutex<HashMap<String, Arc<ParsedFile>>>> =
    LazyLock::new(Mutex::default);

fn read_source(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{path}: cannot read: {error}"))
}

fn parsed(path: &str, overlay: &Overlay) -> Arc<ParsedFile> {
    if let Some(source) = overlay.get(path) {
        return Arc::new(parse_file(path, source));
    }
    let mut cache = PARSED_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(found) = cache.get(path) {
        return Arc::clone(found);
    }
    let file = Arc::new(parse_file(path, &read_source(path)));
    cache.insert(path.to_owned(), Arc::clone(&file));
    file
}

struct FileFacts {
    path: String,
    /// The file whose module this text belongs to (itself, unless `include!`d).
    owner: usize,
    /// The module this text sits in.
    module: Module,
    /// Declared under `#[cfg(test)]`, or only compiled for tests.
    test: bool,
    refs: Vec<Ref>,
    file_uses: Vec<FileUse>,
    /// `(line, path of the included file as joined to this file's directory)`.
    includes_at: Vec<(usize, String)>,
}

struct Ref {
    module: Module,
    segments: Vec<String>,
    alias: Option<String>,
    is_use: bool,
    glob: bool,
    rooted: bool,
    line: usize,
    test: bool,
}

struct Tree {
    files: Vec<FileFacts>,
    /// Every module, mapped to the file index that holds it.
    modules: BTreeMap<Module, usize>,
}

struct Loader<'a> {
    overlay: &'a Overlay,
    tree: Tree,
    /// Each file with the module path it was first reached at.
    visited: BTreeMap<String, Module>,
}

impl Loader<'_> {
    /// `child_base`: directory in which `mod x;` declarations of this file are looked up.
    fn load(
        &mut self,
        path: &str,
        module: Module,
        test: bool,
        child_base: Option<PathBuf>,
        owner: Option<usize>,
    ) {
        match self.visited.get(path) {
            Some(first) if *first == module => return,
            Some(first) => panic!(
                "{path} is compiled at two module paths, {} and {}: the guard would check only \
                 one of them",
                module_string(first),
                module_string(&module)
            ),
            None => {
                self.visited.insert(path.to_owned(), module.clone());
            }
        }
        let file = parsed(path, self.overlay);
        let index = self.tree.files.len();
        let test = test || file.file_test;
        let file_dir = Path::new(path)
            .parent()
            .expect("source files have a directory")
            .to_path_buf();
        // lib.rs, main.rs, mod.rs and `#[path]` files look up children beside
        // themselves; `foo.rs` looks them up in `foo/`.
        let child_base = child_base.unwrap_or_else(|| file_dir.clone());

        let refs = file
            .refs
            .iter()
            .map(|r| {
                let mut at = module.clone();
                at.extend(r.inline.iter().cloned());
                Ref {
                    module: at,
                    segments: r.segments.clone(),
                    alias: r.alias.clone(),
                    is_use: r.is_use,
                    glob: r.glob,
                    rooted: r.rooted,
                    line: r.line,
                    test: r.test,
                }
            })
            .collect();
        let file_uses = file
            .file_uses
            .iter()
            .map(|u| FileUse {
                line: u.line,
                target: u.target.clone(),
                test: u.test,
            })
            .collect();
        self.tree.files.push(FileFacts {
            path: path.to_owned(),
            owner: owner.unwrap_or(index),
            module: module.clone(),
            test,
            refs,
            file_uses,
            includes_at: file
                .include_uses
                .iter()
                .map(|u| (u.line, path_string(&file_dir.join(&u.path))))
                .collect(),
        });
        self.tree.modules.entry(module.clone()).or_insert(index);
        for inline in &file.inline_mods {
            let mut at = module.clone();
            at.extend(inline.iter().cloned());
            self.tree.modules.entry(at).or_insert(index);
        }

        for include in &file.includes {
            let target = file_dir.join(&include.path);
            let mut at = module.clone();
            at.extend(include.inline.iter().cloned());
            self.load(
                &path_string(&target),
                at,
                test || include.test,
                Some(child_base.clone()),
                Some(owner.unwrap_or(index)),
            );
        }
        for decl in &file.mods {
            let mut at = module.clone();
            at.extend(decl.inline.iter().cloned());
            at.push(decl.name.clone());
            let mut base = child_base.clone();
            let mut attr_base = file_dir.clone();
            for name in &decl.inline {
                base.push(name);
                attr_base = base.clone();
            }
            let (target, next_base) = match &decl.path_attr {
                Some(explicit) => (attr_base.join(explicit), None),
                None => {
                    let flat = base.join(format!("{}.rs", decl.name));
                    let nested = base.join(&decl.name).join("mod.rs");
                    if self.exists(&path_string(&flat)) {
                        (flat, Some(base.join(&decl.name)))
                    } else if self.exists(&path_string(&nested)) {
                        (nested, None)
                    } else {
                        panic!(
                            "{path}: `mod {};` has no file at {} or {}",
                            decl.name,
                            path_string(&flat),
                            path_string(&nested)
                        );
                    }
                }
            };
            self.load(
                &path_string(&target),
                at,
                test || decl.test,
                next_base,
                None,
            );
        }
    }

    fn exists(&self, path: &str) -> bool {
        self.overlay.contains_key(path) || Path::new(path).is_file()
    }
}

/// `a/b/../c` as `a/c`.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn path_string(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<String>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: cannot list: {error}", dir.display()));
    for entry in entries {
        let path = entry
            .unwrap_or_else(|error| panic!("{}: cannot list: {error}", dir.display()))
            .path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path_string(&path));
        }
    }
}

fn load_roots(overlay: &Overlay, roots: &[&str]) -> Tree {
    let mut loader = Loader {
        overlay,
        tree: Tree {
            files: Vec::new(),
            modules: BTreeMap::new(),
        },
        visited: BTreeMap::new(),
    };
    for root in roots {
        loader.load(root, Vec::new(), false, None, None);
    }
    loader.tree
}

fn load_tree(overlay: &Overlay) -> Tree {
    let tree = load_roots(overlay, &["src/lib.rs", "src/main.rs"]);

    let mut on_disk = Vec::new();
    collect_rs_files(Path::new("src"), &mut on_disk);
    assert!(
        !on_disk.is_empty() && !tree.files.is_empty(),
        "the scan found no files under src/"
    );
    let reached: BTreeSet<&str> = tree.files.iter().map(|f| f.path.as_str()).collect();
    let orphans: Vec<&String> = on_disk
        .iter()
        .filter(|path| !reached.contains(path.as_str()))
        .collect();
    assert!(
        orphans.is_empty(),
        "files under src/ that no `mod` declaration or `include!` reaches (the guard cannot place \
         them in the module tree): {orphans:?}"
    );
    tree
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

struct Resolved {
    /// Identifies the written path; a path with several candidates has several entries.
    id: usize,
    file: usize,
    line: usize,
    test: bool,
    /// One candidate full path below the crate root.
    path: Module,
    glob: bool,
    is_use: bool,
}

/// Names bound by `use`, per module. A name holds every module it is bound to: two
/// functions of one file may bind it differently, and the guard cannot tell which a
/// path means, so it follows all of them.
type Bindings = BTreeMap<(Module, String), BTreeSet<Module>>;

/// Every full path a written path may stand for. Names are looked up at each step:
/// the first segment in the module's bindings and child modules, and each later
/// segment in the bindings of the module reached so far (`self::layers::x`).
fn resolve_path(
    segments: &[String],
    rooted: bool,
    module: &Module,
    bindings: &Bindings,
    modules: &BTreeMap<Module, usize>,
) -> Vec<Module> {
    let Some(first) = segments.first() else {
        return Vec::new();
    };
    let mut skip = 1;
    let mut candidates: BTreeSet<Module> = BTreeSet::new();
    // A path with a leading `::` starts at a crate: external, unless the crate is this one.
    if rooted && first != "rustain" {
        return Vec::new();
    }
    match first.as_str() {
        // `rustain` is this crate's own name, as the binary and the tests write it.
        "crate" | "rustain" => {
            candidates.insert(Vec::new());
        }
        "self" => {
            candidates.insert(module.clone());
        }
        "super" => {
            let mut up = module.clone();
            if up.pop().is_none() {
                return Vec::new();
            }
            while segments.get(skip).is_some_and(|s| s == "super") {
                if up.pop().is_none() {
                    return Vec::new();
                }
                skip += 1;
            }
            candidates.insert(up);
        }
        name => {
            if let Some(bound) = bindings.get(&(module.clone(), name.to_owned())) {
                candidates.extend(bound.iter().cloned());
            }
            let mut child = module.clone();
            child.push(name.to_owned());
            if modules.contains_key(&child) {
                candidates.insert(child);
            }
        }
    }
    for segment in &segments[skip..] {
        let mut next = BTreeSet::new();
        for candidate in &candidates {
            if let Some(bound) = bindings.get(&(candidate.clone(), segment.clone())) {
                next.extend(bound.iter().cloned());
            }
            let mut extended = candidate.clone();
            extended.push(segment.clone());
            next.insert(extended);
        }
        candidates = next;
    }
    candidates.into_iter().collect()
}

/// The bindings of the whole tree, collected until nothing new turns up. They cross
/// files: a child module sees the names its parent bound (`super::layers::x`).
fn collect_bindings(tree: &Tree) -> Bindings {
    let mut children: BTreeMap<Module, Vec<&Module>> = BTreeMap::new();
    for module in tree.modules.keys().filter(|module| !module.is_empty()) {
        children
            .entry(module[..module.len() - 1].to_vec())
            .or_default()
            .push(module);
    }
    let uses: Vec<&Ref> = tree
        .files
        .iter()
        .flat_map(|file| file.refs.iter().filter(|r| r.is_use))
        .collect();

    let mut bindings: Bindings = BTreeMap::new();
    loop {
        let mut found: Vec<(Module, String, Module)> = Vec::new();
        for leaf in &uses {
            for path in resolve_path(
                &leaf.segments,
                leaf.rooted,
                &leaf.module,
                &bindings,
                &tree.modules,
            ) {
                if !leaf.glob {
                    if let Some(name) = &leaf.alias
                        && tree.modules.contains_key(&path)
                    {
                        found.push((leaf.module.clone(), name.clone(), path));
                    }
                    continue;
                }
                // A glob brings in the child modules and the names bound by `use`.
                for child in children.get(&path).into_iter().flatten() {
                    let name = child.last().cloned().unwrap_or_default();
                    found.push((leaf.module.clone(), name, (*child).clone()));
                }
                found.extend(
                    bindings
                        .range((path.clone(), String::new())..)
                        .take_while(|((module, _), _)| *module == path)
                        .flat_map(|((_, name), bound)| {
                            bound
                                .iter()
                                .map(|target| (leaf.module.clone(), name.clone(), target.clone()))
                        }),
                );
            }
        }
        let mut changed = false;
        for (module, name, target) in found {
            changed |= bindings.entry((module, name)).or_default().insert(target);
        }
        if !changed {
            return bindings;
        }
    }
}

/// Resolves every path of every file.
fn resolve_all(tree: &Tree) -> Vec<Resolved> {
    let bindings = collect_bindings(tree);
    let mut resolved = Vec::new();
    let mut id = 0;
    for (index, file) in tree.files.iter().enumerate() {
        for r in &file.refs {
            id += 1;
            for path in resolve_path(&r.segments, r.rooted, &r.module, &bindings, &tree.modules) {
                if !r.glob && path.is_empty() {
                    continue;
                }
                resolved.push(Resolved {
                    id,
                    file: index,
                    line: r.line,
                    test: r.test,
                    path,
                    glob: r.glob,
                    is_use: r.is_use,
                });
            }
        }
    }
    resolved
}

/// The deepest known module on a path: moving an item inside a module changes nothing.
fn deepest_module(path: &Module, modules: &BTreeMap<Module, usize>) -> Module {
    (0..=path.len())
        .rev()
        .map(|len| path[..len].to_vec())
        .find(|candidate| modules.contains_key(candidate))
        .unwrap_or_default()
}

fn module_string(module: &Module) -> String {
    if module.is_empty() {
        "crate".to_owned()
    } else {
        format!("crate::{}", module.join("::"))
    }
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Violation {
    rule: &'static str,
    file: String,
    line: usize,
    target: String,
}

fn under(path: &str, prefix: &str) -> bool {
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn violations_of(r: &Resolved, file: &str) -> Vec<&'static str> {
    let first = r.path.first().map(String::as_str);
    let second = r.path.get(1).map(String::as_str);
    let mut broken = Vec::new();
    // The domain refers to nothing outside itself: not `crate::adapters`, and not an
    // item re-exported at the crate root (`crate::Something`) either.
    if under(file, "src/domain")
        && (first.is_some_and(|name| name != "domain") || (r.glob && r.path.is_empty()))
    {
        broken.push(DOMAIN);
    }
    let startup_home = file == "src/main.rs"
        || file == "src/infrastructure/startup.rs"
        || under(file, "src/infrastructure/startup");
    if first == Some("infrastructure") && second == Some("startup") && !startup_home {
        broken.push(STARTUP);
    }
    if first == Some("adapters")
        && second == Some("cli")
        && !startup_home
        && !under(file, "src/adapters/cli")
    {
        broken.push(CLI);
    }
    // Imports only: inline CLI-to-TUI paths are not covered yet (see the module comment).
    if r.is_use
        && first == Some("adapters")
        && second == Some("tui")
        && under(file, "src/adapters/cli")
    {
        broken.push(CLI_TUI);
    }
    broken
}

struct Report {
    files: usize,
    violations: Vec<Violation>,
    largest_cyclic_group: usize,
}

fn scan(overlay: &Overlay) -> Report {
    let tree = load_tree(overlay);
    let resolved = resolve_all(&tree);

    let mut violations = Vec::new();
    // A path with several candidates breaks a rule once if any candidate breaks it.
    let mut counted: BTreeSet<(usize, &str)> = BTreeSet::new();
    for r in &resolved {
        let file = &tree.files[r.file];
        let target = deepest_module(&r.path, &tree.modules);
        for rule in violations_of(r, &file.path) {
            if !counted.insert((r.id, rule)) {
                continue;
            }
            violations.push(Violation {
                rule,
                file: file.path.clone(),
                line: r.line,
                target: if r.glob && r.path.is_empty() {
                    "crate::*".to_owned()
                } else {
                    module_string(&target)
                },
            });
        }
    }
    // The domain pulls no source file of the adapters or the infrastructure in by path.
    for file in &tree.files {
        if !under(&file.path, "src/domain") {
            continue;
        }
        for (line, included) in &file.includes_at {
            let target = normalize(included);
            if under(&target, "src") && !under(&target, "src/domain") {
                violations.push(Violation {
                    rule: DOMAIN,
                    file: file.path.clone(),
                    line: *line,
                    target: format!("include of {target}"),
                });
            }
        }
    }
    // File access in domain production code. Test-only code is exempt, decided as
    // `production_edges` decides it: by the file's and the site's own `cfg`.
    for file in &tree.files {
        if !under(&file.path, "src/domain") || file.test {
            continue;
        }
        for site in file.file_uses.iter().filter(|site| !site.test) {
            violations.push(Violation {
                rule: FILES,
                file: file.path.clone(),
                line: site.line,
                target: site.target.clone(),
            });
        }
    }
    violations.sort();
    Report {
        files: tree.files.len(),
        violations,
        largest_cyclic_group: largest_cyclic_group(
            tree.files.len(),
            &production_edges(&tree, &resolved),
        ),
    }
}

// ---------------------------------------------------------------------------
// Cycles
// ---------------------------------------------------------------------------

/// `(from, to)` for every production file that refers to another one. A module's
/// references to its own descendants are left out: the two always move to a crate
/// together, and the `pub use child::X` lines of a `mod.rs` would otherwise tie all
/// its children into one cycle and hide the coupling between parts.
fn production_edges(tree: &Tree, resolved: &[Resolved]) -> Vec<(usize, usize)> {
    let mut edges = BTreeSet::new();
    for r in resolved {
        let file = &tree.files[r.file];
        let target = deepest_module(&r.path, &tree.modules);
        let Some(&home) = tree.modules.get(&target) else {
            continue;
        };
        let (from, to) = (file.owner, tree.files[home].owner);
        if file.test || r.test || tree.files[to].test || from == to {
            continue;
        }
        if tree.files[to].module.starts_with(&tree.files[from].module) {
            continue;
        }
        edges.insert((from, to));
    }
    edges.into_iter().collect()
}

/// Size of the largest strongly connected group (two or more nodes), 0 when the
/// graph has no cycle. Iterative, so a long chain of files cannot overflow the stack.
fn largest_cyclic_group(nodes: usize, edges: &[(usize, usize)]) -> usize {
    let mut next: Vec<Vec<usize>> = vec![Vec::new(); nodes];
    for &(from, to) in edges {
        next[from].push(to);
    }
    let unvisited = usize::MAX;
    let mut order = vec![unvisited; nodes];
    let mut low = vec![0usize; nodes];
    let mut on_stack = vec![false; nodes];
    let mut stack = Vec::new();
    let mut counter = 0;
    let mut largest = 0;
    for root in 0..nodes {
        if order[root] != unvisited {
            continue;
        }
        order[root] = counter;
        low[root] = counter;
        counter += 1;
        stack.push(root);
        on_stack[root] = true;
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some(&(node, edge)) = work.last() {
            if let Some(&to) = next[node].get(edge) {
                if let Some(top) = work.last_mut() {
                    top.1 += 1;
                }
                if order[to] == unvisited {
                    order[to] = counter;
                    low[to] = counter;
                    counter += 1;
                    stack.push(to);
                    on_stack[to] = true;
                    work.push((to, 0));
                } else if on_stack[to] {
                    low[node] = low[node].min(order[to]);
                }
            } else {
                work.pop();
                if low[node] == order[node] {
                    let mut size = 0;
                    while let Some(member) = stack.pop() {
                        on_stack[member] = false;
                        size += 1;
                        if member == node {
                            break;
                        }
                    }
                    if size >= 2 {
                        largest = largest.max(size);
                    }
                }
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[node]);
                }
            }
        }
    }
    largest
}

fn report_line(report: &Report) -> String {
    format!(
        "dependency-direction: scanned {} files; largest cyclic group of production files: {}",
        report.files, report.largest_cyclic_group
    )
}

// ---------------------------------------------------------------------------
// Exception list
// ---------------------------------------------------------------------------

/// `(rule, file, target module, count)`.
type Entry<'a> = (&'a str, &'a str, &'a str, usize);

/// Compares the measured violations with the exception list. Returns one message
/// per problem; empty means the tree and the list agree exactly.
fn check(
    violations: &[Violation],
    entries: &[Entry],
    pinned: &[(&str, usize)],
    accepted: &[Entry],
) -> Vec<String> {
    let mut problems = Vec::new();

    // Every entry must be one of today's, with a count that has not grown.
    let frozen: BTreeMap<(&str, &str, &str), usize> = accepted
        .iter()
        .map(|&(rule, file, target, count)| ((rule, file, target), count))
        .collect();
    for &(rule, file, target, count) in entries {
        match frozen.get(&(rule, file, target)) {
            None => problems.push(format!(
                "exception ({rule}, {file}, {target}) is not in ACCEPTED: an exception may not be \
                 added, even in exchange for removing another; fix the reference"
            )),
            Some(&was) if count > was => problems.push(format!(
                "exception ({rule}, {file}, {target}) lists {count}, above the {was} in ACCEPTED: \
                 counts may only fall"
            )),
            Some(_) => {}
        }
    }

    let mut measured: BTreeMap<(&str, &str, &str), Vec<usize>> = BTreeMap::new();
    for v in violations {
        measured
            .entry((v.rule, v.file.as_str(), v.target.as_str()))
            .or_default()
            .push(v.line);
    }

    let mut listed: BTreeMap<(&str, &str, &str), usize> = BTreeMap::new();
    for &(rule, file, target, count) in entries {
        if !RULES.contains(&rule) {
            problems.push(format!(
                "exception for unknown rule `{rule}`: {file} -> {target}"
            ));
        }
        if listed.insert((rule, file, target), count).is_some() {
            problems.push(format!("exception listed twice: {rule} {file} -> {target}"));
        }
    }

    for (&(rule, file, target), lines) in &measured {
        let allowed = listed.get(&(rule, file, target)).copied().unwrap_or(0);
        if lines.len() > allowed {
            let at: Vec<String> = lines.iter().map(|line| format!("{file}:{line}")).collect();
            problems.push(format!(
                "rule {rule}: {file} refers to {target}, found {} reference(s) but {allowed} listed \
                 (at {}). Fix the reference. The exception list may only shrink; its totals are \
                 pinned and may only fall",
                lines.len(),
                at.join(", ")
            ));
        }
    }
    for (&(rule, file, target), &count) in &listed {
        let found = measured
            .get(&(rule, file, target))
            .map_or(0, |lines| lines.len());
        if found < count || count == 0 {
            problems.push(format!(
                "stale exception ({rule}, {file}, {target}): lists {count} but the tree has {found}; \
                 lower or remove the entry and lower the pinned total"
            ));
        }
    }

    for rule in RULES {
        let total: usize = entries
            .iter()
            .filter(|(r, ..)| *r == rule)
            .map(|(.., count)| count)
            .sum();
        match pinned.iter().find(|(r, _)| *r == rule) {
            None => problems.push(format!("no pinned total for rule {rule}")),
            Some(&(_, pin)) if total > pin => problems.push(format!(
                "rule {rule}: exceptions total {total} above the pinned {pin}; the total may only fall"
            )),
            Some(&(_, pin)) if total < pin => problems.push(format!(
                "rule {rule}: exceptions total {total} below the pinned {pin}; lower the pin to {total}"
            )),
            Some(_) => {}
        }
    }
    problems
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

static BASELINE: LazyLock<Report> = LazyLock::new(|| scan(&Overlay::new()));

#[test]
fn source_dependencies_follow_the_rules_and_the_exception_list_is_exact() {
    let report = &*BASELINE;
    // The test harness hides `println!` of a passing test; stderr is written directly.
    let _ = writeln!(std::io::stderr(), "{}", report_line(report));
    assert!(report.files > 0, "the scan read no files");
    let problems = check(
        &report.violations,
        exceptions::EXCEPTIONS,
        exceptions::PINNED_TOTALS,
        exceptions::ACCEPTED,
    );
    assert!(
        problems.is_empty(),
        "dependency direction broken:\n{}",
        problems.join("\n")
    );
}

/// An exception list that matches `violations` exactly, with matching pins.
fn list_matching(violations: &[Violation]) -> (Vec<Entry<'_>>, Vec<(&'static str, usize)>) {
    let mut counts: BTreeMap<(&'static str, &str, &str), usize> = BTreeMap::new();
    for v in violations {
        *counts
            .entry((v.rule, v.file.as_str(), v.target.as_str()))
            .or_default() += 1;
    }
    let entries: Vec<Entry<'_>> = counts
        .into_iter()
        .map(|((rule, file, target), count)| (rule, file, target, count))
        .collect();
    let pins = RULES
        .iter()
        .map(|&rule| {
            let total = entries
                .iter()
                .filter(|(r, ..)| *r == rule)
                .map(|(.., c)| c)
                .sum();
            (rule, total)
        })
        .collect();
    (entries, pins)
}

const DOMAIN_FILE: &str = "src/domain/clock.rs";
const ADAPTER_FILE: &str = "src/adapters/clipboard_adapter.rs";
const DAEMON_FILE: &str = "src/adapters/daemon/roster_room.rs";
const CLI_FILE: &str = "src/adapters/cli/util.rs";

fn scan_with(file: &str, extra: &str) -> Report {
    let mut overlay = Overlay::new();
    overlay.insert(file.to_owned(), format!("{}\n{extra}\n", read_source(file)));
    scan(&overlay)
}

/// The violations `report` has in `file` for `rule` beyond the unchanged tree.
fn added(report: &Report, rule: &str, file: &str) -> Vec<Violation> {
    let pick = |r: &Report| -> Vec<Violation> {
        r.violations
            .iter()
            .filter(|v| v.rule == rule && v.file == file)
            .cloned()
            .collect()
    };
    let before = pick(&BASELINE).len();
    let mut after = pick(report);
    assert!(
        after.len() >= before,
        "a change removed existing references"
    );
    after.split_off(before)
}

/// The gate's own message for `report` against the real list names file, line and rule.
fn gate_message(report: &Report) -> String {
    check(
        &report.violations,
        exceptions::EXCEPTIONS,
        exceptions::PINNED_TOTALS,
        exceptions::ACCEPTED,
    )
    .join("\n")
}

fn assert_domain_breaks(extra: &str, expected: usize) {
    let report = scan_with(DOMAIN_FILE, extra);
    let new = added(&report, DOMAIN, DOMAIN_FILE);
    assert_eq!(new.len(), expected, "references found in: {extra}\n{new:?}");
    let message = gate_message(&report);
    for v in &new {
        assert!(
            message.contains(&format!("{}:{}", v.file, v.line)) && message.contains(DOMAIN),
            "the gate message must name file, line and rule for {v:?}:\n{message}"
        );
    }
}

#[test]
fn a_plain_import_in_the_domain_fails() {
    assert_domain_breaks("use crate::adapters::cli::commands::Cli;", 1);
}

#[test]
fn a_multi_line_grouped_import_counts_each_leaf() {
    assert_domain_breaks(
        "use crate::{\n    adapters::{\n        cli::commands::Cli,\n        sandbox::SandboxAdapterKind,\n    },\n    domain::errors,\n};",
        2,
    );
}

#[test]
fn an_inline_path_in_a_signature_fails() {
    assert_domain_breaks(
        "pub fn __probe() -> crate::adapters::sandbox::SandboxAdapterKind { unimplemented!() }",
        1,
    );
}

#[test]
fn a_super_path_fails() {
    assert_domain_breaks(
        "fn __probe() { let _ = super::super::adapters::sandbox::SandboxAdapterKind::NoOp; }",
        1,
    );
}

#[test]
fn a_path_inside_a_macro_call_fails() {
    assert_domain_breaks(
        "fn __probe() { let _ = format!(\"{:?}\", crate::adapters::sandbox::SandboxAdapterKind::NoOp); }",
        1,
    );
}

#[test]
fn a_dollar_crate_path_fails() {
    assert_domain_breaks(
        "macro_rules! __probe { () => { $crate::adapters::sandbox::SandboxAdapterKind::NoOp }; }",
        1,
    );
}

#[test]
fn a_path_reached_through_an_alias_fails() {
    assert_domain_breaks(
        "use crate::adapters as a;\nfn __probe() { let _ = a::sandbox::SandboxAdapterKind::NoOp; }",
        2,
    );
}

#[test]
fn a_path_reached_through_an_imported_module_fails() {
    assert_domain_breaks(
        "use crate::adapters;\nfn __probe() { let _ = adapters::sandbox::SandboxAdapterKind::NoOp; }",
        2,
    );
}

#[test]
fn a_glob_of_the_crate_root_or_of_the_adapters_fails() {
    assert_domain_breaks("use crate::*;", 1);
    assert_domain_breaks("use crate::adapters::*;", 1);
}

#[test]
fn a_glob_of_infrastructure_reaches_startup_by_its_short_name() {
    let report = scan_with(
        ADAPTER_FILE,
        "use crate::infrastructure::*;\nfn __probe() { startup::run(); }",
    );
    let new = added(&report, STARTUP, ADAPTER_FILE);
    assert_eq!(new.len(), 1, "{new:?}");
}

#[test]
fn a_startup_import_in_an_adapter_fails() {
    let report = scan_with(ADAPTER_FILE, "use crate::infrastructure::startup::run;");
    let new = added(&report, STARTUP, ADAPTER_FILE);
    assert_eq!(new.len(), 1, "{new:?}");
    let message = gate_message(&report);
    assert!(
        message.contains(&format!("{ADAPTER_FILE}:{}", new[0].line)) && message.contains(STARTUP),
        "{message}"
    );
}

#[test]
fn startup_itself_and_main_may_refer_to_startup() {
    for file in ["src/infrastructure/startup.rs", "src/main.rs"] {
        let report = scan_with(
            file,
            "fn __probe() { crate::infrastructure::startup::run(); }",
        );
        assert!(added(&report, STARTUP, file).is_empty(), "{file}");
    }
}

#[test]
fn a_cli_import_in_the_daemon_fails() {
    let report = scan_with(DAEMON_FILE, "use crate::adapters::cli::commands::Cli;");
    let new = added(&report, CLI, DAEMON_FILE);
    assert_eq!(new.len(), 1, "{new:?}");
    let message = gate_message(&report);
    assert!(
        message.contains(&format!("{DAEMON_FILE}:{}", new[0].line)) && message.contains(CLI),
        "{message}"
    );
}

#[test]
fn the_cli_stays_out_of_the_tui() {
    let report = scan_with(
        CLI_FILE,
        "use crate::adapters::tui::handlers::config::Anything;",
    );
    assert_eq!(added(&report, CLI_TUI, CLI_FILE).len(), 1);
}

#[test]
fn conditional_code_counts_on_every_platform_and_feature_set() {
    for condition in [
        "#[cfg(feature = \"a-feature-that-is-off\")]",
        "#[cfg(target_os = \"macos\")]",
        "#[cfg(test)]",
    ] {
        assert_domain_breaks(
            &format!(
                "{condition}\nfn __probe() -> crate::adapters::sandbox::SandboxAdapterKind {{ unimplemented!() }}"
            ),
            1,
        );
    }
}

#[test]
fn comments_and_strings_are_not_code() {
    let report = scan_with(
        DOMAIN_FILE,
        "// crate::adapters::cli::commands::Cli\n\
         /* crate::adapters::cli::commands::Cli */\n\
         /// crate::adapters::cli::commands::Cli\n\
         //! crate::adapters::cli::commands::Cli\n\
         const __S: &str = \"crate::adapters::cli::commands::Cli\";\n\
         const __R: &str = r#\"crate::adapters::cli::commands::Cli\"#;",
    );
    assert!(added(&report, DOMAIN, DOMAIN_FILE).is_empty());
}

#[test]
fn a_mod_declaration_is_not_a_reference() {
    let report = scan_with(DOMAIN_FILE, "mod __probe { }");
    assert_eq!(report.violations, BASELINE.violations);
}

#[test]
fn a_new_exception_fails_with_or_without_matching_code() {
    let (entries, pins) = list_matching(&BASELINE.violations);
    let mut grown = entries.clone();
    grown.push((DOMAIN, DOMAIN_FILE, "crate::adapters::cli", 1));
    let problems = check(&BASELINE.violations, &grown, &pins, &entries).join("\n");
    assert!(problems.contains("may only fall"), "{problems}");

    // The code exists and the list names it, but the pinned total was not raised.
    let with_code = scan_with(DOMAIN_FILE, "use crate::adapters::cli::commands::Cli;");
    let mut grown = entries.clone();
    grown.push((DOMAIN, DOMAIN_FILE, "crate::adapters::cli::commands", 1));
    let problems = check(&with_code.violations, &grown, &pins, &entries).join("\n");
    assert!(problems.contains("may only fall"), "{problems}");
}

#[test]
fn a_stale_entry_or_an_inflated_count_fails_naming_the_entry() {
    let with_code = scan_with(DOMAIN_FILE, "use crate::adapters::cli::commands::Cli;");
    let (entries, pins) = list_matching(&with_code.violations);
    assert!(check(&with_code.violations, &entries, &pins, &entries).is_empty());

    let mut stale = entries.clone();
    stale.push((
        DOMAIN,
        "src/domain/models/mod.rs",
        "crate::adapters::cli",
        1,
    ));
    let mut stale_pins = pins.clone();
    stale_pins.iter_mut().find(|(r, _)| *r == DOMAIN).unwrap().1 += 1;
    let problems = check(&with_code.violations, &stale, &stale_pins, &entries).join("\n");
    assert!(
        problems.contains("stale exception")
            && problems.contains("src/domain/models/mod.rs")
            && problems.contains("crate::adapters::cli"),
        "{problems}"
    );

    let inflated: Vec<Entry> = entries
        .iter()
        .map(|&(rule, file, target, count)| {
            if file == DOMAIN_FILE && target == "crate::adapters::cli::commands" {
                (rule, file, target, count + 1)
            } else {
                (rule, file, target, count)
            }
        })
        .collect();
    let mut inflated_pins = pins.clone();
    inflated_pins
        .iter_mut()
        .find(|(r, _)| *r == DOMAIN)
        .unwrap()
        .1 += 1;
    let problems = check(&with_code.violations, &inflated, &inflated_pins, &entries).join("\n");
    assert!(
        problems.contains("stale exception") && problems.contains(DOMAIN_FILE),
        "{problems}"
    );
}

#[test]
fn a_second_reference_to_a_listed_target_fails_naming_both_counts() {
    let one = scan_with(DOMAIN_FILE, "use crate::adapters::cli::commands::Cli;");
    let (entries, pins) = list_matching(&one.violations);
    let two = scan_with(
        DOMAIN_FILE,
        "use crate::adapters::cli::commands::Cli;\nuse crate::adapters::cli::commands::Commands;",
    );
    let problems = check(&two.violations, &entries, &pins, &entries).join("\n");
    assert!(
        problems.contains(DOMAIN_FILE) && problems.contains("found 2 reference(s) but 1 listed"),
        "{problems}"
    );
}

#[test]
fn the_largest_cyclic_group_is_the_larger_of_two_cycles() {
    // 0 -> 1 -> 2 -> 0 (three files), 3 <-> 4 (two files), 5 in none, and a chain into the cycle.
    let edges = [(0, 1), (1, 2), (2, 0), (3, 4), (4, 3), (5, 0), (5, 3)];
    assert_eq!(largest_cyclic_group(6, &edges), 3);
    assert_eq!(largest_cyclic_group(3, &[(0, 1), (1, 2)]), 0);
}

#[test]
fn a_small_source_tree_is_measured_from_its_files() {
    let sample = |extra_in_e: &str| {
        let overlay: Overlay = [
            (
                "sample/lib.rs",
                "mod a; mod b; mod c; mod d; mod e; mod f; mod alone;",
            ),
            // Three files in a cycle: an import, an inline path and a relative path.
            // It also refers one way into the second cycle.
            ("sample/a.rs", "use crate::b::B; use crate::d::D;"),
            ("sample/b.rs", "pub fn b() -> crate::c::C { todo!() }"),
            ("sample/c.rs", "use super::a::A;"),
            // Two files in a cycle.
            ("sample/d.rs", "use crate::e::E;"),
            ("sample/e.rs", extra_in_e),
            // A re-exporting parent and its children are not a cycle.
            (
                "sample/f/mod.rs",
                "mod g; mod h; mod i; mod j; pub use g::G; pub use h::H; pub use i::I; pub use j::J;",
            ),
            ("sample/f/g.rs", "use super::H;"),
            ("sample/f/h.rs", "use super::I;"),
            ("sample/f/i.rs", "use super::J;"),
            ("sample/f/j.rs", "use super::G;"),
            ("sample/alone.rs", "use crate::a::A;"),
        ]
        .into_iter()
        .map(|(path, source)| (path.to_owned(), source.to_owned()))
        .collect();
        let tree = load_roots(&overlay, &["sample/lib.rs"]);
        let edges = production_edges(&tree, &resolve_all(&tree));
        largest_cyclic_group(tree.files.len(), &edges)
    };
    assert_eq!(sample("use crate::d::D;"), 3);
    // A reference back joins the two cycles, but only when it is production code.
    assert_eq!(
        sample("use crate::d::D; #[cfg(test)] mod tests { use crate::a::A; }"),
        3
    );
    assert_eq!(sample("use crate::d::D; use crate::a::A;"), 5);
}

#[test]
fn the_real_scan_reports_a_file_count() {
    let line = report_line(&BASELINE);
    assert!(BASELINE.files > 100, "{line}");
    assert!(line.contains(&BASELINE.files.to_string()), "{line}");
}

#[test]
fn a_path_after_a_range_operator_is_still_a_path() {
    assert_domain_breaks(
        "fn __probe() { let _ = ..crate::adapters::sandbox::SandboxAdapterKind::NoOp; }",
        1,
    );
    assert_domain_breaks(
        "fn __probe() { for _ in 0..super::super::adapters::sandbox::LIMIT {} }",
        1,
    );
}

#[test]
fn precise_capturing_is_not_an_import() {
    assert_domain_breaks(
        "pub fn __probe<'a>(x: &'a u8) -> impl Sized + use<'a> { let _ = crate::adapters::sandbox::SandboxAdapterKind::NoOp; x }",
        1,
    );
}

#[test]
fn an_item_at_the_crate_root_is_outside_the_domain() {
    assert_domain_breaks("use crate::Something;", 1);
    assert_domain_breaks("fn __probe() { crate::something(); }", 1);
    let report = scan_with(DOMAIN_FILE, "use crate::domain::errors;");
    assert!(added(&report, DOMAIN, DOMAIN_FILE).is_empty());
}

#[test]
fn cfg_test_on_a_field_or_an_arm_does_not_hide_later_production_code() {
    // The production reference after the test-only field must still be seen as
    // production: it adds an edge to the cyclic graph.
    let tree_with = |extra: &str| {
        let mut overlay = Overlay::new();
        overlay.insert(
            DOMAIN_FILE.to_owned(),
            format!("{}\n{extra}\n", read_source(DOMAIN_FILE)),
        );
        load_tree(&overlay)
    };
    let tree = tree_with(
        "pub struct __Probe<A, B> {\n    #[cfg(test)]\n    a: crate::adapters::noop::A,\n    b: crate::adapters::sandbox::B,\n    c: (A, B),\n}\n\
         pub fn __arm(x: u8) -> u8 { match x { #[cfg(test)] 0 => 1, _ => { let _ = crate::adapters::workspace_worker::W; 2 } } }\n\
         #[cfg(test)]\nfn __generic<A, B>(a: A, b: B) { let _ = crate::adapters::noop::N; }\n\
         pub fn __after() { let _ = crate::adapters::tool_exposure::T; }",
    );
    let flags = |target: &str| -> Vec<bool> {
        tree.files
            .iter()
            .filter(|f| f.path == DOMAIN_FILE)
            .flat_map(|f| f.refs.iter())
            .filter(|r| r.segments.get(2).is_some_and(|s| s == target) && r.segments.len() > 3)
            .map(|r| r.test)
            .collect()
    };
    assert_eq!(
        flags("noop"),
        vec![true, true],
        "test-only field and generic fn"
    );
    assert_eq!(
        flags("sandbox"),
        vec![false],
        "the next field is production"
    );
    assert_eq!(
        flags("workspace_worker"),
        vec![false],
        "the arm after a test arm"
    );
    assert_eq!(flags("tool_exposure"), vec![false]);
}

fn added_in_daemon(extra: &str) -> Vec<Violation> {
    let report = scan_with(DAEMON_FILE, extra);
    added(&report, CLI, DAEMON_FILE)
}

#[test]
fn a_name_is_followed_through_self_and_every_binding() {
    // `self::layers::cli::..` reaches the CLI through a name bound in this module.
    let new = added_in_daemon(
        "use crate::adapters as layers;\nfn __p() { let _ = self::layers::cli::commands::Cli::default(); }",
    );
    assert_eq!(new.len(), 1, "{new:?}");

    // One name bound to two modules by two functions: the CLI path is found in either order.
    for (first, second) in [
        ("crate::domain", "crate::adapters"),
        ("crate::adapters", "crate::domain"),
    ] {
        let new = added_in_daemon(&format!(
            "fn __a() {{ use {first} as x; let _ = x::cli::commands::Cli::default(); }}\n\
             fn __b() {{ use {second} as x; let _ = x::errors::E; }}"
        ));
        assert_eq!(new.len(), 1, "{first} then {second}: {new:?}");
    }

    // Five bindings, declared in reverse order of their dependence.
    let new = added_in_daemon(
        "use l4 as l5;\nuse l3 as l4;\nuse l2::commands as l3;\nuse l1::cli as l2;\n\
         use crate::adapters as l1;\nfn __p() { let _ = l5::Cli::default(); }",
    );
    assert_eq!(new.len(), 5, "{new:?}");
}

#[test]
fn a_name_bound_in_a_parent_file_is_followed_in_its_child() {
    let child = "src/adapters/daemon/roster_room.rs";
    let parent = "src/adapters/daemon/mod.rs";
    for use_in_child in [
        "use super::layers::cli::commands::Cli;",
        "use super::*;\nfn __probe(_: layers::cli::commands::Cli) {}",
    ] {
        let overlay: Overlay = [
            (parent, "use crate::adapters as layers;"),
            (child, use_in_child),
        ]
        .into_iter()
        .map(|(file, extra)| (file.to_owned(), format!("{}\n{extra}\n", read_source(file))))
        .collect();
        let new = added(&scan(&overlay), CLI, child);
        assert_eq!(new.len(), 1, "{use_in_child}: {new:?}");
    }
}

#[test]
fn a_raw_identifier_is_the_same_name() {
    let new = added_in_daemon("use crate::adapters::r#cli::commands::Cli;");
    assert_eq!(new.len(), 1, "{new:?}");
}

#[test]
#[should_panic(expected = "compiled at two module paths")]
fn a_file_compiled_at_two_module_paths_is_refused() {
    let overlay: Overlay = [
        (
            "sample/lib.rs",
            "#[path = \"x.rs\"] mod a; #[path = \"x.rs\"] mod b;",
        ),
        ("sample/x.rs", ""),
    ]
    .into_iter()
    .map(|(path, source)| (path.to_owned(), source.to_owned()))
    .collect();
    load_roots(&overlay, &["sample/lib.rs"]);
}

#[test]
fn only_a_condition_that_needs_test_makes_code_test_only() {
    // The cycle through `tests` exists only when its `cfg` can hold without `test`.
    let group = |condition: &str| {
        let overlay: Overlay = [
            ("sample/lib.rs", "mod a; mod b;".to_owned()),
            ("sample/a.rs", "use crate::b::B;".to_owned()),
            (
                "sample/b.rs",
                format!("{condition} mod tests {{ use crate::a::A; }}"),
            ),
        ]
        .into_iter()
        .map(|(path, source)| (path.to_owned(), source))
        .collect();
        let tree = load_roots(&overlay, &["sample/lib.rs"]);
        largest_cyclic_group(
            tree.files.len(),
            &production_edges(&tree, &resolve_all(&tree)),
        )
    };
    assert_eq!(group("#[cfg(test)]"), 0);
    assert_eq!(group("#[cfg(all(test, feature = \"x\"))]"), 0);
    assert_eq!(group("#[cfg(any(test, test))]"), 0);
    assert_eq!(group("#[cfg(any(test, feature = \"x\"))]"), 2);
    assert_eq!(group("#[cfg(not(test))]"), 2);
    assert_eq!(group("#[cfg(feature = \"x\")]"), 2);
}

#[test]
fn an_entry_with_a_zero_count_is_stale() {
    let with_code = scan_with(DOMAIN_FILE, "use crate::adapters::cli::commands::Cli;");
    let (entries, pins) = list_matching(&with_code.violations);
    let mut zero = entries.clone();
    zero.push((DOMAIN, DOMAIN_FILE, "crate::adapters::sandbox", 0));
    let problems = check(&with_code.violations, &zero, &pins, &zero).join("\n");
    assert!(
        problems.contains("stale exception") && problems.contains("crate::adapters::sandbox"),
        "{problems}"
    );
}

#[test]
fn trading_one_exception_for_another_is_refused_although_the_total_holds() {
    let accepted_report = scan_with(DOMAIN_FILE, "use crate::adapters::cli::commands::Cli;");
    let (accepted, pins) = list_matching(&accepted_report.violations);
    assert!(check(&accepted_report.violations, &accepted, &pins, &accepted).is_empty());

    // The reference in clock.rs is fixed and a different one appears in errors.rs.
    let traded_file = "src/domain/errors.rs";
    let traded = scan_with(traded_file, "use crate::adapters::cli::commands::Cli;");
    let (entries, traded_pins) = list_matching(&traded.violations);
    assert_eq!(
        traded_pins, pins,
        "the pinned totals are unchanged by the trade"
    );
    let problems = check(&traded.violations, &entries, &pins, &accepted).join("\n");
    assert!(
        problems.contains("not in ACCEPTED") && problems.contains(traded_file),
        "{problems}"
    );
}

// ---------------------------------------------------------------------------
// The domain stands alone
// ---------------------------------------------------------------------------

#[test]
fn the_domain_has_no_exception_and_no_pinned_total() {
    for rule in [DOMAIN, FILES] {
        assert!(
            exceptions::EXCEPTIONS.iter().all(|(r, ..)| *r != rule),
            "{rule} must have no exception"
        );
        assert!(
            exceptions::PINNED_TOTALS.contains(&(rule, 0)),
            "{rule} must be pinned at 0"
        );
    }
}

/// Plant `extra` in a domain file and expect exactly `expected` new `FILES` violations, each
/// named by file, line and rule in the gate's message.
fn assert_files_break(extra: &str, expected: usize) {
    let report = scan_with(DOMAIN_FILE, extra);
    let new = added(&report, FILES, DOMAIN_FILE);
    assert_eq!(new.len(), expected, "found in: {extra}\n{new:?}");
    let message = gate_message(&report);
    for v in &new {
        assert!(
            message.contains(&format!("{}:{}", v.file, v.line)) && message.contains(FILES),
            "the gate message must name file, line and rule for {v:?}:\n{message}"
        );
    }
}

#[test]
fn file_access_by_path_fails() {
    assert_files_break("fn __p() { let _ = std::fs::read(\"x\"); }", 1);
    assert_files_break(
        "async fn __p() { let _ = tokio::fs::read(\"x\").await; }",
        1,
    );
    assert_files_break(
        "fn __p() { let _ = std::os::unix::fs::symlink(\"a\", \"b\"); }",
        1,
    );
    assert_files_break("fn __p() { let _ = ::std::fs::read(\"x\"); }", 1);
    assert_files_break("fn __p() { let _ = tempfile::tempdir(); }", 1);
}

#[test]
fn file_access_by_import_fails() {
    assert_files_break("use std::fs;", 1);
    assert_files_break("use std::fs::File;", 1);
    assert_files_break("use std::{fs::File, io};", 1);
    assert_files_break("use ::std::fs::File;", 1);
    assert_files_break("use tokio::fs::File;", 1);
    assert_files_break("use std::os::unix::fs::PermissionsExt;", 1);
    assert_files_break("use tempfile::NamedTempFile;", 1);
    assert_files_break("use tempfile::{TempDir, tempdir};", 1);
}

#[test]
fn a_temp_dir_value_is_not_file_access() {
    assert_files_break(
        "use tempfile::TempDir;\nstruct __S(Option<tempfile::TempDir>);",
        0,
    );
}

#[test]
fn a_lookup_call_fails() {
    for call in [
        "exists",
        "try_exists",
        "is_file",
        "is_dir",
        "is_symlink",
        "canonicalize",
        "symlink_metadata",
        "read_dir",
        "read_link",
    ] {
        assert_files_break(
            &format!("fn __p(p: &std::path::Path) {{ let _ = p.{call}(); }}"),
            1,
        );
    }
    assert_files_break(
        "fn __p(p: &std::path::Path) -> bool { std::path::Path::exists(p) }",
        1,
    );
    // `.metadata()` is left out on purpose: skill catalogues have a method of that name.
    assert_files_break("fn __p(c: &Vec<u8>) { let _ = c.metadata(); }", 0);
    // A field or a name that is not called is not a lookup.
    assert_files_break(
        "struct __F { exists: bool }\nfn __p(f: &__F) -> bool { f.exists }",
        0,
    );
}

#[test]
fn test_only_file_access_passes() {
    assert_files_break(
        "#[cfg(test)]\nmod __tests { fn __p() { let _ = std::fs::read(\"x\"); let _ = std::path::Path::new(\"x\").exists(); } }",
        0,
    );
    assert_files_break("#[cfg(test)]\nuse std::fs::File;", 0);
    assert_files_break(
        "#[cfg(all(test, unix))]\nfn __p() { let _ = tokio::fs::read(\"x\"); }",
        0,
    );
}

#[test]
fn file_access_behind_test_instrumentation_is_not_test_only() {
    assert_files_break(
        "#[cfg(any(test, feature = \"test-instrumentation\"))]\nfn __p() { let _ = std::fs::read(\"x\"); }",
        1,
    );
}

#[test]
fn file_access_in_comments_and_strings_passes() {
    assert_files_break(
        "// std::fs::read(\"x\") and p.exists()\n/* tokio::fs::read */\n/// use std::fs;\n\
         const __S: &str = \"std::fs::read p.exists()\";\n\
         const __R: &str = r#\"tempfile::tempdir()\"#;",
        0,
    );
}

#[test]
fn file_access_in_a_macro_call_fails() {
    assert_files_break("fn __p(p: &std::path::Path) { assert!(p.exists()); }", 1);
}

#[test]
fn file_access_outside_the_domain_is_not_this_rules_business() {
    let report = scan_with(ADAPTER_FILE, "fn __p() { let _ = std::fs::read(\"x\"); }");
    assert!(added(&report, FILES, ADAPTER_FILE).is_empty());
}

// ── names of the crate itself ───────────────────────────────────────────────

#[test]
fn the_crate_is_reached_by_its_own_name() {
    let new = added_in_daemon("use rustain::adapters::cli::commands::Cli;");
    assert_eq!(new.len(), 1, "{new:?}");
    let new =
        added_in_daemon("fn __p() { let _ = ::rustain::adapters::cli::commands::Cli::default(); }");
    assert_eq!(new.len(), 1, "{new:?}");
    let new = added_in_daemon("use ::rustain::adapters::cli::commands::Cli;");
    assert_eq!(new.len(), 1, "{new:?}");
}

#[test]
fn the_crate_name_is_followed_in_a_file_only_the_binary_reaches() {
    // The binary's own modules name the library as `rustain`; such a path is a path
    // into the crate.
    let overlay: Overlay = [
        ("sample/lib.rs", "pub mod adapters;"),
        ("sample/adapters/mod.rs", "pub mod cli;"),
        ("sample/adapters/cli.rs", ""),
        ("sample/main.rs", "mod entry;"),
        ("sample/entry.rs", "use rustain::adapters::cli::Anything;"),
    ]
    .into_iter()
    .map(|(path, source)| (path.to_owned(), source.to_owned()))
    .collect();
    let tree = load_roots(&overlay, &["sample/lib.rs", "sample/main.rs"]);
    let reached: Vec<_> = resolve_all(&tree)
        .iter()
        .filter(|r| tree.files[r.file].path == "sample/entry.rs")
        .map(|r| module_string(&deepest_module(&r.path, &tree.modules)))
        .collect();
    assert_eq!(reached, vec!["crate::adapters::cli".to_owned()]);
}

#[test]
#[should_panic(expected = "extern crate self")]
fn a_second_name_for_the_crate_is_refused() {
    let overlay: Overlay = [("sample/lib.rs", "extern crate self as here;")]
        .into_iter()
        .map(|(path, source)| (path.to_owned(), source.to_owned()))
        .collect();
    load_roots(&overlay, &["sample/lib.rs"]);
}

#[test]
fn the_refusal_of_a_second_crate_name_names_file_and_line() {
    let result = std::panic::catch_unwind(|| {
        let overlay: Overlay = [("sample/lib.rs", "\n\nextern crate self as here;")]
            .into_iter()
            .map(|(path, source)| (path.to_owned(), source.to_owned()))
            .collect();
        load_roots(&overlay, &["sample/lib.rs"]);
    });
    let message = *result
        .expect_err("must panic")
        .downcast::<String>()
        .expect("a formatted message");
    assert!(message.starts_with("sample/lib.rs:3:"), "{message}");
}

// ── `use` that is not an import, and `::` roots ─────────────────────────────

#[test]
fn a_use_inside_macro_arguments_does_not_hide_the_path() {
    let new =
        added_in_daemon("fn __p() { take!(use crate::adapters::cli::commands::cli_command()); }");
    assert_eq!(new.len(), 1, "{new:?}");
    // The tokens after the path are scanned too, and no path is counted twice.
    let new = added_in_daemon(
        "fn __p() { take!(use crate::adapters::cli::commands::A, other(crate::adapters::cli::peer::B)); }",
    );
    assert_eq!(new.len(), 2, "{new:?}");
    // Without a `;`, a well-formed import is still one import.
    let new = added_in_daemon("fn __p() { take!(use crate::adapters::cli::commands::A); }");
    assert_eq!(new.len(), 1, "{new:?}");
    // A real import is counted once, as before.
    let new = added_in_daemon("use crate::adapters::cli::commands::A;");
    assert_eq!(new.len(), 1, "{new:?}");
}

#[test]
fn a_leading_colon_path_is_external_unless_it_names_this_crate() {
    // `std` is a local alias for the CLI; `::std::..` is the standard library.
    let new = added_in_daemon("use crate::adapters::cli as std;\nuse ::std::commands::Cli;");
    assert_eq!(new.len(), 1, "{new:?}");
    let new = added_in_daemon("use crate::adapters::cli as std;\nuse std::commands::Cli;");
    assert_eq!(new.len(), 2, "{new:?}");
    let new = added_in_daemon(
        "use crate::adapters::cli as std;\nfn __p() { let _ = ::std::commands::Cli::default(); }",
    );
    assert_eq!(new.len(), 1, "{new:?}");
}

// ── review follow-ups ───────────────────────────────────────────────────────

#[test]
fn a_domain_include_of_adapter_source_fails() {
    assert_domain_breaks(
        "const __A: &str = include_str!(\"../adapters/a2a/provider.rs\");",
        1,
    );
    assert_domain_breaks(
        "const __A: &[u8] = include_bytes!(\"../adapters/a2a/provider.rs\");",
        1,
    );
    assert_domain_breaks(
        "const __A: &str = include_str!(\"../infrastructure/startup.rs\");",
        1,
    );
    // `include!` of a source file outside the domain is the same reference.
    let probe = "src/domain/../adapters/__probe_include.rs";
    let mut overlay = Overlay::new();
    overlay.insert(
        DOMAIN_FILE.to_owned(),
        format!(
            "{}\ninclude!(\"../adapters/__probe_include.rs\");\n",
            read_source(DOMAIN_FILE)
        ),
    );
    overlay.insert(probe.to_owned(), String::new());
    let report = scan(&overlay);
    assert_eq!(added(&report, DOMAIN, DOMAIN_FILE).len(), 1);
}

#[test]
fn a_domain_include_of_a_file_outside_src_or_inside_the_domain_passes() {
    for path in [
        "../../tests/fixtures/conformance/interleaved_streaming.jsonl",
        "../../.github/workflows/ci.yml",
        "services/pairing_words.txt",
        "models/mod.rs",
    ] {
        let report = scan_with(
            DOMAIN_FILE,
            &format!("const __A: &str = include_str!(\"{path}\");"),
        );
        assert!(
            added(&report, DOMAIN, DOMAIN_FILE).is_empty(),
            "{path} must stay allowed"
        );
    }
}

#[test]
fn only_naming_the_temp_dir_type_is_exempt() {
    assert_files_break("fn __p() { let _ = tempfile::TempDir::new(); }", 1);
    assert_files_break(
        "use tempfile::TempDir;\nfn __p() { let _ = TempDir::new(); }",
        1,
    );
    assert_files_break(
        "use tempfile::TempDir;\nfn __p(_: Option<TempDir>, _: tempfile::TempDir) {}",
        0,
    );
}

#[test]
fn a_keyword_never_starts_a_path() {
    assert_files_break(
        "fn __p() -> std::io::Result<Vec<u8>> { return ::std::fs::read(\"x\"); }",
        1,
    );
    assert_domain_breaks(
        "fn __p() { return ::rustain::adapters::cli::commands::Cli::default(); }",
        1,
    );
}

#[test]
fn an_import_of_a_parent_of_the_file_modules_fails() {
    for import in [
        "use std::os::unix;",
        "use std::os::unix::{self};",
        "use std as s;",
        "use std::*;",
        "use tokio as t;",
        "use tokio::*;",
        "use std::os::*;",
        "use std::os::unix::*;",
        "use std::os;",
        "use ::std::os::windows;",
    ] {
        assert_files_break(import, 1);
    }
    for import in [
        "use std::os::fd;",
        "use std::os::fd::AsRawFd;",
        "use std::os::raw::c_int;",
        "use std::{fmt, io};",
        "use tokio::sync::Mutex;",
    ] {
        assert_files_break(import, 0);
    }
}
