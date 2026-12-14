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

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use lru::LruCache;
use parking_lot::{Condvar, Mutex};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

use super::highlight::{BlockKey, Highlighted, Run, TokenClass, Wanted};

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
    /// Wall-clock budget for the whole block. The grammar engine cannot be interrupted inside
    /// a line, so it is checked after every line and once more at the end: a result that
    /// finished past it is rejected, and the overrun is bounded by one line (`max_line_bytes`)
    /// and by `budget / 10` per line.
    pub budget: Duration,
    /// Memory the verdict cache may hold (token runs of every cached block).
    pub cache_bytes: usize,
}

impl Limits {
    pub const DEFAULT: Self = Self {
        max_bytes: 64 * 1024,
        max_lines: 2000,
        max_line_bytes: 2048,
        max_runs: 32_768,
        // Off the render thread, so generous: a 64 KiB block of the slowest curated grammar
        // takes a few hundred ms size-optimised. Unoptimised builds are far slower still.
        budget: Duration::from_millis(if cfg!(test) {
            // Unit tests run thousands of unoptimised tests at once; wall-clock limits are
            // exercised explicitly with a zero budget instead.
            600_000
        } else if cfg!(debug_assertions) {
            10_000
        } else {
            1_000
        }),
        cache_bytes: 8 * 1024 * 1024,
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
        let set: SyntaxSet =
            syntect::dumps::from_binary(include_bytes!("syntax_assets/curated.packdump"));
        // Grammars deserialise their contexts lazily, on first use; walking every context once
        // here (it is what this check does) keeps that one-time cost out of any block's clock.
        let _ = set.find_unlinked_contexts();
        set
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
    let line_budget = limits.budget / 10;
    for (index, line) in content.split('\n').enumerate() {
        if index >= limits.max_lines
            || line.len() > limits.max_line_bytes
            || started.elapsed() > limits.budget
        {
            return None;
        }
        let line_started = Instant::now();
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
        if total_runs > limits.max_runs || line_started.elapsed() > line_budget {
            return None;
        }
        lines.push(runs);
    }
    // A result that arrived past the deadline is never a success, whatever it holds.
    (started.elapsed() <= limits.budget).then_some(Highlighted { lines })
}

fn push_run(runs: &mut Vec<Run>, end: usize, class: Option<TokenClass>) {
    let Ok(end) = u32::try_from(end) else { return };
    match runs.last_mut() {
        Some((last_end, last_class)) if *last_class == class => *last_end = end,
        _ => runs.push((end, class)),
    }
}

/// Most blocks the cache holds, whatever their size.
const CACHE_ENTRIES: usize = 512;
/// Blocks waiting for the worker; a full queue leaves the block plain until a later frame asks again.
const QUEUE_DEPTH: usize = 16;

type Key = (&'static str, [u8; 32]);

enum Slot {
    /// Queued or being highlighted by the worker; the block paints plain meanwhile.
    Pending,
    /// The verdict: runs, or `None` for "stays plain" (too big, too slow, grammar failure).
    Done(Option<Arc<Highlighted>>),
}

impl Slot {
    /// Bytes charged against the cache budget.
    fn weight(&self) -> usize {
        match self {
            Self::Done(Some(runs)) => {
                128 + runs
                    .lines
                    .iter()
                    .map(|line| 24 + line.len() * std::mem::size_of::<Run>())
                    .sum::<usize>()
            }
            Self::Done(None) => 128,
            // Charged nothing: a queued job must never push a painted block out (the queue
            // depth bounds how many there are).
            Self::Pending => 0,
        }
    }
}

/// The verdict cache: LRU by recency, evicting until the entry count and the byte budget hold.
struct Cache {
    lru: LruCache<Key, Slot>,
    weight: usize,
    budget: usize,
}

impl Cache {
    /// Store `slot`; returns how many other entries had to go.
    fn put(&mut self, key: Key, slot: Slot) -> usize {
        let queued = matches!(slot, Slot::Pending);
        self.weight += slot.weight();
        if let Some(old) = self.lru.put(key, slot) {
            self.weight -= old.weight();
        }
        let mut evicted = 0;
        while !queued
            && self.lru.len() > 1
            && (self.weight > self.budget || self.lru.len() > CACHE_ENTRIES)
        {
            let Some((_, gone)) = self.lru.pop_lru() else {
                break;
            };
            self.weight -= gone.weight();
            evicted += 1;
        }
        evicted
    }
}

struct Job {
    lang: &'static Language,
    content: String,
    key: Key,
}

struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    wake: Condvar,
    closed: AtomicBool,
    depth: usize,
}

struct Inner {
    cache: Mutex<Cache>,
    queue: Queue,
    limits: Limits,
    /// Parses performed (a cache hit adds none); tests assert on it.
    computes: AtomicUsize,
    /// A result that changes what is painted landed since the last [`Engine::take_ready`].
    ready: AtomicBool,
}

/// What the paint path learns about a block from the cache alone.
pub enum Peek {
    /// Highlighted: paint these runs.
    Ready(Arc<Highlighted>),
    /// Stays plain: not curated, too big, or a cached "stays plain" verdict.
    Plain,
    /// Queued or being highlighted.
    Pending,
    /// Never seen (or evicted): wants a highlight if the block is on screen.
    Miss(BlockKey),
}

/// The highlighter: a byte-budgeted LRU of verdicts keyed by (language, content hash) and one
/// worker thread. The paint path only peeks the cache (one content hash); the caller schedules
/// the blocks it actually shows, and the worker's result paints from the next repaint (the
/// event loops poll [`take_ready`]). Parsing never runs on the render thread.
pub struct Engine {
    inner: Arc<Inner>,
}

impl Engine {
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self::with_queue_depth(limits, QUEUE_DEPTH)
    }

