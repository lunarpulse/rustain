//! The syntect-backed engine behind [`super::highlight`] (Story 21.15, feature
//! `syntax-highlight`).
//!
//! * Syntaxes: a curated dump (`syntax_assets/curated.packdump`, see `NOTICE.md` there),
//!   not syntect's default set. Pure-Rust `fancy-regex` backend; no onig, no C. Regenerate
//!   with the ignored test `regenerate_curated_syntax_dump`.
//! * Languages: the explicit [`LANGUAGES`] table, matched against the fence info string
//!   only. Content is never sniffed.
//! * Output: token classes, not colours (the theme decides colours at layout).
//! * Cost: one parse per distinct (language, content hash), cached (including the verdict
//!   "stay plain"), on a worker thread; the render thread only looks the cache up. Size,
//!   line-length and time caps bound a hostile block.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use lru::LruCache;
use parking_lot::Mutex;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

use super::highlight::{Highlighted, Run, TokenClass};

/// One curated language: the fence tags that select it (matched ASCII case-insensitively
/// against the first word of the info string) and the syntect scope of its grammar.
#[derive(Debug)]
pub struct Language {
    pub name: &'static str,
    pub tags: &'static [&'static str],
    pub scope: &'static str,
}

/// The curated language list. Adding a language means adding a grammar to the dump and a
/// row here, in a reviewed change. `typescript` deliberately reuses the JavaScript grammar
/// (syntect ships no TypeScript grammar; the keywords/strings/comments/numbers it colours
/// are shared) and `jsonc`/`jsx`/`tsx` map likewise.
pub const LANGUAGES: &[Language] = &[
    Language {
        name: "rust",
        tags: &["rust", "rs"],
        scope: "source.rust",
    },
    Language {
        name: "python",
        tags: &["python", "py", "python3"],
        scope: "source.python",
    },
    Language {
        name: "javascript",
        tags: &["javascript", "js", "jsx", "mjs", "cjs"],
        scope: "source.js",
    },
    Language {
        name: "typescript",
        tags: &["typescript", "ts", "tsx"],
        scope: "source.js",
    },
    Language {
        name: "json",
        tags: &["json", "jsonc"],
        scope: "source.json",
    },
    Language {
        name: "toml",
        tags: &["toml"],
        scope: "source.toml",
    },
    Language {
        name: "yaml",
        tags: &["yaml", "yml"],
        scope: "source.yaml",
    },
    Language {
        name: "bash",
        tags: &["bash", "sh", "shell", "zsh"],
        scope: "source.shell.bash",
    },
    Language {
        name: "markdown",
        tags: &["markdown", "md"],
        scope: "text.html.markdown",
    },
    Language {
        name: "html",
        tags: &["html", "htm"],
        scope: "text.html.basic",
    },
    Language {
        name: "css",
        tags: &["css"],
        scope: "source.css",
    },
    Language {
        name: "c",
        tags: &["c", "h"],
        scope: "source.c",
    },
    Language {
        name: "cpp",
        tags: &["cpp", "c++", "cc", "cxx", "hpp", "hh"],
        scope: "source.c++",
    },
    Language {
        name: "go",
        tags: &["go", "golang"],
        scope: "source.go",
    },
    Language {
        name: "diff",
        tags: &["diff", "patch"],
        scope: "source.diff",
    },
];

/// Grammars in the dump that no fence tag selects: they exist because a curated grammar
/// embeds them (HTML embeds CSS and JavaScript, JavaScript its regular-expression grammar,
/// Bash its shell and builtin-command grammars).
pub const DEPENDENCY_SCOPES: &[&str] = &[
    "source.regexp.js",
    "source.shell",
    "commands.builtin.shell.bash",
];

/// The bounds on one block's highlighting.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: usize,
    pub max_lines: usize,
    /// Longest single line; a longer one (minified code) keeps the block plain, because the
    /// regex engine's worst case grows with line length.
    pub max_line_bytes: usize,
    /// Most token runs one block may produce: bounds what a cached verdict can hold.
    pub max_runs: usize,
    /// Wall-clock budget for the whole block, checked between lines.
    pub budget: Duration,
}

