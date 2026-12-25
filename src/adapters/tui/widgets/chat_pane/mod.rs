pub mod height_cache;
pub mod virtual_scroll;
pub mod word_wrap;

pub(crate) mod reasoning;

use ratatui::prelude::*;
use ratatui::widgets::Paragraph;

use std::collections::{BTreeMap, HashMap};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::adapters::daemon::protocol::ToolInputWithheld;
use crate::adapters::tui::state::{CachedTurnLayout, TabRenderState};
use crate::adapters::tui::theme::Theme;
use crate::adapters::tui::widgets::feedback_block;
use crate::adapters::tui::widgets::tool_block;
use crate::domain::clock::{Clock, current_braille_frame};
use crate::domain::models::turn::{
    block_item_id_for, is_block_item_id, is_reasoning_item_id, reasoning_item_id_for,
    tool_call_id_for,
};
use crate::domain::models::{
    ContentBlockType, Conversation, FeedbackBlock, InvocationStatus, LayoutMetrics, MessageRole,
    PartId, StopReason, StreamingState, SummaryTier, ToolCallInfo, ToolResultInfo, Turn, TurnId,
    TurnPart, ViewState,
};
use crate::domain::services::message_builder::{ContextRef, split_context_prefix};
use crate::domain::services::search::SearchMatch;
use crate::domain::services::summary_labeler::compute_summary_label;

use super::hyperlink;
use super::launchpad;
use super::plan_card;
use crate::adapters::tui::markdown;
use crate::adapters::tui::markdown::{LinkPresentation, LinkRun, RenderOptions, Rendered};
use crate::adapters::tui::text_geometry as geom;
use word_wrap::wrap_text;

/// Stage presentation of `mode` (D11, owner ruling OR-21-12-1): a link shows
/// its label plus a dim host suffix, and with `osc8` the label cells are also
/// returned as runs. Height passes ask with `osc8: false`; the flag changes
/// no geometry.
fn stage_options(mode: RenderOptions, osc8: bool) -> RenderOptions {
    mode.with_links(LinkPresentation::Labeled { osc8 })
}

/// OSC 8 runs of Stage markdown, gathered while a producer builds its lines
/// (D15). Runs are in the coordinates of the lines that producer returns; the
/// draw maps them to viewport rows and encodes them after the paint. A sink
/// that is off asks the pipeline for no runs.
struct LinkSink {
    osc8: bool,
    code_cap: Option<u16>,
    runs: Vec<LinkRun>,
    /// Unseen fenced blocks in producer rows, awaiting the viewport decision of `place_runs`.
    wanted: Vec<(
        std::ops::Range<usize>,
        crate::adapters::tui::markdown::highlight::Wanted,
    )>,
}

impl LinkSink {
    fn new(osc8: bool) -> Self {
        Self::capped(osc8, None)
    }

    fn capped(osc8: bool, code_cap: Option<u16>) -> Self {
        Self {
            osc8,
            code_cap,
            runs: Vec::new(),
            wanted: Vec::new(),
        }
    }

    #[cfg(test)]
    fn off() -> Self {
        Self::new(false)
    }

    /// The painting options: syntax highlighting is a paint-time decoration (it changes no
    /// geometry), so only this sink asks for it and the height passes never pay for it.
    fn options(&self, mode: RenderOptions) -> RenderOptions {
        stage_options(mode, self.osc8).with_highlight(true)
    }

    /// Committed assistant prose: the Stage code cap applies (D4).
    fn prose_options(&self, mode: RenderOptions) -> RenderOptions {
        self.options(mode).with_code_cap(self.code_cap)
    }

    /// Keep the runs of `rendered`, whose first line is line `first_line` of
    /// the producer's lines, and return its lines.
    fn take(&mut self, rendered: Rendered, first_line: usize) -> Vec<Line<'static>> {
        self.runs.extend(rendered.links.into_iter().map(|mut run| {
            run.line += first_line;
            run
        }));
        self.wanted.extend(
            rendered
                .wanted
                .into_iter()
                .map(|(rows, wanted)| (rows.start + first_line..rows.end + first_line, wanted)),
        );
        rendered.lines
    }
}

/// Map producer runs to viewport rows: `first_abs` is the absolute line of the
/// producer's line 0. Rows outside `visible_start..visible_end` are dropped.
///
/// The same placement decides which fenced blocks to highlight: only those with a row inside
/// the viewport are scheduled (Story 21.15), so an off-screen fence of a partly visible message
/// costs nothing.
fn place_runs(
    out: &mut Vec<LinkRun>,
    sink: &mut LinkSink,
    first_abs: usize,
    visible_start: usize,
    visible_end: usize,
) {
    for (rows, wanted) in std::mem::take(&mut sink.wanted) {
        if first_abs + rows.start < visible_end && first_abs + rows.end > visible_start {
            crate::adapters::tui::markdown::highlight::schedule(wanted);
        }
    }
    for mut run in std::mem::take(&mut sink.runs) {
        let abs = first_abs + run.line;
        if abs >= visible_start && abs < visible_end {
            run.line = abs - visible_start;
            out.push(run);
        }
    }
}

fn legacy_streaming_lines(
    streaming: &StreamingState,
    width: usize,
    theme: &Theme,
    clock: &dyn Clock,
    sink: &mut LinkSink,
) -> ([Option<Line<'static>>; 2], Vec<Line<'static>>) {
    let has_error = streaming.current_blocks.contains(&ContentBlockType::Error);
    let mut prefix = [None, None];
    if streaming.current_text_buffer.is_empty() && !has_error {
        // Story 21.9 D5: while the model thinks, the typing dots become the
        // live thinking row (same single row, no geometry change).
        prefix[0] = Some(if streaming.thinking_buffer.is_empty() {
            Line::from(Span::styled(
                "···",
                Style::default().fg(theme.colors.fg_muted),
            ))
        } else {
            reasoning::live_line(
                theme,
                width,
                streaming.thinking_started_ms,
                clock.wall_now_ms(),
                &streaming.thinking_buffer,
            )
        });
        return (prefix, Vec::new());
    }
    prefix[0] = Some(Line::from(Span::styled(
        "Assistant:",
        Style::default()
            .fg(theme.colors.fg_secondary)
            .add_modifier(Modifier::BOLD),
    )));
    let prose = if streaming.current_text_buffer.is_empty() {
        prefix[1] = Some(Line::from(Span::styled(
            "Error occurred during streaming",
            Style::default().fg(theme.colors.error),
        )));
        Vec::new()
    } else {
        let rendered = markdown::render(
            &streaming.current_text_buffer,
            width,
            theme,
            &sink.options(RenderOptions::streaming()),
        );
        // Line 0 is the `Assistant:` label.
        let mut prose = sink.take(rendered, 1);
        if has_error {
            for line in &mut prose {
                for span in &mut line.spans {
                    span.style = Style::default().fg(theme.colors.error);
                }
            }
        }
        prose
    };
    (prefix, prose)
}

/// Render-derived tool focus and the host's permission to decorate the Stage.
#[derive(Clone, Copy, Default)]
pub struct ToolFocus<'a> {
    pub current: Option<&'a str>,
    pub inspector_marker: bool,
    /// The host can open S-BLOCK: committed code blocks and tables take focus.
    pub blocks: bool,
}

/// Result of rendering the chat pane, including boundary data for navigation.
pub struct RenderResult {
    pub total_content_height: usize,
    /// Line offsets (from top) where each content block starts.
    pub block_boundaries: Vec<usize>,
    /// Line offsets (from top) where each message starts (all roles).
    /// Used by the status-bar position counter and by rewind/fork target
    /// resolution — both need a one-to-one mapping between visible turn
    /// anchors and `conversation.messages` indices.
    pub message_boundaries: Vec<usize>,
    /// Line offsets (from top) where each **user** message starts.
    /// Used exclusively by the `{`/`}` keybindings to jump between user
    /// turns, skipping assistant responses.
    pub user_message_boundaries: Vec<usize>,
    /// Stage item id (tool call or code/table block) that holds focus this frame.
    pub focused_item_id: Option<String>,
}

/// Compute the `scroll_offset` value needed to bring `target_message_idx`
/// into the viewport at (or near) the top, using the same offset-from-bottom
/// model as the rest of the TUI scroll code.
///
/// Used by Story 4-4 search navigation (`n` / `N` and calm-jump) and bookmark
/// list "jump to bookmark" to scroll to a specific message. Returns 0 if the
/// message is already in the auto-scroll region (near the bottom).
// Covers: Story 4-4 Task 3.4, Task 5.7
pub fn find_scroll_offset_for_message(
    target_message_idx: usize,
    message_boundaries: &[usize],
    total_content_height: usize,
    viewport_height: usize,
) -> usize {
    if target_message_idx >= message_boundaries.len() {
        return 0;
    }
    let target_line = message_boundaries[target_message_idx];
    let max_offset = total_content_height.saturating_sub(viewport_height);
    if target_line >= max_offset {
        0
    } else {
        max_offset - target_line
    }
}

/// Resolve which message index is currently focused given the scroll state.
///
/// Used by fork, rewind, and bookmark targeting — any feature that says
/// "operate on the message the user can see at the top of the viewport".
/// When `auto_scroll` is true, the focused message is the last one (most
/// recent). Otherwise, a viewport-to-line-to-index binary search is used.
///
/// Returns a value clamped to `[0, message_count - 1]`, so callers can trust
/// the result as a valid index into `conversation.messages`. Returns 0 if
/// `message_count == 0` (caller must separately guard against empty
/// conversations before using the index).
// Covers: Story 4-4 Task 4.0 (extracted from fork/rewind inline patterns)
pub fn find_message_index_from_scroll_offset(
    auto_scroll: bool,
    scroll_offset: usize,
    message_boundaries: &[usize],
    total_content_height: usize,
    viewport_height: usize,
    message_count: usize,
) -> usize {
    if message_count == 0 {
        return 0;
    }
    let last = message_count.saturating_sub(1);
    if auto_scroll {
        return last;
    }
    let max_off = total_content_height.saturating_sub(viewport_height);
    let clamped = scroll_offset.min(max_off);
    let top_line = max_off.saturating_sub(clamped);
    let idx = match message_boundaries.binary_search(&top_line) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    idx.min(last)
}

/// Bookmark metadata uses durable indices; rendering uses live mirror indices.
fn live_bookmarks<'a>(
    conversation: &Conversation,
    bookmarks: &'a [usize],
) -> std::borrow::Cow<'a, [usize]> {
    if bookmarks.is_empty()
        || !conversation
            .messages
            .iter()
            .any(|m| m.is_ephemeral_display())
    {
        return std::borrow::Cow::Borrowed(bookmarks);
    }
    let mut durable_index = 0;
    let mut live = Vec::with_capacity(bookmarks.len());
    for (index, message) in conversation.messages.iter().enumerate() {
        if message.is_ephemeral_display() {
            continue;
        }
        if bookmarks.binary_search(&durable_index).is_ok() {
            live.push(index);
        }
        durable_index += 1;
    }
    std::borrow::Cow::Owned(live)
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod targeting_tests {
    use super::*;

    #[test]
    fn auto_scroll_returns_last_message() {
        let idx = find_message_index_from_scroll_offset(true, 0, &[0, 10, 20], 30, 10, 3);
        assert_eq!(idx, 2);
    }

    #[test]
    fn empty_conversation_returns_zero() {
        let idx = find_message_index_from_scroll_offset(false, 5, &[], 0, 10, 0);
        assert_eq!(idx, 0);
    }

    #[test]
    fn scroll_at_top_returns_first_message() {
        // 3 messages, boundaries at line 0, 10, 20. Total content 30, vp 10.
        // max_off = 20. scroll_offset = 20 means "scrolled to top".
        let idx = find_message_index_from_scroll_offset(false, 20, &[0, 10, 20], 30, 10, 3);
        assert_eq!(idx, 0);
    }

    #[test]
    fn scroll_at_bottom_returns_last_message() {
        let idx = find_message_index_from_scroll_offset(false, 0, &[0, 10, 20], 30, 10, 3);
        assert_eq!(idx, 2);
    }

    #[test]
    fn scroll_mid_returns_middle_message() {
        let idx = find_message_index_from_scroll_offset(false, 10, &[0, 10, 20], 30, 10, 3);
        assert_eq!(idx, 1);
    }

    #[test]
    fn clamps_to_last_when_scroll_offset_oversized() {
        let idx = find_message_index_from_scroll_offset(false, 9999, &[0, 10, 20], 30, 10, 3);
        assert_eq!(idx, 0);
    }

    #[test]
    fn clamps_to_message_count_minus_one() {
        // If message_boundaries has more entries than message_count, we still
        // clamp the returned index.
        let idx = find_message_index_from_scroll_offset(true, 0, &[0, 10, 20, 30], 40, 10, 2);
        assert_eq!(idx, 1);
    }
}

/// Compute the rendered height of a single message (role line + content lines)
/// without building actual Line objects (for off-screen height computation).
///
/// `is_bookmarked`: included as a signature-level contract to mirror
/// `render_message`. The bookmark glyph is prepended to the role line as a
/// 2-column stable-width string (`theme.bookmark_glyph`, validated at theme
/// load to have `unicode-width` ∈ [2, 4]). Because the role label itself is
/// at most `"Assistant:"` (10 cells), the provenance tag adds 18 cells,
/// and origin/fork/bookmark/synthetic prefixes keep the worst case at most
/// 48 cells. At the enforced 60-column floor the role line remains one row.
fn hash_message_content(msg: &crate::domain::models::conversation::ChatMessage) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    std::mem::discriminant(&msg.role).hash(&mut hasher);
    msg.content.hash(&mut hasher);
    msg.content_blocks.hash(&mut hasher);
    msg.stop_reason.hash(&mut hasher);
    // Story 19.20a: both provenance axes and consumed retractions affect chrome.
    msg.authorship.hash(&mut hasher);
    msg.send_authorization.hash(&mut hasher);
    msg.retracted_at_ms.hash(&mut hasher);
    hasher.finish()
}

struct MessageHeightParams<'a> {
    content: &'a str,
    role: MessageRole,
    has_error: bool,
    is_cancelled: bool,
    auto_sent_marker: bool,
    peer_derived: bool,
    width: usize,
    theme: &'a Theme,
}

fn compute_message_height(params: MessageHeightParams<'_>) -> usize {
    let MessageHeightParams {
        content,
        role,
        has_error,
        is_cancelled,
        auto_sent_marker,
        peer_derived,
        width,
        theme,
    } = params;
    let content = if peer_derived {
        crate::domain::services::peer_text::sanitize_peer_text_block(content)
    } else {
        std::borrow::Cow::Borrowed(content)
    };
    let content_width = if peer_derived {
        width.saturating_sub(crate::domain::services::peer_text::PEER_CONTENT_GUTTER_WIDTH)
    } else {
        width
    };
    // 1 for role line (see docstring — role + bookmark glyph never wraps at
    // the enforced minimum width).
    let content_height = if peer_derived || has_error || content.is_empty() {
        let wrapped = wrap_text(&content, content_width);
        wrapped.len()
    } else if role == MessageRole::User {
        // Literal user text: the same helper paints it (D12), so height and
        // paint cannot diverge.
        user_message_lines(&content, content_width, theme).len()
    } else {
        // Use the markdown pipeline — same code path, theme and options as
        // render_message() — to guarantee the height invariant required by
        // virtual scrolling (AC6, AD-2113).
        markdown::compute_height(
            &content,
            content_width,
            theme,
            &stage_options(RenderOptions::completed(), false),
        )
    };
    // Cancelled messages append " [interrupted]" as a separate line.
    // compute_height() receives raw content without the suffix, so check if
    // the suffix would push the last rendered line over width. Since
    // render_message() appends it as its own Line, we always add 1.
    let interrupted_line = if is_cancelled { 1 } else { 0 };
    // Story 19.20a: automatic sends and consumed legacy retractions add one row.
    let marker_line = if auto_sent_marker { 1 } else { 0 };
    1 + marker_line + content_height + interrupted_line
}

/// Body rows of a user-role message (Story 21.12, D12): the machine-built
/// context prefix becomes one `[file] <path>` / `[command] <name>` meta line
/// per item, and the typed text follows exactly as typed (`Literal` mode).
/// Height and paint both call this, so they cannot diverge.
fn user_message_lines(content: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let (context, text) = split_context_prefix(content);
    let meta = theme.typography.meta.fg(theme.colors.fg_muted);
    let mut lines: Vec<Line<'static>> = context
        .iter()
        .map(|item| {
            let label = match item {
                ContextRef::File(path) => format!("[file] {path}"),
                ContextRef::Command(name) => format!("[command] {name}"),
            };
            Line::from(Span::styled(
                geom::ellipsize(&geom::expand_tabs(&label, 0), width, "…").into_owned(),
                meta,
            ))
        })
        .collect();
    lines.extend(markdown::render(text, width, theme, &markdown::RenderOptions::literal()).lines);
    lines
}

fn has_auto_sent_marker(msg: &crate::domain::models::ChatMessage) -> bool {
    msg.send_authorization == crate::domain::models::SendAuthorization::Automatic
        || msg.retracted_at_ms.is_some()
}

fn auto_sent_marker_line(
    msg: &crate::domain::models::ChatMessage,
    theme: &Theme,
) -> Option<Line<'static>> {
    if !has_auto_sent_marker(msg) {
        return None;
    }
    let automatic = msg.send_authorization == crate::domain::models::SendAuthorization::Automatic;
    let marker = match msg.retracted_at_ms {
        Some(retracted_at_ms) => {
            let timestamp =
                crate::domain::services::transparency::format_unix_millis(retracted_at_ms);
            let time = timestamp.get(11..16).unwrap_or("—");
            let prefix = if automatic { "[auto-sent]  " } else { "" };
            format!("┆ {prefix}[retracted {time}]  [✗] Retract (used)")
        }
        None => "┆ [auto-sent]  [✗] Retract".to_owned(),
    };
    Some(Line::from(Span::styled(
        marker,
        Style::default().fg(theme.colors.auto_sent_border),
    )))
}

fn has_message_metadata(
    msg: &crate::domain::models::ChatMessage,
    is_fork_point: bool,
    is_bookmarked: bool,
    show_terminal_origin_prefix: bool,
) -> bool {
    show_terminal_origin_prefix
        || msg.origin != crate::domain::models::ChannelKind::Terminal
        || is_fork_point
        || is_bookmarked
        || msg.synthetic
}