    #[must_use]
    pub fn with_queue_depth(limits: Limits, depth: usize) -> Self {
        let inner = Arc::new(Inner {
            cache: Mutex::new(Cache {
                lru: LruCache::unbounded(),
                weight: 0,
                budget: limits.cache_bytes,
            }),
            queue: Queue {
                jobs: Mutex::new(VecDeque::new()),
                wake: Condvar::new(),
                closed: AtomicBool::new(false),
                depth,
            },
            limits,
            computes: AtomicUsize::new(0),
            ready: AtomicBool::new(false),
        });
        let worker = Arc::clone(&inner);
        // No thread (resource limits): jobs are never taken and every block stays plain.
        let _ = std::thread::Builder::new()
            .name("rustain-highlight".to_owned())
            .spawn(move || worker.run());
        Self { inner }
    }

    /// The cache's answer for a block tagged `info`; never queues and never copies.
    #[must_use]
    pub fn peek(&self, info: &str, content: &str) -> Peek {
        let Some(lang) = language_for_info(info) else {
            return Peek::Plain;
        };
        if content.is_empty() || content.len() > self.inner.limits.max_bytes {
            return Peek::Plain;
        }
        let key: Key = (lang.name, *blake3::hash(content.as_bytes()).as_bytes());
        match self.inner.cache.lock().lru.get(&key) {
            Some(Slot::Done(Some(runs))) => Peek::Ready(Arc::clone(runs)),
            Some(Slot::Done(None)) => Peek::Plain,
            Some(Slot::Pending) => Peek::Pending,
            None => Peek::Miss(BlockKey {
                language: lang.name,
                digest: key.1,
            }),
        }
    }

    /// Whether the queue can take a job now; checked before a block's text is copied.
    #[must_use]
    pub fn has_room(&self) -> bool {
        self.inner.queue.jobs.lock().len() < self.inner.queue.depth
    }

    /// Queue a block for highlighting. False when the queue is full or the block is already
    /// known: it stays plain and a later frame asks again.
    pub fn schedule(&self, wanted: Wanted) -> bool {
        let Some(lang) = LANGUAGES.iter().find(|l| l.name == wanted.key.language) else {
            return false;
        };
        let key: Key = (lang.name, wanted.key.digest);
        // Reserve the queue slot first: the cache entry exists only for a queued job.
        let mut jobs = self.inner.queue.jobs.lock();
        if jobs.len() >= self.inner.queue.depth {
            return false;
        }
        let mut cache = self.inner.cache.lock();
        if cache.lru.contains(&key) {
            return false;
        }
        cache.put(key, Slot::Pending);
        jobs.push_back(Job {
            lang,
            content: wanted.content,
            key,
        });
        drop(cache);
        drop(jobs);
        self.inner.queue.wake.notify_one();
        true
    }

    /// Whether a result that changes the picture landed since the last call (clears the flag).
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

impl Drop for Engine {
    fn drop(&mut self) {
        self.inner.queue.closed.store(true, Ordering::Release);
        self.inner.queue.wake.notify_all();
    }
}

impl Inner {
    fn run(&self) {
        loop {
            let job = {
                let mut jobs = self.queue.jobs.lock();
                loop {
                    if let Some(job) = jobs.pop_front() {
                        break job;
                    }
                    if self.queue.closed.load(Ordering::Acquire) {
                        return;
                    }
                    self.queue.wake.wait(&mut jobs);
                }
            };
            self.computes.fetch_add(1, Ordering::Relaxed);
            let verdict = compute(job.lang, &job.content, &self.limits).map(Arc::new);
            let paints = verdict.is_some();
            let evicted = self.cache.lock().put(job.key, Slot::Done(verdict));
            if paints {
                super::highlight::bump_epoch();
                // A repaint only helps when the new colours are kept: a result that pushed
                // other entries out would be asked for again by the next paint, forever.
                if evicted == 0 {
                    self.ready.store(true, Ordering::Release);
                }
            }
        }
    }
}

fn engine_cell() -> &'static OnceLock<Engine> {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    &ENGINE
}