impl Limits {
    pub const DEFAULT: Self = Self {
        max_bytes: 64 * 1024,
        max_lines: 2000,
        max_line_bytes: 4096,
        max_runs: 32_768,
        // Off the render thread, so generous: a 64 KiB block of the slowest curated grammar
        // takes a few hundred ms size-optimised. Unoptimised builds are far slower still.
        budget: Duration::from_millis(if cfg!(debug_assertions) {
            10_000
        } else {
            1_000
        }),
    };
}

/// The language for a fence info string: its first word (`rust`, `rust,ignore`,
/// `{.rust .numberLines}`), matched against the curated tags only.
#[must_use]
pub fn language_for_info(info: &str) -> Option<&'static Language> {
    let word = info
        .trim()
        .trim_start_matches(['{', '.'])
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{' | '}' | ':' | ';'))
        .next()?;
    LANGUAGES
        .iter()
        .find(|lang| lang.tags.iter().any(|tag| tag.eq_ignore_ascii_case(word)))
}

fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(|| {
        syntect::dumps::from_binary(include_bytes!("syntax_assets/curated.packdump"))
    })
}

/// Scope-prefix rules, most specific first; the innermost scope of a token that matches
/// any rule decides its class. `Some(None)` stops the search at plain text.
fn rules() -> &'static [(Scope, Option<TokenClass>)] {
    static RULES: OnceLock<Vec<(Scope, Option<TokenClass>)>> = OnceLock::new();
    RULES.get_or_init(|| {
        use TokenClass as T;
        let table: &[(&str, Option<TokenClass>)] = &[
            ("comment", Some(T::Comment)),
            ("string", Some(T::Str)),
            ("constant.numeric", Some(T::Number)),
            ("constant", Some(T::Constant)),
            ("keyword.operator", None),
            ("keyword", Some(T::Keyword)),
            ("storage", Some(T::Keyword)),
            ("entity.name.function", Some(T::Function)),
            ("support.function", Some(T::Function)),
            ("support.macro", Some(T::Function)),
            ("variable.function", Some(T::Function)),
            ("entity.name.tag", Some(T::Tag)),
            ("punctuation.definition.tag", Some(T::Tag)),
            ("entity.other.attribute-name", Some(T::Attribute)),
            ("support.type.property-name", Some(T::Attribute)),
            ("variable.other.key", Some(T::Attribute)),
            ("entity.name.section", Some(T::Heading)),
            ("markup.heading", Some(T::Heading)),
            ("markup.inserted", Some(T::Inserted)),
            ("markup.deleted", Some(T::Deleted)),
            ("entity.name.type", Some(T::Type)),
            ("entity.name.class", Some(T::Type)),
            ("entity.name.struct", Some(T::Type)),
            ("entity.name.enum", Some(T::Type)),
            ("entity.name.trait", Some(T::Type)),
            ("entity.other.inherited-class", Some(T::Type)),
            ("support.type", Some(T::Type)),
            ("support.class", Some(T::Type)),
            ("support.constant", Some(T::Constant)),
        ];
        table
            .iter()
            .map(|(scope, class)| {
                (
                    Scope::new(scope).unwrap_or_else(|_| unreachable!("static scope {scope}")),
                    *class,
                )
            })
            .collect()
    })
}

fn classify(stack: &[Scope]) -> Option<TokenClass> {
    let rules = rules();
    for scope in stack.iter().rev() {
        if let Some((_, class)) = rules.iter().find(|(rule, _)| rule.is_prefix_of(*scope)) {
            return *class;
        }
    }
    None
}

/// Highlight `content` (no trailing newline) with `lang`'s grammar, or `None` when a limit
/// is exceeded or the grammar fails: the block then stays plain.
pub fn compute(lang: &Language, content: &str, limits: &Limits) -> Option<Highlighted> {
    if content.len() > limits.max_bytes {
        return None;
    }
    let set = syntax_set();
    let syntax = set.find_syntax_by_scope(Scope::new(lang.scope).ok()?)?;
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    // The grammar's contexts are deserialised on first use, once per process: warm them
    // outside the block's budget so a cold start never turns the first block plain.
    state.parse_line("\n", set).ok()?;
    state = ParseState::new(syntax);
    let started = Instant::now();
    let mut lines = Vec::new();
    let mut total_runs = 0usize;
    let mut buffer = String::new();
    for (index, line) in content.split('\n').enumerate() {
        if index >= limits.max_lines
            || line.len() > limits.max_line_bytes
            || started.elapsed() > limits.budget
        {
            return None;
        }
        // Grammars are the newline-including variant.
        buffer.clear();
        buffer.push_str(line);
        buffer.push('\n');
        let ops = state.parse_line(&buffer, set).ok()?;
        let mut runs: Vec<Run> = Vec::new();
        let mut at = 0usize;
        for (pos, op) in ops {
            let pos = pos.min(line.len());
            if pos > at {
                push_run(&mut runs, pos, classify(stack.as_slice()));
                at = pos;
            }
            stack.apply(&op).ok()?;
        }
        if at < line.len() {
            push_run(&mut runs, line.len(), classify(stack.as_slice()));
        }
        total_runs += runs.len();
        if total_runs > limits.max_runs {
            return None;
        }
        lines.push(runs);
    }
    Some(Highlighted { lines })
}

