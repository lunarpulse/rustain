//! Stage 4: syntax highlighting of completed fenced code (Story 21.15).
//!
//! The pass attaches token classes to a closed, language-tagged fenced block; it never
//! changes a source character, so highlighting is decoration only: the code reads the same
//! (and copies the same) with colour off, and every class is also carried by a modifier or
//! by the text itself. Layout turns classes into styles from the painting theme.
//!
//! Guarantees (the hot path is the transcript paint, one pass per visible message per frame):
//! * only a block whose closing fence has arrived is highlighted (a streaming block is plain);
//! * the language comes from the fence info string alone, never from the content, and only
//!   from the curated list in [`crate::adapters::tui::markdown::syntax`];
//! * work happens once per distinct (language, content): results, including "too big / too
//!   slow, stay plain", are cached by language and content hash;
//! * a block over the size caps, or one that exhausts the time budget, stays plain;
//! * a monochrome theme (`NO_COLOR` / no colour capability), the `[markdown] syntax_highlight`
//!   switch and a build without the `syntax-highlight` feature all leave the block plain.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ratatui::prelude::Color;

use super::transform::StyledBlock;
use crate::adapters::tui::theme::Theme;

/// The semantic class of a token. Deliberately coarse: a class maps to one theme style, and
/// the set is small enough to review. Text with no class is plain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenClass {
    Keyword,
    Str,
    Comment,
    Number,
    Constant,
    Function,
    Type,
    Tag,
    Attribute,
    Heading,
    Inserted,
    Deleted,
}

/// A run of one class ending (exclusive) at byte `end` of its source line; the runs of a
/// line partition it from byte 0. `None` is plain text.
pub type Run = (u32, Option<TokenClass>);

/// The token runs of every line of a block (`content.split('\n')`), cached by content.
#[derive(Debug, PartialEq, Eq)]
pub struct Highlighted {
    pub lines: Vec<Vec<Run>>,
}

/// Serialises the tests that read or flip the process-wide switch.
#[cfg(test)]
pub(crate) static GATE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

static ENABLED: AtomicBool = AtomicBool::new(true);
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Identifies a block's text and language in the verdict cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub language: &'static str,
    pub digest: [u8; 32],
}

/// A closed block the cache has not seen: its key and a copy of its text (taken only when the
/// queue has room), to be scheduled by whoever knows the block is on screen.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub key: BlockKey,
    pub content: String,
}

/// Changes whenever what a highlight pass would paint changes: a result that adds colours
/// landed, or the switch flipped. A cached rendering keyed on it stays honest.
#[must_use]
pub fn epoch() -> u64 {
    EPOCH.load(Ordering::Relaxed)
}

pub(super) fn bump_epoch() {
    EPOCH.fetch_add(1, Ordering::Relaxed);
}

/// Queue a block for highlighting; the caller has established that it is on screen.
pub fn schedule(wanted: Wanted) {
    #[cfg(feature = "syntax-highlight")]
    {
        super::syntax::schedule(wanted);
    }
    #[cfg(not(feature = "syntax-highlight"))]
    drop(wanted);
}

/// `[markdown] syntax_highlight`: the process-wide display switch. Highlighting changes no
/// geometry, so flipping it needs no height invalidation; the next paint reads it.
pub fn set_enabled(enabled: bool) {
    if ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        bump_epoch();
    }
}

#[must_use]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Whether `theme` has colour to carry a class (a monochrome theme maps every colour to
/// `Reset`, the convention `transform` already uses).
#[must_use]
pub fn theme_has_colour(theme: &Theme) -> bool {
    theme.colors.accent != Color::Reset
}

/// Stage 4 under the process-wide `[markdown] syntax_highlight` switch.
pub fn highlight(blocks: Vec<StyledBlock>, theme: &Theme) -> Vec<StyledBlock> {
    apply(blocks, theme, enabled())
}