fn engine() -> &'static Engine {
    engine_cell().get_or_init(|| Engine::new(Limits::DEFAULT))
}

/// The paint path's view of a closed block: its runs if cached, else, when the block is a
/// curated language the cache has not seen and the queue has room, a request carrying a copy
/// of the text for the caller to schedule once it knows the block is on screen.
#[must_use]
pub fn lookup(info: &str, content: &str) -> (Option<Arc<Highlighted>>, Option<Wanted>) {
    let engine = engine();
    match engine.peek(info, content) {
        Peek::Ready(runs) => (Some(runs), None),
        Peek::Plain | Peek::Pending => (None, None),
        Peek::Miss(key) => {
            let wanted = engine.has_room().then(|| Wanted {
                key,
                content: content.to_owned(),
            });
            (None, wanted)
        }
    }
}

/// [`Engine::schedule`] on the process-wide engine.
pub fn schedule(wanted: Wanted) -> bool {
    engine().schedule(wanted)
}

/// Whether a highlight that changes the picture finished since the last call: the event loops
/// poll it on their render tick and repaint. It never starts the worker: a terminal that
/// never highlights (monochrome, switched off) pays nothing.
pub fn take_ready() -> bool {
    poll_ready(engine_cell())
}

fn poll_ready(cell: &OnceLock<Engine>) -> bool {
    cell.get().is_some_and(Engine::take_ready)
}