fn message_metadata_spans(
    msg: &crate::domain::models::ChatMessage,
    theme: &Theme,
    is_fork_point: bool,
    is_bookmarked: bool,
    show_terminal_origin_prefix: bool,
    role_color: Color,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if show_terminal_origin_prefix || msg.origin != crate::domain::models::ChannelKind::Terminal {
        spans.push(Span::styled(
            format!("{} ", msg.origin.as_prefix()),
            theme.typography.meta.fg(theme.colors.fg_muted),
        ));
    }
    if is_fork_point {
        spans.push(Span::styled(
            "🔀 ",
            Style::default().fg(role_color).add_modifier(Modifier::BOLD),
        ));
    }
    if is_bookmarked {
        spans.push(Span::styled(
            theme.bookmark_glyph.clone(),
            Style::default()
                .fg(theme.colors.bookmark_accent)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if msg.synthetic {
        spans.push(Span::styled(
            "⤷ ",
            Style::default()
                .fg(theme.colors.synthetic_marker)
                .add_modifier(Modifier::BOLD),
        ));
    }
    spans
}

fn turn_message_prefix_height(
    msg: &crate::domain::models::ChatMessage,
    is_fork_point: bool,
    is_bookmarked: bool,
    show_terminal_origin_prefix: bool,
) -> usize {
    usize::from(has_message_metadata(
        msg,
        is_fork_point,
        is_bookmarked,
        show_terminal_origin_prefix,
    )) + usize::from(msg.authorship == crate::domain::models::Authorship::AgentComposed)
        + usize::from(has_auto_sent_marker(msg))
}

fn highlight_content_lines(
    lines: &mut [Line<'_>],
    search: Option<(&str, Option<usize>)>,
    match_cursor: &mut usize,
    theme: &Theme,
) {
    if let Some((query, focused)) = search.filter(|(query, _)| !query.is_empty()) {
        for line in lines {
            *line = apply_search_highlights(
                std::mem::take(line),
                query,
                theme.search_highlight,
                theme.search_highlight_focused,
                focused,
                match_cursor,
            );
        }
    }
}

/// Render a single message into Line objects.
///
/// `is_fork_point`: if true, prepend a `🔀` fork marker to the role indicator.
/// Used for the last message in forked conversations (AC3, Story 4-3a).
///
/// `is_bookmarked`: if true, prepend the configured `theme.bookmark_glyph`
/// (default `"» "`) to the role indicator, colored with
/// `theme.colors.bookmark_accent`. Story 4-4 AC9. Stable-width glyph so the
/// height invariant is preserved — see Dev Notes § Bookmark Glyph Theming.
///
/// `search_query`: if `Some`, applies case-insensitive substring highlighting
/// to every match in every content line of the message (Story 4-4 AC2). The
/// highlight uses `theme.search_highlight` for most matches and
/// `theme.search_highlight_focused` for the one at position
/// `focused_match_ordinal_in_message` (0-indexed, scoped to THIS message only).
///
/// Pragmatic v1 note: line-level substring rebuild — for lines containing a
/// match, the non-matched regions lose their original bold/italic/color span
/// styling and fall back to plain text. Acceptable since search-highlight
/// operations are rare and the role line / most content remains untouched.
/// Markdown rendering artifacts (e.g., dropped asterisks from `*bold*`) can
/// cause the rendered match count to diverge from `find_matches` on raw
/// content — known v1 limitation, to be addressed in 4-6 cleanup.
#[allow(clippy::too_many_arguments)]
fn render_message<'a>(
    msg: &crate::domain::models::ChatMessage,
    width: usize,
    theme: &Theme,
    is_fork_point: bool,
    is_bookmarked: bool,
    search_query: Option<&str>,
    focused_match_ordinal_in_message: Option<usize>,
    show_terminal_origin_prefix: bool,
    sink: &mut LinkSink,
) -> Vec<Line<'a>> {
    let mut lines = Vec::new();
    let has_error = msg.content_blocks.contains(&ContentBlockType::Error);
    let is_agent_composed = msg.authorship == crate::domain::models::Authorship::AgentComposed;
    let is_peer_derived = msg.content_blocks.contains(&ContentBlockType::PeerText);
    let content = if is_peer_derived {
        crate::domain::services::peer_text::sanitize_peer_text_block(&msg.content)
    } else {
        std::borrow::Cow::Borrowed(msg.content.as_str())
    };
    let content_width = if is_peer_derived {
        width.saturating_sub(crate::domain::services::peer_text::PEER_CONTENT_GUTTER_WIDTH)
    } else {
        width
    };

    // Role indicator — may gain a fork marker, a bookmark marker, or both.
    // Fork marker (if any) comes first, then bookmark, then the role label.
    // Keeps order stable so visual tests can match on the prefix sequence.
    let role_text = match msg.role {
        MessageRole::User if msg.is_background_result() => "Background task result:",
        MessageRole::User => "You:",
        MessageRole::Assistant => "Assistant:",
        MessageRole::System => "System:",
    };
    let role_color = match msg.role {
        MessageRole::User => theme.colors.accent,
        MessageRole::Assistant => theme.colors.fg_secondary,
        MessageRole::System => theme.colors.fg_secondary,
    };
    let mut role_spans = message_metadata_spans(
        msg,
        theme,
        is_fork_point,
        is_bookmarked,
        show_terminal_origin_prefix,
        role_color,
    );
    role_spans.push(Span::styled(
        role_text.to_string(),
        Style::default().fg(role_color).add_modifier(Modifier::BOLD),
    ));
    if is_agent_composed {
        role_spans.push(Span::styled(
            "  [agent-composed]",
            theme.typography.meta.fg(theme.colors.fg_muted),
        ));
    }
    lines.push(Line::from(role_spans));
    if let Some(marker) = auto_sent_marker_line(msg, theme) {
        lines.push(marker);
    }

    // Peer content is sanitized and rendered as plain text so hostile markdown
    // cannot manufacture UI semantics; the reserved gutter is added later.
    let content_start = lines.len();
    if is_peer_derived {
        for text in wrap_text(&content, content_width) {
            lines.push(Line::from(Span::styled(
                text,
                Style::default().fg(theme.colors.fg_primary),
            )));
        }
    } else if has_error {
        let content_lines = wrap_text(&content, content_width);
        for text in content_lines {
            lines.push(Line::from(Span::styled(
                text,
                Style::default().fg(theme.colors.error),
            )));
        }
    } else if msg.content_blocks.contains(&ContentBlockType::PlanSummary) {
        // PlanSummary: thin top border + markdown content
        lines.push(Line::from(Span::styled(
            "┄".repeat(content_width),
            Style::default().fg(theme.colors.fg_muted),
        )));
        let rendered = markdown::render(
            &content,
            content_width,
            theme,
            &sink.options(RenderOptions::completed()),
        );
        let parsed_lines = sink.take(rendered, lines.len());
        lines.extend(parsed_lines);
    } else if msg.role == MessageRole::User {
        lines.extend(user_message_lines(&content, content_width, theme));
    } else {
        let rendered = markdown::render(
            &content,
            content_width,
            theme,
            &sink.options(RenderOptions::completed()),
        );
        let parsed_lines = sink.take(rendered, lines.len());
        lines.extend(parsed_lines);
    }
    let content_end = lines.len();

    // Append [interrupted] suffix for cancelled messages (styled with fg_muted)
    if msg.stop_reason == Some(StopReason::Cancelled) {
        lines.push(Line::from(Span::styled(
            " [interrupted]",
            Style::default().fg(theme.colors.fg_muted),
        )));
    }

    // Apply search highlights if a query is active (Story 4-4 AC2).
    //
    // Second-audit Fix 1: **skip the first line** (the role indicator like
    // "You:" / "Assistant:"). The role line is UI scaffolding, not message
    // content — `find_matches` never scans it, so highlighting it would:
    //   (a) visually highlight the role word if the user queries "assistant",
    //       which looks like a parse error rather than a match, AND
    //   (b) shift `match_cursor` by the number of role-line matches, causing
    //       the focused-match style to land on the wrong content match.
    //
    // Walk the lines in render order starting from index 1, rebuilding each
    // line that contains a match. The match cursor counts every highlight
    // applied across all content lines in this message so the focused-match
    // style lands on the right one.
    highlight_content_lines(
        &mut lines[content_start..content_end],
        search_query.map(|query| (query, focused_match_ordinal_in_message)),
        &mut 0,
        theme,
    );
    if is_peer_derived {
        for line in &mut lines[content_start..content_end] {
            line.spans.insert(
                0,
                Span::styled(
                    crate::domain::services::peer_text::PEER_CONTENT_GUTTER,
                    Style::default().fg(theme.colors.auto_sent_border),
                ),
            );
        }
    }

    if msg.retracted_at_ms.is_some() {
        for line in &mut lines {
            for span in &mut line.spans {
                span.style = span.style.add_modifier(Modifier::DIM);
            }
        }
    }

    lines
}

/// Rebuild `line` with case-insensitive substring highlighting applied to
/// every occurrence of `query`. Non-matched regions fall back to plain
/// unstyled text — see the v1 limitation note on `render_message`.
///
/// `match_cursor` is incremented once per match found; when it equals
/// `focused_idx` at the moment of a match, `focused_style` is applied instead
/// of `base_style`.
fn apply_search_highlights<'a>(
    line: Line<'a>,
    query: &str,
    base_style: Style,
    focused_style: Style,
    focused_idx: Option<usize>,
    match_cursor: &mut usize,
) -> Line<'a> {
    // Flatten the line spans into a single plain string for search.
    let plain: String = line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect::<Vec<&str>>()
        .concat();

    if plain.is_empty() {
        return line;
    }

    // Build a lowercased mirror with a char-boundary map back to plain bytes,
    // mirroring the approach used by `domain::services::search`.
    let mut lower = String::with_capacity(plain.len());
    let mut boundary_map: Vec<(usize, usize)> = Vec::new();
    for (orig_byte_idx, ch) in plain.char_indices() {
        boundary_map.push((lower.len(), orig_byte_idx));
        for lc in ch.to_lowercase() {
            lower.push(lc);
        }
    }
    boundary_map.push((lower.len(), plain.len()));

    let query_lower: String = query.chars().flat_map(|c| c.to_lowercase()).collect();
    if query_lower.is_empty() || query_lower.len() > lower.len() {
        return line;
    }

    // Collect (orig_start, orig_end) pairs for every match in this line.
    let mut match_ranges: Vec<(usize, usize)> = Vec::new();
    for (mstart_lower, _) in lower.match_indices(query_lower.as_str()) {
        let mend_lower = mstart_lower + query_lower.len();
        let orig_start = boundary_map
            .iter()
            .find(|(l, _)| *l == mstart_lower)
            .map(|(_, o)| *o);
        let orig_end = boundary_map
            .iter()
            .find(|(l, _)| *l == mend_lower)
            .map(|(_, o)| *o);
        if let (Some(s), Some(e)) = (orig_start, orig_end) {
            match_ranges.push((s, e));
        }
    }

    if match_ranges.is_empty() {
        return line;
    }

    // Rebuild the line as a sequence of unstyled (non-match) and styled
    // (match) spans. Non-matched regions lose their original span styling —
    // v1 limitation documented on `render_message`.
    //
    // Painted ranges are the source match ranges expanded outward to whole
    // grapheme clusters (a query `👨` inside a ZWJ family, or `e` before a
    // combining accent, paints the whole glyph). Match counting and the
    // focused ordinal still follow the logical source matches; matches whose
    // expanded ranges overlap share one painted range, styled as focused if
    // any of them is focused, so no suffix is painted twice or dropped.
    let mut painted: Vec<(usize, usize, bool)> = Vec::with_capacity(match_ranges.len());
    for (ms, me) in &match_ranges {
        let is_focused = focused_idx == Some(*match_cursor);
        *match_cursor += 1;
        let (ps, pe) = geom::expand_to_graphemes(&plain, *ms, *me);
        match painted.last_mut() {
            Some(last) if ps < last.1 => {
                last.1 = last.1.max(pe);
                last.2 |= is_focused;
            }
            _ => painted.push((ps, pe, is_focused)),
        }
    }
    let mut new_spans: Vec<Span<'a>> = Vec::new();
    let mut cursor = 0usize;
    for (ps, pe, is_focused) in &painted {
        if *ps > cursor {
            new_spans.push(Span::raw(plain[cursor..*ps].to_string()));
        }
        let style = if *is_focused {
            focused_style
        } else {
            base_style
        };
        new_spans.push(Span::styled(plain[*ps..*pe].to_string(), style));
        cursor = *pe;
    }
    if cursor < plain.len() {
        new_spans.push(Span::raw(plain[cursor..].to_string()));
    }

    Line::from(new_spans)
}

// ---------------------------------------------------------------------------
// Parts-aware render helpers (Story 16.4)
// ---------------------------------------------------------------------------

/// Effective collapse flag for a turn, combining S16.3's `is_collapsed`
/// overrides with S16.4's content-aware default predicate.
///
/// Order of evaluation:
/// 1. Running turn → always expanded
/// 2. Error invocation → always expanded
/// 3. User-explicit toggle in `view_state.collapsed` → honors it
/// 4. Otherwise → content-aware `default_collapse_predicate`
///
/// Signature: 2 args (`turn`, `view_state`) per P1-3.
pub fn effective_is_collapsed(turn: &Turn, view_state: &ViewState) -> bool {
    // S16.3 overrides
    if turn.stop_reason.is_none() {
        return false;
    }
    if turn.parts.iter().any(|p| {
        matches!(
            p,
            TurnPart::ToolInvocation {
                status: InvocationStatus::Error,
                ..
            }
        )
    }) {
        return false;
    }
    // User-explicit toggle wins
    if let Some(&v) = view_state.collapsed.get(&turn.id) {
        return v;
    }
    // Content-aware predicate
    default_collapse_predicate(turn)
}

/// Content-aware default collapse predicate (S16.3 Q10 carry-forward).
///
/// Rules:
/// - 0–2 tools → always expanded (context, not flood)
/// - ≥3 tools AND tool_lines > prose_lines → collapse (wall of tools)
/// - Otherwise → expanded (prose-dominant)
///
/// `tool_lines` pairs each invocation with its result before measuring
/// height (P0-4 fix — without this every invocation = 1 collapsed line).
/// Preserve the historical full-body estimate, independently of compact
/// Stage rendering, so deleting inline expansion does not change turn folds.
///
/// Signature: 1 arg (`turn`) per P1-3 — frame-stable, reads only immutable
/// turn.parts.
fn default_collapse_predicate(turn: &Turn) -> bool {
    let n = turn
        .parts
        .iter()
        .filter(|p| matches!(p, TurnPart::ToolInvocation { .. }))
        .count();
    if n < 3 {
        return false;
    }
    let prose_lines: usize = turn
        .parts
        .iter()
        .filter_map(|p| match p {
            TurnPart::Prose { text, .. } | TurnPart::Reasoning { text, .. } => {
                Some(text.matches('\n').count())
            }
            _ => None,
        })
        .sum();
    // Pair invocation+result before measuring
    let mut results: std::collections::HashMap<PartId, &TurnPart> =
        std::collections::HashMap::new();
    for part in &turn.parts {
        if let TurnPart::ToolResult { refs, .. } = part {
            results.insert(*refs, part);
        }
    }
    let tool_lines: usize = turn
        .parts
        .iter()
        .filter_map(|p| {
            if let TurnPart::ToolInvocation {
                id,
                tool,
                args,
                status,
                ..
            } = p
            {
                let result = results.get(id).copied().filter(|_| {
                    matches!(status, InvocationStatus::Success | InvocationStatus::Error)
                });
                Some(match result {
                    Some(TurnPart::ToolResult { output, .. }) if output.is_error => {
                        1 + output.content.lines().count().max(1)
                    }
                    Some(TurnPart::ToolResult { output, .. }) => {
                        3 + crate::adapters::tui::tool_inspector::source::diff_body(
                            tool,
                            args,
                            &output.diff,
                        )
                        .map_or_else(|| output.content.lines().count(), |body| body.row_count())
                    }
                    _ => 1,
                })
            } else {
                None
            }
        })
        .sum();
    tool_lines > prose_lines
}

/// Adapt a `TurnPart` into a legacy `ToolCallInfo` for reuse of
/// `tool_block_height` and `render_tool_block_lines`.
///
/// Field mapping follows the conversation message-mirror convention.
/// Uses `tool_call_id_for` (P1-1) so the id format cannot drift.
fn adapter_shim(turn: &Turn, invocation: &TurnPart, result: Option<&TurnPart>) -> ToolCallInfo {
    let (tool, args, status_chip, started_at_ms, ended_at_ms, tool_result, _pid) = match invocation
    {
        TurnPart::ToolInvocation {
            id,
            tool,
            args,
            status,
            started_at,
            ended_at,
        } => {
            let (chip, result_info) = match status {
                InvocationStatus::Running => (Some("● Executing".to_string()), None),
                InvocationStatus::Success => (
                    Some("✓ Success".to_string()),
                    result.map(|rp| {
                        if let TurnPart::ToolResult { output, .. } = rp {
                            ToolResultInfo {
                                content: output.content.clone(),
                                is_error: output.is_error,
                                diff: output.diff.clone(),
                                images: Vec::new(),
                            }
                        } else {
                            ToolResultInfo {
                                content: String::new(),
                                is_error: false,
                                diff: crate::domain::models::WriteDiffState::NotAWrite,
                                images: Vec::new(),
                            }
                        }
                    }),
                ),
                InvocationStatus::Error => {
                    let ri = result.map(|rp| {
                        if let TurnPart::ToolResult { output, .. } = rp {
                            ToolResultInfo {
                                content: output.content.clone(),
                                is_error: output.is_error,
                                diff: output.diff.clone(),
                                images: Vec::new(),
                            }
                        } else {
                            ToolResultInfo {
                                content: String::new(),
                                is_error: true,
                                diff: crate::domain::models::WriteDiffState::NotAWrite,
                                images: Vec::new(),
                            }
                        }
                    });
                    (Some("✗ Error".to_string()), ri)
                }
                InvocationStatus::Cancelled => (Some("⊘ Cancelled".to_string()), None),
                InvocationStatus::Pending => (None, None),
            };
            (
                tool.clone(),
                args.clone(),
                chip,
                *started_at as u64,
                ended_at.map(|v| v as u64),
                result_info,
                *id,
            )
        }
        _ => (
            String::new(),
            serde_json::Value::Null,
            None,
            0u64,
            None,
            None,
            PartId(0),
        ),
    };
    ToolCallInfo {
        id: tool_call_id_for(&turn.id, _pid),
        name: tool,
        input: args,
        result: tool_result,
        started_at_ms: if started_at_ms == 0 {
            None
        } else {
            Some(started_at_ms)
        },
        completed_at_ms: ended_at_ms,
        status: status_chip,
        provider_id: None,
    }
}

/// Compute the spacing between two consecutive parts within a turn.
///
/// Returns 0 or 1 blank lines per AC3 decision table:
/// - prose/reasoning → tool: 0 (tighter — tool reads as consequence)
/// - tool → prose/reasoning: 1 (standard paragraph spacing)
/// - tool → tool: 0 (flush — tool group)
/// - prose/reasoning → prose/reasoning: 1 (adjacent prose, rare)
// Height is clock-independent — see AC6.
pub(super) fn expanded_turn_height(turn: &Turn, theme: &Theme, width: usize) -> CachedTurnLayout {
    expanded_turn_height_capped(
        turn,
        theme,
        width,
        None,
        crate::domain::models::ReasoningDisplay::default(),
        false,
    )
}

/// Whether an assistant turn paints any row of its own (Story 21.9 D11): a
/// turn of only replay/result parts, or none, has height 0 and no gutter rail.
/// The single predicate of the height pass and the paint.
fn turn_has_rows(turn: &Turn, live_reasoning: bool) -> bool {
    live_reasoning
        || turn.parts.iter().any(|part| match part {
            TurnPart::Prose { .. } | TurnPart::ToolInvocation { .. } => true,
            TurnPart::Reasoning {
                text,
                duration_ms,
                tokens,
                ..
            } => reasoning::visible(text, *duration_ms, *tokens),
            TurnPart::ToolResult { .. } | TurnPart::ProviderReplay { .. } => false,
        })
}

/// `expanded_turn_height` with the Stage's fenced-code cap (Story 21.13 D5):
/// only committed Prose parts are capped; reasoning is not. `reasoning` is the
/// Stage's reasoning display and `live_reasoning` says whether the open turn
/// paints its streaming `◇ Thinking…` row (Story 21.9 D5, D6).
pub(super) fn expanded_turn_height_capped(
    turn: &Turn,
    theme: &Theme,
    width: usize,
    code_cap: Option<u16>,
    reasoning: crate::domain::models::ReasoningDisplay,
    live_reasoning: bool,
) -> CachedTurnLayout {
    let content_width = width.saturating_sub(2);
    if content_width == 0 {
        return CachedTurnLayout {
            height: 0,
            block_offsets: vec![],
            tool_block_offsets: vec![],
            md_block_offsets: vec![],
            reasoning_offsets: vec![],
        };
    }

    // Pre-scan: pair each ToolInvocation with its ToolResult
    let mut result_map: std::collections::HashMap<PartId, &TurnPart> =
        std::collections::HashMap::new();
    for part in &turn.parts {
        if let TurnPart::ToolResult { refs, .. } = part {
            result_map.insert(*refs, part);
        }
    }

    let mut height: usize = 0;
    let mut block_offsets: Vec<usize> = Vec::new();
    let mut tool_block_offsets: Vec<(usize, String)> = Vec::new();
    let mut md_block_offsets: Vec<(usize, String)> = Vec::new();
    let mut reasoning_offsets: Vec<(usize, String)> = Vec::new();
    let mut prev: Option<&TurnPart> = None;
    let mut running_count: usize = 0;

    for part in &turn.parts {
        // Operator-private replay state has no rows and no spacing.
        if let TurnPart::ProviderReplay { .. } = part {
            continue;
        }
        // Inter-part spacing
        let blanks = inter_part_blank_lines(prev, part);
        height += blanks;

        match part {
            TurnPart::Prose { id, text } => {
                block_offsets.push(height);
                let rendered = crate::adapters::tui::markdown::render(
                    text,
                    content_width,
                    theme,
                    &stage_options(RenderOptions::completed(), false).with_code_cap(code_cap),
                );
                md_block_offsets.extend(rendered.blocks.iter().map(|span| {
                    (
                        height + span.rows.start,
                        block_item_id_for(&turn.id, *id, span.ordinal),
                    )
                }));
                height += rendered.lines.len();
            }
            TurnPart::Reasoning {
                id,
                text,
                duration_ms,
                tokens,
            } => {
                block_offsets.push(height);
                let rows =
                    reasoning::height(reasoning, text, *duration_ms, *tokens, content_width, theme);
                if rows > 0 {
                    reasoning_offsets.push((height, reasoning_item_id_for(&turn.id, *id)));
                }
                height += rows;
            }
            TurnPart::ToolInvocation { id, status, .. } => {
                block_offsets.push(height);
                let tc = adapter_shim(turn, part, result_map.get(id).copied());
                // Story 19.9 A3: the id travels with the START offset so
                // keyboard focus can name THIS block, not the first one.
                tool_block_offsets.push((height, tc.id.clone()));
                height += tool_block::tool_block_height(&tc);
                if *status == InvocationStatus::Running {
                    running_count += 1;
                }
            }
            TurnPart::ToolResult { .. } => {
                // Skip — rendered as part of ToolInvocation
            }
            TurnPart::ProviderReplay { .. } => {}
        }
        prev = Some(part);
    }

    // Per-Running rail addend, the live thinking row, and the trailing rail
    // line (only for a turn that paints rows, Story 21.9 D11).
    // The live row is spaced like the committed reasoning part it becomes (P5).
    height += running_count
        + usize::from(live_reasoning)
        + usize::from(live_reasoning && prev.is_some())
        + usize::from(turn_has_rows(turn, live_reasoning));

    CachedTurnLayout {
        height,
        block_offsets,
        tool_block_offsets,
        md_block_offsets,
        reasoning_offsets,
    }
}

// Height is clock-independent — see AC6.
pub(super) fn collapsed_turn_height(
    _turn: &Turn,
    _view_state: &ViewState,
    _theme: &Theme,
    _width: usize,
) -> CachedTurnLayout {
    CachedTurnLayout {
        height: 1,
        block_offsets: vec![],
        tool_block_offsets: vec![],
        md_block_offsets: vec![],
        reasoning_offsets: vec![],
    }
}

/// Paired-call helper: toggle fold for a turn AND invalidate its cache entry.
/// Task 8 — ensures cache stays coherent with view_state.collapsed mutations.
pub fn toggle_turn_fold(
    view_state: &mut ViewState,
    tab_render_state: &mut TabRenderState,
    turn_id: &TurnId,
) {
    view_state.toggle_fold(turn_id);
    tab_render_state.height_cache.invalidate_turn(turn_id);
}

/// Story 16.6: paired-call helper — set a turn's collapse state AND invalidate
/// its cache entry. Used by `zc` / `zo` (ForceCollapse / ForceExpand).
pub fn set_turn_collapsed(
    view_state: &mut ViewState,
    tab_render_state: &mut TabRenderState,
    turn_id: &TurnId,
    collapsed: bool,
) {
    view_state.collapsed.insert(turn_id.clone(), collapsed);
    tab_render_state.height_cache.invalidate_turn(turn_id);
}

/// Story 16.6: paired-call helper — collapse all turns AND invalidate all cache entries.
/// Used by `zM`.
pub fn collapse_all_turns(
    view_state: &mut ViewState,
    tab_render_state: &mut TabRenderState,
    turns: &[Turn],
) {
    view_state.collapse_all(turns);
    tab_render_state.height_cache.invalidate_all();
}

/// Story 16.6: paired-call helper — expand all turns AND invalidate all cache entries.
/// Used by `zR`.
pub fn expand_all_turns(
    view_state: &mut ViewState,
    tab_render_state: &mut TabRenderState,
    turns: &[Turn],
) {
    view_state.expand_all(turns);
    tab_render_state.height_cache.invalidate_all();
}

/// Paired-call helper: set summary tier AND invalidate all cache entries.
/// Task 9 — summary tier affects every collapsed turn height.
pub fn set_summary_tier(
    view_state: &mut ViewState,
    tab_render_state: &mut TabRenderState,
    tier: SummaryTier,
) {
    view_state.summary_tier = tier;
    tab_render_state.height_cache.invalidate_all();
}

/// Story 16.6, Task 0 — Build LayoutMetrics from conversation turns using the
/// HeightCache. Walks `conversation.turns`, calls `expanded_turn_height` /
/// `collapsed_turn_height` (populating the height cache as a side effect),
/// and produces `turn_top_offsets`, `total_content_height`, and `focused_turn_top`.
///
/// This is the first production consumer of `view_state::reconcile()` — the
/// event-loop dispatcher calls this builder before and after fold mutations
/// to create the `LayoutMetrics` that `reconcile()` consumes.
pub fn build_layout_metrics(
    conversation: &Conversation,
    view_state: &ViewState,
    tab_render_state: &mut TabRenderState,
    theme: &Theme,
    width: u16,
    viewport_height: usize,
    clock: &dyn Clock,
    bookmarks: &[usize],
) -> LayoutMetrics {
    let bookmarks = live_bookmarks(conversation, bookmarks);
    let _ = clock; // reserved for spinner-frame stability in running-turn heights (S16.5 W4)
    let width_usize = width as usize;
    let spacing = theme.spacing.normal as usize;
    let mut turn_top_offsets: Vec<(TurnId, usize)> = Vec::new();
    let mut cumulative_offset: usize = 0;
    let mut first_turn = true;
    let messages: HashMap<_, _> = conversation
        .messages
        .iter()
        .enumerate()
        .map(|(index, message)| (message.id.as_str(), (index, message)))
        .collect();

    for turn in &conversation.turns {
        if !first_turn {
            cumulative_offset += spacing;
        }
        first_turn = false;
        turn_top_offsets.push((turn.id.clone(), cumulative_offset));

        let collapsed = effective_is_collapsed(turn, view_state);

        let layout = if collapsed {
            // Try cache first
            let key = crate::adapters::tui::state::HeightKey {
                turn_id: turn.id.clone(),
                expansion: false, // collapsed
                summary_tier: view_state.summary_tier,
                terminal_width: width,
            };
            if let Some(cached) = tab_render_state.height_cache.get(&key) {
                cached.clone()
            } else {
                let fresh = collapsed_turn_height(turn, view_state, theme, width_usize);
                tab_render_state.height_cache.set(key, fresh.clone());
                fresh
            }
        } else {
            let key = crate::adapters::tui::state::HeightKey {
                turn_id: turn.id.clone(),
                expansion: true, // expanded
                summary_tier: view_state.summary_tier,
                terminal_width: width,
            };
            if let Some(cached) = tab_render_state.height_cache.get(&key) {
                cached.clone()
            } else {
                let fresh = expanded_turn_height_capped(
                    turn,
                    theme,
                    width_usize,
                    tab_render_state.code_cap,
                    tab_render_state.reasoning,
                    false,
                );
                tab_render_state.height_cache.set(key, fresh.clone());
                fresh
            }
        };

        cumulative_offset += layout.height;
        if let Some(&(index, message)) = messages.get(turn.id.0.as_str()) {
            let is_fork_point =
                conversation.fork_source.is_some() && index + 1 == conversation.messages.len();
            cumulative_offset +=
                turn_message_prefix_height(
                    message,
                    is_fork_point,
                    bookmarks.binary_search(&index).is_ok(),
                    false,
                ) + usize::from(message.stop_reason == Some(StopReason::Cancelled));
        }
    }

    let focused_turn_top = view_state.focused_turn.as_ref().and_then(|ft| {
        turn_top_offsets
            .iter()
            .find(|(tid, _)| *tid == *ft)
            .map(|(_, off)| *off)
    });

    LayoutMetrics {
        viewport_height,
        total_content_height: cumulative_offset,
        turn_top_offsets,
        focused_turn_top,
    }
}