/// Stage 4: attach token runs to every closed, language-tagged code block in the tree.
/// `on` is the caller's decision (its options and the config switch); a colourless theme
/// never highlights.
pub fn apply(mut blocks: Vec<StyledBlock>, theme: &Theme, on: bool) -> Vec<StyledBlock> {
    if on && theme_has_colour(theme) {
        walk(&mut blocks);
    }
    blocks
}

fn walk(blocks: &mut [StyledBlock]) {
    for block in blocks {
        match block {
            StyledBlock::Code {
                language: Some(info),
                content,
                closed: true,
                runs,
                wanted,
            } if runs.is_none() => (*runs, *wanted) = runs_for(info, content),
            StyledBlock::Quote(children) => walk(children),
            StyledBlock::List(list) => {
                for item in &mut list.items {
                    walk(&mut item.blocks);
                }
            }
            _ => {}
        }
    }
}

/// Whether a highlight finished since the last call; the event loops poll it on their render
/// tick and repaint, so a block turns coloured a frame after it closed without any input.
#[cfg(feature = "syntax-highlight")]
pub fn take_ready() -> bool {
    super::syntax::take_ready()
}

#[cfg(not(feature = "syntax-highlight"))]
pub fn take_ready() -> bool {
    false
}

/// The wanted blocks of the tree with the rows each occupies; `spans` are the layout's
/// inspectable blocks, numbered in the tree's code-and-table order.
pub(super) fn take_wanted(
    blocks: &mut [StyledBlock],
    spans: &[super::BlockSpan],
) -> Vec<(std::ops::Range<usize>, Wanted)> {
    fn visit(
        blocks: &mut [StyledBlock],
        spans: &[super::BlockSpan],
        ordinal: &mut usize,
        out: &mut Vec<(std::ops::Range<usize>, Wanted)>,
    ) {
        for block in blocks {
            match block {
                StyledBlock::Code { wanted, .. } => {
                    if let (Some(wanted), Some(span)) = (wanted.take(), spans.get(*ordinal)) {
                        out.push((span.rows.clone(), wanted));
                    }
                    *ordinal += 1;
                }
                StyledBlock::Table(_) => *ordinal += 1,
                StyledBlock::Quote(children) => visit(children, spans, ordinal, out),
                StyledBlock::List(list) => {
                    for item in &mut list.items {
                        visit(&mut item.blocks, spans, ordinal, out);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    if blocks.iter().any(has_wanted) {
        visit(blocks, spans, &mut 0, &mut out);
    }
    out
}

fn has_wanted(block: &StyledBlock) -> bool {
    match block {
        StyledBlock::Code { wanted, .. } => wanted.is_some(),
        StyledBlock::Quote(children) => children.iter().any(has_wanted),
        StyledBlock::List(list) => list.items.iter().any(|i| i.blocks.iter().any(has_wanted)),
        _ => false,
    }
}

#[cfg(feature = "syntax-highlight")]
fn runs_for(info: &str, content: &str) -> (Option<Arc<Highlighted>>, Option<Wanted>) {
    super::syntax::lookup(info, content)
}

#[cfg(not(feature = "syntax-highlight"))]
fn runs_for(_info: &str, _content: &str) -> (Option<Arc<Highlighted>>, Option<Wanted>) {
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::tui::theme::Theme;
    use crate::infrastructure::terminal_info::ColorCapability;

    fn code(info: &str, content: &str, closed: bool) -> StyledBlock {
        StyledBlock::Code {
            language: Some(info.to_owned()),
            content: content.to_owned(),
            closed,
            runs: None,
            wanted: None,
        }
    }

    fn runs(block: &StyledBlock) -> Option<&Arc<Highlighted>> {
        match block {
            StyledBlock::Code { runs, .. } => runs.as_ref(),
            _ => panic!("not code"),
        }
    }

    #[test]
    fn test_highlight_leaves_non_code_blocks_alone() {
        let theme = Theme::dark();
        let out = apply(
            vec![StyledBlock::Paragraph(vec![]), StyledBlock::Rule],
            &theme,
            true,
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn test_unclosed_block_stays_plain() {
        let theme = Theme::dark();
        let out = apply(vec![code("rust", "fn main() {}", false)], &theme, true);
        assert!(runs(&out[0]).is_none());
    }

    #[test]
    fn test_disabled_and_monochrome_stay_plain() {
        let dark = Theme::dark();
        let off = apply(vec![code("rust", "fn off() {}", true)], &dark, false);
        assert!(runs(&off[0]).is_none());
        let mono = Theme::for_capability(ColorCapability::Monochrome);
        let out = apply(vec![code("rust", "fn mono() {}", true)], &mono, true);
        assert!(runs(&out[0]).is_none());
    }

    #[cfg(feature = "syntax-highlight")]
    #[test]
    fn test_closed_rust_block_is_highlighted_and_nested_blocks_are_reached() {
        let theme = Theme::dark();
        super::super::syntax::warm("rust", "fn top() {}");
        super::super::syntax::warm("rust", "fn nested() {}");
        let nested = StyledBlock::Quote(vec![code("rust", "fn nested() {}", true)]);
        let out = apply(
            vec![code("rust", "fn top() {}", true), nested],
            &theme,
            true,
        );
        assert!(runs(&out[0]).is_some());
        let StyledBlock::Quote(children) = &out[1] else {
            panic!("quote")
        };
        assert!(runs(&children[0]).is_some());
    }

    #[test]
    fn test_unknown_or_missing_language_stays_plain() {
        let theme = Theme::dark();
        let out = apply(vec![code("klingon", "qapla", true)], &theme, true);
        assert!(runs(&out[0]).is_none());
        let bare = StyledBlock::Code {
            language: None,
            content: "fn main() {}".to_owned(),
            closed: true,
            runs: None,
            wanted: None,
        };
        let out = apply(vec![bare], &theme, true);
        assert!(runs(&out[0]).is_none());
    }
}

#[cfg(all(test, feature = "syntax-highlight"))]
mod pipeline_tests {
    use ratatui::prelude::*;

    use super::super::{RenderOptions, render};
    use super::*;
    use crate::adapters::tui::text_geometry as geom;
    use crate::infrastructure::terminal_info::ColorCapability;

    const RUST: &str = "```rust\nfn main() {\n    let n = 42; // note\n}\n```\n";

    fn gate() -> parking_lot::MutexGuard<'static, ()> {
        GATE_LOCK.lock()
    }

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn paint(source: &str, width: usize, theme: &Theme, opts: RenderOptions) -> Vec<Line<'static>> {
        render(source, width, theme, &opts).lines
    }

    /// Finish the highlight of every fenced block of `source` now (the worker would do it a
    /// frame later), so a render in the test sees the settled state.
    fn warm(source: &str) {
        let parsed = super::super::parse::parse(source, super::super::LinkPresentation::Explicit);
        fn walk(blocks: &[super::super::parse::Block]) {
            use super::super::parse::Block;
            for block in blocks {
                match block {
                    Block::Code {
                        language: Some(info),
                        content,
                        ..
                    } => {
                        super::super::syntax::warm(info, content);
                    }
                    Block::Quote(children) => walk(children),
                    _ => {}
                }
            }
        }
        walk(&parsed);
    }

    /// The style of the span that is exactly `word` in the first line containing it.
    fn style_of(lines: &[Line<'_>], word: &str) -> Option<Style> {
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.trim() == word)
            .map(|span| span.style)
    }

    #[test]
    fn test_highlighted_block_carries_class_styles_without_changing_text_or_height() {
        let _gate = gate();
        warm(RUST);
        let theme = Theme::dark();
        let plain = paint(RUST, 40, &theme, RenderOptions::completed());
        let lit = paint(
            RUST,
            40,
            &theme,
            RenderOptions::completed().with_highlight(true),
        );
        assert_eq!(
            plain.iter().map(text).collect::<Vec<_>>(),
            lit.iter().map(text).collect::<Vec<_>>(),
            "highlighting never changes a character or a row"
        );
        let colors = &theme.colors;
        assert_eq!(style_of(&lit, "fn").and_then(|s| s.fg), Some(colors.accent));
        assert_eq!(
            style_of(&lit, "42").and_then(|s| s.fg),
            Some(colors.warning)
        );
        let comment = style_of(&lit, "// note").expect("comment run");
        assert_eq!(comment.fg, Some(colors.fg_secondary));
        assert!(
            comment.add_modifier.contains(Modifier::ITALIC),
            "colour is not the only carrier of the comment class"
        );
        assert!(
            lit.iter()
                .flat_map(|l| l.spans.iter())
                .filter(|s| s.content.contains("42"))
                .all(|s| s.style.bg == Some(colors.code_block_bg)),
            "the code background is kept under every token"
        );
        assert_eq!(style_of(&plain, "fn").and_then(|s| s.fg), None);
    }

    #[test]
    fn test_streaming_block_is_plain_until_its_closing_fence_arrives() {
        let _gate = gate();
        warm("```rust\nfn streaming_probe() {}\n```\n");
        let theme = Theme::dark();
        let opts = RenderOptions::streaming().with_highlight(true);
        let open = "```rust\nfn streaming_probe() {}\n";
        let growing = paint(open, 40, &theme, opts);
        assert_eq!(
            style_of(&growing, "fn").and_then(|s| s.fg),
            None,
            "open block is plain"
        );
        let closed = paint(&format!("{open}```\n"), 40, &theme, opts);
        assert_eq!(
            style_of(&closed, "fn").and_then(|s| s.fg),
            Some(theme.colors.accent),
            "the closing fence highlights it"
        );
        // A completed message whose fence never closed is just as incomplete.
        let cut = paint(
            open,
            40,
            &theme,
            RenderOptions::completed().with_highlight(true),
        );
        assert_eq!(style_of(&cut, "fn").and_then(|s| s.fg), None);
    }

    #[test]
    fn test_highlight_is_opt_in_per_call_and_off_for_a_colourless_theme() {
        let _gate = gate();
        let dark = Theme::dark();
        let off = paint(RUST, 40, &dark, RenderOptions::completed());
        assert_eq!(
            style_of(&off, "fn").and_then(|s| s.fg),
            None,
            "heights and tests default plain"
        );
        let mono = Theme::for_capability(ColorCapability::Monochrome);
        let opts = RenderOptions::completed().with_highlight(true);
        let plain_mono = paint(RUST, 40, &mono, RenderOptions::completed());
        let lit_mono = paint(RUST, 40, &mono, opts);
        for (a, b) in plain_mono.iter().zip(&lit_mono) {
            assert_eq!(
                a, b,
                "NO_COLOR leaves every row exactly as the plain render"
            );
        }
        assert_eq!(plain_mono.len(), lit_mono.len());
    }

    #[test]
    fn test_escape_sequences_in_code_never_reach_a_span() {
        let _gate = gate();
        let theme = Theme::dark();
        // CSI colour, an OSC hyperlink opener (the separator is spliced in so the source
        // carries no literal encoder), BEL, NUL and a C1 CSI.
        let hostile = format!(
            "```rust\nlet s = \"\u{1b}[31mred\u{1b}]8{}http://x\u{7}\u{0}\u{9b}2J\";\nfn a() {{}}\n```\n",
            ";;"
        );
        warm(&hostile);
        let lines = paint(
            &hostile,
            60,
            &theme,
            RenderOptions::completed().with_highlight(true),
        );
        for line in &lines {
            for span in &line.spans {
                assert!(
                    !span.content.chars().any(char::is_control),
                    "control character in {:?}",
                    span.content
                );
            }
        }
        assert!(lines.iter().map(text).any(|row| row.contains("[31mred")));
        assert_eq!(
            style_of(&lines, "fn").and_then(|s| s.fg),
            Some(theme.colors.accent)
        );
    }

    #[test]
    fn test_clipped_and_tabbed_lines_keep_the_border_straight() {
        let _gate = gate();
        let theme = Theme::dark();
        let source = "```rust\nfn\tmain() { let very_long_identifier_name = \"a long string literal\"; }\n\tlet x = 1;\n```\n";
        warm(source);
        for width in [3, 4, 10, 20, 38] {
            let plain = paint(source, width, &theme, RenderOptions::completed());
            let lit = paint(
                source,
                width,
                &theme,
                RenderOptions::completed().with_highlight(true),
            );
            assert_eq!(plain.len(), lit.len(), "width {width}");
            for (a, b) in plain.iter().zip(&lit) {
                assert_eq!(text(a), text(b), "width {width}");
                let cells: usize = b.spans.iter().map(|s| geom::cells(&s.content)).sum();
                assert_eq!(cells, geom::cells(&text(a)), "width {width}");
            }
        }
    }

    #[test]
    fn test_block_window_is_highlighted_and_matches_the_plain_window() {
        use crate::adapters::tui::markdown::{BlockMode, BlockRender, render_block};
        let _gate = gate();
        let theme = Theme::dark();
        let source = "```rust\nfn main() { let n = 42; }\n```\n";
        warm(source);
        for wrap in [None, Some(8)] {
            let view = render_block(
                source,
                0,
                &theme,
                &BlockRender {
                    mode: BlockMode::Rendered,
                    wrap,
                },
            )
            .expect("rendered block");
            let plain = super::super::layout::inspect(
                &StyledBlock::Code {
                    language: Some("rust".into()),
                    content: "fn main() { let n = 42; }".into(),
                    closed: true,
                    runs: None,
                    wanted: None,
                },
                &theme,
                wrap,
            )
            .expect("inspect")
            .0;
            assert_eq!(
                view.rows.iter().map(text).collect::<Vec<_>>(),
                plain.iter().map(text).collect::<Vec<_>>(),
                "wrap {wrap:?}"
            );
            assert!(
                view.rows
                    .iter()
                    .flat_map(|r| r.spans.iter())
                    .any(|s| s.style.fg == Some(theme.colors.accent) && s.content.contains("fn")),
                "wrap {wrap:?}: keyword coloured in the window"
            );
        }
        // The source view is the exact source, never coloured.
        let source_view = render_block(
            source,
            0,
            &theme,
            &BlockRender {
                mode: BlockMode::Source,
                wrap: None,
            },
        )
        .expect("source block");
        assert!(
            source_view
                .rows
                .iter()
                .all(|r| r.spans.iter().all(|s| s.style.fg.is_none()))
        );
    }

    #[test]
    fn test_config_switch_turns_highlighting_off() {
        use crate::domain::models::MarkdownConfig;
        let _gate = gate();
        warm(RUST);
        assert!(MarkdownConfig::default().syntax_highlight, "on by default");
        let off: MarkdownConfig =
            serde_json::from_str(r#"{"syntax_highlight": false}"#).expect("config");
        assert!(!off.syntax_highlight);
        let unset: MarkdownConfig = serde_json::from_str("{}").expect("config");
        assert!(
            unset.syntax_highlight,
            "an existing config keeps highlighting on"
        );

        let theme = Theme::dark();
        let opts = RenderOptions::completed().with_highlight(true);
        set_enabled(false);
        let plain = paint(RUST, 40, &theme, opts);
        set_enabled(true);
        let lit = paint(RUST, 40, &theme, opts);
        assert_eq!(style_of(&plain, "fn").and_then(|s| s.fg), None);
        assert_eq!(
            style_of(&lit, "fn").and_then(|s| s.fg),
            Some(theme.colors.accent)
        );
    }
}