/// [`Engine::peek`] on the process-wide engine.
#[cfg(test)]
pub(crate) fn peek_global(info: &str, content: &str) -> Peek {
    engine().peek(info, content)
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
        DEPENDENCY_SCOPES, Engine, LANGUAGES, Limits, Peek, Wanted, classify, compute,
        language_for_info, lookup, poll_ready, syntax_set,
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
        assert!(lookup("text", "fn main() { let x = 1; }").1.is_none());
        assert!(lookup("", "fn main() { let x = 1; }").1.is_none());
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

    /// Wait (bounded) for the worker to land a result that asks for a repaint.
    fn wait_ready(engine: &Engine) {
        for _ in 0..4000 {
            if engine.take_ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the worker never finished");
    }

    /// Wait (bounded) until the block's verdict is stored (neither queued nor unseen).
    fn wait_done(engine: &Engine, info: &str, content: &str) {
        for _ in 0..4000 {
            if matches!(engine.peek(info, content), Peek::Ready(_) | Peek::Plain) {
                // The flags are set just after the verdict is stored.
                std::thread::sleep(Duration::from_millis(50));
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the worker never finished");
    }

    /// The paint path's two steps for one block: peek, then schedule on a miss.
    fn request(engine: &Engine, info: &str, content: &str) -> Peek {
        let peek = engine.peek(info, content);
        if let Peek::Miss(key) = &peek {
            assert!(engine.schedule(Wanted {
                key: *key,
                content: content.to_owned(),
            }));
        }
        peek
    }

    #[test]
    fn first_sight_queues_and_paints_plain_then_the_cache_answers() {
        let engine = Engine::new(Limits::DEFAULT);
        let src = "fn cache_probe_unique_8f3a() { let n = 1; }";
        assert!(matches!(request(&engine, "rust", src), Peek::Miss(_)));
        assert!(
            matches!(engine.peek("rust", src), Peek::Pending),
            "pending stays plain, no second job"
        );
        wait_ready(&engine);
        let Peek::Ready(first) = engine.peek("rust", src) else {
            panic!("highlighted")
        };
        assert_eq!(engine.computes(), 1);
        let Peek::Ready(second) = engine.peek("rust", src) else {
            panic!("hit")
        };
        assert!(std::sync::Arc::ptr_eq(&first, &second), "same cached value");
        assert_eq!(engine.computes(), 1, "a hit never parses again");
        // The language is part of the key: the same text under another tag is its own entry.
        assert!(matches!(request(&engine, "python", src), Peek::Miss(_)));
        wait_done(&engine, "python", src);
        assert_eq!(engine.computes(), 2);
        // A block that must stay plain is remembered too, so the budget is spent once.
        let long = format!(
            "let s = \"{}\";",
            "x".repeat(Limits::DEFAULT.max_line_bytes + 1)
        );
        assert!(matches!(request(&engine, "rust", &long), Peek::Miss(_)));
        wait_done(&engine, "rust", &long);
        assert!(matches!(engine.peek("rust", &long), Peek::Plain));
        assert_eq!(engine.computes(), 3, "the plain verdict is cached");
    }

    #[test]
    fn the_render_thread_never_parses() {
        // A block big enough that parsing it inline would take far longer than a frame in an
        // unoptimised build: the paint path only hashes.
        let engine = Engine::new(Limits::DEFAULT);
        let block = "let alpha = beta + gamma; // comment\n".repeat(1500);
        assert!(block.len() < Limits::DEFAULT.max_bytes);
        let started = std::time::Instant::now();
        assert!(matches!(engine.peek("rust", &block), Peek::Miss(_)));
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(engine.computes(), 0, "peeking never schedules");
    }

    #[test]
    fn a_full_queue_is_checked_before_the_text_is_copied_and_never_blocks() {
        let engine = Engine::with_queue_depth(Limits::DEFAULT, 0);
        assert!(!engine.has_room());
        let src = "fn queued() {}";
        let Peek::Miss(key) = engine.peek("rust", src) else {
            panic!("miss")
        };
        assert!(!engine.schedule(Wanted {
            key,
            content: src.to_owned()
        }));
        assert!(
            matches!(engine.peek("rust", src), Peek::Miss(_)),
            "a refused job leaves no cache entry, so the next frame asks again"
        );
        let started = std::time::Instant::now();
        let busy = Engine::new(Limits::DEFAULT);
        for n in 0..200 {
            let src = format!("fn queued_{n}() {{ let x = {n}; }}\n").repeat(40);
            if let Peek::Miss(key) = busy.peek("rust", &src) {
                let _ = busy.schedule(Wanted { key, content: src });
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_screenful_cannot_evict_itself_and_eviction_asks_for_no_repaint() {
        // Many distinct small blocks all stay under the default budget.
        let engine = Engine::new(Limits::DEFAULT);
        for n in 0..300 {
            engine.warm("rust", &format!("fn screenful_{n}() {{ let v = {n}; }}"));
        }
        for n in 0..300 {
            let src = format!("fn screenful_{n}() {{ let v = {n}; }}");
            assert!(matches!(engine.peek("rust", &src), Peek::Ready(_)), "{n}");
        }
        // With a budget for about one block, the second result pushes the first out: it still
        // lands, but it asks for no repaint (the next paint would just ask for the first again).
        let tight = Limits {
            cache_bytes: 300,
            ..Limits::DEFAULT
        };
        let engine = Engine::new(tight);
        assert!(matches!(
            request(&engine, "rust", "fn a() {}"),
            Peek::Miss(_)
        ));
        wait_ready(&engine);
        assert!(matches!(
            request(&engine, "rust", "fn b() { let two = 2; }"),
            Peek::Miss(_)
        ));
        wait_done(&engine, "rust", "fn b() { let two = 2; }");
        assert!(
            !engine.take_ready(),
            "an evicting result requests no repaint"
        );
        assert!(matches!(engine.peek("rust", "fn a() {}"), Peek::Miss(_)));
    }

    #[test]
    fn a_plain_verdict_requests_no_repaint_and_a_colour_result_moves_the_epoch() {
        let engine = Engine::new(Limits::DEFAULT);
        let long = format!(
            "let s = \"{}\";",
            "x".repeat(Limits::DEFAULT.max_line_bytes + 1)
        );
        assert!(matches!(request(&engine, "rust", &long), Peek::Miss(_)));
        wait_done(&engine, "rust", &long);
        assert!(!engine.take_ready(), "nothing changed on screen");
        let before = super::super::highlight::epoch();
        assert!(matches!(
            request(&engine, "rust", "fn epoch_probe() {}"),
            Peek::Miss(_)
        ));
        wait_ready(&engine);
        assert!(super::super::highlight::epoch() > before);
    }

    #[test]
    fn polling_for_a_repaint_never_starts_the_worker() {
        let cell = std::sync::OnceLock::new();
        assert!(!poll_ready(&cell));
        assert!(cell.get().is_none(), "no engine was created by polling");
    }

    #[test]
    fn oversize_line_count_and_time_budget_fall_back_to_plain() {
        let rust = language_for_info("rust").expect("rust");
        let limits = Limits::DEFAULT;
        let big = "let a = 1;\n".repeat(limits.max_bytes / 11 + 10);
        assert!(big.len() > limits.max_bytes);
        assert!(compute(rust, &big, &limits).is_none(), "byte cap");
        assert!(
            lookup("rust", &big).1.is_none(),
            "byte cap: not even a request"
        );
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
            compute(rust, "fn a() {}", &none).is_none(),
            "a single line that finishes past the deadline is not a success"
        );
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
                started.elapsed() < Duration::from_secs(20),
                "{tag}: {:?}",
                started.elapsed()
            );
        }
    }
}