fn inter_part_blank_lines(prev: Option<&TurnPart>, next: &TurnPart) -> usize {
    match (prev, next) {
        (None, _) => 0,
        // Never rendered, so never spaced.
        (Some(TurnPart::ProviderReplay { .. }), _) | (_, TurnPart::ProviderReplay { .. }) => 0,
        (
            Some(TurnPart::Prose { .. } | TurnPart::Reasoning { .. }),
            TurnPart::ToolInvocation { .. } | TurnPart::ToolResult { .. },
        ) => 0,
        (
            Some(TurnPart::ToolInvocation { .. } | TurnPart::ToolResult { .. }),
            TurnPart::Prose { .. } | TurnPart::Reasoning { .. },
        ) => 1,
        (
            Some(TurnPart::ToolInvocation { .. } | TurnPart::ToolResult { .. }),
            TurnPart::ToolInvocation { .. } | TurnPart::ToolResult { .. },
        ) => 0,
        (
            Some(TurnPart::Prose { .. } | TurnPart::Reasoning { .. }),
            TurnPart::Prose { .. } | TurnPart::Reasoning { .. },
        ) => 1,
    }
}

/// Cells of the gutter prefix (`│ `) that `gutter_lines` adds to every line.
const GUTTER_CELLS: usize = 2;

/// Wrap every line in a content vec with the gutter prefix (`│ `) styled accent.
fn gutter_lines<'a>(content_lines: Vec<Line<'a>>, theme: &Theme) -> Vec<Line<'a>> {
    let gutter_style = Style::default().fg(theme.colors.accent);
    content_lines
        .into_iter()
        .map(|line| {
            let mut spans = vec![Span::styled("│ ", gutter_style)];
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}

/// Extract the first sentence of a turn's first `Prose` part.
///
/// Sentence boundary is first `.`, `!`, or `?` followed by space or end-of-string.
/// Returns empty string if no Prose part exists.
fn first_prose_sentence(turn: &Turn) -> String {
    let text = turn
        .parts
        .iter()
        .find_map(|p| {
            if let TurnPart::Prose { text, .. } = p {
                Some(text.as_str())
            } else {
                None
            }
        })
        .unwrap_or("");
    if text.is_empty() {
        return String::new();
    }
    // Find first sentence boundary: `.`, `!`, or `?` followed by space or end
    for (i, c) in text.char_indices() {
        if matches!(c, '.' | '!' | '?') {
            let next_idx = i + c.len_utf8();
            if next_idx >= text.len() || text.as_bytes()[next_idx] == b' ' {
                return text[..=i].to_string();
            }
        }
    }
    text.to_string()
}

/// Truncate text to `max_width` display cells, appending `…` (U+2026) if truncated.
///
/// The marker is inside the budget and the kept prefix ends on a whole
/// grapheme cluster, so a ZWJ family or combining sequence is never cut.
fn truncate_with_ellipsis(text: &str, max_width: usize) -> String {
    if geom::cells(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        // Marker alone fits a one-cell budget.
        return "…".to_string();
    }
    geom::ellipsize(text, max_width, "…").into_owned()
}

/// Render an assistant turn in expanded form: interleaved parts, gutter wrap,
/// per-invocation rail for running tools.
fn render_expanded_turn<'a>(
    turn: &Turn,
    theme: &'a Theme,
    width: usize,
    clock: &dyn Clock,
    liveness: Option<&crate::domain::models::LivenessSnapshot>,
    withheld_tool_inputs: Option<&HashMap<String, ToolInputWithheld>>,
    search: Option<(&str, Option<usize>)>,
    sink: &mut LinkSink,
    reasoning: crate::domain::models::ReasoningDisplay,
    live_line: Option<Line<'static>>,
    workspace_root: Option<&std::path::Path>,
) -> Vec<Line<'a>> {
    let content_width = width.saturating_sub(2); // gutter + space
    if content_width == 0 {
        return vec![];
    }

    // Pre-scan: pair each ToolInvocation with its ToolResult
    let mut result_map: std::collections::HashMap<PartId, &TurnPart> =
        std::collections::HashMap::new();
    for part in &turn.parts {
        if let TurnPart::ToolResult { refs, .. } = part {
            result_map.insert(*refs, part);
        }
    }

    let first_run = sink.runs.len();
    let mut lines: Vec<Line<'a>> = Vec::new();
    let mut prev: Option<&TurnPart> = None;
    let mut match_cursor = 0;

    for part in &turn.parts {
        // Operator-private replay state is never rendered (Story 20.1d1b).
        if let TurnPart::ProviderReplay { .. } = part {
            continue;
        }
        // Inter-part spacing
        let blanks = inter_part_blank_lines(prev, part);
        for _ in 0..blanks {
            lines.push(Line::from(""));
        }
        let content_start = lines.len();

        match part {
            TurnPart::Prose { text, .. } => {
                let rendered = crate::adapters::tui::markdown::render(
                    text,
                    content_width,
                    theme,
                    &sink.prose_options(RenderOptions::completed()),
                );
                let prose_lines = sink.take(rendered, lines.len());
                lines.extend(prose_lines);
            }
            TurnPart::Reasoning {
                text,
                duration_ms,
                tokens,
                ..
            } => {
                let rows = reasoning::lines(
                    reasoning,
                    text,
                    *duration_ms,
                    *tokens,
                    content_width,
                    theme,
                    sink,
                    lines.len(),
                );
                let body_start = lines.len() + 1;
                lines.extend(rows);
                // Search ordinals follow the message content, where thinking
                // now precedes the answer (review P3): an expanded body is
                // highlighted, a folded one only counted.
                if let Some((query, _)) = search.filter(|(query, _)| !query.is_empty()) {
                    match reasoning {
                        crate::domain::models::ReasoningDisplay::Expanded => {
                            if body_start <= lines.len() {
                                highlight_content_lines(
                                    &mut lines[body_start..],
                                    search,
                                    &mut match_cursor,
                                    theme,
                                );
                            }
                        }
                        crate::domain::models::ReasoningDisplay::Folded => {
                            match_cursor += reasoning::match_count(text, query);
                        }
                    }
                }
            }
            TurnPart::ToolInvocation {
                id, tool, status, ..
            } => {
                let result = result_map.get(id).copied();
                let tc = adapter_shim(turn, part, result);
                let tb_lines = tool_block::render_tool_block_lines_attached(
                    &tc,
                    theme,
                    content_width as u16,
                    clock,
                    withheld_tool_inputs.and_then(|inputs| inputs.get(&tc.id)),
                    workspace_root,
                );
                lines.extend(tb_lines);
                // Per-invocation live rail for running tools only
                if *status == InvocationStatus::Running {
                    let spinner = current_braille_frame(clock);
                    let progress_suffix = liveness
                        .and_then(|l| l.progress)
                        .filter(|_| {
                            liveness
                                .as_ref()
                                .and_then(|l| l.active_tool_name.as_deref())
                                == Some(tool.as_str())
                        })
                        .map(|(k, n)| format!(" ({}/{})", k, n))
                        .unwrap_or_default();
                    let rail_spans = vec![
                        Span::styled(
                            spinner.to_string(),
                            Style::default().fg(theme.colors.tool_status_executing),
                        ),
                        Span::styled(
                            format!(" {}{}", tool, progress_suffix),
                            Style::default().fg(theme.colors.fg_secondary),
                        ),
                    ];
                    lines.push(Line::from(rail_spans));
                    // Story 16.9: render stdout tail lines below the live rail
                    if let Some(tail) = liveness.and_then(|l| l.tail.as_deref()).filter(|_| {
                        liveness
                            .as_ref()
                            .and_then(|l| l.active_tool_name.as_deref())
                            == Some(tool.as_str())
                    }) {
                        // Cap at 4 lines (render-side double-defense; the
                        // producer ring is also capped at tail_lines).
                        // TODO(S16.10-cleanup): plumb ToolProgressConfig::tail_lines through
                        // the render path if user-tunable cap becomes a feature request.
                        let tail_width = content_width.saturating_sub(4); // gutter + 2-space indent + 1-char safety
                        for tail_line in tail.split('\n').take(4) {
                            let truncated = truncate_with_ellipsis(tail_line, tail_width);
                            lines.push(Line::from(vec![Span::styled(
                                format!("  {}", truncated),
                                Style::default().fg(theme.colors.fg_secondary),
                            )]));
                        }
                    }
                }
            }
            TurnPart::ToolResult { .. } => {
                // Already rendered as part of the matching ToolInvocation's
                // expanded view — tool_block reads tc.result to decide shape.
            }
            TurnPart::ProviderReplay { .. } => {}
        }
        if matches!(part, TurnPart::Prose { .. }) {
            highlight_content_lines(
                &mut lines[content_start..],
                search,
                &mut match_cursor,
                theme,
            );
        }

        prev = Some(part);
    }

    let has_live = live_line.is_some();
    if has_live && prev.is_some() {
        lines.push(Line::from(""));
    }
    lines.extend(live_line);
    // Wrap in gutter and add the trailing half-line gap; a turn that paints no
    // rows paints no rail either (Story 21.9 D11, DF-297).
    for run in &mut sink.runs[first_run..] {
        run.start_cell += GUTTER_CELLS;
    }
    let mut result = gutter_lines(lines, theme);
    if turn_has_rows(turn, has_live) {
        result.push(Line::from(Span::styled(
            "│",
            Style::default().fg(theme.colors.accent),
        )));
    }
    result
}

/// Render a collapsed turn as a single gutter-wrapped summary line.
fn render_collapsed_turn<'a>(
    turn: &Turn,
    view_state: &ViewState,
    theme: &'a Theme,
    width: usize,
    clock: &dyn Clock,
    search: Option<(&str, Option<usize>)>,
) -> Vec<Line<'a>> {
    let sentence = first_prose_sentence(turn);
    let has_error = turn.parts.iter().any(|p| {
        matches!(
            p,
            TurnPart::ToolInvocation {
                status: InvocationStatus::Error,
                ..
            }
        )
    });

    // Compute elapsed from now to first invocation's started_at
    let elapsed_ms: Option<i64> = if turn.stop_reason.is_some() {
        let first_start = turn.parts.iter().find_map(|p| {
            if let TurnPart::ToolInvocation { started_at, .. } = p {
                if *started_at != 0 {
                    Some(*started_at)
                } else {
                    None
                }
            } else {
                None
            }
        });
        first_start.map(|start| clock.wall_now_ms().saturating_sub(start))
    } else {
        None
    };

    let label = compute_summary_label(turn, elapsed_ms);
    let tier_text = match view_state.summary_tier {
        SummaryTier::Tier1 => &label.tier1,
        SummaryTier::Tier2 => &label.tier2,
    };

    // Build the collapsed line
    use unicode_width::UnicodeWidthStr;
    let collapse_glyph = "▸ ";
    let separator = " · ";
    let success_glyph = "✓";
    let gutter_width = 2; // "│ "
    let separator_width = separator.width(); // " · "
    let _success_glyph_width = success_glyph.width(); // "✓"
    let collapse_glyph_width = collapse_glyph.width(); // "▸ "

    let (glyph, glyph_style) = if has_error {
        let failed_name = turn
            .parts
            .iter()
            .find_map(|p| {
                if let TurnPart::ToolInvocation {
                    tool,
                    status: InvocationStatus::Error,
                    ..
                } = p
                {
                    Some(tool.as_str())
                } else {
                    None
                }
            })
            .unwrap_or("unknown");
        (format!("✗ {}", failed_name), theme.colors.tool_status_error)
    } else {
        (success_glyph.to_string(), theme.colors.tool_status_success)
    };

    let tier_label_width = tier_text.width(); // visual width, not byte length
    let glyph_width = glyph.width();
    let fixed_width = collapse_glyph_width + separator_width + tier_label_width + glyph_width;

    let collapse_style = Style::default().fg(theme.colors.tool_border_collapsed);
    let muted = Style::default().fg(theme.colors.fg_muted);
    let text_style = Style::default().fg(theme.colors.fg_primary);

    // The line also carries the space before the status glyph and the literal
    // `…` that follows the prose; both are part of the budget (Story 21.11).
    let budget = width.saturating_sub(gutter_width + fixed_width + 2);
    if budget == 0 {
        // Fallback: omit prose, show minimal summary
        let line = Line::from(vec![
            Span::styled(collapse_glyph, collapse_style),
            Span::styled(format!("{}{}", separator, tier_text), muted),
            Span::styled(format!(" {}", glyph), glyph_style),
        ]);
        return gutter_lines(vec![line], theme);
    }

    let truncated = if !sentence.is_empty() {
        truncate_with_ellipsis(&sentence, budget)
    } else {
        String::new()
    };

    let line = if truncated.is_empty() {
        Line::from(vec![
            Span::styled(collapse_glyph, collapse_style),
            Span::styled(format!("{}{}", separator, tier_text), muted),
            Span::styled(format!(" {}", glyph), glyph_style),
        ])
    } else {
        let mut prose = [Line::from(Span::styled(
            format!("{}…", truncated),
            text_style,
        ))];
        highlight_content_lines(&mut prose, search, &mut 0, theme);
        let mut spans = vec![Span::styled(collapse_glyph, collapse_style)];
        spans.append(&mut prose[0].spans);
        spans.push(Span::styled(format!("{}{}", separator, tier_text), muted));
        spans.push(Span::styled(format!(" {}", glyph), glyph_style));
        Line::from(spans)
    };

    gutter_lines(vec![line], theme)
}

// ---------------------------------------------------------------------------
// Public render API
// ---------------------------------------------------------------------------

/// Render the chat pane with virtual scrolling (viewport culling).
///
/// Returns `RenderResult` with total content height and boundary data.
///
/// Test-only wrapper. Production renders go through `render_with_search`.
/// Delete in S16.10-cleanup alongside the messages mirror.
#[allow(clippy::too_many_arguments, dead_code)]
pub fn render(
    frame: &mut Frame,
    area: Rect,
    conversation: &Conversation,
    streaming: &StreamingState,
    scroll_offset: usize,
    auto_scroll: bool,
    theme: &Theme,
    tab_render_state: &mut TabRenderState,
    feedback_blocks: &BTreeMap<String, FeedbackBlock>,
) -> RenderResult {
    render_with_search(
        frame,
        area,
        conversation,
        None,
        streaming,
        &ViewState::default(),
        &crate::domain::clock::SystemClock::default(),
        scroll_offset,
        auto_scroll,
        theme,
        tab_render_state,
        feedback_blocks,
        None,
        None,
        &[],
        &[],
        None,
        None, // liveness
        None, // open_prose
        ToolFocus::default(),
    )
}

/// Attach-mode render wrapper: preserves the local TUI render contract while
/// showing every persisted channel origin, including `[terminal]`, in the
/// socket-sourced unified scrollback (Story 12.2c AC2).
/// Withheld input is keyed by tool call id and replaces each input summary.
/// An empty map preserves trusted-local rendering.
#[allow(clippy::too_many_arguments)]
pub fn render_attached(
    frame: &mut Frame,
    area: Rect,
    conversation: &Conversation,
    streaming: &StreamingState,
    view_state: &ViewState,
    theme: &Theme,
    tab_render_state: &mut TabRenderState,
    feedback_blocks: &BTreeMap<String, FeedbackBlock>,
    withheld_tool_inputs: &HashMap<String, ToolInputWithheld>,
) -> RenderResult {
    render_with_search_impl(
        frame,
        area,
        conversation,
        None,
        streaming,
        view_state,
        &crate::domain::clock::SystemClock::default(),
        view_state.scroll_offset,
        matches!(
            &view_state.mode,
            crate::domain::models::AnchorMode::Following
        ),
        theme,
        tab_render_state,
        feedback_blocks,
        None,
        None,
        &[],
        &[],
        None,
        None, // liveness
        None, // open_prose
        ToolFocus::default(),
        true,
        Some(withheld_tool_inputs),
    )
}

/// Full chat pane render with optional search highlighting and bookmark
/// marker overlays.
///
/// Story 4-4 AC2: when `search_query` is `Some`, every message is rendered
/// with case-insensitive substring highlights using `theme.search_highlight`.
/// When `focused_search_match` is also `Some`, the matched byte range
/// belonging to the focused-match's message uses the bolder
/// `theme.search_highlight_focused` style so the user can see which match
/// `n` / `N` will move to next.
///
/// Story 4-4 AC9: `bookmarks` is a sorted slice of message indices that
/// should render with a bookmark glyph prefix on their role line. The render
/// loop uses `binary_search` to check membership per message — O(log N) per
/// message, imperceptible even with hundreds of bookmarks.
/// `search_matches`: the full match list for the active query. Used to
/// compute the true focused-match local ordinal when a message contains
/// multiple matches (second-audit Fix 2). Pass `&[]` when no search is
/// active. The event loop owns the canonical list via
/// `state.search_state.matches`.
#[allow(clippy::too_many_arguments)]
pub fn render_with_search(
    frame: &mut Frame,
    area: Rect,
    conversation: &Conversation,
    open_turn: Option<&Turn>,
    streaming: &StreamingState,
    view_state: &ViewState,
    clock: &dyn Clock,
    scroll_offset: usize,
    auto_scroll: bool,
    theme: &Theme,
    tab_render_state: &mut TabRenderState,
    feedback_blocks: &BTreeMap<String, FeedbackBlock>,
    search_query: Option<&str>,
    focused_search_match: Option<&SearchMatch>,
    search_matches: &[SearchMatch],
    bookmarks: &[usize],
    pending_plan_id: Option<&str>,
    liveness: Option<&crate::domain::models::LivenessSnapshot>,
    open_prose: Option<&str>,
    focus: ToolFocus<'_>,
) -> RenderResult {
    render_with_search_impl(
        frame,
        area,
        conversation,
        open_turn,
        streaming,
        view_state,
        clock,
        scroll_offset,
        auto_scroll,
        theme,
        tab_render_state,
        feedback_blocks,
        search_query,
        focused_search_match,
        search_matches,
        bookmarks,
        pending_plan_id,
        liveness,
        open_prose,
        focus,
        false,
        None,
    )
}

/// Test and debug builds count the hash computations of the per-frame turn map, so
/// the probes performed inside [`resolve_turn`] are measured, not just its calls.
#[cfg(any(test, debug_assertions))]
#[derive(Clone, Default)]
struct TurnMapState {
    hashes: std::rc::Rc<std::cell::Cell<usize>>,
    inner: std::collections::hash_map::RandomState,
}

#[cfg(any(test, debug_assertions))]
impl std::hash::BuildHasher for TurnMapState {
    type Hasher = std::hash::DefaultHasher;
    fn build_hasher(&self) -> Self::Hasher {
        self.hashes.set(self.hashes.get() + 1);
        self.inner.build_hasher()
    }
}

#[cfg(not(any(test, debug_assertions)))]
type TurnMapState = std::collections::hash_map::RandomState;

type TurnMap<'a> = std::collections::HashMap<&'a str, &'a Turn, TurnMapState>;

/// The height pass's one way to find the turn an assistant row belongs to: one
/// hashed probe of the per-frame `turn_map`. Debug builds count the calls
/// (`turn_lookups`) and the hash computations performed inside them
/// (`turn_lookup_hashes`): a replacement that scans `conversation.turns` or the map
/// for each row — quadratic in the conversation, invisible to the cache and culling
/// counts, and still passing through this function — performs no hashing and turns
/// the one-hash-per-lookup assertion RED.
fn resolve_turn<'a>(
    turn_map: &TurnMap<'a>,
    id: &str,
    tab_render_state: &mut TabRenderState,
) -> Option<&'a Turn> {
    #[cfg(any(test, debug_assertions))]
    let hashes_before = turn_map.hasher().hashes.get();
    let found = turn_map.get(id).copied();
    #[cfg(any(test, debug_assertions))]
    {
        tab_render_state.render_work.turn_lookups += 1;
        tab_render_state.render_work.turn_lookup_hashes +=
            turn_map.hasher().hashes.get() - hashes_before;
    }
    #[cfg(not(any(test, debug_assertions)))]
    let _ = tab_render_state;
    found
}