fn push_run(runs: &mut Vec<Run>, end: usize, class: Option<TokenClass>) {
    let Ok(end) = u32::try_from(end) else { return };
    match runs.last_mut() {
        Some((last_end, last_class)) if *last_class == class => *last_end = end,
        _ => runs.push((end, class)),
    }
}

const CACHE_ENTRIES: usize = 64;
/// Blocks waiting for the worker; a full queue leaves the block plain until a later frame asks again.
const QUEUE_DEPTH: usize = 16;

type Key = (&'static str, [u8; 32]);

enum Slot {
    /// Queued or being highlighted by the worker; the block paints plain meanwhile.
    Pending,
    /// The verdict: runs, or `None` for "stays plain" (too big, too slow, grammar failure).
    Done(Option<Arc<Highlighted>>),
}

struct Job {
    lang: &'static Language,
    content: String,
    key: Key,
}

struct Inner {
    cache: Mutex<LruCache<Key, Slot>>,
    limits: Limits,
    /// Parses performed (a cache hit adds none); tests assert on it.
    computes: AtomicUsize,
    /// A result landed since the last [`Engine::take_ready`]: the transcript should repaint.
    ready: AtomicBool,
}

/// The highlighter: a small LRU of verdicts keyed by (language, content hash) and one
/// worker thread. The paint path only looks the cache up (one content hash); a miss queues
/// the block and paints it plain, and the worker's result shows from the next repaint
/// (the event loops poll [`take_ready`]). Parsing therefore never runs on the render thread.
pub struct Engine {
    inner: Arc<Inner>,
    queue: Option<SyncSender<Job>>,
}

impl Engine {
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        let capacity = NonZeroUsize::new(CACHE_ENTRIES).unwrap_or(NonZeroUsize::MIN);
        let inner = Arc::new(Inner {
            cache: Mutex::new(LruCache::new(capacity)),
            limits,
            computes: AtomicUsize::new(0),
            ready: AtomicBool::new(false),
        });
        let (tx, rx) = sync_channel::<Job>(QUEUE_DEPTH);
        let worker = Arc::clone(&inner);
        let spawned = std::thread::Builder::new()
            .name("rustain-highlight".to_owned())
            .spawn(move || {
                for job in rx {
                    worker.computes.fetch_add(1, Ordering::Relaxed);
                    let result = compute(job.lang, &job.content, &worker.limits).map(Arc::new);
                    worker.cache.lock().put(job.key, Slot::Done(result));
                    worker.ready.store(true, Ordering::Release);
                }
            });
        // No thread (resource limits): every block stays plain; nothing else depends on it.
        Self {
            inner,
            queue: spawned.ok().map(|_| tx),
        }
    }

    /// The token runs for a block tagged `info`, if already highlighted. A first sight queues
    /// the block and returns `None` (plain for now); `None` is also the cached verdict for a
    /// language outside the list and for a block that must stay plain.
    #[must_use]
    pub fn lookup(&self, info: &str, content: &str) -> Option<Arc<Highlighted>> {
        let lang = language_for_info(info)?;
        if content.is_empty() || content.len() > self.inner.limits.max_bytes {
            return None;
        }
        let key: Key = (lang.name, *blake3::hash(content.as_bytes()).as_bytes());
        let mut cache = self.inner.cache.lock();
        match cache.get(&key) {
            Some(Slot::Done(done)) => return done.clone(),
            Some(Slot::Pending) => return None,
            None => {}
        }
        let queued = self.queue.as_ref().is_some_and(|queue| {
            queue
                .try_send(Job {
                    lang,
                    content: content.to_owned(),
                    key,
                })
                .is_ok()
        });
        if queued {
            cache.put(key, Slot::Pending);
        }
        None
    }

    /// Whether a result landed since the last call (clears the flag).
    pub fn take_ready(&self) -> bool {
        self.inner.ready.swap(false, Ordering::AcqRel)
    }

    /// Parses performed so far.
    #[must_use]
    pub fn computes(&self) -> usize {
        self.inner.computes.load(Ordering::Relaxed)
    }

    /// Highlight `content` now on the calling thread and cache the verdict, for tests that
    /// need the finished state without waiting for the worker.
    #[cfg(test)]
    pub(crate) fn warm(&self, info: &str, content: &str) {
        let Some(lang) = language_for_info(info) else {
            return;
        };
        let key: Key = (lang.name, *blake3::hash(content.as_bytes()).as_bytes());
        self.inner.computes.fetch_add(1, Ordering::Relaxed);
        let result = compute(lang, content, &self.inner.limits).map(Arc::new);
        self.inner.cache.lock().put(key, Slot::Done(result));
    }
}

fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| Engine::new(Limits::DEFAULT))
}

/// [`Engine::lookup`] on the process-wide engine.
#[must_use]
pub fn lookup(info: &str, content: &str) -> Option<Arc<Highlighted>> {
    engine().lookup(info, content)
}

/// Whether a highlight finished since the last call: the event loops poll it on their
/// render tick and repaint, so a block turns coloured without any input.
pub fn take_ready() -> bool {
    engine().take_ready()
}

/// [`Engine::warm`] on the process-wide engine.
#[cfg(test)]
pub(crate) fn warm(info: &str, content: &str) {
    engine().warm(info, content);
}

#[cfg(test)]
mod tests {
    // Story 21.15 engine tests: curated dump contents, golden token classes per language,
    // cache, limits and hostile input. Render-level tests live with the stage and layout.

    use std::collections::BTreeSet;
    use std::time::Duration;

    use syntect::parsing::{Scope, SyntaxDefinition, SyntaxSet, SyntaxSetBuilder};

    use super::super::highlight::{Highlighted, TokenClass};
    use super::{
        DEPENDENCY_SCOPES, Engine, LANGUAGES, Limits, classify, compute, language_for_info, lookup,
        syntax_set,
    };

    const DUMP: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/adapters/tui/markdown/syntax_assets/curated.packdump"
    );
    const TOML_SYNTAX: &str = include_str!("syntax_assets/toml.sublime-syntax");

    /// The scopes the dump must hold: every curated language plus the declared dependencies.
    fn expected_scopes() -> BTreeSet<String> {
        LANGUAGES
            .iter()
            .map(|lang| lang.scope)
            .chain(DEPENDENCY_SCOPES.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    fn serialized_syntax_index(value: &serde_json::Value) -> Option<usize> {
        let map = value.as_object()?;
        if map.len() != 2 || !map.contains_key("context_index") {
            return None;
        }
        usize::try_from(map.get("syntax_index")?.as_u64()?).ok()
    }

    /// Whether `value` holds a context id into a dropped syntax.
    fn references_dropped(value: &serde_json::Value, keep: &[bool]) -> bool {
        if let Some(index) = serialized_syntax_index(value) {
            return !keep[index];
        }
        match value {
            serde_json::Value::Object(map) => map.values().any(|v| references_dropped(v, keep)),
            serde_json::Value::Array(items) => items.iter().any(|v| references_dropped(v, keep)),
            _ => false,
        }
    }

    fn renumber(value: &mut serde_json::Value, map: &[usize]) {
        if let Some(index) = serialized_syntax_index(value) {
            value["syntax_index"] = map[index].into();
            return;
        }
        match value {
            serde_json::Value::Object(object) => object.values_mut().for_each(|v| renumber(v, map)),
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| renumber(v, map)),
            _ => {}
        }
    }

    /// Cut syntect's default grammar set down to the curated scopes and add the TOML grammar.
    /// syntect cannot remove a syntax from a built set, so the definitions go through their
    /// serde form: patterns that reach into a dropped grammar are removed (Markdown's embedded
    /// code of other languages) and the remaining grammar indices are renumbered.
    fn build_curated_set() -> SyntaxSet {
        let defaults = SyntaxSet::load_defaults_newlines().into_builder();
        let wanted = expected_scopes();
        let definitions = defaults.syntaxes();
        let keep: Vec<bool> = definitions
            .iter()
            .map(|def| wanted.contains(&def.scope.build_string()))
            .collect();
        let mut renumbered = vec![usize::MAX; definitions.len()];
        let mut next = 0;
        for (old, kept) in keep.iter().enumerate() {
            if *kept {
                renumbered[old] = next;
                next += 1;
            }
        }
        let mut builder = SyntaxSetBuilder::new();
        for (index, def) in definitions.iter().enumerate() {
            if !keep[index] {
                continue;
            }
            let mut value = serde_json::to_value(def).expect("serialize syntax definition");
            if let Some(contexts) = value["contexts"].as_object_mut() {
                for context in contexts.values_mut() {
                    if let Some(patterns) = context["patterns"].as_array_mut() {
                        patterns.retain(|pattern| !references_dropped(pattern, &keep));
                    }
                }
            }
            renumber(&mut value, &renumbered);
            builder.add(serde_json::from_value::<SyntaxDefinition>(value).expect("restore syntax"));
        }
        builder
            .add(SyntaxDefinition::load_from_str(TOML_SYNTAX, true, None).expect("TOML grammar"));
        builder.build()
    }

    /// Regenerates `syntax_assets/curated.packdump`:
    /// `cargo test --offline --locked regenerate_curated_syntax_dump -- --ignored`.
    #[test]
    #[ignore = "writes src/adapters/tui/markdown/syntax_assets/curated.packdump"]
    fn regenerate_curated_syntax_dump() {
        syntect::dumps::dump_to_file(&build_curated_set(), DUMP).expect("write dump");
    }

    #[test]
    fn curated_dump_holds_exactly_the_listed_grammars() {
        let held: BTreeSet<String> = syntax_set()
            .syntaxes()
            .iter()
            .map(|syntax| syntax.scope.build_string())
            .collect();
        assert_eq!(held, expected_scopes());
        assert!(
            syntax_set().find_unlinked_contexts().is_empty(),
            "{:?}",
            syntax_set().find_unlinked_contexts()
        );
    }

    #[test]
    fn every_curated_language_resolves_to_a_grammar_and_tags_are_unique() {
        let mut seen = BTreeSet::new();
        for lang in LANGUAGES {
            let scope = Scope::new(lang.scope).expect("scope");
            assert!(
                syntax_set().find_syntax_by_scope(scope).is_some(),
                "{} has no grammar",
                lang.name
            );
            for tag in lang.tags {
                assert!(seen.insert(*tag), "tag {tag} is claimed twice");
            }
        }
    }

    #[test]
    fn language_comes_from_the_info_string_only() {
        for (info, name) in [
            ("rust", "rust"),
            ("Rust", "rust"),
            ("rs", "rust"),
            ("rust,ignore", "rust"),
            ("rust {ignore}", "rust"),
            ("{.python .numberLines}", "python"),
            ("ts", "typescript"),
            ("sh", "bash"),
            ("yml", "yaml"),
            ("c++", "cpp"),
            ("patch", "diff"),
        ] {
            assert_eq!(
                language_for_info(info).map(|l| l.name),
                Some(name),
                "{info}"
            );
        }
        for info in ["", "klingon", "text", "rustacean", "  ", "{}"] {
            assert!(language_for_info(info).is_none(), "{info:?}");
        }
        // A Rust-looking body under an unknown tag, or none, is never highlighted.
        assert!(lookup("text", "fn main() { let x = 1; }").is_none());
        assert!(lookup("", "fn main() { let x = 1; }").is_none());
    }

    /// The class of the token that starts at the first occurrence of `needle` in `src`.
    fn class_of(tag: &str, src: &str, needle: &str) -> Option<TokenClass> {
        let lang = language_for_info(tag).expect("language");
        let highlighted: Highlighted = compute(lang, src, &Limits::DEFAULT).expect("highlights");
        let at = src
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {src:?}"));
        let line = src[..at].matches('\n').count();
        let column = at - src[..at].rfind('\n').map_or(0, |i| i + 1);
        let runs = &highlighted.lines[line];
        let (_, class) = runs
            .iter()
            .find(|(end, _)| (*end as usize) > column)
            .unwrap_or_else(|| panic!("no run at {needle:?}"));
        *class
    }

    fn assert_classes(tag: &str, src: &str, expected: &[(&str, Option<TokenClass>)]) {
        let wrong: Vec<String> = expected
            .iter()
            .filter_map(|(needle, want)| {
                let got = class_of(tag, src, needle);
                (got != *want).then(|| format!("{needle:?}: want {want:?}, got {got:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{tag}: {wrong:#?}");
    }

    use TokenClass as T;

    #[test]
    fn golden_rust() {
        assert_classes(
            "rust",
            "fn main() {\n    let n: u32 = 42; // note\n    println!(\"hi\");\n}",
            &[
                ("fn", Some(T::Keyword)),
                ("main", Some(T::Function)),
                ("let", Some(T::Keyword)),
                ("42", Some(T::Number)),
                ("// note", Some(T::Comment)),
                ("println!", Some(T::Function)),
                ("\"hi\"", Some(T::Str)),
                ("=", None),
            ],
        );
    }

    #[test]
    fn golden_python() {
        assert_classes(
            "python",
            "def greet(name):\n    # say hi\n    return \"hi\" + str(1)\n",
            &[
                ("def", Some(T::Keyword)),
                ("greet", Some(T::Function)),
                ("# say hi", Some(T::Comment)),
                ("return", Some(T::Keyword)),
                ("\"hi\"", Some(T::Str)),
                ("1", Some(T::Number)),
            ],
        );
    }

    #[test]
    fn golden_javascript_and_typescript() {
        let js = "function f(x) {\n  // c\n  const s = 'a';\n  return 1;\n}";
        let expected = [
            ("function", Some(T::Keyword)),
            ("f(", Some(T::Function)),
            ("// c", Some(T::Comment)),
            ("const", Some(T::Keyword)),
            ("'a'", Some(T::Str)),
            ("return", Some(T::Keyword)),
            ("1;", Some(T::Number)),
        ];
        assert_classes("js", js, &expected);
        assert_classes("typescript", js, &expected);
    }

    #[test]
    fn golden_json() {
        assert_classes(
            "json",
            "{\"a\": [1, true, \"s\", null]}",
            &[
                ("1", Some(T::Number)),
                ("true", Some(T::Constant)),
                ("\"s\"", Some(T::Str)),
                ("null", Some(T::Constant)),
            ],
        );
    }

    #[test]
    fn golden_toml() {
        assert_classes(
            "toml",
            "# c\n[package]\nname = \"x\"\nn = 0x1F\nd = 1979-05-27\nok = true\nf = 2.5\n",
            &[
                ("# c", Some(T::Comment)),
                ("package", Some(T::Heading)),
                ("name", Some(T::Attribute)),
                ("\"x\"", Some(T::Str)),
                ("0x1F", Some(T::Number)),
                ("1979-05-27", Some(T::Constant)),
                ("true", Some(T::Constant)),
                ("2.5", Some(T::Number)),
            ],
        );
    }

    #[test]
    fn golden_yaml() {
        assert_classes(
            "yaml",
            "# c\nname: demo\nitems:\n  - 1\n  - true\n  - \"q\"\n",
            &[
                ("# c", Some(T::Comment)),
                ("1", Some(T::Number)),
                ("true", Some(T::Constant)),
                ("\"q\"", Some(T::Str)),
            ],
        );
    }

    #[test]
    fn golden_bash() {
        assert_classes(
            "bash",
            "if [ -f x ]; then\n  echo \"$HOME\" # c\nfi\n",
            &[
                ("if", Some(T::Keyword)),
                ("then", Some(T::Keyword)),
                ("echo", Some(T::Function)),
                ("\"$HOME", Some(T::Str)),
                ("# c", Some(T::Comment)),
                ("fi", Some(T::Keyword)),
            ],
        );
    }

    #[test]
    fn golden_markdown() {
        assert_classes(
            "markdown",
            "# Title\n\nSome *em* text\n",
            &[("Title", Some(T::Heading))],
        );
    }

    #[test]
    fn golden_html_with_embedded_css_and_javascript() {
        assert_classes(
            "html",
            "<div class=\"a\">x</div>\n<script>let n = 1;</script>\n<style>p { color: red; }</style>\n",
            &[
                ("div", Some(T::Tag)),
                ("class", Some(T::Attribute)),
                ("\"a\"", Some(T::Str)),
                ("let", Some(T::Keyword)),
                ("1;", Some(T::Number)),
                ("color", Some(T::Attribute)),
            ],
        );
    }

    #[test]
    fn golden_css() {
        assert_classes(
            "css",
            "/* c */\na { color: red; margin: 0; }\n",
            &[
                ("/* c */", Some(T::Comment)),
                ("color", Some(T::Attribute)),
                ("red", Some(T::Constant)),
                ("0;", Some(T::Number)),
            ],
        );
    }

    #[test]
    fn golden_c_and_cpp() {
        let c = "int main(void) {\n  // c\n  return 0;\n}";
        assert_classes(
            "c",
            c,
            &[
                ("int", Some(T::Keyword)),
                ("main", Some(T::Function)),
                ("// c", Some(T::Comment)),
                ("return", Some(T::Keyword)),
                ("0;", Some(T::Number)),
            ],
        );
        assert_classes(
            "cpp",
            "class Foo {\n  // c\n  int x = 1;\n};\n",
            &[
                ("class", Some(T::Keyword)),
                ("// c", Some(T::Comment)),
                ("1;", Some(T::Number)),
            ],
        );
    }

    #[test]
    fn golden_go() {
        assert_classes(
            "go",
            "func main() {\n\t// c\n\tx := \"s\"\n\treturn\n}\n",
            &[
                ("func", Some(T::Keyword)),
                ("main", Some(T::Function)),
                ("// c", Some(T::Comment)),
                ("\"s\"", Some(T::Str)),
                ("return", Some(T::Keyword)),
            ],
        );
    }

    #[test]
    fn golden_diff() {
        assert_classes(
            "diff",
            "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n context\n",
            &[
                ("old", Some(T::Deleted)),
                ("new", Some(T::Inserted)),
                (" context", None),
            ],
        );
    }

    #[test]
    fn runs_partition_every_line_at_character_boundaries() {
        let src = "fn \u{e9}t\u{e9}() { let s = \"na\u{ef}ve \u{4f60}\u{597d}\"; } // \u{1f600}\n\nfn g() {}";
        let lang = language_for_info("rust").expect("rust");
        let hl = compute(lang, src, &Limits::DEFAULT).expect("highlights");
        let lines: Vec<&str> = src.split('\n').collect();
        assert_eq!(hl.lines.len(), lines.len());
        for (line, runs) in lines.iter().zip(&hl.lines) {
            let mut last = 0usize;
            for (end, _) in runs {
                let end = *end as usize;
                assert!(end > last, "runs must advance: {runs:?}");
                assert!(line.is_char_boundary(end), "{end} splits {line:?}");
                last = end;
            }
            assert_eq!(last, line.len(), "runs cover the whole line {line:?}");
        }
    }

    #[test]
    fn classify_stops_at_the_innermost_decided_scope() {
        let stack = |names: &[&str]| -> Vec<Scope> {
            names
                .iter()
                .map(|n| Scope::new(n).expect("scope"))
                .collect()
        };
        assert_eq!(
            classify(&stack(&[
                "source.rust",
                "string.quoted.double.rust",
                "punctuation.definition.string.begin.rust"
            ])),
            Some(T::Str)
        );
        // An operator is decided (plain) even inside a keyword-ish outer scope.
        assert_eq!(
            classify(&stack(&[
                "source.rust",
                "keyword.control.rust",
                "keyword.operator.rust"
            ])),
            None
        );
    }

    /// Wait (bounded) for the worker to land a result.
    fn wait_ready(engine: &Engine) {
        for _ in 0..4000 {
            if engine.take_ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the worker never finished");
    }

    #[test]
    fn first_sight_queues_and_paints_plain_then_the_cache_answers() {
        let engine = Engine::new(Limits::DEFAULT);
        let src = "fn cache_probe_unique_8f3a() { let n = 1; }";
        assert!(engine.lookup("rust", src).is_none(), "first sight is plain");
        assert!(
            engine.lookup("rust", src).is_none(),
            "pending stays plain, no second job"
        );
        wait_ready(&engine);
        let first = engine.lookup("rust", src).expect("highlighted");
        assert_eq!(engine.computes(), 1);
        let second = engine.lookup("rust", src).expect("hit");
        assert!(std::sync::Arc::ptr_eq(&first, &second), "same cached value");
        assert_eq!(engine.computes(), 1, "a hit never parses again");
        // The language is part of the key: the same text under another tag is its own entry.
        assert!(engine.lookup("python", src).is_none());
        wait_ready(&engine);
        assert_eq!(engine.computes(), 2);
        // A block that must stay plain is remembered too, so the budget is spent once.
        let long = format!(
            "let s = \"{}\";",
            "x".repeat(Limits::DEFAULT.max_line_bytes + 1)
        );
        assert!(engine.lookup("rust", &long).is_none());
        wait_ready(&engine);
        assert_eq!(engine.computes(), 3);
        assert!(engine.lookup("rust", &long).is_none());
        assert_eq!(engine.computes(), 3, "the plain verdict is cached");
    }

    #[test]
    fn the_render_thread_never_parses() {
        // A block big enough that parsing it inline would take far longer than a frame in an
        // unoptimised build: the lookup only hashes and queues.
        let engine = Engine::new(Limits::DEFAULT);
        let block = "let alpha = beta + gamma; // comment\n".repeat(1500);
        assert!(block.len() < Limits::DEFAULT.max_bytes);
        let started = std::time::Instant::now();
        assert!(engine.lookup("rust", &block).is_none());
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_full_queue_leaves_blocks_plain_instead_of_blocking() {
        let engine = Engine::new(Limits::DEFAULT);
        let started = std::time::Instant::now();
        for n in 0..200 {
            let src = format!("fn queued_{n}() {{ let x = {n}; }}\n").repeat(40);
            assert!(engine.lookup("rust", &src).is_none());
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn oversize_line_count_and_time_budget_fall_back_to_plain() {
        let rust = language_for_info("rust").expect("rust");
        let limits = Limits::DEFAULT;
        let big = "let a = 1;\n".repeat(limits.max_bytes / 11 + 10);
        assert!(big.len() > limits.max_bytes);
        assert!(compute(rust, &big, &limits).is_none(), "byte cap");
        assert!(lookup("rust", &big).is_none(), "byte cap via lookup");
        assert_eq!(Engine::new(limits).computes(), 0);
        let many = "\n".repeat(limits.max_lines + 1);
        assert!(compute(rust, &many, &limits).is_none(), "line cap");
        let wide = "x".repeat(limits.max_line_bytes + 1);
        assert!(compute(rust, &wide, &limits).is_none(), "line length cap");
        let few_runs = Limits {
            max_runs: 3,
            ..limits
        };
        assert!(
            compute(rust, "let a = 1;\nlet b = 2;\n", &few_runs).is_none(),
            "run cap"
        );
        let src = "fn a() {}\nfn b() {}\n";
        let none = Limits {
            budget: Duration::ZERO,
            ..limits
        };
        // A zero budget is already spent when the second line is reached.
        std::thread::sleep(Duration::from_millis(1));
        assert!(compute(rust, src, &none).is_none(), "time budget");
        assert!(
            compute(rust, src, &limits).is_some(),
            "control: within limits"
        );
    }

    #[test]
    fn hostile_blocks_finish_within_the_budget_and_never_panic() {
        let limits = Limits::DEFAULT;
        let cases: Vec<(&str, String)> = vec![
            ("rust", format!("let s = \"{}", "\\".repeat(4000))),
            ("python", format!("x = '''{}", "'".repeat(4000))),
            ("javascript", format!("a = /{}/;", "(a+)+".repeat(700))),
            ("html", format!("<a {}", "b=\"c\" ".repeat(500))),
            ("markdown", format!("{}\n", "*_".repeat(2000))),
            ("yaml", format!("k: {}", "[{".repeat(1500))),
            ("bash", format!("echo $(({}", "(".repeat(3000))),
            ("json", "[".repeat(4000)),
            (
                "rust",
                "\u{0}\u{1b}[31m\u{7f}\u{200b}\u{feff}\u{0301}".repeat(100),
            ),
        ];
        for (tag, src) in cases {
            let lang = language_for_info(tag).expect("language");
            let started = std::time::Instant::now();
            let _ = compute(lang, &src, &limits);
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "{tag}: {:?}",
                started.elapsed()
            );
        }
    }
}