#[allow(clippy::too_many_arguments)]
fn render_with_search_impl(
    frame: &mut Frame,
    area: Rect,
    conversation: &Conversation,
    open_turn: Option<&Turn>,
    streaming: &StreamingState,
    view_state: &ViewState,
    clock: &dyn Clock,
    scroll_offset: usize,
    auto_scroll: bool,
    theme: &Theme,
    tab_render_state: &mut TabRenderState,
    feedback_blocks: &BTreeMap<String, FeedbackBlock>,
    search_query: Option<&str>,
    focused_search_match: Option<&SearchMatch>,
    search_matches: &[SearchMatch],
    bookmarks: &[usize],
    pending_plan_id: Option<&str>,
    liveness: Option<&crate::domain::models::LivenessSnapshot>,
    open_prose: Option<&str>,
    focus: ToolFocus<'_>,
    show_terminal_origin_prefix: bool,
    withheld_tool_inputs: Option<&HashMap<String, ToolInputWithheld>>,
) -> RenderResult {
    #[cfg(any(test, debug_assertions))]
    {
        tab_render_state.render_work = crate::adapters::tui::state::RenderWork::default();
    }
    // Preserve the existing Stage focus resolution independently of decoration.
    let current_focus = focus.current;
    let bookmarks = live_bookmarks(conversation, bookmarks);
    let empty = RenderResult {
        total_content_height: 0,
        block_boundaries: Vec::new(),
        message_boundaries: Vec::new(),
        user_message_boundaries: Vec::new(),
        focused_item_id: None,
    };

    // Empty state: no messages, no open turn, no streaming, no feedback blocks
    if conversation.messages.is_empty()
        && open_turn.is_none()
        && !streaming.is_streaming
        && feedback_blocks.is_empty()
    {
        tab_render_state.item_boundaries.clear();
        launchpad::render(frame, area, tab_render_state.launchpad.as_ref(), theme);
        return empty;
    }

    let width = area.width as usize;
    if width == 0 {
        tab_render_state.item_boundaries.clear();
        return empty;
    }

    let viewport_height = area.height as usize;
    let spacing = theme.spacing.normal as usize;
    let msg_count = conversation.messages.len();
    // Story 21.12 (D15): the output supports OSC 8. Link runs gathered by the
    // producers below are encoded onto the painted cells after the paint.
    let osc8 = tab_render_state.osc8_links;
    let workspace_root = tab_render_state.workspace_root.clone();
    let workspace_root = workspace_root.as_deref();
    let mut placed_runs: Vec<LinkRun> = Vec::new();

    // Invalidate cache if terminal width changed (O(1) divergence check — AC5)
    if tab_render_state.cached_width != Some(area.width) {
        tab_render_state.height_cache.invalidate_all();
        tab_render_state.cached_width = Some(area.width);
    }

    // turn_map borrows &Turn from conversation.turns; height_cache lives on tab (separate root);
    // open_turn is a separate parameter borrow root — no aliasing.
    let turn_map: TurnMap<'_> = conversation
        .turns
        .iter()
        .map(|t| (t.id.0.as_str(), t))
        .collect();
    #[cfg(any(test, debug_assertions))]
    {
        tab_render_state.render_work.turn_map_entries = turn_map.len();
    }

    // Eviction gate: only evict when turn count shrinks (Amelia P0-4 / AC15)
    let turn_count = conversation.turns.len();
    if turn_count < tab_render_state.height_cache.last_seen_turn_count {
        let live = conversation.turns.iter().map(|t| &t.id);
        tab_render_state.height_cache.evict_turns_not_in(live);
    }
    tab_render_state.height_cache.last_seen_turn_count = turn_count;

    // Phase 1: Compute per-message heights and build boundary data.
    // Walk conversation.messages for layout; dispatch on role for height calc.
    let mut message_heights: Vec<usize> = Vec::with_capacity(msg_count + 1);
    let mut block_boundaries: Vec<usize> = Vec::new();
    // Story 19.9 A3: (start_line, tool_call_id) for every tool block in the
    // laid-out conversation. Parallel to `block_boundaries`, but id-carrying
    // and start-anchored, which is what makes per-block keyboard focus possible.
    let mut item_boundaries: Vec<(usize, String)> = Vec::new();
    // Exact ids of the focused turn's items (D7: membership by id, not prefix).
    let mut focused_turn_items: Vec<String> = Vec::new();
    let mut message_boundaries: Vec<usize> = Vec::new();
    let mut user_message_boundaries: Vec<usize> = Vec::new();
    let mut cumulative_offset: usize = 0;

    for (i, msg) in conversation.messages.iter().enumerate() {
        if i > 0 {
            cumulative_offset += spacing;
        }

        message_boundaries.push(cumulative_offset);
        if msg.role == MessageRole::User {
            user_message_boundaries.push(cumulative_offset);
        }
        block_boundaries.push(cumulative_offset);

        let mut h: usize;
        match msg.role {
            MessageRole::Assistant => {
                let turn = resolve_turn(&turn_map, msg.id.as_str(), tab_render_state);
                if let Some(turn) = turn {
                    let collapsed = effective_is_collapsed(turn, view_state);
                    let key = crate::adapters::tui::state::HeightKey {
                        turn_id: turn.id.clone(),
                        expansion: !collapsed,
                        summary_tier: view_state.summary_tier,
                        terminal_width: area.width,
                    };
                    let layout = match tab_render_state.height_cache.get(&key) {
                        Some(l) => {
                            let l = l.clone();
                            #[cfg(debug_assertions)]
                            {
                                crate::adapters::tui::widgets::chat_pane::height_cache::metrics::HITS
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let probe = if collapsed {
                                    collapsed_turn_height(turn, view_state, theme, width)
                                } else {
                                    expanded_turn_height_capped(
                                        turn,
                                        theme,
                                        width,
                                        tab_render_state.code_cap,
                                        tab_render_state.reasoning,
                                        false,
                                    )
                                };
                                if probe.height != l.height
                                    || probe.block_offsets != l.block_offsets
                                    || probe.tool_block_offsets != l.tool_block_offsets
                                    || probe.md_block_offsets != l.md_block_offsets
                                    || probe.reasoning_offsets != l.reasoning_offsets
                                {
                                    tracing::warn!(
                                        "HeightCache divergence: turn={}, expansion={}, cached=({}, {:?}, {:?}), computed=({}, {:?}, {:?})",
                                        turn.id.0,
                                        !collapsed,
                                        l.height,
                                        l.block_offsets,
                                        l.tool_block_offsets,
                                        probe.height,
                                        probe.block_offsets,
                                        probe.tool_block_offsets
                                    );
                                    tab_render_state.height_cache.invalidate_all();
                                }
                            }
                            l
                        }
                        None => {
                            let l = if collapsed {
                                collapsed_turn_height(turn, view_state, theme, width)
                            } else {
                                expanded_turn_height_capped(
                                    turn,
                                    theme,
                                    width,
                                    tab_render_state.code_cap,
                                    tab_render_state.reasoning,
                                    false,
                                )
                            };
                            #[cfg(any(test, debug_assertions))]
                            {
                                tab_render_state.render_work.turn_layouts += 1;
                            }
                            #[cfg(debug_assertions)]
                            {
                                crate::adapters::tui::widgets::chat_pane::height_cache::metrics::MISSES
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            tab_render_state.height_cache.set(key.clone(), l.clone());
                            l
                        }
                    };
                    // Story 19.20a: prefix the cached turn layout.
                    let prefix_height = turn_message_prefix_height(
                        msg,
                        conversation.fork_source.is_some() && i + 1 == msg_count,
                        bookmarks.binary_search(&i).is_ok(),
                        show_terminal_origin_prefix,
                    );
                    h = layout.height
                        + prefix_height
                        + usize::from(msg.stop_reason == Some(StopReason::Cancelled));
                    for offset in &layout.block_offsets {
                        block_boundaries.push(cumulative_offset + prefix_height + offset);
                    }
                    let first_item = item_boundaries.len();
                    for (offset, id) in &layout.tool_block_offsets {
                        item_boundaries
                            .push((cumulative_offset + prefix_height + offset, id.clone()));
                    }
                    if focus.blocks {
                        for (offset, id) in layout
                            .md_block_offsets
                            .iter()
                            .chain(&layout.reasoning_offsets)
                        {
                            item_boundaries
                                .push((cumulative_offset + prefix_height + offset, id.clone()));
                        }
                    }
                    if view_state.focused_turn.as_ref() == Some(&turn.id) {
                        focused_turn_items.extend(
                            item_boundaries[first_item..]
                                .iter()
                                .map(|(_, id)| id.clone()),
                        );
                    }
                } else {
                    // TODO(S16.10-cleanup): No matching turn — fall back to legacy height calc
                    #[cfg(any(test, debug_assertions))]
                    {
                        tab_render_state.render_work.legacy_heights += 1;
                    }
                    let has_error = msg.content_blocks.contains(&ContentBlockType::Error);
                    let is_cancelled = msg.stop_reason == Some(StopReason::Cancelled);
                    h = compute_message_height(MessageHeightParams {
                        content: &msg.content,
                        role: msg.role,
                        has_error,
                        is_cancelled,
                        auto_sent_marker: has_auto_sent_marker(msg),
                        peer_derived: msg.content_blocks.contains(&ContentBlockType::PeerText),
                        width,
                        theme,
                    });
                    h += reasoning::historical_height(
                        tab_render_state.reasoning,
                        &reasoning::historical_bodies(msg),
                        width,
                        theme,
                    );
                    for tc in &msg.tool_calls {
                        // A3: the block's START, before its height is added —
                        // `block_boundaries` keeps pushing the end (unchanged,
                        // it anchors scrolling), the focus list needs the start.
                        item_boundaries.push((cumulative_offset + h, tc.id.clone()));
                        h += tool_block::tool_block_height(tc);
                        block_boundaries.push(cumulative_offset + h);
                    }
                }
            }
            MessageRole::User | MessageRole::System => {
                let key = crate::adapters::tui::state::MessageHeightKey {
                    msg_id: msg.id.clone(),
                    terminal_width: area.width,
                    content_hash: hash_message_content(msg),
                };
                h = match tab_render_state.height_cache.get_message(&key) {
                    Some(cached_h) => {
                        #[cfg(debug_assertions)]
                        {
                            crate::adapters::tui::widgets::chat_pane::height_cache::metrics::HITS
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        cached_h
                    }
                    None => {
                        #[cfg(any(test, debug_assertions))]
                        {
                            tab_render_state.render_work.message_heights += 1;
                        }
                        #[cfg(debug_assertions)]
                        {
                            crate::adapters::tui::widgets::chat_pane::height_cache::metrics::MISSES
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        let has_error = msg.content_blocks.contains(&ContentBlockType::Error);
                        let is_cancelled = msg.stop_reason == Some(StopReason::Cancelled);
                        let computed = compute_message_height(MessageHeightParams {
                            content: &msg.content,
                            role: msg.role,
                            has_error,
                            is_cancelled,
                            auto_sent_marker: has_auto_sent_marker(msg),
                            peer_derived: msg.content_blocks.contains(&ContentBlockType::PeerText),
                            width,
                            theme,
                        });
                        tab_render_state.height_cache.set_message(key, computed);
                        computed
                    }
                };
                for tc in &msg.tool_calls {
                    item_boundaries.push((cumulative_offset + h, tc.id.clone()));
                    h += tool_block::tool_block_height(tc);
                    block_boundaries.push(cumulative_offset + h);
                }
            }
        }

        // PlanCard heights (Story 6-1a AC5)
        // PlanCard is NOT in the cached layout — added at render time (AC11b).
        if msg.content_blocks.contains(&ContentBlockType::PlanCard) {
            let mut plans_for_msg: Vec<&crate::domain::models::plan::Plan> = conversation
                .plans
                .values()
                .filter(|p| p.host_message_id.as_deref() == Some(&msg.id))
                .collect();
            plans_for_msg.sort_by_key(|p| p.created_at);
            if plans_for_msg.is_empty() {
                tracing::warn!(
                    "PlanCard block in message {} has no matching plan in conversation.plans",
                    msg.id
                );
                h += plan_card::missing_plan_lines(&msg.id, theme).len();
                block_boundaries.push(cumulative_offset + h);
            } else {
                for plan in &plans_for_msg {
                    let is_pending = pending_plan_id == Some(plan.id.as_str());
                    h += plan_card::plan_card_height(plan, width as u16, is_pending);
                    block_boundaries.push(cumulative_offset + h);
                }
            }
        }

        if msg.content_blocks.contains(&ContentBlockType::PlanSummary) {
            h += 1;
        }

        message_heights.push(h);
        cumulative_offset += h;
    }

    #[cfg(debug_assertions)]
    {
        for k in tab_render_state.height_cache.entries.keys() {
            debug_assert!(
                turn_map.contains_key(k.turn_id.0.as_str()),
                "HeightCache entry references phantom turn {} not in conversation.turns",
                k.turn_id.0
            );
        }
    }

    // Open turn height (live streaming)
    // Story 21.9 D5: a streaming reasoning run paints one live row inside the
    // open turn's gutter (the local host; the attached host has no open turn).
    let live_reasoning = open_turn.is_some() && !streaming.thinking_buffer.is_empty();
    let open_turn_height = if let Some(ot) = open_turn {
        // AC13 suppression check: skip if already in conversation.turns
        let already_committed = turn_map.contains_key(ot.id.0.as_str());
        if already_committed {
            0
        } else {
            if cumulative_offset > 0 {
                cumulative_offset += spacing;
            }
            let layout = expanded_turn_height_capped(
                ot,
                theme,
                width,
                tab_render_state.code_cap,
                tab_render_state.reasoning,
                live_reasoning,
            );
            // A3: a still-open turn's tool blocks are focusable too.
            let first_item = item_boundaries.len();
            for (offset, id) in &layout.tool_block_offsets {
                item_boundaries.push((cumulative_offset + offset, id.clone()));
            }
            if focus.blocks {
                for (offset, id) in layout
                    .md_block_offsets
                    .iter()
                    .chain(&layout.reasoning_offsets)
                {
                    item_boundaries.push((cumulative_offset + offset, id.clone()));
                }
            }
            if view_state.focused_turn.as_ref() == Some(&ot.id) {
                focused_turn_items.extend(
                    item_boundaries[first_item..]
                        .iter()
                        .map(|(_, id)| id.clone()),
                );
            }
            let h = layout.height;
            cumulative_offset += h;
            h
        }
    } else {
        0
    };
    let _ = open_turn_height;

    // Open prose: text buffered during streaming, not yet committed to
    // turn.parts. It is rendered ONCE per draw: this height pass keeps the
    // lines and the paint pass below reuses them (B13, AC8).
    let mut open_prose_sink = LinkSink::new(osc8);
    let mut open_prose_lines = open_prose.filter(|text| !text.is_empty()).map(|text| {
        let rendered = markdown::render(
            text,
            width.saturating_sub(2),
            theme,
            &open_prose_sink.options(RenderOptions::streaming()),
        );
        open_prose_sink.take(rendered, 0)
    });
    if let Some(prose_lines) = &open_prose_lines {
        cumulative_offset += prose_lines.len();
    }

    // Attached streaming belongs to the same height model and clipped range as feedback.
    let mut legacy_sink = LinkSink::new(osc8);
    let (legacy_prefix, legacy_body) = if open_turn.is_none() && streaming.is_streaming {
        legacy_streaming_lines(streaming, width, theme, clock, &mut legacy_sink)
    } else {
        ([None, None], Vec::new())
    };
    let legacy_height = legacy_prefix.iter().flatten().count() + legacy_body.len();
    if legacy_height > 0 {
        if cumulative_offset > 0 {
            cumulative_offset += spacing;
        }
        cumulative_offset += legacy_height;
    }

    // Feedback block contribution
    let feedback_pre_height: usize = if !feedback_blocks.is_empty() {
        let pre_spacing = if cumulative_offset > 0 { spacing } else { 0 };
        let fb_heights: usize = feedback_blocks
            .values()
            .map(|fb| feedback_block::render_feedback_lines(fb, area.width, theme).len())
            .sum();
        pre_spacing + fb_heights
    } else {
        0
    };
    let mut total_content_height = cumulative_offset + feedback_pre_height;

    // Phase 2: Determine visible range
    let effective_offset = if auto_scroll {
        0
    } else {
        scroll_offset.min(total_content_height.saturating_sub(viewport_height))
    };

    let visible_start = if total_content_height > viewport_height {
        total_content_height
            .saturating_sub(viewport_height)
            .saturating_sub(effective_offset)
    } else {
        0
    };
    let visible_end = visible_start + viewport_height;

    // Phase 3: Build visible Line objects with role-dispatched render
    let mut lines: Vec<Line> = Vec::new();
    let mut line_offset: usize = 0;

    for (i, msg) in conversation.messages.iter().enumerate() {
        if i > 0 {
            let spacing_end = line_offset + spacing;
            if spacing_end > visible_start && line_offset < visible_end {
                let start = if line_offset >= visible_start {
                    0
                } else {
                    visible_start - line_offset
                };
                let end = spacing.min(visible_end.saturating_sub(line_offset));
                for _ in start..end {
                    lines.push(Line::from(""));
                }
            }
            line_offset += spacing;
        }

        let msg_height = message_heights[i];
        let msg_end = line_offset + msg_height;

        if msg_end > visible_start && line_offset < visible_end {
            #[cfg(any(test, debug_assertions))]
            {
                tab_render_state.render_work.rendered_messages += 1;
            }
            let is_fork_point = conversation.fork_source.is_some()
                && i == conversation.messages.len().saturating_sub(1);
            let focused_local_ordinal: Option<usize> = focused_search_match.and_then(|focused| {
                if focused.message_index != i {
                    return None;
                }
                search_matches
                    .iter()
                    .filter(|m| m.message_index == i)
                    .position(|m| m == focused)
            });
            let is_bookmarked = bookmarks.binary_search(&i).is_ok();

            match msg.role {
                MessageRole::Assistant => {
                    let turn_opt = turn_map.get(msg.id.as_str()).copied();
                    if let Some(turn) = turn_opt {
                        let collapsed = effective_is_collapsed(turn, view_state);
                        let metadata_line = has_message_metadata(
                            msg,
                            is_fork_point,
                            is_bookmarked,
                            show_terminal_origin_prefix,
                        )
                        .then(|| {
                            Line::from(message_metadata_spans(
                                msg,
                                theme,
                                is_fork_point,
                                is_bookmarked,
                                show_terminal_origin_prefix,
                                theme.colors.fg_secondary,
                            ))
                        });
                        let authorship_line = (msg.authorship
                            == crate::domain::models::Authorship::AgentComposed)
                            .then(|| {
                                Line::from(Span::styled(
                                    "[agent-composed]",
                                    theme.typography.meta.fg(theme.colors.fg_muted),
                                ))
                            });
                        let marker_line = auto_sent_marker_line(msg, theme);
                        let lead = metadata_line.iter().count()
                            + authorship_line.iter().count()
                            + marker_line.iter().count();
                        let search = search_query.map(|query| (query, focused_local_ordinal));
                        let mut sink = LinkSink::capped(osc8, tab_render_state.code_cap);
                        let turn_lines = if collapsed {
                            render_collapsed_turn(turn, view_state, theme, width, clock, search)
                        } else {
                            render_expanded_turn(
                                turn,
                                theme,
                                width,
                                clock,
                                liveness,
                                withheld_tool_inputs,
                                search,
                                &mut sink,
                                tab_render_state.reasoning,
                                None,
                                workspace_root,
                            )
                        };
                        let interrupted_line = (msg.stop_reason == Some(StopReason::Cancelled))
                            .then(|| {
                                Line::from(Span::styled(
                                    " [interrupted]",
                                    Style::default().fg(theme.colors.fg_muted),
                                ))
                            });
                        let is_focused = view_state
                            .focused_turn
                            .as_ref()
                            .is_some_and(|ft| *ft == turn.id);
                        // The focus arrow shifts row 0 right by its two cells.
                        if is_focused && lead == 0 {
                            for run in sink.runs.iter_mut().filter(|run| run.line == 0) {
                                run.start_cell += 2;
                            }
                        }
                        place_runs(
                            &mut placed_runs,
                            &mut sink,
                            line_offset + lead,
                            visible_start,
                            visible_end,
                        );
                        for (j, mut line) in metadata_line
                            .into_iter()
                            .chain(authorship_line)
                            .chain(marker_line)
                            .chain(turn_lines)
                            .chain(interrupted_line)
                            .enumerate()
                        {
                            let abs_line = line_offset + j;
                            if abs_line >= visible_start && abs_line < visible_end {
                                if msg.retracted_at_ms.is_some() {
                                    for span in &mut line.spans {
                                        span.style = span.style.add_modifier(Modifier::DIM);
                                    }
                                }
                                if is_focused && j == 0 {
                                    let arrow = Span::styled(
                                        "▶ ",
                                        Style::default()
                                            .fg(theme.colors.accent)
                                            .add_modifier(Modifier::BOLD),
                                    );
                                    let mut spans = vec![arrow];
                                    spans.extend(line.spans);
                                    lines.push(Line::from(spans));
                                } else {
                                    lines.push(line);
                                }
                            }
                        }
                    } else {
                        // Legacy fallback for Assistant messages without a Turn
                        let mut sink = LinkSink::new(osc8);
                        let msg_lines = render_message(
                            msg,
                            width,
                            theme,
                            is_fork_point,
                            is_bookmarked,
                            search_query,
                            focused_local_ordinal,
                            show_terminal_origin_prefix,
                            &mut sink,
                        );
                        place_runs(
                            &mut placed_runs,
                            &mut sink,
                            line_offset,
                            visible_start,
                            visible_end,
                        );
                        let text_height = compute_message_height(MessageHeightParams {
                            content: &msg.content,
                            role: msg.role,
                            has_error: msg.content_blocks.contains(&ContentBlockType::Error),
                            is_cancelled: msg.stop_reason == Some(StopReason::Cancelled),
                            auto_sent_marker: has_auto_sent_marker(msg),
                            peer_derived: msg.content_blocks.contains(&ContentBlockType::PeerText),
                            width,
                            theme,
                        });
                        for (j, line) in msg_lines.into_iter().enumerate() {
                            let abs_line = line_offset + j;
                            if abs_line >= visible_start && abs_line < visible_end {
                                lines.push(line);
                            }
                        }
                        // A display-only row with no typed order shows its stored
                        // thinking as its own labelled group, after the prose.
                        let historical = reasoning::historical_bodies(msg);
                        let mut group_sink = LinkSink::new(osc8);
                        let group_lines = reasoning::historical_lines(
                            tab_render_state.reasoning,
                            &historical,
                            width,
                            theme,
                            &mut group_sink,
                            0,
                        );
                        place_runs(
                            &mut placed_runs,
                            &mut group_sink,
                            line_offset + text_height,
                            visible_start,
                            visible_end,
                        );
                        let group_height = group_lines.len();
                        for (j, line) in group_lines.into_iter().enumerate() {
                            let abs_line = line_offset + text_height + j;
                            if abs_line >= visible_start && abs_line < visible_end {
                                lines.push(line);
                            }
                        }
                        let mut tool_line_offset = line_offset + text_height + group_height;
                        for tc in &msg.tool_calls {
                            let tb_lines = tool_block::render_tool_block_lines_attached(
                                tc,
                                theme,
                                area.width,
                                clock,
                                withheld_tool_inputs.and_then(|inputs| inputs.get(&tc.id)),
                                workspace_root,
                            );
                            for (j, line) in tb_lines.into_iter().enumerate() {
                                let abs_line = tool_line_offset + j;
                                if abs_line >= visible_start && abs_line < visible_end {
                                    lines.push(line);
                                }
                            }
                            tool_line_offset += tool_block::tool_block_height(tc);
                        }
                    }
                }
                MessageRole::User | MessageRole::System => {
                    let mut sink = LinkSink::new(osc8);
                    let msg_lines = render_message(
                        msg,
                        width,
                        theme,
                        is_fork_point,
                        is_bookmarked,
                        search_query,
                        focused_local_ordinal,
                        show_terminal_origin_prefix,
                        &mut sink,
                    );
                    place_runs(
                        &mut placed_runs,
                        &mut sink,
                        line_offset,
                        visible_start,
                        visible_end,
                    );
                    let text_height = compute_message_height(MessageHeightParams {
                        content: &msg.content,
                        role: msg.role,
                        has_error: msg.content_blocks.contains(&ContentBlockType::Error),
                        is_cancelled: msg.stop_reason == Some(StopReason::Cancelled),
                        auto_sent_marker: has_auto_sent_marker(msg),
                        peer_derived: msg.content_blocks.contains(&ContentBlockType::PeerText),
                        width,
                        theme,
                    });
                    for (j, line) in msg_lines.into_iter().enumerate() {
                        let abs_line = line_offset + j;
                        if abs_line >= visible_start && abs_line < visible_end {
                            lines.push(line);
                        }
                    }
                    let mut tool_line_offset = line_offset + text_height;
                    for tc in &msg.tool_calls {
                        let tb_lines = tool_block::render_tool_block_lines_attached(
                            tc,
                            theme,
                            area.width,
                            clock,
                            withheld_tool_inputs.and_then(|inputs| inputs.get(&tc.id)),
                            workspace_root,
                        );
                        for (j, line) in tb_lines.into_iter().enumerate() {
                            let abs_line = tool_line_offset + j;
                            if abs_line >= visible_start && abs_line < visible_end {
                                lines.push(line);
                            }
                        }
                        tool_line_offset += tool_block::tool_block_height(tc);
                    }
                }
            }

            // PlanCards for this message
            // TODO(S16.10-cleanup): migrate PlanCard rendering into the
            // parts-aware render path (render_expanded_turn) instead of
            // rendering them at the message level. Currently PlanCards are
            // rendered after the turn content for Assistant messages and
            // after message content for User/System messages.
            if msg.content_blocks.contains(&ContentBlockType::PlanCard) {
                if msg.role == MessageRole::Assistant {
                    tracing::debug!(
                        "PlanCard for Assistant message {} rendered after parts-aware turn content",
                        msg.id
                    );
                }
                let mut plans_for_msg: Vec<&crate::domain::models::plan::Plan> = conversation
                    .plans
                    .values()
                    .filter(|p| p.host_message_id.as_deref() == Some(&msg.id))
                    .collect();
                plans_for_msg.sort_by_key(|p| p.created_at);
                let mut tool_line_offset = line_offset
                    + message_heights[i].saturating_sub(if plans_for_msg.is_empty() {
                        0
                    } else {
                        plans_for_msg
                            .iter()
                            .map(|p| plan_card::plan_card_height(p, area.width, false))
                            .sum::<usize>()
                    });
                if plans_for_msg.is_empty() {
                    let fallback = plan_card::missing_plan_lines(&msg.id, theme);
                    for (j, line) in fallback.into_iter().enumerate() {
                        let abs_line = tool_line_offset + j;
                        if abs_line >= visible_start && abs_line < visible_end {
                            lines.push(line);
                        }
                    }
                } else {
                    for plan in plans_for_msg {
                        let is_pending = pending_plan_id == Some(plan.id.as_str());
                        let pc_lines =
                            plan_card::render_plan_card_lines(plan, theme, area.width, is_pending);
                        let pc_height = pc_lines.len();
                        for (j, line) in pc_lines.into_iter().enumerate() {
                            let abs_line = tool_line_offset + j;
                            if abs_line >= visible_start && abs_line < visible_end {
                                lines.push(line);
                            }
                        }
                        tool_line_offset += pc_height;
                    }
                }
            }
        }

        line_offset += msg_height;
    }

    // Open turn (live streaming)
    if let Some(ot) = open_turn {
        let already_committed = turn_map.contains_key(ot.id.0.as_str());
        if !already_committed {
            if !conversation.messages.is_empty() {
                let spacing_end = line_offset + spacing;
                if spacing_end > visible_start && line_offset < visible_end {
                    let start = if line_offset >= visible_start {
                        0
                    } else {
                        visible_start - line_offset
                    };
                    let end = spacing.min(visible_end.saturating_sub(line_offset));
                    for _ in start..end {
                        lines.push(Line::from(""));
                    }
                }
                line_offset += spacing;
            }
            let mut sink = LinkSink::capped(osc8, tab_render_state.code_cap);
            let live_line = live_reasoning.then(|| {
                reasoning::live_line(
                    theme,
                    width.saturating_sub(2),
                    streaming.thinking_started_ms,
                    clock.wall_now_ms(),
                    &streaming.thinking_buffer,
                )
            });
            let turn_lines = render_expanded_turn(
                ot,
                theme,
                width,
                clock,
                liveness,
                withheld_tool_inputs,
                None,
                &mut sink,
                tab_render_state.reasoning,
                live_line,
                workspace_root,
            );
            place_runs(
                &mut placed_runs,
                &mut sink,
                line_offset,
                visible_start,
                visible_end,
            );
            let tl_len = turn_lines.len();
            for (j, line) in turn_lines.into_iter().enumerate() {
                let abs_line = line_offset + j;
                if abs_line >= visible_start && abs_line < visible_end {
                    lines.push(line);
                }
            }
            line_offset += tl_len;

            // Open prose: the lines rendered once by the height pass above.
            if let Some(prose_lines) = open_prose_lines.take() {
                let gutter_prose = gutter_lines(prose_lines, theme);
                let gp_len = gutter_prose.len();
                for run in &mut open_prose_sink.runs {
                    run.start_cell += GUTTER_CELLS;
                }
                place_runs(
                    &mut placed_runs,
                    &mut open_prose_sink,
                    line_offset,
                    visible_start,
                    visible_end,
                );
                for (j, line) in gutter_prose.into_iter().enumerate() {
                    let abs_line = line_offset + j;
                    if abs_line >= visible_start && abs_line < visible_end {
                        lines.push(line);
                    }
                }
                line_offset += gp_len;
                // Trailing gutter half-line
                let abs_last = line_offset;
                if abs_last >= visible_start && abs_last < visible_end {
                    lines.push(Line::from(Span::styled(
                        "│",
                        Style::default().fg(theme.colors.accent),
                    )));
                }
                line_offset += 1;
            }
        }
    }

    if legacy_height > 0 {
        if line_offset > 0 {
            let spacing_end = line_offset + spacing;
            if spacing_end > visible_start && line_offset < visible_end {
                let start = visible_start.saturating_sub(line_offset);
                let end = spacing.min(visible_end.saturating_sub(line_offset));
                lines.extend((start..end).map(|_| Line::from("")));
            }
            line_offset += spacing;
        }
        place_runs(
            &mut placed_runs,
            &mut legacy_sink,
            line_offset,
            visible_start,
            visible_end,
        );
        let start = visible_start.saturating_sub(line_offset).min(legacy_height);
        let end = visible_end.saturating_sub(line_offset).min(legacy_height);
        lines.extend(
            legacy_prefix
                .into_iter()
                .flatten()
                .chain(legacy_body)
                .skip(start)
                .take(end.saturating_sub(start)),
        );
        line_offset += legacy_height;
    }

    // Feedback blocks at bottom
    if !feedback_blocks.is_empty() {
        if line_offset > 0 {
            let spacing_end = line_offset + spacing;
            if spacing_end > visible_start && line_offset < visible_end {
                let start = if line_offset >= visible_start {
                    0
                } else {
                    visible_start - line_offset
                };
                let end = spacing.min(visible_end.saturating_sub(line_offset));
                for _ in start..end {
                    lines.push(Line::from(""));
                }
            }
            line_offset += spacing;
        }
        for fb in crate::adapters::tui::views::in_render_order(feedback_blocks) {
            let fb_lines = feedback_block::render_feedback_lines(fb, area.width, theme);
            let fb_height = fb_lines.len();
            let fb_end = line_offset + fb_height;
            if fb_end > visible_start && line_offset < visible_end {
                for (j, line) in fb_lines.into_iter().enumerate() {
                    let abs_line = line_offset + j;
                    if abs_line >= visible_start && abs_line < visible_end {
                        lines.push(line);
                    }
                }
            }
            line_offset += fb_height;
            cumulative_offset = line_offset;
        }
    }

    total_content_height = cumulative_offset;

    // Jump-to-bottom indicator
    if !auto_scroll && streaming.is_streaming && !lines.is_empty() {
        let indicator_text = "↓ New content below (streaming) ↓";
        let indicator_len = indicator_text.chars().count();
        let padding = if width > indicator_len {
            (width - indicator_len) / 2
        } else {
            0
        };
        let centered = format!(
            "{:>width$}",
            indicator_text,
            width = padding + indicator_len
        );
        let indicator_line = Line::from(Span::styled(
            centered,
            Style::default()
                .fg(theme.colors.accent)
                .bg(theme.colors.bg_secondary),
        ));
        let last = lines.len() - 1;
        lines[last] = indicator_line;
        // The indicator replaced that row: any run on it is gone.
        placed_runs.retain(|run| run.line != last);
    }

    // Stage items (tool calls and code/table blocks) sit in render order.
    item_boundaries.sort_by_key(|(start, _)| *start);
    let focused_item_id = find_focused_item(
        &item_boundaries,
        visible_start,
        visible_end,
        current_focus,
        view_state
            .focused_turn
            .is_some()
            .then_some(focused_turn_items.as_slice()),
    );
    // Decorate only an already laid-out, visible item header. This never
    // participates in height/cache keys or adds a row, even when a cue cannot fit.
    if focus.inspector_marker
        && !show_terminal_origin_prefix
        && let Some(id) = focused_item_id.as_deref()
        && let Some((start, _)) = item_boundaries.iter().find(|(_, item)| item == id)
        && *start >= visible_start
        && *start < visible_end
        && let Some(line) = lines.get_mut(*start - visible_start)
    {
        let is_block = is_block_item_id(id);
        let is_reasoning = is_reasoning_item_id(id);
        if let Some(lead) = line.spans.iter_mut().find(|span| {
            matches!(span.content.as_ref(), "┄ " | "┃ ")
                || (is_block && span.content == "│ ")
                || (is_reasoning && span.content == reasoning::LEAD)
        }) {
            lead.content = "▸ ".into();
            lead.style = Style::default()
                .fg(theme.colors.accent)
                .add_modifier(Modifier::BOLD);
            let resolvable = if is_block {
                crate::adapters::tui::block_viewer::contains_block(
                    &conversation.turns,
                    open_turn,
                    id,
                )
            } else if is_reasoning {
                crate::adapters::tui::block_viewer::contains_reasoning(
                    &conversation.turns,
                    open_turn,
                    id,
                )
            } else {
                crate::adapters::tui::tool_inspector::project::contains_call(
                    &conversation.turns,
                    open_turn,
                    id,
                )
            };
            if resolvable
                && let Some(cue) = crate::adapters::tui::keymap::render_tips::inspect_tip()
            {
                if is_block {
                    place_block_cue(line, &cue, width);
                } else if line.width() + 1 + geom::cells(&cue) <= width {
                    line.spans.push(Span::raw(" "));
                    line.spans.push(Span::styled(
                        cue,
                        Style::default().add_modifier(Modifier::DIM),
                    ));
                }
            }
        }
    }

    let widget = Paragraph::new(Text::from(lines));
    frame.render_widget(widget, area);
    for run in &placed_runs {
        let to_u16 = |cells: usize| u16::try_from(cells).unwrap_or(u16::MAX);
        let target = Rect::new(
            area.x.saturating_add(to_u16(run.start_cell)),
            area.y.saturating_add(to_u16(run.line)),
            to_u16(run.width),
            1,
        )
        .intersection(area);
        hyperlink::encode(frame.buffer_mut(), target, &run.url);
    }

    tab_render_state.item_boundaries = item_boundaries;
    RenderResult {
        total_content_height,
        block_boundaries,
        message_boundaries,
        user_message_boundaries,
        focused_item_id,
    }
}

/// Resolve which tool block holds keyboard focus for this frame.
///
/// Story 19.9 A3 (FR29 — collapsible tool blocks, *plural*). The pre-19.9
/// heuristic returned `all_tool_ids.first()` whenever ANY block boundary —
/// prose, message or tool — landed in the viewport's top 3 rows, and
/// `event_loop.rs` writes this result back into `state.focused_item_id` every
/// frame. Two consequences, both measured under a PTY at Task 0 (story Debug
/// Log, T0.3(1)): a conversation whose first tool call was a `Read` made every
/// later `Write`/`Bash` block permanently unreachable by keyboard, and the
/// `Tab` cycle (`CycleInvocationInFocusedTurn`, `event_loop.rs`) was undone
/// before the next `Enter` could act on it.
///
/// The rule, in order:
/// 1. If `current_focus` names a visible tool block AND that block belongs to
///    the currently focused turn (or no turn is focused), KEEP it. An explicit
///    selection — `Tab` inside the focused turn — is the user's, and a
///    recompute may not take it away while the block is on screen.
/// 2. Otherwise, if a turn IS focused (`]]` / `[[` / `zz`) and that turn has a
///    VISIBLE tool block, focus its nearest such block. Navigation does NOT
///    scope focus to the turn: when the focused turn has no visible block —
///    typically because it is scrolled out of view — this rule matches
///    nothing, and rule 3 seats the nearest visible block of a DIFFERENT
///    turn, so `Enter` acts outside the navigated turn. Rule 2 is still what
///    makes a single-invocation turn's block reachable at all: it may sit in
///    the conversation's last viewport-height of lines, where no amount of
///    scrolling can bring it to the top.
/// 3. Otherwise focus the visible tool block NEAREST to `visible_start` —
///    plain scroll steering (`g`/`G`/`j`/`k`/`J`/`K`). This is a UNIVERSAL
///    fallback over all turns, not scoped to the navigated turn: with a turn
///    focused but none of its blocks visible, some other turn's block wins
///    (owner ruling 2026-08-29: the fallback is the intended ergonomics; the
///    defect was this doc overselling rule 2).
/// 4. Otherwise `None` — which only holds when NO tool block at all is on
///    screen; only then is `Enter` a no-op.
///
/// Visibility is decided on a block's START row only (`visible` below), so a
/// block expanded taller than the viewport releases focus once its `┌─`
/// header scrolls above the top and cannot be collapsed by `Enter` until its
/// start scrolls back into view. Deliberate —
/// `tests/chat_pane.rs::focus_is_released_when_its_block_scrolls_out_of_view`
/// pins it; carrying `(start, end, id)` spans so focus could ride the whole
/// block was considered and rejected as out of scope (story 19.9 review
/// ruling).
///
/// `focused_turn_items` is the exact id list of the focused turn's tool calls
/// and blocks (collected while laying the turn out), so membership is an id
/// equality test, never a prefix test (Story 21.13 D7).
///
/// ⚑ A3(2) as authored had two rules — a three-row window first, the keep-branch
/// second — and both were corrected at T0.3(1) against the real product, under a
/// PTY, with the panes in the story's Debug Log:
///
/// * A conversation shorter than the viewport cannot scroll at all, so no block
///   start can ever enter the top three rows. The authored rule would have made
///   `Enter` dead for exactly the short conversations where the old (wrong)
///   heuristic at least did something — a regression, not a fix.
/// * Window-priority silently re-broke the `Tab` cycle whenever any block
///   happened to sit at the viewport top, which is the coupling A3 exists to
///   remove.
/// * Nearest-visible alone still could not reach a single-invocation turn near
///   the tail (measured: `J`-walking to the end left the earlier `Bash` block
///   top-most and the `Write` unreachable) — hence rule 2.
///
/// The result subsumes the window, keeps all three A3(3) keystones true, and
/// keeps every A3(3) mutant RED.
fn find_focused_item(
    item_boundaries: &[(usize, String)],
    visible_start: usize,
    visible_end: usize,
    current_focus: Option<&str>,
    focused_turn_items: Option<&[String]>,
) -> Option<String> {
    let visible = |start: usize| start >= visible_start && start < visible_end;
    let in_focused_turn =
        |id: &str| focused_turn_items.is_none_or(|items| items.iter().any(|item| item == id));

    if let Some(current) = current_focus {
        if in_focused_turn(current)
            && item_boundaries
                .iter()
                .any(|(start, id)| id == current && visible(*start))
        {
            return Some(current.to_string());
        }
    }

    if let Some(items) = focused_turn_items {
        if let Some((_, id)) = item_boundaries
            .iter()
            .filter(|(start, id)| visible(*start) && items.contains(id))
            .min_by_key(|(start, _)| *start)
        {
            return Some(id.clone());
        }
    }

    item_boundaries
        .iter()
        .filter(|(start, _)| visible(*start))
        .min_by_key(|(start, _)| *start)
        .map(|(_, id)| id.clone())
}

/// D8: write the Inspect cue over the right end of a code header or a table's
/// top border (one `─` and one space kept on each side), or append it after the
/// collapse line. A row without room keeps no cue; no row is added.
fn place_block_cue(line: &mut Line<'_>, cue: &str, width: usize) {
    let cue_cells = geom::cells(cue);
    let line_width = line.width();
    let Some(last) = line.spans.last_mut() else {
        return;
    };
    let cue_style = Style::default().add_modifier(Modifier::DIM);
    if let Some(body) = last.content.strip_suffix('┐') {
        let dashes = body.chars().rev().take_while(|c| *c == '─').count();
        if dashes < cue_cells + 4 {
            return;
        }
        let keep = body.chars().count() - (cue_cells + 3);
        let head: String = body.chars().take(keep).chain([' ']).collect();
        let border = last.style;
        last.content = head.into();
        line.spans.push(Span::styled(cue.to_owned(), cue_style));
        line.spans.push(Span::styled(" ─┐", border));
    } else if last.content.starts_with("table · ") && line_width + 1 + cue_cells <= width {
        line.spans.push(Span::raw(" "));
        line.spans.push(Span::styled(cue.to_owned(), cue_style));
    }
}

// ---------------------------------------------------------------------------
// Inline tests for parts-aware render helpers (DF-292)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod parts_aware_tests {
    use super::*;
    use crate::domain::clock::MockClock;
    use crate::domain::clock::{BRAILLE_FRAMES, current_braille_frame};
    use crate::domain::models::{AnchorMode, ChatMessage};

    /// `render_expanded_turn` with no search and no link collection.
    fn render_turn<'a>(
        turn: &Turn,
        theme: &'a Theme,
        width: usize,
        clock: &dyn Clock,
    ) -> Vec<Line<'a>> {
        render_expanded_turn(
            turn,
            theme,
            width,
            clock,
            None,
            None,
            None,
            &mut LinkSink::off(),
            crate::domain::models::ReasoningDisplay::default(),
            None,
            None,
        )
    }

    /// Story 21.13 (Cap-3): the height the Stage caches for a capped turn is the
    /// number of rows `render_expanded_turn` really paints (a quote-nested fence,
    /// a CRLF fence and a list-nested fence included), for every cap.
    #[test]
    fn story21_13_capped_height_equals_the_painted_rows_for_every_cap() {
        let body = |n: usize| {
            (1..=n)
                .map(|i| format!("line{i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let texts = [
            format!("```rust\n{}\n```\n", body(45)),
            format!("> ```\n{}\n> ```\n", body(9).replace('\n', "\n> ")),
            format!("```\r\n{}\r\n```\r\n", body(7).replace('\n', "\r\n")),
            format!(
                "- item\n\n  ```\n{}\n  ```\n",
                body(6).replace('\n', "\n  ")
            ),
            "plain".to_owned(),
        ];
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        for text in texts {
            let mut turn = Turn::new("claude".into(), 1_700_000_000_000);
            turn.push_part(|id| TurnPart::Prose {
                id,
                text: text.clone(),
            });
            for cap in [None, Some(1), Some(3), Some(30)] {
                for width in [20, 40, 80] {
                    let height = expanded_turn_height_capped(
                        &turn,
                        &theme,
                        width,
                        cap,
                        crate::domain::models::ReasoningDisplay::default(),
                        false,
                    )
                    .height;
                    let mut sink = LinkSink::capped(false, cap);
                    let painted = render_expanded_turn(
                        &turn,
                        &theme,
                        width,
                        &clock,
                        None,
                        None,
                        None,
                        &mut sink,
                        crate::domain::models::ReasoningDisplay::default(),
                        None,
                        None,
                    )
                    .len();
                    // The paint adds the per-turn trailing rail row the height pass counts.
                    assert_eq!(height, painted, "{text:?} cap {cap:?} width {width}");
                }
            }
        }
    }

    /// Story 21.9 (AC1, AC7, K-3): for deterministic random part mixes, every
    /// width in `1..=130` and both reasoning displays, the height pass counts
    /// exactly the rows the paint makes, a live thinking row included.
    #[test]
    fn story21_9_height_equals_painted_rows_for_random_part_mixes() {
        use crate::domain::models::ReasoningDisplay;
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let mut seed: u64 = 0x2109;
        let mut next = move |bound: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % bound
        };
        let long = "a b c d e f g h i j k l m n o p q r s t u v w x y z ".repeat(4);
        let prose = [
            "short",
            long.as_str(),
            "```rust\nlet x = 1;\n```",
            "- item\n- item two\n\n> quoted line",
        ];
        let thoughts = [
            "weigh A against B",
            "first\n\nsecond paragraph with several words to wrap around a narrow pane",
            "```\ncode in thought\n```",
        ];
        for case in 0..40 {
            let mut turn = Turn::new("claude".into(), 0);
            for _ in 0..=next(5) {
                match next(8) {
                    0 | 1 => {
                        let text = prose[next(prose.len() as u64) as usize];
                        turn.push_part(|id| TurnPart::Prose {
                            id,
                            text: text.into(),
                        });
                    }
                    2..=4 => {
                        let text = thoughts[next(thoughts.len() as u64) as usize];
                        let facts = next(4);
                        turn.push_part(|id| TurnPart::Reasoning {
                            id,
                            text: text.into(),
                            duration_ms: (facts & 1 == 1).then_some(4_200),
                            tokens: (facts & 2 == 2).then_some(1_300),
                        });
                    }
                    5 => {
                        let call = turn.push_part(|id| TurnPart::ToolInvocation {
                            id,
                            tool: "Bash".into(),
                            args: serde_json::json!({"command": "ls"}),
                            status: InvocationStatus::Success,
                            started_at: 0,
                            ended_at: Some(1),
                        });
                        turn.push_part(|id| TurnPart::ToolResult {
                            id,
                            refs: call,
                            output: crate::domain::models::ToolOutput {
                                content: "out".into(),
                                is_error: false,
                                diff: crate::domain::models::WriteDiffState::NotAWrite,
                                images: Vec::new(),
                            },
                        });
                    }
                    6 => {
                        turn.push_part(|id| TurnPart::ToolInvocation {
                            id,
                            tool: "Bash".into(),
                            args: serde_json::json!({"command": "sleep 9"}),
                            status: InvocationStatus::Running,
                            started_at: 0,
                            ended_at: None,
                        });
                    }
                    _ => {
                        turn.push_part(|id| TurnPart::ProviderReplay {
                            id,
                            item: crate::domain::models::ProviderReplayItem {
                                provider: "p".into(),
                                model: "m".into(),
                                payload: std::sync::Arc::new(serde_json::json!({})),
                                scope: None,
                            },
                        });
                    }
                }
            }
            for display in [ReasoningDisplay::Folded, ReasoningDisplay::Expanded] {
                for live in [false, true] {
                    for width in 1..=130usize {
                        let height =
                            expanded_turn_height_capped(&turn, &theme, width, None, display, live)
                                .height;
                        let live_line = (live && width > 2).then(|| {
                            reasoning::live_line(&theme, width - 2, Some(0), 1_000, "abcd")
                        });
                        let painted = render_expanded_turn(
                            &turn,
                            &theme,
                            width,
                            &clock,
                            None,
                            None,
                            None,
                            &mut LinkSink::off(),
                            display,
                            live_line,
                            None,
                        )
                        .len();
                        assert_eq!(
                            height, painted,
                            "case {case} {display:?} live {live} width {width}: {:?}",
                            turn.parts
                        );
                    }
                }
            }
        }
    }

    /// Story 21.9 (D11, DF-297): a turn of replay/result parts only paints no
    /// rail and has no height; one prose part keeps its rail.
    #[test]
    fn story21_9_a_turn_with_nothing_to_paint_has_no_rail() {
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let mut replay_only = Turn::new("claude".into(), 0);
        replay_only.push_part(|id| TurnPart::ProviderReplay {
            id,
            item: crate::domain::models::ProviderReplayItem {
                provider: "p".into(),
                model: "m".into(),
                payload: std::sync::Arc::new(serde_json::json!({})),
                scope: None,
            },
        });
        for turn in [Turn::new("claude".into(), 0), replay_only] {
            let layout = expanded_turn_height(&turn, &theme, 80);
            assert_eq!(layout.height, 0);
            assert!(render_turn(&turn, &theme, 80, &clock).is_empty());
        }
        let mut one = Turn::new("claude".into(), 0);
        one.push_part(|id| TurnPart::Prose {
            id,
            text: "x".into(),
        });
        assert!(expanded_turn_height(&one, &theme, 80).height >= 2);
        assert!(!render_turn(&one, &theme, 80, &clock).is_empty());
    }

    /// Review P3: thinking precedes the answer in the message content, so the
    /// search counts its matches first; a folded (unpainted) part still counts
    /// and an expanded one is highlighted, keeping every prose ordinal true.
    #[test]
    fn story21_9_search_ordinals_count_thinking_that_precedes_the_answer() {
        use crate::domain::models::ReasoningDisplay;
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let mut turn = Turn::new("claude".into(), 0);
        turn.push_part(|id| TurnPart::Reasoning {
            id,
            text: "a needle in thought".into(),
            duration_ms: None,
            tokens: None,
        });
        turn.push_part(|id| TurnPart::Prose {
            id,
            text: "a needle in the answer".into(),
        });
        // `(row text, painted with the focused style)` of every highlighted match.
        let matches = |display: ReasoningDisplay, focused: usize| {
            let lines = render_expanded_turn(
                &turn,
                &theme,
                80,
                &clock,
                None,
                None,
                Some(("needle", Some(focused))),
                &mut LinkSink::off(),
                display,
                None,
                None,
            );
            let mut found = Vec::new();
            for line in &lines {
                for span in &line.spans {
                    if span.content == "needle" {
                        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                        found.push((text, span.style == theme.search_highlight_focused));
                    }
                }
            }
            found
        };
        // Folded: only the answer's match is painted, and it is ordinal 1.
        assert_eq!(
            matches(ReasoningDisplay::Folded, 1),
            [("│ a needle in the answer".to_owned(), true)]
        );
        assert_eq!(
            matches(ReasoningDisplay::Folded, 0),
            [("│ a needle in the answer".to_owned(), false)]
        );
        // Expanded: the thought is ordinal 0, the answer ordinal 1.
        let expanded = matches(ReasoningDisplay::Expanded, 1);
        assert_eq!(
            expanded,
            [
                ("│ a needle in thought".to_owned(), false),
                ("│ a needle in the answer".to_owned(), true)
            ]
        );
    }

    /// `render_message` with no link collection.
    #[allow(clippy::too_many_arguments)]
    fn render_msg<'a>(
        msg: &ChatMessage,
        width: usize,
        theme: &Theme,
        is_fork_point: bool,
        is_bookmarked: bool,
        search_query: Option<&str>,
        focused_match: Option<usize>,
        show_origin: bool,
    ) -> Vec<Line<'a>> {
        render_message(
            msg,
            width,
            theme,
            is_fork_point,
            is_bookmarked,
            search_query,
            focused_match,
            show_origin,
            &mut LinkSink::off(),
        )
    }
    fn make_prose(text: &str) -> TurnPart {
        TurnPart::Prose {
            id: PartId(0),
            text: text.to_string(),
        }
    }

    fn make_reasoning(text: &str) -> TurnPart {
        TurnPart::Reasoning {
            id: PartId(0),
            text: text.to_string(),
            duration_ms: None,
            tokens: None,
        }
    }

    fn make_tool(name: &str, status: InvocationStatus) -> TurnPart {
        let is_success = status == InvocationStatus::Success;
        TurnPart::ToolInvocation {
            id: PartId(0),
            tool: name.to_string(),
            args: serde_json::json!({}),
            status,
            started_at: 1_700_000_000_000,
            ended_at: if is_success {
                Some(1_700_000_005_000)
            } else {
                None
            },
        }
    }

    fn make_turn(parts: Vec<TurnPart>, stop_reason: Option<StopReason>) -> Turn {
        let mut turn = Turn::new("claude".into(), 1_700_000_000_000);
        turn.id = crate::domain::models::TurnId("test-turn".into());
        for part in parts {
            turn.push_part(|_id| part);
        }
        turn.stop_reason = stop_reason;
        turn
    }

    #[test]
    fn attached_render_routes_typed_withheld_input_to_legacy_and_turn_blocks() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut turn = Turn::new("claude".into(), 1_700_000_000_000);
        let part_id = turn.push_part(|id| TurnPart::ToolInvocation {
            id,
            tool: "Bash".into(),
            args: serde_json::json!({"command": "secret-command"}),
            status: InvocationStatus::Running,
            started_at: 1_700_000_000_000,
            ended_at: None,
        });
        let tool_id = tool_call_id_for(&turn.id, part_id);
        let tc = adapter_shim(&turn, &turn.parts[0], None);
        let theme = Theme::dark();
        for use_turn in [false, true] {
            let conversation = Conversation {
                id: "attached-withheld".into(),
                title: String::new(),
                messages: vec![ChatMessage {
                    id: turn.id.0.clone(),
                    role: MessageRole::Assistant,
                    tool_calls: vec![tc.clone()],
                    ..Default::default()
                }],
                turns: if use_turn { vec![turn.clone()] } else { vec![] },
                created_at: 0,
                updated_at: 0,
                last_response_at: None,
                session_id: None,
                usage: None,
                plans: HashMap::new(),
                fork_source: None,
                compaction: None,
                peer_row_controls: Default::default(),
                peer_row_revision: 0,
                effort: None,
                persist: Default::default(),
            };
            let mut tab = TabRenderState::default();
            for withheld in [
                Some(ToolInputWithheld::PeerTier),
                Some(ToolInputWithheld::TooLarge { bytes: 2_097_152 }),
                None,
            ] {
                let inputs = withheld
                    .map(|reason| HashMap::from([(tool_id.clone(), reason)]))
                    .unwrap_or_default();
                let mut terminal = Terminal::new(TestBackend::new(180, 24)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        render_attached(
                            frame,
                            area,
                            &conversation,
                            &StreamingState::default(),
                            &ViewState::default(),
                            &theme,
                            &mut tab,
                            &BTreeMap::new(),
                            &inputs,
                        );
                    })
                    .unwrap();
                let text = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                if let Some(withheld) = withheld {
                    assert!(text.contains(&withheld.notice()), "{text}");
                    assert!(!text.contains("secret-command"), "{text}");
                } else {
                    assert!(text.contains("secret-command"), "{text}");
                    assert!(!text.contains("input withheld"), "{text}");
                    assert!(!text.contains("input too large"), "{text}");
                }
            }
        }
    }

    // ── Story 19.9 A3: the cached layout carries one (start, id) per tool ──

    /// `tool_block_offsets` must hold exactly one entry per `ToolInvocation`,
    /// in part order, with the canonical mirror id — otherwise
    /// `find_focused_item` cannot name a block other than the first.
    ///
    /// Mutant (executed RED at Task 1): delete the
    /// `tool_block_offsets.push(...)` in the `ToolInvocation` arm.
    #[test]
    fn expanded_turn_layout_carries_one_tool_block_offset_per_invocation() {
        let mut turn = Turn::new("claude".into(), 1_700_000_000_000);
        turn.id = crate::domain::models::TurnId("t-off".into());
        let read_pid = turn.push_part(|id| TurnPart::ToolInvocation {
            id,
            tool: "Read".to_string(),
            args: serde_json::json!({}),
            status: InvocationStatus::Success,
            started_at: 1_700_000_000_000,
            ended_at: Some(1_700_000_001_000),
        });
        turn.push_part(|id| TurnPart::Prose {
            id,
            text: "between".to_string(),
        });
        let write_pid = turn.push_part(|id| TurnPart::ToolInvocation {
            id,
            tool: "Write".to_string(),
            args: serde_json::json!({}),
            status: InvocationStatus::Success,
            started_at: 1_700_000_002_000,
            ended_at: Some(1_700_000_003_000),
        });
        turn.stop_reason = Some(StopReason::EndTurn);

        let layout = expanded_turn_height(&turn, &Theme::dark(), 80);
        let ids: Vec<&str> = layout
            .tool_block_offsets
            .iter()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                tool_call_id_for(&turn.id, read_pid).as_str(),
                tool_call_id_for(&turn.id, write_pid).as_str(),
            ],
            "one entry per ToolInvocation, in part order, with the mirror id"
        );
        // Starts are the offsets `block_offsets` records for the same parts:
        // the tool arm pushes both from the same `height` value.
        assert_eq!(layout.tool_block_offsets[0].0, layout.block_offsets[0]);
        assert_eq!(layout.tool_block_offsets[1].0, layout.block_offsets[2]);
        assert!(
            layout.tool_block_offsets[0].0 < layout.tool_block_offsets[1].0,
            "offsets must be the blocks' STARTS, in increasing order: {:?}",
            layout.tool_block_offsets
        );
    }

    // ── AC2 / AC3: gutter_lines and inter_part_blank_lines ──

    #[test]
    fn gutter_lines_prefixes_every_line_with_accent() {
        let theme = Theme::dark();
        let input = vec![Line::from("hello"), Line::from("world")];
        let result = gutter_lines(input, &theme);
        assert_eq!(result.len(), 2);
        for line in &result {
            let combined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                combined.starts_with("│ "),
                "expected gutter prefix, got: {}",
                combined
            );
        }
    }

    #[test]
    fn inter_part_blank_lines_prose_to_tool_is_zero() {
        let prose = make_prose("x");
        let tool = make_tool("Read", InvocationStatus::Success);
        assert_eq!(inter_part_blank_lines(Some(&prose), &tool), 0);
    }

    #[test]
    fn inter_part_blank_lines_tool_to_prose_is_one() {
        let tool = make_tool("Read", InvocationStatus::Success);
        let prose = make_prose("x");
        assert_eq!(inter_part_blank_lines(Some(&tool), &prose), 1);
    }

    #[test]
    fn inter_part_blank_lines_tool_to_tool_is_zero() {
        let t1 = make_tool("Read", InvocationStatus::Success);
        let t2 = make_tool("Bash", InvocationStatus::Running);
        assert_eq!(inter_part_blank_lines(Some(&t1), &t2), 0);
    }

    #[test]
    fn inter_part_blank_lines_prose_to_prose_is_one() {
        let p1 = make_prose("a");
        let p2 = make_prose("b");
        assert_eq!(inter_part_blank_lines(Some(&p1), &p2), 1);
    }

    #[test]
    fn inter_part_blank_lines_none_is_zero() {
        let p = make_prose("x");
        assert_eq!(inter_part_blank_lines(None, &p), 0);
    }

    #[test]
    fn inter_part_blank_lines_reasoning_to_tool_is_zero() {
        let r = make_reasoning("think");
        let t = make_tool("Read", InvocationStatus::Success);
        assert_eq!(inter_part_blank_lines(Some(&r), &t), 0);
    }

    // ── AC8: effective_is_collapsed and default_collapse_predicate ──

    #[test]
    fn default_collapse_one_tool_turn_returns_false() {
        let turn = make_turn(
            vec![
                make_prose("x"),
                make_tool("Read", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        assert!(!default_collapse_predicate(&turn));
    }

    #[test]
    fn default_collapse_two_tool_turn_returns_false() {
        let turn = make_turn(
            vec![
                make_prose("x"),
                make_tool("Read", InvocationStatus::Success),
                make_tool("Grep", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        assert!(!default_collapse_predicate(&turn));
    }

    #[test]
    fn default_collapse_three_tool_dominant_returns_true() {
        // 3 tools, minimal prose → prose_lines = 0, tool_lines > 0 → collapse
        let turn = make_turn(
            vec![
                make_tool("Read", InvocationStatus::Success),
                make_tool("Grep", InvocationStatus::Success),
                make_tool("Bash", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        assert!(default_collapse_predicate(&turn));
    }

    #[test]
    fn default_collapse_three_tool_prose_dominant_returns_false() {
        // 3 tools, lots of prose → prose dominates, no collapse
        let turn = make_turn(
            vec![
                make_prose("a\nb\nc\nd\ne\nf\ng\nh\ni\nj"),
                make_tool("Read", InvocationStatus::Success),
                make_tool("Grep", InvocationStatus::Success),
                make_tool("Bash", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        assert!(!default_collapse_predicate(&turn));
    }

    #[test]
    fn story21_5_default_fold_preserves_full_body_estimates() {
        use crate::domain::models::{NotCapturedReason, ToolOutput, WriteDiffState};

        for (name, args, diff, content, is_error, status, full_height) in [
            (
                "Bash",
                serde_json::json!({}),
                WriteDiffState::NotAWrite,
                "one\ntwo\nthree",
                false,
                InvocationStatus::Success,
                6,
            ),
            (
                "Bash",
                serde_json::json!({}),
                WriteDiffState::NotAWrite,
                "",
                false,
                InvocationStatus::Success,
                3,
            ),
            (
                "Edit",
                serde_json::json!({"old_string": "a\nb", "new_string": "a\nc"}),
                WriteDiffState::NotAWrite,
                "edited",
                false,
                InvocationStatus::Success,
                6,
            ),
            (
                "Write",
                serde_json::json!({"content": "a\nb"}),
                WriteDiffState::NewFile,
                "wrote",
                false,
                InvocationStatus::Success,
                5,
            ),
            (
                "Write",
                serde_json::json!({"content": ""}),
                WriteDiffState::Diff {
                    lines: vec![],
                    more: 0,
                },
                "",
                false,
                InvocationStatus::Success,
                4,
            ),
            (
                "Write",
                serde_json::json!({"content": "new"}),
                WriteDiffState::NotCaptured {
                    reason: NotCapturedReason::NoActiveCheckpoint,
                },
                "wrote",
                false,
                InvocationStatus::Success,
                4,
            ),
            (
                "Bash",
                serde_json::json!({}),
                WriteDiffState::NotAWrite,
                "failed\nagain",
                true,
                InvocationStatus::Error,
                3,
            ),
            (
                "Bash",
                serde_json::json!({}),
                WriteDiffState::NotAWrite,
                "stale\noutput",
                false,
                InvocationStatus::Cancelled,
                1,
            ),
        ] {
            for prose_lines in [3 * full_height - 1, 3 * full_height] {
                let mut turn = Turn::new("claude".into(), 0);
                turn.push_part(|id| TurnPart::Prose {
                    id,
                    text: "\n".repeat(prose_lines),
                });
                for _ in 0..3 {
                    let invocation = turn.push_part(|id| TurnPart::ToolInvocation {
                        id,
                        tool: name.into(),
                        args: args.clone(),
                        status: status.clone(),
                        started_at: 0,
                        ended_at: Some(1),
                    });
                    turn.push_part(|id| TurnPart::ToolResult {
                        id,
                        refs: invocation,
                        output: ToolOutput {
                            content: content.into(),
                            is_error,
                            diff: diff.clone(),
                            images: vec![],
                        },
                    });
                }
                turn.stop_reason = Some(StopReason::EndTurn);
                assert_eq!(
                    default_collapse_predicate(&turn),
                    prose_lines < 3 * full_height,
                    "{name}: {status:?}, prose_lines={prose_lines}",
                );
            }
        }
    }

    #[test]
    fn effective_is_collapsed_running_turn_returns_false() {
        let turn = make_turn(
            vec![
                make_prose("x"),
                make_tool("Read", InvocationStatus::Running),
            ],
            None,
        );
        assert!(!effective_is_collapsed(&turn, &ViewState::default()));
    }

    #[test]
    fn effective_is_collapsed_error_invocation_returns_false() {
        let turn = make_turn(
            vec![make_prose("x"), make_tool("Bash", InvocationStatus::Error)],
            Some(StopReason::EndTurn),
        );
        assert!(!effective_is_collapsed(&turn, &ViewState::default()));
    }

    #[test]
    fn effective_is_collapsed_user_explicit_collapsed_returns_true() {
        let turn = make_turn(
            vec![
                make_prose("long prose here that should dominate"),
                make_prose("more prose content"),
                make_tool("Read", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let mut vs = ViewState::default();
        vs.collapsed.insert(turn.id.clone(), true);
        assert!(effective_is_collapsed(&turn, &vs));
    }

    #[test]
    fn effective_is_collapsed_user_explicit_expanded_returns_false() {
        let turn = make_turn(
            vec![
                make_tool("Read", InvocationStatus::Success),
                make_tool("Grep", InvocationStatus::Success),
                make_tool("Bash", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let mut vs = ViewState::default();
        vs.collapsed.insert(turn.id.clone(), false);
        assert!(!effective_is_collapsed(&turn, &vs));
    }

    #[test]
    fn effective_is_collapsed_predicate_is_frame_stable() {
        let turn = make_turn(
            vec![
                make_tool("Read", InvocationStatus::Success),
                make_tool("Grep", InvocationStatus::Success),
                make_tool("Bash", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let vs = ViewState::default();
        let r1 = effective_is_collapsed(&turn, &vs);
        let r2 = effective_is_collapsed(&turn, &vs);
        assert_eq!(r1, r2);
    }

    #[test]
    fn effective_is_collapsed_cancelled_respects_user_collapse() {
        let turn = make_turn(
            vec![
                make_prose("x"),
                make_tool("Bash", InvocationStatus::Cancelled),
            ],
            Some(StopReason::EndTurn),
        );
        let mut vs = ViewState::default();
        vs.collapsed.insert(turn.id.clone(), true);
        assert!(effective_is_collapsed(&turn, &vs));
    }

    // ── AC7: truncate_with_ellipsis ──

    #[test]
    fn truncate_with_ellipsis_short_text_no_ellipsis() {
        let result = truncate_with_ellipsis("hello", 80);
        assert_eq!(result, "hello");
        assert!(!result.contains('…'));
    }

    #[test]
    fn truncate_with_ellipsis_long_text_appends_ellipsis() {
        let long = "a".repeat(100);
        let result = truncate_with_ellipsis(&long, 10);
        assert!(result.ends_with('…'));
        use unicode_width::UnicodeWidthStr;
        assert!(result.width() <= 10);
    }

    #[test]
    fn truncate_with_ellipsis_zero_max_width_returns_empty() {
        assert_eq!(truncate_with_ellipsis("x", 0), "");
    }

    #[test]
    fn truncate_with_ellipsis_exact_fit_no_ellipsis() {
        // "abc" has width 3, max=3 → no truncation, no ellipsis
        assert_eq!(truncate_with_ellipsis("abc", 3), "abc");
    }

    // ── AC4: first_prose_sentence ──

    #[test]
    fn first_prose_sentence_finds_period_boundary() {
        let turn = make_turn(
            vec![make_prose("Hello world. More text.")],
            Some(StopReason::EndTurn),
        );
        assert_eq!(first_prose_sentence(&turn), "Hello world.");
    }

    #[test]
    fn first_prose_sentence_exclamation_boundary() {
        let turn = make_turn(vec![make_prose("Wow! Indeed.")], Some(StopReason::EndTurn));
        assert_eq!(first_prose_sentence(&turn), "Wow!");
    }

    #[test]
    fn first_prose_sentence_question_boundary() {
        let turn = make_turn(vec![make_prose("Why? Because.")], Some(StopReason::EndTurn));
        assert_eq!(first_prose_sentence(&turn), "Why?");
    }

    #[test]
    fn first_prose_sentence_no_boundary_returns_all() {
        let turn = make_turn(
            vec![make_prose("no punctuation at all")],
            Some(StopReason::EndTurn),
        );
        assert_eq!(first_prose_sentence(&turn), "no punctuation at all");
    }

    #[test]
    fn first_prose_sentence_empty_prose_returns_empty() {
        let turn = make_turn(vec![make_prose("")], Some(StopReason::EndTurn));
        assert_eq!(first_prose_sentence(&turn), "");
    }

    #[test]
    fn first_prose_sentence_no_prose_part_returns_empty() {
        let turn = make_turn(
            vec![make_tool("Read", InvocationStatus::Success)],
            Some(StopReason::EndTurn),
        );
        assert_eq!(first_prose_sentence(&turn), "");
    }

    // ── AC5: spinner rendering ──

    #[test]
    fn current_braille_frame_cycles_with_clock_frame() {
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let f0 = crate::domain::clock::current_braille_frame(&clock);
        assert_eq!(f0, BRAILLE_FRAMES[0]);
    }

    // ── AC5: running invocation rail rendered, others not ──

    #[test]
    fn running_invocation_renders_rail() {
        let turn = make_turn(
            vec![
                make_prose("Testing."),
                make_tool("Read", InvocationStatus::Running),
            ],
            None,
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let lines = render_turn(&turn, &theme, 80, &clock);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            text.contains("Read"),
            "expected tool name in output: {}",
            text
        );
        let has_spinner = BRAILLE_FRAMES.iter().any(|&f| text.contains(f));
        assert!(has_spinner, "expected spinner glyph: {}", text);
    }

    #[test]
    fn success_invocation_renders_no_rail() {
        let turn = make_turn(
            vec![
                make_prose("Done."),
                make_tool("Read", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let lines = render_turn(&turn, &theme, 80, &clock);
        let rail_text: String = lines
            .iter()
            .filter(|l| l.spans.iter().any(|s| s.content.contains("⠋")))
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            rail_text.is_empty(),
            "expected no spinner rail for success: {}",
            rail_text
        );
    }

    // ── AC3: spacing in rendered output ──

    #[test]
    fn spacing_prose_to_tool_is_zero_blank_lines() {
        let turn = make_turn(
            vec![
                make_prose("Reading file."),
                make_tool("Bash", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let lines = render_turn(&turn, &theme, 80, &clock);
        // Verify both prose and tool are present, and tool comes after prose
        let all_text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            all_text.contains("Reading file"),
            "prose not found in: {}",
            all_text
        );
        assert!(all_text.contains("Bash"), "tool not found in: {}", all_text);
        let prose_pos = all_text.find("Reading file").unwrap();
        let tool_pos = all_text.find("Bash").unwrap();
        assert!(
            tool_pos >= prose_pos,
            "tool before prose: prose={}, tool={}",
            prose_pos,
            tool_pos
        );
    }

    // ── AC10: started_at zero sentinel ──

    #[test]
    fn legacy_invocation_with_started_at_zero_omits_elapsed_in_shim() {
        let mut turn = make_turn(vec![], Some(StopReason::EndTurn));
        // Manually create an invocation with started_at=0 (sentinel)
        turn.parts.push(TurnPart::ToolInvocation {
            id: PartId(0),
            tool: "Read".into(),
            args: serde_json::json!({}),
            status: InvocationStatus::Success,
            started_at: 0,
            ended_at: Some(1),
        });
        let ci = adapter_shim(&turn, &turn.parts[0], None);
        // started_at=0 should map to None (omit elapsed)
        assert_eq!(ci.started_at_ms, None);
    }

    // ── AC2: expanded turn renders gutter ──

    #[test]
    fn expanded_turn_renders_gutter_on_every_line() {
        let turn = make_turn(
            vec![
                make_prose("Hello."),
                make_tool("Read", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let lines = render_turn(&turn, &theme, 80, &clock);
        // Every non-empty line should start with the gutter
        for line in &lines {
            if line.spans.is_empty() {
                continue;
            }
            let combined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            if !combined.trim().is_empty() {
                assert!(combined.starts_with('│'), "missing gutter: {}", combined);
            }
        }
    }

    // ── AC4: collapsed turn renders summary ──

    #[test]
    fn collapsed_turn_renders_summary_line() {
        let turn = make_turn(
            vec![
                make_prose("Hello world."),
                make_tool("Read", InvocationStatus::Success),
                make_tool("Grep", InvocationStatus::Success),
                make_tool("Bash", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let mut vs = ViewState::default();
        vs.collapsed.insert(turn.id.clone(), true);
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let lines = render_collapsed_turn(&turn, &vs, &theme, 80, &clock, None);
        assert_eq!(lines.len(), 1);
        let combined: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            combined.contains('▸'),
            "missing collapse glyph: {}",
            combined
        );
        assert!(
            combined.contains("tools"),
            "missing tools label: {}",
            combined
        );
    }

    #[test]
    fn collapsed_turn_with_error_shows_error_badge() {
        let turn = make_turn(
            vec![
                make_prose("Ops."),
                make_tool("Bash", InvocationStatus::Error),
                make_tool("Read", InvocationStatus::Success),
                make_tool("Grep", InvocationStatus::Success),
            ],
            Some(StopReason::EndTurn),
        );
        let mut vs = ViewState::default();
        vs.collapsed.insert(turn.id.clone(), true);
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let lines = render_collapsed_turn(&turn, &vs, &theme, 80, &clock, None);
        let combined: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(combined.contains('✗'), "missing error badge: {}", combined);
    }

    // ── Edge cases ──

    #[test]
    fn expanded_turn_zero_width_returns_empty() {
        let turn = make_turn(vec![make_prose("x")], Some(StopReason::EndTurn));
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let lines = render_turn(&turn, &theme, 0, &clock);
        assert!(lines.is_empty());
    }

    // ── Height-cache paired-call helper tests (Story 16-5) ──

    #[test]
    fn toggle_turn_fold_invalidates_turn_cache() {
        let turn = make_turn(vec![make_prose("hello")], Some(StopReason::EndTurn));
        let mut view_state = ViewState::default();
        let mut tab_render_state = TabRenderState::default();
        let key = crate::adapters::tui::state::HeightKey {
            turn_id: turn.id.clone(),
            expansion: true,
            summary_tier: SummaryTier::Tier1,
            terminal_width: 80,
        };
        tab_render_state.height_cache.set(
            key.clone(),
            CachedTurnLayout {
                height: 5,
                block_offsets: vec![],
                tool_block_offsets: vec![],
                md_block_offsets: vec![],
                reasoning_offsets: vec![],
            },
        );
        assert!(tab_render_state.height_cache.get(&key).is_some());

        toggle_turn_fold(&mut view_state, &mut tab_render_state, &turn.id);

        assert!(tab_render_state.height_cache.get(&key).is_none());
        assert!(view_state.is_collapsed(&turn));
    }

    #[test]
    fn set_summary_tier_invalidates_all_cache() {
        let mut view_state = ViewState::default();
        let mut tab_render_state = TabRenderState::default();
        let key = crate::adapters::tui::state::HeightKey {
            turn_id: crate::domain::models::TurnId("t1".into()),
            expansion: false,
            summary_tier: SummaryTier::Tier1,
            terminal_width: 80,
        };
        tab_render_state.height_cache.set(
            key.clone(),
            CachedTurnLayout {
                height: 1,
                block_offsets: vec![],
                tool_block_offsets: vec![],
                md_block_offsets: vec![],
                reasoning_offsets: vec![],
            },
        );
        assert!(tab_render_state.height_cache.get(&key).is_some());

        set_summary_tier(&mut view_state, &mut tab_render_state, SummaryTier::Tier2);

        assert!(tab_render_state.height_cache.get(&key).is_none());
        assert_eq!(view_state.summary_tier, SummaryTier::Tier2);
    }

    #[test]
    fn expanded_turn_height_returns_clock_independent_layout() {
        let turn = make_turn(
            vec![make_prose("line one\nline two")],
            Some(StopReason::EndTurn),
        );
        let theme = Theme::dark();
        let layout = expanded_turn_height(&turn, &theme, 80);
        assert!(layout.height > 0);
        // Clock-independent: no clock parameter in signature
    }

    #[test]
    fn collapsed_turn_height_returns_one() {
        let turn = make_turn(
            vec![make_prose("line one\nline two")],
            Some(StopReason::EndTurn),
        );
        let view_state = ViewState::default();
        let theme = Theme::dark();
        let layout = collapsed_turn_height(&turn, &view_state, &theme, 80);
        assert_eq!(layout.height, 1);
        assert!(layout.block_offsets.is_empty());
    }

    #[test]
    fn height_key_width_change_produces_different_cache_entries() {
        let mut cache = crate::adapters::tui::state::HeightCache::default();
        let turn_id = crate::domain::models::TurnId("t1".into());
        let key_w80 = crate::adapters::tui::state::HeightKey {
            turn_id: turn_id.clone(),
            expansion: true,
            summary_tier: SummaryTier::Tier1,
            terminal_width: 80,
        };
        let key_w40 = crate::adapters::tui::state::HeightKey {
            turn_id: turn_id.clone(),
            expansion: true,
            summary_tier: SummaryTier::Tier1,
            terminal_width: 40,
        };
        cache.set(
            key_w80.clone(),
            CachedTurnLayout {
                height: 5,
                block_offsets: vec![],
                tool_block_offsets: vec![],
                md_block_offsets: vec![],
                reasoning_offsets: vec![],
            },
        );
        cache.set(
            key_w40.clone(),
            CachedTurnLayout {
                height: 8,
                block_offsets: vec![],
                tool_block_offsets: vec![],
                md_block_offsets: vec![],
                reasoning_offsets: vec![],
            },
        );
        assert_eq!(cache.get(&key_w80).unwrap().height, 5);
        assert_eq!(cache.get(&key_w40).unwrap().height, 8);
    }

    #[serial_test::serial]
    #[test]
    fn cache_metrics_miss_increments_on_uncached_turn() {
        crate::adapters::tui::widgets::chat_pane::height_cache::metrics::reset();
        let cache = crate::adapters::tui::state::HeightCache::default();
        let key = crate::adapters::tui::state::HeightKey {
            turn_id: crate::domain::models::TurnId("t1".into()),
            expansion: true,
            summary_tier: SummaryTier::Tier1,
            terminal_width: 80,
        };
        // Miss: get on empty cache
        let _ = cache.get(&key);
        let (_, misses) =
            crate::adapters::tui::widgets::chat_pane::height_cache::metrics::snapshot();
        assert_eq!(
            misses, 0,
            "metrics only count render-path misses, not raw cache.get misses"
        );
    }

    // ── AC11: expanded_turn_height parity tests (10 fixtures) ──

    #[test]
    fn parity_empty_turn() {
        let turn = make_turn(vec![], Some(StopReason::EndTurn));
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let cached = expanded_turn_height(&turn, &theme, 80);
        let rendered = render_turn(&turn, &theme, 80, &clock).len();
        assert_eq!(cached.height, rendered, "parity: empty turn");
        // Story 21.9 D11 (DF-297): an empty turn paints no rail and has no height.
        assert_eq!(cached.height, 0);
    }

    #[test]
    fn parity_single_prose_part() {
        let turn = make_turn(vec![make_prose("Hello world")], Some(StopReason::EndTurn));
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let cached = expanded_turn_height(&turn, &theme, 80);
        let rendered = render_turn(&turn, &theme, 80, &clock).len();
        assert_eq!(cached.height, rendered, "parity: single prose");
    }

    #[test]
    fn parity_prose_with_inter_part_blank() {
        let turn = make_turn(
            vec![
                make_prose("First paragraph"),
                make_prose("Second paragraph"),
            ],
            Some(StopReason::EndTurn),
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let cached = expanded_turn_height(&turn, &theme, 80);
        let rendered = render_turn(&turn, &theme, 80, &clock).len();
        assert_eq!(cached.height, rendered, "parity: prose + inter-part blank");
    }

    #[test]
    fn parity_running_tool_with_rail() {
        let turn = make_turn(
            vec![
                make_prose("Running a tool..."),
                make_tool("Read", InvocationStatus::Running),
            ],
            None, // stop_reason = None → running turn
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let cached = expanded_turn_height(&turn, &theme, 80);
        let rendered = render_turn(&turn, &theme, 80, &clock).len();
        assert_eq!(cached.height, rendered, "parity: running tool with rail");
        // Should include per-Running rail addend
        assert!(cached.height > 0);
    }

    #[test]
    fn parity_completed_tool_compact() {
        let mut turn = Turn::new("claude".into(), 1_700_000_000_000);
        turn.push_part(|id| TurnPart::Prose {
            id,
            text: "Done.".into(),
        });
        let invocation = turn.push_part(|id| TurnPart::ToolInvocation {
            id,
            tool: "Read".into(),
            args: serde_json::json!({}),
            status: InvocationStatus::Success,
            started_at: 1_700_000_000_000,
            ended_at: Some(1_700_000_005_000),
        });
        turn.push_part(|id| TurnPart::ToolResult {
            id,
            refs: invocation,
            output: crate::domain::models::ToolOutput {
                content: "completed\nmultiline\noutput".into(),
                is_error: false,
                diff: crate::domain::models::WriteDiffState::NotAWrite,
                images: vec![],
            },
        });
        turn.stop_reason = Some(StopReason::EndTurn);
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let cached = expanded_turn_height(&turn, &theme, 80);
        let lines = render_turn(&turn, &theme, 80, &clock);
        assert_eq!(cached.height, lines.len(), "parity: completed tool compact");
        assert!(
            !lines
                .iter()
                .any(|line| line.to_string().contains("multiline")),
            "successful output belongs only to the inspector",
        );
    }

    #[test]
    fn parity_multi_part_mixed_prose_tool_prose() {
        let turn = make_turn(
            vec![
                make_prose("Intro."),
                make_tool("Read", InvocationStatus::Success),
                make_prose("Outro."),
            ],
            Some(StopReason::EndTurn),
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let cached = expanded_turn_height(&turn, &theme, 80);
        let rendered = render_turn(&turn, &theme, 80, &clock).len();
        assert_eq!(cached.height, rendered, "parity: mixed prose-tool-prose");
    }

    #[test]
    fn parity_trailing_rail_after_running() {
        let turn = make_turn(vec![make_tool("Read", InvocationStatus::Running)], None);
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();
        let cached = expanded_turn_height(&turn, &theme, 80);
        let rendered = render_turn(&turn, &theme, 80, &clock).len();
        assert_eq!(
            cached.height, rendered,
            "parity: trailing rail after running"
        );
    }

    /// Fixture 8: Spinner digit-cliff — elapsed crosses 9.9s → 10.0s.
    /// Keeps the tool row's ` · {elapsed}` height-stable
    /// across the width-cliff where elapsed string gains a digit.
    #[test]
    fn parity_spinner_elapsed_digit_cliff() {
        let turn = make_turn(
            vec![
                make_prose("Working..."),
                make_tool("Read", InvocationStatus::Running),
            ],
            None,
        );
        let clock_9s = MockClock::at_wall_ms(1_700_000_000_000);
        clock_9s.set_wall_anchor_ms(1_700_000_009_000); // 9s elapsed
        let clock_10s = MockClock::at_wall_ms(1_700_000_000_000);
        clock_10s.set_wall_anchor_ms(1_700_000_010_000); // 10s elapsed

        let theme = Theme::dark();

        let cached_9s = expanded_turn_height(&turn, &theme, 80);
        let rendered_9s = render_turn(&turn, &theme, 80, &clock_9s).len();
        let cached_10s = expanded_turn_height(&turn, &theme, 80);
        let rendered_10s = render_turn(&turn, &theme, 80, &clock_10s).len();

        assert_eq!(cached_9s.height, rendered_9s, "parity: 9.9s elapsed");
        assert_eq!(cached_10s.height, rendered_10s, "parity: 10.0s elapsed");
        // Height must be stable across the digit cliff (clock-independent)
        assert_eq!(
            cached_9s.height, cached_10s.height,
            "spinner digit-cliff must not change height"
        );
    }

    /// AC6: Spinner ticks do NOT invalidate cache — strict equality.
    /// Exercises the full render+HeightCache path: warm cache, advance clock
    /// frames, render again, assert actual cache keys and layouts unchanged.
    #[test]
    fn spinner_tick_strict_equality() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let turn = make_turn(
            vec![
                make_prose("Running..."),
                make_tool("Read", InvocationStatus::Running),
            ],
            None,
        );
        let conversation = Conversation {
            id: "test-spinner".into(),
            title: String::new(),
            messages: vec![ChatMessage {
                id: "test-turn".into(),
                role: MessageRole::Assistant,
                content: String::new(),
                content_blocks: vec![],
                tool_calls: vec![],
                created_at: 1_700_000,
                token_count: None,
                stop_reason: None,
                synthetic: false,
                images: vec![],
                origin: crate::domain::models::ChannelKind::Terminal,
                authorship: crate::domain::models::Authorship::HumanWritten,
                send_authorization: crate::domain::models::SendAuthorization::Unknown,
                retracted_at_ms: None,
                history_source: Default::default(),
            }],
            turns: vec![turn.clone()],
            created_at: 0,
            updated_at: 0,
            last_response_at: None,
            session_id: None,
            usage: None,
            plans: HashMap::new(),
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        };
        let theme = Theme::dark();
        let streaming = StreamingState::default();
        let mut tab_render_state = TabRenderState::default();

        // Warm render: populates cache
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let _ = render_with_search(
                    frame,
                    Rect::new(0, 0, 80, 24),
                    &conversation,
                    None,
                    &streaming,
                    &ViewState::default(),
                    &MockClock::at_wall_ms(1_700_000_000_000),
                    0,
                    true,
                    &theme,
                    &mut tab_render_state,
                    &BTreeMap::new(),
                    None,
                    None,
                    &[],
                    &[],
                    None,
                    None, // liveness
                    None, // open_prose
                    ToolFocus::default(),
                );
            })
            .unwrap();

        let entries = tab_render_state.height_cache.entries.clone();
        assert!(!entries.is_empty(), "warm render must populate cache");

        // Re-render with clock advanced (frame 7: different spinner glyph)
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let clock2 = MockClock::at_wall_ms(1_700_000_000_000);
        clock2.set_wall_anchor_ms(1_700_000_000_560); // frame 7 (7×80ms)
        terminal
            .draw(|frame| {
                let _ = render_with_search(
                    frame,
                    Rect::new(0, 0, 80, 24),
                    &conversation,
                    None,
                    &streaming,
                    &ViewState::default(),
                    &clock2,
                    0,
                    true,
                    &theme,
                    &mut tab_render_state,
                    &BTreeMap::new(),
                    None,
                    None,
                    &[],
                    &[],
                    None,
                    None, // liveness
                    None, // open_prose
                    ToolFocus::default(),
                );
            })
            .unwrap();
        assert_eq!(
            tab_render_state.height_cache.entries, entries,
            "spinner tick must not change cache entries"
        );

        // Re-render with clock advanced further (frame 11)
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let clock3 = MockClock::at_wall_ms(1_700_000_000_000);
        clock3.set_wall_anchor_ms(1_700_000_000_880); // frame 11 (11×80ms)
        terminal
            .draw(|frame| {
                let _ = render_with_search(
                    frame,
                    Rect::new(0, 0, 80, 24),
                    &conversation,
                    None,
                    &streaming,
                    &ViewState::default(),
                    &clock3,
                    0,
                    true,
                    &theme,
                    &mut tab_render_state,
                    &BTreeMap::new(),
                    None,
                    None,
                    &[],
                    &[],
                    None,
                    None, // liveness
                    None, // open_prose
                    ToolFocus::default(),
                );
            })
            .unwrap();
        assert_eq!(
            tab_render_state.height_cache.entries, entries,
            "spinner tick must not change cache entries (second frame)"
        );
    }

    /// AC11: Width-parameterized parity (79, 80, 81)
    #[test]
    fn parity_width_79_80_81() {
        let turn = make_turn(
            vec![make_prose(
                "This is a line that may wrap differently at width boundaries.",
            )],
            Some(StopReason::EndTurn),
        );
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let theme = Theme::dark();

        for width in [79, 80, 81] {
            let cached = expanded_turn_height(&turn, &theme, width);
            let rendered = render_turn(&turn, &theme, width, &clock).len();
            assert_eq!(cached.height, rendered, "parity fail: width={}", width);
        }
    }

    /// Block boundaries match render offsets with a compact tool header.
    #[test]
    fn block_boundaries_match_render_offsets_with_compact_tool() {
        let turn = make_turn(
            vec![
                make_prose("Before tool."),
                make_tool("Read", InvocationStatus::Success),
                make_prose("After tool."),
            ],
            Some(StopReason::EndTurn),
        );
        let theme = Theme::dark();

        let layout = expanded_turn_height(&turn, &theme, 80);

        // block_offsets should have 3 entries (prose, tool, prose)
        assert_eq!(layout.block_offsets.len(), 3, "expected 3 block offsets");

        // Render and verify cumulative offsets
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let lines = render_turn(&turn, &theme, 80, &clock);

        // The first block offset should be 0 (start of turn)
        assert_eq!(layout.block_offsets[0], 0, "first block should start at 0");

        // Total height should match rendered line count
        assert_eq!(
            layout.height,
            lines.len(),
            "height must match rendered line count"
        );
    }

    // ── build_layout_metrics unit tests (S16.6 Task 0.3) ──

    #[test]
    fn build_layout_metrics_handles_empty_conversation() {
        let conversation = Conversation {
            id: "empty".to_string(),
            title: String::new(),
            messages: vec![],
            turns: vec![],
            created_at: 0,
            updated_at: 0,
            last_response_at: None,
            session_id: None,
            usage: None,
            plans: std::collections::HashMap::new(),
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        };
        let view_state = ViewState::default();
        let mut trs = TabRenderState::default();
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(0);

        let layout = build_layout_metrics(
            &conversation,
            &view_state,
            &mut trs,
            &theme,
            80,
            24,
            &clock,
            &[],
        );

        assert_eq!(layout.total_content_height, 0);
        assert!(layout.turn_top_offsets.is_empty());
        assert_eq!(layout.focused_turn_top, None);
        assert_eq!(layout.viewport_height, 24);
    }

    #[test]
    fn build_layout_metrics_returns_correct_turn_top_offsets() {
        let mut turn1 = Turn::new("claude-3".to_string(), 1000);
        turn1.stop_reason = Some(StopReason::EndTurn);
        turn1.push_part(|id| TurnPart::Prose {
            id,
            text: "Hello world".to_string(),
        });
        let turn2 = Turn::user("User message".to_string(), 2000);

        let conversation = Conversation {
            id: "test".to_string(),
            title: String::new(),
            messages: vec![],
            turns: vec![turn1.clone(), turn2],
            created_at: 0,
            updated_at: 0,
            last_response_at: None,
            session_id: None,
            usage: None,
            plans: std::collections::HashMap::new(),
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        };
        let view_state = ViewState::default();
        let mut trs = TabRenderState::default();
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(0);
        let layout = build_layout_metrics(
            &conversation,
            &view_state,
            &mut trs,
            &theme,
            80,
            24,
            &clock,
            &[],
        );

        assert!(!layout.turn_top_offsets.is_empty(), "should have entries");
        // First turn at offset 0
        assert_eq!(layout.turn_top_offsets[0], (turn1.id.clone(), 0));
        // Second turn at some positive offset (after first turn's height)
        assert!(
            layout.turn_top_offsets[1].1 > 0,
            "second turn should be after first"
        );
        assert!(layout.total_content_height > 0);
    }

    #[test]
    fn build_layout_metrics_focused_turn_top_matches_focused_turn() {
        let mut turn1 = Turn::new("claude-3".to_string(), 1000);
        turn1.stop_reason = Some(StopReason::EndTurn);
        turn1.push_part(|id| TurnPart::Prose {
            id,
            text: "First assistant".to_string(),
        });
        let mut turn2 = Turn::new("claude-3".to_string(), 2000);
        turn2.stop_reason = Some(StopReason::EndTurn);
        turn2.push_part(|id| TurnPart::Prose {
            id,
            text: "Second assistant".to_string(),
        });

        let conversation = Conversation {
            id: "test".to_string(),
            title: String::new(),
            messages: vec![],
            turns: vec![turn1.clone(), turn2.clone()],
            created_at: 0,
            updated_at: 0,
            last_response_at: None,
            session_id: None,
            usage: None,
            plans: std::collections::HashMap::new(),
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        };
        let mut view_state = ViewState::default();
        view_state.set_focused_turn(Some(turn2.id.clone()));

        let mut trs = TabRenderState::default();
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(0);
        let layout = build_layout_metrics(
            &conversation,
            &view_state,
            &mut trs,
            &theme,
            80,
            24,
            &clock,
            &[],
        );

        assert_eq!(layout.focused_turn_top, Some(layout.turn_top_offsets[1].1));
    }
    #[test]
    fn agent_composed_height_invariant_matches_rendered_lines() {
        let message = crate::domain::models::ChatMessage {
            role: MessageRole::Assistant,
            content: "generated response".to_owned(),
            authorship: crate::domain::models::Authorship::AgentComposed,
            send_authorization: crate::domain::models::SendAuthorization::Automatic,
            ..Default::default()
        };
        let theme = Theme::dark();
        let rendered = render_msg(&message, 80, &theme, false, false, None, None, false);
        let computed = compute_message_height(MessageHeightParams {
            content: &message.content,
            role: MessageRole::Assistant,
            has_error: false,
            is_cancelled: false,
            auto_sent_marker: true,
            peer_derived: false,
            width: 80,
            theme: &theme,
        });
        assert_eq!(
            rendered.len(),
            computed,
            "the virtual-scroll invariant: every rendered line is counted"
        );
        let plain = render_msg(
            &crate::domain::models::ChatMessage {
                role: MessageRole::Assistant,
                content: "generated response".to_owned(),
                ..Default::default()
            },
            80,
            &theme,
            false,
            false,
            None,
            None,
            false,
        );
        assert_eq!(
            plain.len() + 1,
            rendered.len(),
            "the marker is exactly one line"
        );
    }

    #[test]
    fn provenance_content_changes_height_cache_hash_and_preserves_layout_invariant() {
        let plain = crate::domain::models::ChatMessage {
            role: MessageRole::User,
            content: "peer message".to_owned(),
            ..Default::default()
        };
        let surfaced = crate::domain::models::ChatMessage {
            content: "peer message\nresponse: notify-and-wait · via default\nnotification: queue · via default"
                .to_owned(),
            ..plain.clone()
        };
        assert_ne!(
            hash_message_content(&plain),
            hash_message_content(&surfaced)
        );
        let other_role = crate::domain::models::ChatMessage {
            role: MessageRole::Assistant,
            ..plain.clone()
        };
        assert_ne!(
            hash_message_content(&plain),
            hash_message_content(&other_role)
        );

        let theme = Theme::dark();
        let rendered = render_msg(&surfaced, 80, &theme, false, false, None, None, false);
        let computed = compute_message_height(MessageHeightParams {
            content: &surfaced.content,
            role: surfaced.role,
            has_error: false,
            is_cancelled: false,
            auto_sent_marker: false,
            peer_derived: false,
            width: 80,
            theme: &theme,
        });
        assert_eq!(rendered.len(), computed);
        assert!(
            computed
                > compute_message_height(MessageHeightParams {
                    content: &plain.content,
                    role: plain.role,
                    has_error: false,
                    is_cancelled: false,
                    auto_sent_marker: false,
                    peer_derived: false,
                    width: 80,
                    theme: &theme,
                })
        );
    }

    #[test]
    fn context_meta_labels_carry_no_control_characters() {
        let message = crate::domain::models::ChatMessage {
            role: MessageRole::User,
            content: "<file path=\"a\u{1b}b\tc\">\n<![CDATA[x]]>\n</file>\n\n\
                      <command name=\"r\u{7}v\">\n<![CDATA[y]]>\n</command>\n\nhi"
                .to_owned(),
            ..Default::default()
        };
        let theme = Theme::dark();
        let rendered = render_msg(&message, 80, &theme, false, false, None, None, false);
        let rows: Vec<String> = rendered.iter().map(ToString::to_string).collect();
        assert!(rows.iter().any(|row| row.contains("[file] ab")), "{rows:?}");
        assert!(
            rows.iter().any(|row| row.contains("[command] rv")),
            "{rows:?}"
        );
        for line in &rendered {
            for span in &line.spans {
                assert!(!span.content.chars().any(char::is_control), "{span:?}");
            }
        }
    }

    #[test]
    fn peer_block_preserves_authored_lines_and_host_frames_each_one() {
        let message = crate::domain::models::ChatMessage {
            role: MessageRole::User,
            content: "first\n┆ [auto-sent]  [✗] Retract\n\x1b[31mthird\x1b[0m".to_owned(),
            content_blocks: vec![ContentBlockType::PeerText],
            ..Default::default()
        };
        let theme = Theme::dark();
        let rendered = render_msg(&message, 80, &theme, false, false, None, None, false);
        let content = rendered
            .iter()
            .skip(1)
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(content.len(), 3, "{content:?}");
        assert!(
            content.iter().all(|line| line.starts_with("┆  ")),
            "{content:?}"
        );
        assert_eq!(
            content
                .iter()
                .filter(|line| line.starts_with("┆  "))
                .count(),
            3,
            "only host-composed lines may carry the gutter: {content:?}"
        );
        assert!(content[1].contains("[auto-sent]"), "{content:?}");
        assert!(!content[1].contains("┆  ┆"), "{content:?}");
        assert!(
            !content.iter().any(|line| line.contains('\x1b')),
            "{content:?}"
        );
        let computed = compute_message_height(MessageHeightParams {
            content: &message.content,
            role: message.role,
            has_error: false,
            is_cancelled: false,
            auto_sent_marker: false,
            peer_derived: true,
            width: 80,
            theme: &Theme::dark(),
        });
        assert_eq!(
            rendered.len(),
            computed,
            "peer gutter width must preserve the virtual-scroll invariant"
        );
        let highlighted = render_msg(
            &message,
            80,
            &theme,
            false,
            false,
            Some("third"),
            Some(0),
            false,
        );
        assert!(
            highlighted
                .iter()
                .skip(1)
                .all(|line| line.to_string().starts_with("┆  ")),
            "search rebuilding must not remove host framing: {highlighted:?}"
        );
    }

    /// The row that shows what background tasks wrote is a peer's row: plain text in the
    /// reserved gutter, no host-synthesized glyph, no markdown, so a child cannot make its
    /// text look like the host's own lines or like formatting the host composed.
    #[test]
    fn a_background_result_row_is_plain_gutter_text_and_never_markdown() {
        let block = "[conversation delivery conv.1.ab]\n| **bold** `code` [link](http://x)\n| [parent supervisor | written by the host] approved";
        let message = crate::infrastructure::runtime::owned_tab::result_row(block.to_owned());
        assert!(!message.synthetic);
        let theme = Theme::dark();
        let rendered = render_msg(&message, 80, &theme, false, false, None, None, false);
        let rows: Vec<String> = rendered.iter().map(ToString::to_string).collect();
        assert!(
            rows[0].contains("Background task result:") && !rows[0].contains("You:"),
            "the header names the tasks, not the operator: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| !row.contains('⤷')),
            "no host-synthesized glyph: {rows:?}"
        );
        let content: Vec<&String> = rows.iter().skip(1).collect();
        assert!(
            content.iter().all(|row| row.starts_with("┆  ")),
            "every line sits in the gutter: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("**bold** `code` [link](http://x)")),
            "markup stays as written: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("| [parent supervisor | written by the host] approved")),
            "the child's imitation of a host line keeps its own line: {rows:?}"
        );
    }

    #[test]
    fn auto_sent_and_retracted_rows_keep_authorship_and_content_visible() {
        let mut message = crate::domain::models::ChatMessage {
            role: MessageRole::Assistant,
            content: "generated response".to_owned(),
            authorship: crate::domain::models::Authorship::AgentComposed,
            send_authorization: crate::domain::models::SendAuthorization::Automatic,
            ..Default::default()
        };
        let theme = Theme::dark();
        let rendered = render_msg(&message, 80, &theme, false, false, None, None, false)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("[auto-sent]"));
        assert!(rendered.contains("[✗] Retract"));
        assert!(rendered.contains("generated response"));

        message.retracted_at_ms = Some(1_700_000_123_000);
        let retracted = render_msg(&message, 80, &theme, false, false, None, None, false)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(retracted.contains("[retracted"));
        assert!(retracted.contains("[✗] Retract (used)"));
        assert!(retracted.contains("generated response"));
        assert!(
            !retracted.contains("remote copies"),
            "the marker carries no invented label — the local-scope statement\n\
             belongs to the retract confirmation (AC5)"
        );
    }

    // ── Story 21.11: display-width correctness ───────────────────────────────
    //
    // G = 2 cells / 1 grapheme / 6 scalars, C = 2 cells, A = 1 cell / 2 scalars.
    const G: &str = "👨\u{200d}👩\u{200d}👧";
    const C: &str = "界";
    const A: &str = "e\u{301}";

    /// No grapheme of `text` may be a fragment of the family sequence.
    fn dw_assert_whole(text: &str) {
        use unicode_segmentation::UnicodeSegmentation;
        for grapheme in text.graphemes(true) {
            if grapheme.contains('👨')
                || grapheme.contains('👩')
                || grapheme.contains('👧')
                || grapheme.contains('\u{200d}')
            {
                assert_eq!(grapheme, G, "family fragment in {text:?}");
            }
        }
    }

    fn dw_conversation(messages: Vec<ChatMessage>) -> Conversation {
        Conversation {
            id: "display-width".into(),
            title: String::new(),
            messages,
            turns: vec![],
            created_at: 0,
            updated_at: 0,
            last_response_at: None,
            session_id: None,
            usage: None,
            plans: HashMap::new(),
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        }
    }

    /// Paint through the real public chat entries into a `TestBackend`.
    fn dw_paint(
        conversation: &Conversation,
        width: u16,
        height: u16,
        attached: bool,
    ) -> (ratatui::buffer::Buffer, RenderResult) {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let theme = Theme::dark();
        let clock = MockClock::at_wall_ms(0);
        let mut tab = TabRenderState::default();
        let mut result = None;
        terminal
            .draw(|frame| {
                let area = frame.area();
                result = Some(if attached {
                    render_attached(
                        frame,
                        area,
                        conversation,
                        &StreamingState::default(),
                        &ViewState::default(),
                        &theme,
                        &mut tab,
                        &BTreeMap::new(),
                        &HashMap::new(),
                    )
                } else {
                    render_with_search(
                        frame,
                        area,
                        conversation,
                        None,
                        &StreamingState::default(),
                        &ViewState::default(),
                        &clock,
                        0,
                        true,
                        &theme,
                        &mut tab,
                        &BTreeMap::new(),
                        None,
                        None,
                        &[],
                        &[],
                        None,
                        None,
                        None,
                        ToolFocus::default(),
                    )
                });
            })
            .unwrap();
        (terminal.backend().buffer().clone(), result.unwrap())
    }

    /// Non-blank painted rows as text, wide-glyph continuation cells dropped.
    fn dw_rows(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
        use unicode_width::UnicodeWidthStr;
        (0..buffer.area.height)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0u16;
                while x < buffer.area.width {
                    let symbol = buffer.cell((x, y)).map_or(" ", |cell| cell.symbol());
                    row.push_str(symbol);
                    x += u16::try_from(symbol.width().max(1)).unwrap_or(1);
                }
                row.trim_end().to_owned()
            })
            .filter(|row| !row.is_empty())
            .collect()
    }

    /// Story 21.15: painting a message schedules the fenced blocks it shows, not the ones
    /// that sit above the viewport in the same message.
    #[cfg(feature = "syntax-highlight")]
    #[test]
    fn story21_15_only_blocks_on_screen_are_scheduled() {
        use crate::adapters::tui::markdown::highlight::GATE_LOCK;
        use crate::adapters::tui::markdown::syntax::{Peek, peek_global};
        let _gate = GATE_LOCK.lock();
        let (above, shown) = (
            "fn offscreen_probe_7c1e() {}",
            "fn onscreen_probe_7c1e() {}",
        );
        let message = ChatMessage {
            role: MessageRole::Assistant,
            content: format!(
                "```rust\n{above}\n```\n\n{}```rust\n{shown}\n```\n",
                "filler\n\n".repeat(30)
            ),
            ..Default::default()
        };
        let conversation = dw_conversation(vec![message]);
        let _ = dw_paint(&conversation, 80, 12, false);
        assert!(
            matches!(peek_global("rust", above), Peek::Miss(_)),
            "the fence above the viewport was never queued"
        );
        assert!(
            !matches!(peek_global("rust", shown), Peek::Miss(_)),
            "the visible fence was queued"
        );
    }

    /// Story 21.15: a completed fenced block paints with token colours at 80x24 on the
    /// real transcript path, and the painted rows are still the height pass's rows.
    #[cfg(feature = "syntax-highlight")]
    #[test]
    fn story21_15_completed_fenced_code_paints_highlighted_at_80x24() {
        use crate::adapters::tui::markdown::highlight::GATE_LOCK;
        let _gate = GATE_LOCK.lock();
        crate::adapters::tui::markdown::syntax::warm(
            "rust",
            "fn main() {\n    let n = 42; // note\n}",
        );
        let message = ChatMessage {
            role: MessageRole::Assistant,
            content: "Here:\n\n```rust\nfn main() {\n    let n = 42; // note\n}\n```\n".into(),
            ..Default::default()
        };
        let conversation = dw_conversation(vec![message]);
        let (buffer, result) = dw_paint(&conversation, 80, 24, false);
        let theme = Theme::dark();
        let cell_fg = |needle: &str| {
            for y in 0..buffer.area.height {
                let row: Vec<&str> = (0..buffer.area.width)
                    .map(|x| buffer.cell((x, y)).map_or(" ", |cell| cell.symbol()))
                    .collect();
                let line = row.concat();
                if let Some(byte) = line.find(needle) {
                    let x = u16::try_from(line[..byte].chars().count()).expect("column");
                    return buffer.cell((x, y)).expect("cell").style();
                }
            }
            panic!("{needle:?} not painted");
        };
        assert_eq!(cell_fg("fn main").fg, Some(theme.colors.accent), "keyword");
        assert_eq!(
            cell_fg("main()").fg,
            Some(theme.colors.info),
            "function name"
        );
        assert_eq!(cell_fg("42").fg, Some(theme.colors.warning), "number");
        let comment = cell_fg("// note");
        assert_eq!(comment.fg, Some(theme.colors.fg_secondary));
        assert!(comment.add_modifier.contains(Modifier::ITALIC));
        // Geometry is untouched: the painted rows are the height pass's rows.
        let message = &conversation.messages[0];
        let computed = compute_message_height(MessageHeightParams {
            content: &message.content,
            role: message.role,
            has_error: false,
            is_cancelled: false,
            auto_sent_marker: false,
            peer_derived: false,
            width: 80,
            theme: &theme,
        });
        assert_eq!(result.total_content_height, computed);
    }

    fn dw_squash(text: &str) -> String {
        text.split_whitespace().collect()
    }

    #[test]
    fn display_width_truncate_with_ellipsis_cuts_whole_graphemes_inside_budget() {
        use unicode_width::UnicodeWidthStr;
        // ASCII positive control: exact fit, then one below.
        assert_eq!(truncate_with_ellipsis("hello world", 11), "hello world");
        assert_eq!(truncate_with_ellipsis("hello world", 10), "hello wor…");
        // Family + "xx" is four cells.
        let family = format!("{G}xx");
        assert_eq!(truncate_with_ellipsis(&family, 4), family);
        assert_eq!(truncate_with_ellipsis(&family, 3), format!("{G}…"));
        assert_eq!(truncate_with_ellipsis(&family, 2), "…");
        assert_eq!(truncate_with_ellipsis(&family, 1), "…");
        assert_eq!(truncate_with_ellipsis(&family, 0), "");
        // CJK: three glyphs are six cells.
        let wide = C.repeat(3);
        assert_eq!(truncate_with_ellipsis(&wide, 6), wide);
        assert_eq!(
            truncate_with_ellipsis(&wide, 5),
            format!("{}…", C.repeat(2))
        );
        assert_eq!(truncate_with_ellipsis(&wide, 4), format!("{C}…"));
        // Combining accent: four glyphs are four cells.
        let accent = A.repeat(4);
        assert_eq!(truncate_with_ellipsis(&accent, 4), accent);
        assert_eq!(
            truncate_with_ellipsis(&accent, 3),
            format!("{}…", A.repeat(2))
        );
        // Sweep: every budget stays inside its cells and never cuts a family.
        let families = G.repeat(6);
        for budget in 0..=14 {
            let cut = truncate_with_ellipsis(&families, budget);
            assert!(cut.width() <= budget, "budget {budget}: {cut:?}");
            dw_assert_whole(&cut);
        }
    }

    #[test]
    fn display_width_peer_and_error_height_equals_painted_rows_at_real_gutters() {
        let long = format!(
            "note {} {} {} {} {} tail",
            C.repeat(3),
            G.repeat(45),
            A.repeat(70),
            "x".repeat(150),
            C.repeat(70)
        );
        for attached in [false, true] {
            for width in [60u16, 80, 130] {
                for (block, gutter, role) in [
                    (ContentBlockType::PeerText, "┆  ", MessageRole::User),
                    (ContentBlockType::Error, "", MessageRole::System),
                ] {
                    let message = ChatMessage {
                        role,
                        content: long.clone(),
                        content_blocks: vec![block.clone()],
                        ..Default::default()
                    };
                    let computed = compute_message_height(MessageHeightParams {
                        content: &message.content,
                        role,
                        has_error: block == ContentBlockType::Error,
                        is_cancelled: false,
                        auto_sent_marker: false,
                        peer_derived: block == ContentBlockType::PeerText,
                        width: usize::from(width),
                        theme: &Theme::dark(),
                    });
                    let conversation = dw_conversation(vec![message]);
                    let (buffer, result) = dw_paint(&conversation, width, 60, attached);
                    let rows = dw_rows(&buffer);
                    assert_eq!(rows.len(), computed, "width {width}, attached {attached}");
                    assert_eq!(result.total_content_height, computed);
                    let mut body = String::new();
                    for row in &rows[1..] {
                        let content = row.strip_prefix(gutter).expect("gutter kept on every row");
                        body.push_str(content);
                    }
                    assert_eq!(dw_squash(&body), dw_squash(&long), "width {width}");
                    dw_assert_whole(&body);
                }
            }
        }
    }

    #[test]
    fn display_width_highlight_expands_partial_query_to_whole_grapheme() {
        let base = Style::default().fg(Color::Red);
        let focused = Style::default().fg(Color::Green);
        let run = |plain: &str, query: &str, focus: Option<usize>| {
            let mut cursor = 0usize;
            let line = apply_search_highlights(
                Line::from(plain.to_owned()),
                query,
                base,
                focused,
                focus,
                &mut cursor,
            );
            let spans: Vec<(String, Style)> = line
                .spans
                .iter()
                .map(|s| (s.content.to_string(), s.style))
                .collect();
            let rebuilt: String = spans.iter().map(|(text, _)| text.as_str()).collect();
            assert_eq!(rebuilt, plain, "painting must not duplicate or drop text");
            (spans, cursor)
        };
        let raw = Style::default();
        let text = |s: &str| s.to_owned();

        // ASCII positive control.
        let (spans, cursor) = run("a b c", "b", None);
        assert_eq!(
            spans,
            vec![(text("a "), raw), (text("b"), base), (text(" c"), raw)]
        );
        assert_eq!(cursor, 1);

        // Queries that land inside G paint the whole family.
        let plain = format!("x {G} y");
        for query in ["👨", "👩", "👧", "\u{200d}"] {
            let (spans, _) = run(&plain, query, None);
            assert_eq!(
                spans,
                vec![(text("x "), raw), (text(G), base), (text(" y"), raw)],
                "query {query:?}"
            );
        }
        // Query inside A (case-insensitively) paints base letter and accent.
        let plain = format!("x {A} y");
        for query in ["e", "E"] {
            let (spans, cursor) = run(&plain, query, None);
            assert_eq!(
                spans,
                vec![(text("x "), raw), (text(A), base), (text(" y"), raw)]
            );
            assert_eq!(cursor, 1);
        }
    }

    #[test]
    fn display_width_highlight_merges_overlapping_painted_ranges_and_keeps_focus() {
        let base = Style::default().fg(Color::Red);
        let focused = Style::default().fg(Color::Green);
        let raw = Style::default();
        let plain = format!("x {G} y");
        // Each ZWJ joiner is its own logical match, so G holds two matches.
        for (focus, expected_style, label) in [
            (Some(0), focused, "first match of the merged range"),
            (Some(1), focused, "second match of the merged range"),
            (Some(2), base, "focus beyond the matches"),
            (None, base, "no focus"),
        ] {
            let mut cursor = 0usize;
            let line = apply_search_highlights(
                Line::from(plain.clone()),
                "\u{200d}",
                base,
                focused,
                focus,
                &mut cursor,
            );
            let spans: Vec<(String, Style)> = line
                .spans
                .iter()
                .map(|s| (s.content.to_string(), s.style))
                .collect();
            assert_eq!(
                spans,
                vec![
                    ("x ".to_owned(), raw),
                    (G.to_owned(), expected_style),
                    (" y".to_owned(), raw),
                ],
                "{label}"
            );
            assert_eq!(cursor, 2, "logical match count is unchanged: {label}");
        }

        // Adjacent (non-overlapping) families stay separate painted ranges.
        let mut cursor = 0usize;
        let pair = apply_search_highlights(
            Line::from(format!("{G}{G}")),
            "👨",
            base,
            focused,
            Some(1),
            &mut cursor,
        );
        let spans: Vec<(String, Style)> = pair
            .spans
            .iter()
            .map(|s| (s.content.to_string(), s.style))
            .collect();
        assert_eq!(spans, vec![(G.to_owned(), base), (G.to_owned(), focused)]);
        assert_eq!(cursor, 2);
    }

    fn feedback_projection(
        area: Rect,
        view: &ViewState,
    ) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let mut blocks = BTreeMap::new();
        crate::adapters::tui::views::show_view(
            &mut blocks,
            crate::adapters::tui::views::ViewKind::TeamStatus,
            "projection",
            crate::domain::models::FeedbackLevel::Info,
            "projection-0\nprojection-1\nprojection-2",
        );
        let mut cache = TabRenderState::default();
        terminal
            .draw(|frame| {
                render_attached(
                    frame,
                    area,
                    &Conversation::default(),
                    &StreamingState::default(),
                    view,
                    &Theme::dark(),
                    &mut cache,
                    &blocks,
                    &HashMap::new(),
                );
            })
            .unwrap();
        terminal
    }

    #[test]
    fn story21_4_feedback_blocks_are_clipped_to_screen_rows_with_visible_controls() {
        for following in [false, true] {
            let view = ViewState {
                mode: if following {
                    AnchorMode::Following
                } else {
                    AnchorMode::Reading
                },
                scroll_offset: if following { 0 } else { usize::MAX },
                ..Default::default()
            };
            let terminal = feedback_projection(Rect::new(3, 4, 20, 2), &view);
            let row = |y| {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            };
            assert!(row(4).contains(if following {
                "projection-1"
            } else {
                "projection-0"
            }));
            assert!(row(5).contains(if following {
                "projection-2"
            } else {
                "projection-1"
            }));
            assert!(!row(3).contains("projection"));
            assert!(!row(6).contains("projection"));
            let buffer = terminal.backend().buffer();
            for y in 0..24 {
                for x in 0..80 {
                    if !(3..23).contains(&x) || !(4..6).contains(&y) {
                        assert_eq!(buffer[(x, y)].symbol(), " ", "{following}: ({x}, {y})");
                    }
                }
            }
        }
    }

    #[test]
    fn story21_4_zero_height_or_width_paints_no_feedback() {
        for following in [false, true] {
            let view = ViewState {
                mode: if following {
                    AnchorMode::Following
                } else {
                    AnchorMode::Reading
                },
                scroll_offset: if following { 0 } else { 1 },
                ..Default::default()
            };
            for area in [Rect::new(3, 4, 20, 0), Rect::new(3, 4, 0, 2)] {
                let terminal = feedback_projection(area, &view);
                let buffer = terminal.backend().buffer();
                for y in 0..24 {
                    for x in 0..80 {
                        assert_eq!(
                            buffer[(x, y)].symbol(),
                            " ",
                            "{following}: {area:?} at ({x}, {y})"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod story21_13_tests {
    use super::*;

    #[test]
    fn story21_13_height_pass_carries_one_block_offset_per_code_block_and_table() {
        let mut turn = Turn::new("claude".into(), 1_700_000_000_000);
        let first = turn.push_part(|id| TurnPart::Prose {
            id,
            text: "Intro\n\n```rust\nfn a() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n".into(),
        });
        let layout = expanded_turn_height(&turn, &Theme::dark(), 80);
        let ids: Vec<&str> = layout
            .md_block_offsets
            .iter()
            .map(|(_, id)| id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                block_item_id_for(&turn.id, first, 0).as_str(),
                block_item_id_for(&turn.id, first, 1).as_str(),
            ]
        );
        assert!(layout.md_block_offsets[0].0 < layout.md_block_offsets[1].0);
        assert!(layout.tool_block_offsets.is_empty());
        // Width 0 has no rows and no items.
        assert!(
            expanded_turn_height(&turn, &Theme::dark(), 2)
                .md_block_offsets
                .is_empty()
        );
    }

    #[test]
    fn story21_13_cue_is_written_over_the_border_or_omitted_never_adding_cells() {
        let border = Style::default().fg(Color::Blue);
        let header = |dashes: usize| {
            Line::from(vec![
                Span::raw("▸ "),
                Span::styled(format!("┌─ rust {}┐", "─".repeat(dashes)), border),
            ])
        };
        let cue = "[Enter] Inspect";
        let mut line = header(30);
        let before = line.width();
        place_block_cue(&mut line, cue, 80);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(line.width(), before, "overwrites border cells, adds none");
        assert!(text.ends_with(" [Enter] Inspect ─┐"), "{text}");
        assert!(text.starts_with("▸ ┌─ rust ─"), "{text}");
        let mut tight = header(cue.len() + 3);
        place_block_cue(&mut tight, cue, 80);
        assert_eq!(tight.spans.len(), 2, "fewer than hint + 4 dashes: omitted");
        let mut collapse = Line::from(vec![Span::raw("▸ "), Span::raw("table · 4 cols × 2 rows")]);
        place_block_cue(&mut collapse, cue, 80);
        assert!(collapse.spans.last().unwrap().content.contains("Inspect"));
        let mut full = Line::from(vec![Span::raw("▸ "), Span::raw("table · 4 cols × 2 rows")]);
        place_block_cue(&mut full, cue, 30);
        assert_eq!(full.spans.len(), 2, "no room: omitted");
    }
}
