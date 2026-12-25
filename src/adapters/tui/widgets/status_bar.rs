use ratatui::prelude::*;
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use crate::adapters::tui::decision_queue;
use crate::adapters::tui::state::{DailyBudgetState, LogAwareness};
use crate::adapters::tui::text_geometry as geom;
use crate::adapters::tui::theme::Theme;
use crate::adapters::tui::widgets::chat_pane::virtual_scroll::offset_to_message_index;
use crate::adapters::tui::widgets::model_selector::humanize_ctx;
use crate::domain::models::{ActiveProfileSnapshot, PermissionMode, StatusState, UsageInfo};
use crate::infrastructure::clock_util::now_unix;
use unicode_segmentation::UnicodeSegmentation as _;

/// Cells the painter spends on `text`: Ratatui's `Paragraph` places one grapheme at a time,
/// so the total is the sum of per-grapheme widths (what `geom::clip` also budgets), which can
/// exceed the whole-string width for mixed-script runs (Arabic lam-alef pairs, for one). Every
/// width the left row is laid out with must be this one, or prediction and paint drift apart.
fn painted(text: &str) -> usize {
    text.graphemes(true).map(geom::cells).sum()
}

/// Render the status bar with model name, current status, scroll position, and permission mode.
// Covers: FR38, UX-DR76, UX-DR93
pub fn render(
    frame: &mut Frame,
    area: Rect,
    model: &str,
    provider_status: Option<&str>,
    status: &StatusState,
    theme: &Theme,
    scroll_offset: usize,
    message_boundaries: &[usize],
    total_content_height: usize,
    viewport_height: u16,
    permission_mode: PermissionMode,
    token_usage: Option<&UsageInfo>,
    context_window: u32,
    has_project_context: bool,
    session_title: Option<&str>,
    multiline_mode: bool,
    context_injection_on: bool,
    injected_tokens: u32,
    current_hint: Option<&str>,
    active_skill_count: usize,
    active_agent_name: Option<&str>,
    pending_plan_reminder_at_turn: Option<u32>,
    drill_down_breadcrumb: Option<&str>,
    pinned_active: bool,
    daily_budget: Option<&DailyBudgetState>,
    active_profile: Option<&ActiveProfileSnapshot>,
    tab_read_only: bool,
    attached: Option<&crate::adapters::tui::state::AttachInfo>,
    log_awareness: LogAwareness,
    badges: impl Into<NoticeBadges>,
) {
    let badges: NoticeBadges = badges.into();
    let unseen_notices = badges.unseen;
    if area.width == 0 || area.height == 0 {
        return;
    }
    // Story 21.1 A12: YOLO is a status FACT of the permission mode, not a flash.
    // It shows while nothing more specific (streaming, executing, retrying) does.
    let yolo_fact_shown = (permission_mode == PermissionMode::Yolo
        && matches!(status, StatusState::Idle))
    .then(|| yolo_fact(sandbox_enforced()));
    let status_text = match yolo_fact_shown {
        Some(fact) => fact.to_string(),
        None => status.display_text(),
    };
    let fg = theme.colors.status_fg;
    let sep = " │ ";

    // Build left side: model [ctx] │ mode │ tokens │ status
    // Spec layout: "sonnet-4-6 [ctx] │ normal │ ↑1.2k ↓3.4k │ Ready"
    let model_label = match provider_status {
        Some(provider_id) => {
            let combined = format!(" {}/{}", provider_id, model);
            if has_project_context {
                format!("{} [ctx]", combined)
            } else {
                combined
            }
        }
        None => {
            if has_project_context {
                format!(" {} [ctx]", model)
            } else {
                format!(" {}", model)
            }
        }
    };
    let mut left_spans: Vec<Span> = Vec::new();

    // S16.8 AC15: Persistent anchor indicator when Pinned (LEFT slot).
    if pinned_active {
        left_spans.push(Span::styled(
            " ⚓ ".to_string(),
            Style::default()
                .fg(theme.colors.accent)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let model_span_index = left_spans.len();
    left_spans.push(Span::styled(model_label, Style::default().fg(fg)));

    if tab_read_only {
        left_spans.push(Span::styled(
            " [READ-ONLY]".to_string(),
            Style::default()
                .fg(theme.colors.warning)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // Story 12.2c AC1/AC6 — attach-mode indicator. Shown only for an attached
    // client (`run_attached`); the local TUI passes `None`. When this client was
    // granted read-only (another client holds the writer slot) the segment is the
    // dimmed never-silent `read-only — another client holds write` (AC6 #2);
    // otherwise a plain `attached` chip.
    let mut attached_role_span = None;
    if let Some(info) = attached {
        left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
        if info.read_only {
            attached_role_span = Some(left_spans.len());
            left_spans.push(Span::styled(
                "read-only — another client holds write",
                theme.typography.meta.fg(theme.colors.fg_muted),
            ));
        } else {
            left_spans.push(Span::styled(
                "attached".to_string(),
                Style::default().fg(theme.colors.accent),
            ));
        }
        if info.channel_count > 1 {
            left_spans.push(Span::styled(
                format!(" ({} channels)", info.channel_count),
                theme.typography.meta.fg(theme.colors.fg_muted),
            ));
        }
        // Story 26.7: a replayed decision is never taken for a person's.
        if info.replay {
            left_spans.push(Span::styled(
                " REPLAY".to_string(),
                Style::default()
                    .fg(theme.colors.warning)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }

    if let Some(breadcrumb) = drill_down_breadcrumb {
        left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
        left_spans.push(Span::styled(
            breadcrumb.to_string(),
            Style::default().fg(theme.colors.fg_muted),
        ));
    }

    // Session title (after model, if restored session)
    let mut title_span_index = None;
    if let Some(title) = session_title {
        let display = if title.is_empty() { "Untitled" } else { title };
        left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
        title_span_index = Some(left_spans.len());
        left_spans.push(Span::styled(display.to_string(), Style::default().fg(fg)));
    }

    // Permission mode (second segment)
    let mode_text = match permission_mode {
        PermissionMode::Plan => "PLAN",
        PermissionMode::Normal => "Normal",
        PermissionMode::AutoEdit => "AUTOEDIT",
        PermissionMode::Yolo => "YOLO",
    };
    left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
    left_spans.push(match permission_mode {
        PermissionMode::Plan => {
            Span::styled(mode_text.to_string(), Style::default().fg(Color::Blue))
        }
        PermissionMode::Normal => Span::styled(mode_text.to_string(), Style::default().fg(fg)),
        PermissionMode::AutoEdit => Span::styled(
            mode_text.to_string(),
            Style::default().fg(theme.colors.accent),
        ),
        PermissionMode::Yolo => Span::styled(
            mode_text.to_string(),
            Style::default()
                .fg(Color::White)
                .bg(theme.colors.status_yolo_warning)
                .add_modifier(Modifier::BOLD),
        ),
    });

    // Plan-mode reminder chip ( Story 6-0d AC5/AC8 )
    if permission_mode == PermissionMode::Plan {
        if let Some(turn) = pending_plan_reminder_at_turn {
            left_spans.push(Span::styled(
                format!("{}⟳ plan-reminder t+{}", sep, turn),
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }

    // Token usage (third segment)
    if let Some(usage) = token_usage {
        left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
        left_spans.push(Span::styled(
            format_token_usage(usage),
            Style::default().fg(fg),
        ));
    }

    let optional_start = left_spans.len();
    // Story 11.4 AC3: injected context token cost (shown when > 0).
    if injected_tokens > 0 {
        left_spans.push(Span::styled(
            format!("{}+{} ctx", sep, format_token_count(injected_tokens)),
            Style::default().fg(theme.colors.accent),
        ));
    }

    // Daily budget segment (Story 7.5 AC5). Suppressed when paused
    // (`unix_now <= dismissed_until_unix`).
    // The segment only appears at ≥80% utilization (yellow/red).
    // Below 80% the budget is invisible — users see utilization in the
    // usage panel (Ctrl+X, U) instead. This is intentional: the status bar
    // is reserved for actionable warnings, not informational displays.
    if let Some(b) = daily_budget {
        if b.limit_usd > 0.0 && now_unix() > b.dismissed_until_unix {
            let pct = b.percent();
            // Only render when ≥80% (yellow) or ≥100% (red) per AC5.
            if pct >= 80 {
                let color = if pct >= 100 {
                    theme.colors.error
                } else {
                    theme.colors.warning
                };
                left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
                left_spans.push(Span::styled(
                    format!(
                        "budget: ${:.2}/${:.2} ({}%)",
                        b.spent_today_usd, b.limit_usd, pct
                    ),
                    Style::default().fg(color),
                ));
            }
        }
    }

    // Story 22.2: the effort chip, an optional fact beside the context ratio: it yields
    // at the far end of a crowded row like it, and a default session paints nothing.
    let mut effort_forms = None;
    if let Some(chip) = badges.effort {
        let wide = area.width >= EFFORT_WIDE_COLUMNS;
        left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
        effort_forms = Some((left_spans.len(), chip.compact()));
        left_spans.push(Span::styled(
            if wide { chip.wide() } else { chip.compact() },
            Style::default().fg(theme.colors.accent),
        ));
    }

    // Context window ratio (Story 7.4 AC1/AC2)
    if context_window > 0 {
        let used = token_usage.map_or(0, |u| u.prompt_tokens());
        let pct = used
            .saturating_mul(100)
            .checked_div(context_window)
            .unwrap_or(0);
        let ctx_color = if pct >= 95 {
            theme.colors.error
        } else if pct >= 80 {
            theme.colors.warning
        } else {
            theme.colors.status_fg
        };
        left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
        left_spans.push(Span::styled(
            format!(
                "ctx: {}/{} ({}%)",
                humanize_ctx(used),
                humanize_ctx(context_window),
                pct
            ),
            Style::default().fg(ctx_color),
        ));
    }

    let optional_end = left_spans.len();
    // Status (fourth segment — rightmost, most dynamic)
    left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
    left_spans.push(Span::styled(
        status_text,
        Style::default().fg(if status.is_active() {
            theme.colors.status_streaming
        } else {
            fg
        }),
    ));

    // ML mode indicator
    // Covers: UX-DR76
    if multiline_mode {
        left_spans.push(Span::styled(
            format!("{}[ML]", sep),
            Style::default()
                .fg(theme.colors.accent)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // Story 11.4 (AC7) — memory-injection toggle indicator. A DISTINCT `mem: off`
    // segment (NOT overloading the `ctx: N/M (P%)` window ratio above — Q3).
    // Shown only when OFF (the notable state); ON is the default, left unannotated.
    if !context_injection_on {
        left_spans.push(Span::styled(
            format!("{}mem: off", sep),
            Style::default()
                .fg(theme.colors.warning)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // Active skill count (AC12: suppressed when zero)
    if active_skill_count > 0 {
        left_spans.push(Span::styled(
            format!("{}Skills: {} active", sep, active_skill_count),
            Style::default().fg(theme.colors.accent),
        ));
    }

    // Active agent (Story 5.4 AC7: show name when active, suppress when none)
    if let Some(name) = active_agent_name {
        // 24 display cells, the `…` marker included in the budget, cut on a
        // whole-grapheme boundary.
        let truncated = geom::ellipsize(name, 24, "…").into_owned();
        left_spans.push(Span::styled(
            format!("{}Agent: {}", sep, truncated),
            Style::default().fg(theme.colors.accent),
        ));
    }

    // AC4: Show scroll position indicator when scrolled
    if scroll_offset > 0 && !message_boundaries.is_empty() {
        let (current, total) = offset_to_message_index(
            scroll_offset,
            viewport_height,
            message_boundaries,
            total_content_height,
        );
        left_spans.push(Span::styled(
            format!(" │ msg {}/{}", current, total),
            Style::default().fg(fg),
        ));
    }

    if let Some(profile) = active_profile {
        let profile_label = if profile.preview {
            format!("{} (preview)", profile.name)
        } else {
            profile.name.clone()
        };
        left_spans.push(Span::styled(sep.to_string(), Style::default().fg(fg)));
        left_spans.push(Span::styled(
            "█".to_string(),
            Style::default().fg(Color::Indexed(profile.identity_color.0)),
        ));
        left_spans.push(Span::styled(
            format!(" {}", profile_label),
            Style::default().fg(fg),
        ));
    }

    let (mut left_width, mut model_width) = (0, 0);
    for (index, span) in left_spans.iter().enumerate() {
        let width = painted(&span.content);
        left_width += width;
        if index == model_span_index {
            model_width = width;
        }
    }
    let reminder = log_reminder_text(log_awareness);
    let cue = decision_queue::status_cue_with_asks(badges.decisions, badges.asks)
        .or_else(|| decision_queue::mirror_cue(badges.mirror_waiting))
        .or_else(|| {
            badges
                .pair_waiting
                .then(|| "1 pairing waiting for the writer".to_owned())
        })
        .or_else(|| badges.stage.clone());
    let reserved_width = reminder.as_deref().map_or(0, |text| geom::cells(text) + 1)
        + cue.as_deref().map_or(0, |text| geom::cells(text) + 1);
    // The focused tool's `[Enter] Inspect` cue (one gap cell included) is reserved against
    // the flexible model before the tail is admitted.
    let inspect_cells = current_hint
        .filter(|hint| {
            crate::adapters::tui::keymap::render_tips::inspect_tip().as_deref() == Some(*hint)
        })
        .map_or(0, |hint| geom::cells(hint) + 1);
    // Story 22.2: the effort chip is whole or absent. It is the lowest-priority fact (UX
    // addendum D5): the `^X menu` tail, then the `Log !N` badge, outrank it. The forms are
    // tried widest first (spelled out, compact code, absent) and the first that keeps every
    // fact the chip-free row would paint wins. `admits` mirrors the admission code below
    // (inspect reservation, model clip, tail, hint, badge) so the two cannot drift; a marker
    // is never painted alone and the chip is never half clipped. When the chip-free row
    // paints neither tail nor badge there is nothing to protect and the model stays the
    // flexible part, as before.
    if let Some((index, compact)) = effort_forms {
        let width = usize::from(area.width);
        let tail_cells = badges.tail.text().map_or(0, |tail| geom::cells(&tail) + 1);
        let badge_cells =
            notice_badge_text(unseen_notices).map_or(0, |badge| geom::cells(&badge) + 1);
        let hint_cells = current_hint.map_or(0, geom::cells);
        let model_label = left_spans[model_span_index].content.to_string();
        // (tail painted, badge painted) for a row of `left` cells whose model takes `model`.
        let admits = |left: usize, model: usize| -> (bool, bool) {
            let rest = left - model + reserved_width;
            let inspect = if rest + inspect_cells <= width {
                inspect_cells
            } else {
                0
            };
            // The renderer's own clip, measured: a prefix can be narrower than its budget.
            let budget = width.saturating_sub(rest + inspect);
            let kept = if model > budget {
                painted(geom::clip(&model_label, budget))
            } else {
                model
            };
            let left = left - model + kept;
            let tail = tail_cells > 0 && left + reserved_width + inspect + tail_cells <= width;
            let bar = width.saturating_sub(reserved_width + if tail { tail_cells } else { 0 });
            let hint = current_hint.is_some() && left + 1 + hint_cells <= bar;
            let badge = badge_cells > 0
                && left + badge_cells + if hint { 1 + hint_cells } else { 0 } <= bar;
            (tail, badge)
        };
        let marker_cells = painted(&left_spans[index - 1].content);
        let current_cells = painted(&left_spans[index].content);
        let others = left_spans
            .iter()
            .map(|span| painted(&span.content))
            .sum::<usize>()
            - marker_cells
            - current_cells;
        let protected = admits(others, model_width);
        let keeps = |chip: usize| {
            if protected == (false, false) {
                others + chip - model_width + reserved_width <= width
            } else {
                let now = admits(others + chip, model_width);
                (!protected.0 || now.0) && (!protected.1 || now.1)
            }
        };
        let compact_cells = painted(&compact);
        let (form, chip_cells) = if keeps(marker_cells + current_cells) {
            (None, current_cells)
        } else if keeps(marker_cells + compact_cells) {
            (Some(compact), compact_cells)
        } else {
            (Some(String::new()), 0)
        };
        if let Some(form) = form {
            left_spans[index].content = form.into();
            if chip_cells == 0 {
                left_spans[index - 1].content = "".into();
            }
            let kept = if chip_cells == 0 {
                0
            } else {
                marker_cells + chip_cells
            };
            left_width -= marker_cells + current_cells - kept;
        }
    }
    // The role is mandatory, its explanation is not: keep the complete state
    // word ahead of optional detail even when the model has already yielded.
    if let Some(index) = attached_role_span {
        let core_width = left_spans[..optional_start]
            .iter()
            .map(|span| painted(&span.content))
            .sum::<usize>()
            + painted(&left_spans[optional_end].content)
            + painted(&left_spans[optional_end + 1].content);
        let deficit =
            (core_width - model_width + reserved_width).saturating_sub(usize::from(area.width));
        if deficit > 0 {
            let old_width = painted(&left_spans[index].content);
            let budget = old_width.saturating_sub(deficit).max("read-only".len());
            left_spans[index].content =
                geom::ellipsize("read-only — another client holds write", budget, "…");
            left_width -= old_width - painted(&left_spans[index].content);
        }
    }
    // If context/budget details alone would crowd state/counters, let them
    // clip at the far end instead. Keep their full width for hint admission:
    // a hint must never reappear merely because a fact was clipped.
    if optional_start != optional_end
        && left_width - model_width + reserved_width > usize::from(area.width)
    {
        left_spans[optional_start..].rotate_left(optional_end - optional_start);
    }
    // Story 23.1 review CR231-02: the YOLO fact's bound (confined, or NO
    // SANDBOX) is mandatory; a long session title yields to it before it clips.
    if let (Some(index), Some(fact)) = (title_span_index, yolo_fact_shown) {
        let bound = fact.split(" —").next().unwrap_or(fact);
        let core_width = left_spans[..optional_start]
            .iter()
            .map(|span| painted(&span.content))
            .sum::<usize>()
            + painted(sep)
            + painted(bound);
        let deficit =
            (core_width - model_width + reserved_width).saturating_sub(usize::from(area.width));
        if deficit > 0 {
            let old_width = painted(&left_spans[index].content);
            let title = left_spans[index].content.to_string();
            left_spans[index].content =
                geom::ellipsize(&title, old_width.saturating_sub(deficit), "…")
                    .into_owned()
                    .into();
            left_width -= old_width - painted(&left_spans[index].content);
        }
    }
    // A focused tool has no Stage marker in this slice: fit its compact,
    // registry-derived discovery cue using the existing flexible model slot.
    // State/counters/mode/host/log/decision facts still win; if those leave
    // insufficient room, omit the cue whole rather than displacing a fact.
    let inspect_width =
        if left_width - model_width + reserved_width + inspect_cells <= usize::from(area.width) {
            inspect_cells
        } else {
            0
        };
    let model_budget = usize::from(area.width)
        .saturating_sub(left_width - model_width + reserved_width + inspect_width);
    if model_width > model_budget {
        let label = left_spans[model_span_index].content.to_mut();
        let end = geom::clip(label, model_budget).len();
        label.truncate(end);
        left_width -= model_width - painted(label);
    }
    let required_width = left_width + reserved_width + inspect_width;
    // Key hints yield whole before state, tokens, mode/host, log or decision
    // facts. Once admitted, the generated tail remains the rightmost segment.
    let area = match badges.tail.text() {
        Some(tail) if required_width + 1 + geom::cells(&tail) <= usize::from(area.width) => {
            let reserved = (geom::cells(&tail) + 1).min(usize::from(area.width)) as u16;
            let left = Rect {
                width: area.width - reserved,
                ..area
            };
            let right = Rect {
                x: area.x + left.width,
                width: reserved,
                ..area
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    tail,
                    theme.typography.meta.fg(theme.colors.fg_muted),
                )))
                .alignment(Alignment::Right)
                .style(Style::default().bg(theme.colors.status_bg)),
                right,
            );
            left
        }
        _ => area,
    };

    // Story 19.16g — the transparency-log reminder owns the right edge. Its
    // whole display width (plus one separating space when room permits) is
    // reserved BEFORE the optional hint and the left content are laid out,
    // so neither can overwrite it; they clip on the left region instead. A bar
    // narrower than the segment omits it whole — never a partial number.
    let area = match reminder {
        Some(reminder) if usize::from(area.width) >= reminder.width() => {
            let reserved = (reminder.width() + 1).min(usize::from(area.width)) as u16;
            let left = Rect {
                width: area.width - reserved,
                ..area
            };
            let right = Rect {
                x: area.x + left.width,
                width: reserved,
                ..area
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    reminder,
                    theme.typography.meta.fg(theme.colors.fg_muted),
                )))
                .alignment(Alignment::Right)
                .style(Style::default().bg(theme.colors.status_bg)),
                right,
            );
            left
        }
        _ => area,
    };

    // Story 21.1 S2 AC10 — `Needs you (N) ^X q` while decisions wait. A question
    // nobody sees is lost, so like the log reminder it is reserved at the right
    // edge BEFORE the left content is laid out: a long model/token/context row
    // clips on the left instead of hiding it (omitted whole only when the bar is
    // narrower than the cue itself).
    let area = match cue {
        Some(cue) if usize::from(area.width) >= geom::cells(&cue) => {
            let reserved = (geom::cells(&cue) + 1).min(usize::from(area.width)) as u16;
            let left = Rect {
                width: area.width - reserved,
                ..area
            };
            let right = Rect {
                x: area.x + left.width,
                width: reserved,
                ..area
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    cue,
                    Style::default()
                        .fg(theme.colors.accent)
                        .add_modifier(Modifier::BOLD),
                )))
                .alignment(Alignment::Right)
                .style(Style::default().bg(theme.colors.status_bg)),
                right,
            );
            left
        }
        _ => area,
    };
    // Contextual hint and the Story 21.1 `Log !N` notice badge: right-aligned in
    // the remaining space (UX-DR93, UX-DR96). Admission order: the `log: N`
    // reminder (reserved above) first, then the hint, then the badge — the badge
    // is only painted when it still fits; the hint is the first thing truncated
    // if the terminal is too narrow.
    let bar_width = area.width as usize;
    let hint = current_hint.filter(|hint| left_width + 1 + geom::cells(hint) <= bar_width);
    let hint_width = hint.map_or(0, geom::cells);
    let badge = notice_badge_text(unseen_notices).filter(|badge| {
        let gap = usize::from(hint.is_some());
        left_width + 1 + geom::cells(badge) + gap + hint_width <= bar_width
    });
    if hint.is_some() || badge.is_some() {
        let mut right: Vec<Span> = Vec::new();
        let mut right_width = hint_width;
        if let Some(badge) = badge {
            right_width += geom::cells(&badge) + usize::from(hint.is_some());
            right.push(Span::styled(
                badge,
                Style::default()
                    .fg(theme.colors.warning)
                    .add_modifier(Modifier::BOLD),
            ));
            if hint.is_some() {
                right.push(Span::raw(" "));
            }
        }
        if let Some(hint) = hint {
            right.push(Span::styled(
                hint,
                theme.typography.hint.fg(theme.colors.text_hint),
            ));
        }
        let padding = bar_width - left_width - right_width;
        let mut spans = left_spans;
        spans.push(Span::raw(" ".repeat(padding)));
        spans.extend(right);
        let widget =
            Paragraph::new(Line::from(spans)).style(Style::default().bg(theme.colors.status_bg));
        return frame.render_widget(widget, area);
    }

    let line = Line::from(left_spans);
    let widget = Paragraph::new(line).style(Style::default().bg(theme.colors.status_bg));
    frame.render_widget(widget, area);
}

/// At this width the effort chip spells out its word, chord and legend (Story 22.2).
const EFFORT_WIDE_COLUMNS: u16 = 120;

/// What the status row's right edge may add beside the hint: the unseen
/// warning/error badge and the waiting-decision cue. A bare `u64` is a badge
/// with no decisions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoticeBadges {
    pub unseen: u64,
    pub decisions: usize,
    /// A read-only mirror's count of approvals waiting for the writer (it never
    /// holds an actionable decision, so `decisions` stays 0 there).
    pub mirror_waiting: usize,
    /// Story 26.5: agents that need the operator (the cue offers `^X j next`).
    pub asks: usize,
    /// Story 26.2: a read-only mirror was told a pairing waits for the writer.
    pub pair_waiting: bool,
    /// Story 26.3: the newest conversation send's receipt line, `-> srv [steer] queued 3s`.
    pub stage: Option<String>,
    /// Story 21.3 A10: the rightmost segment (`^X menu` / pending prefix).
    pub tail: crate::adapters::tui::keymap::render::StatusTail,
    /// Story 22.2: the conversation's effort, when it is not the provider's own.
    pub effort: Option<crate::adapters::tui::effort::EffortChip>,
}

impl From<u64> for NoticeBadges {
    fn from(unseen: u64) -> Self {
        Self {
            unseen,
            decisions: 0,
            mirror_waiting: 0,
            asks: 0,
            pair_waiting: false,
            stage: None,
            tail: Default::default(),
            effort: None,
        }
    }
}

/// Story 21.1 A12, amended by Story 23.1 AC8: the status fact painted while
/// YOLO is the permission mode. It names the bound first — confined commands,
/// or no sandbox at all — so a narrow row that clips the explanation still
/// shows it (review CR231-02).
pub const YOLO_FACT_CONFINED: &str = "⚠ YOLO confined to the workspace — all tools auto-approved";
pub const YOLO_FACT_UNCONFINED: &str = "⚠ YOLO NO SANDBOX — all tools auto-approved";

/// Story 23.1 — whether this process's tool commands are kernel-confined.
/// Set once by the TUI root after the sandbox resolves; never changes during
/// the session. Unset reads as unconfined: the fact never claims a bound that
/// nobody established.
static SANDBOX_ENFORCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// Test seam: a per-thread value, so a test can render either fact without
    /// racing the process-wide flag.
    static TEST_SANDBOX_ENFORCED: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Record the session's sandbox status for the YOLO fact.
pub fn set_sandbox_enforced(enforced: bool) {
    SANDBOX_ENFORCED.store(enforced, std::sync::atomic::Ordering::Relaxed);
}

fn sandbox_enforced() -> bool {
    #[cfg(test)]
    if let Some(enforced) = TEST_SANDBOX_ENFORCED.with(std::cell::Cell::get) {
        return enforced;
    }
    SANDBOX_ENFORCED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The YOLO status fact for a session whose commands are (or are not) confined.
pub fn yolo_fact(enforced: bool) -> &'static str {
    if enforced {
        YOLO_FACT_CONFINED
    } else {
        YOLO_FACT_UNCONFINED
    }
}

/// Story 21.1 AC5 — the unseen warning/error badge (`Log !N`, capped `99+`).
/// `None` hides it: it appears only while something still needs a look.
fn notice_badge_text(unseen: u64) -> Option<String> {
    match unseen {
        0 => None,
        1..=99 => Some(format!("Log !{unseen}")),
        _ => Some("Log !99+".to_owned()),
    }
}

/// Story 19.16g — the reminder's ceiling. The count still moves with journal
/// activity; the cap bounds its magnitude, not peer influence.
pub const LOG_REMINDER_CAP: usize = 99;

/// Story 19.16g — the segment text: locally authored ASCII and a bounded
/// count, nothing else (no peer, item, task, timestamp, or kind). `None`
/// hides the segment and its separator.
fn log_reminder_text(awareness: LogAwareness) -> Option<String> {
    match awareness {
        LogAwareness::Hidden | LogAwareness::Unseen(0) => None,
        LogAwareness::Unseen(count) if count > LOG_REMINDER_CAP => {
            Some(format!("log: {LOG_REMINDER_CAP}+"))
        }
        LogAwareness::Unseen(count) => Some(format!("log: {count}")),
        LogAwareness::Unavailable => Some("log: ?".to_owned()),
    }
}

/// Format token counts compactly: raw numbers below 1000, `Xk` suffix above.
///
/// Story 7.5: promoted from `fn` to `pub fn` for reuse by `usage_panel.rs`.
pub fn format_token_count(count: u32) -> String {
    if count >= 1000 {
        format!("{:.1}k", count as f64 / 1000.0)
    } else {
        count.to_string()
    }
}

/// Format token usage as `↑{prompt size} ↓{output}` (prompt size = input + cache
/// reads and writes, see `UsageInfo::prompt_tokens`).
pub fn format_token_usage(usage: &UsageInfo) -> String {
    format!(
        "↑{} ↓{}",
        format_token_count(usage.prompt_tokens()),
        format_token_count(usage.output_tokens)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::StatusState;

    #[test]
    fn test_format_token_count_small() {
        assert_eq!(format_token_count(500), "500");
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(999), "999");
    }

    #[test]
    fn test_format_token_count_large() {
        assert_eq!(format_token_count(1000), "1.0k");
        assert_eq!(format_token_count(1200), "1.2k");
        assert_eq!(format_token_count(3400), "3.4k");
        assert_eq!(format_token_count(10000), "10.0k");
    }

    #[test]
    fn test_format_token_usage() {
        let usage = UsageInfo {
            input_tokens: 1200,
            output_tokens: 3400,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        assert_eq!(format_token_usage(&usage), "↑1.2k ↓3.4k");
    }

    // ── Story 7.5 AC2 + AC5: fixture-driven status-bar render tests ─────────
    // These tests use ratatui's TestBackend to verify the rendered buffer
    // contains the expected `↑/↓` token segment (AC2 — already shipping from 7-4)
    // and `budget:` segment (AC5 — new in 7-5) substrings.

    use crate::adapters::tui::state::DailyBudgetState;
    use crate::adapters::tui::theme::Theme;
    use crate::domain::models::PermissionMode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn buffer_text(t: &Terminal<TestBackend>) -> String {
        let buf = t.backend().buffer();
        let mut s = String::new();
        let term_size = t.size().unwrap();
        for y in 0..term_size.height {
            for x in 0..term_size.width {
                if let Some(cell) = buf.cell((x, y)) {
                    s.push_str(cell.symbol());
                }
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn status_bar_renders_token_arrows_segment() {
        let backend = TestBackend::new(200, 1);
        let mut t = Terminal::new(backend).unwrap();
        let theme = Theme::dark();
        let usage = UsageInfo {
            input_tokens: 1200,
            output_tokens: 3400,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "sonnet-4-6",
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                Some(&usage),
                200_000, // context_window
                false,
                None,
                false,
                true,
                0, // injected_tokens
                None,
                0,
                None,
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                LogAwareness::Hidden,
                0,
            );
        })
        .unwrap();
        let txt = buffer_text(&t);
        assert!(txt.contains("↑1.2k ↓3.4k"), "↑/↓ segment missing: {txt}");
        assert!(txt.contains("ctx:"), "ctx: segment missing: {txt}");
    }

    /// Renders the bar for `usage` against a 2000-token context window.
    fn render_with_usage(usage: &UsageInfo) -> String {
        let backend = TestBackend::new(200, 1);
        let mut t = Terminal::new(backend).unwrap();
        let theme = Theme::dark();
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "sonnet-4-6",
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                Some(usage),
                2000, // context_window
                false,
                None,
                false,
                true,
                0, // injected_tokens
                None,
                0,
                None,
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                LogAwareness::Hidden,
                0,
            );
        })
        .unwrap();
        buffer_text(&t)
    }

    fn usage_of(input: u32, cache_read: Option<u32>, output: u32) -> UsageInfo {
        UsageInfo {
            input_tokens: input,
            output_tokens: output,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: cache_read,
            reasoning_tokens: None,
            counters_observed: false,
        }
    }

    /// eval-2 AC6: the prompt a call sent is input + cache reads, whichever
    /// provider family reported it, for both the `↑` count and the context ratio.
    #[test]
    fn eval2_status_bar_shows_prompt_size_for_cached_calls() {
        // Normalised call (what the Anthropic and, after eval-2, the Chat decoders emit).
        let txt = render_with_usage(&usage_of(141, Some(1408), 10));
        let up = format!("↑{}", format_token_count(1549));
        let ctx = format!("ctx: {}/{} (77%)", humanize_ctx(1549), humanize_ctx(2000));
        assert!(txt.contains(&up), "↑ must show the prompt size {up}: {txt}");
        assert!(txt.contains(&ctx), "context ratio must be {ctx}: {txt}");

        // Positive control: no cache, same prompt size.
        let txt = render_with_usage(&usage_of(1549, None, 10));
        assert!(txt.contains(&up), "control ↑ {up}: {txt}");
        assert!(txt.contains(&ctx), "control ctx {ctx}: {txt}");
    }

    #[test]
    fn status_bar_renders_budget_warning_at_85_percent() {
        let backend = TestBackend::new(200, 1);
        let mut t = Terminal::new(backend).unwrap();
        let theme = Theme::dark();
        let usage = UsageInfo {
            input_tokens: 10,
            output_tokens: 5,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        let db = DailyBudgetState {
            spent_today_usd: 4.25,
            limit_usd: 5.00,
            computed_at_ms: 0,
            dismissed_until_unix: 0,
        };
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "sonnet-4-6",
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                Some(&usage),
                0,
                false,
                None,
                false,
                true,
                0, // injected_tokens
                None,
                0,
                None,
                None,
                None,
                false,
                Some(&db),
                None,
                false,
                None,
                LogAwareness::Hidden,
                0,
            );
        })
        .unwrap();
        let txt = buffer_text(&t);
        assert!(
            txt.contains("budget: $4.25/$5.00 (85%)"),
            "85% budget segment missing: {txt}"
        );
    }

    #[test]
    fn status_bar_suppresses_budget_when_paused() {
        let backend = TestBackend::new(200, 1);
        let mut t = Terminal::new(backend).unwrap();
        let theme = Theme::dark();
        let usage = UsageInfo {
            input_tokens: 10,
            output_tokens: 5,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        let db = DailyBudgetState {
            spent_today_usd: 10.0,
            limit_usd: 5.00,
            computed_at_ms: 0,
            // far future → paused
            dismissed_until_unix: now_unix() + 86_400,
        };
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "sonnet-4-6",
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                Some(&usage),
                0,
                false,
                None,
                false,
                true,
                0, // injected_tokens
                None,
                0,
                None,
                None,
                None,
                false,
                Some(&db),
                None,
                false,
                None,
                LogAwareness::Hidden,
                0,
            );
        })
        .unwrap();
        let txt = buffer_text(&t);
        assert!(
            !txt.contains("budget:"),
            "paused budget should not render: {txt}"
        );
    }

    #[test]
    fn test_status_state_display_text() {
        assert_eq!(StatusState::Idle.display_text(), "Ready");
        assert_eq!(StatusState::Streaming.display_text(), "Streaming...");
        assert_eq!(
            StatusState::Executing {
                tool_name: "bash".to_string(),
                elapsed_ms: 500,
            }
            .display_text(),
            "Executing bash..."
        );
        assert_eq!(
            StatusState::Retrying {
                attempt: 2,
                max: 5,
                next_in_ms: 4000,
            }
            .display_text(),
            "Retrying (2/5) in 4.0s"
        );
    }

    #[test]
    fn test_status_state_is_active() {
        assert!(!StatusState::Idle.is_active());
        assert!(StatusState::Streaming.is_active());
        assert!(
            StatusState::Executing {
                tool_name: "test".to_string(),
                elapsed_ms: 0,
            }
            .is_active()
        );
        assert!(
            StatusState::Retrying {
                attempt: 1,
                max: 5,
                next_in_ms: 1000,
            }
            .is_active()
        );
    }

    #[test]
    fn status_bar_renders_read_only_badge() {
        let backend = TestBackend::new(200, 1);
        let mut t = Terminal::new(backend).unwrap();
        let theme = Theme::dark();
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "sonnet-4-6",
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                None,
                0,
                false,
                None,
                false,
                true,
                0, // injected_tokens
                None,
                0,
                None,
                None,
                None,
                false,
                None,
                None,
                true,
                None,
                LogAwareness::Hidden,
                0,
            );
        })
        .unwrap();
        let txt = buffer_text(&t);
        assert!(txt.contains("READ-ONLY"), "READ-ONLY badge missing: {txt}");
    }

    // Story 11.4 AC7: `mem: off` segment renders iff context injection is OFF;
    // it is distinct from the `ctx: N/M` window ratio (Q3).
    #[test]
    fn status_bar_renders_mem_off_when_injection_disabled() {
        fn draw(injection_on: bool) -> String {
            let backend = TestBackend::new(200, 1);
            let mut t = Terminal::new(backend).unwrap();
            let theme = Theme::dark();
            t.draw(|frame| {
                render(
                    frame,
                    frame.area(),
                    "sonnet-4-6",
                    None,
                    &StatusState::Idle,
                    &theme,
                    0,
                    &[],
                    0,
                    20,
                    PermissionMode::Normal,
                    None,
                    200_000,
                    false,
                    None,
                    false,
                    injection_on,
                    0, // injected_tokens
                    None,
                    0,
                    None,
                    None,
                    None,
                    false,
                    None,
                    None,
                    false,
                    None,
                    LogAwareness::Hidden,
                    0,
                );
            })
            .unwrap();
            buffer_text(&t)
        }

        let off = draw(false);
        assert!(
            off.contains("mem: off"),
            "expected `mem: off` segment: {off}"
        );
        let on = draw(true);
        assert!(
            !on.contains("mem: off"),
            "`mem: off` must NOT show when injection is on: {on}"
        );
    }

    // Story 11.4 AC3: injected token cost is shown when > 0.
    #[test]
    fn status_bar_renders_injected_token_cost_when_present() {
        let backend = TestBackend::new(200, 1);
        let mut t = Terminal::new(backend).unwrap();
        let theme = Theme::dark();
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "sonnet-4-6",
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                None,
                200_000,
                false,
                None,
                false,
                true,
                123, // injected_tokens
                None,
                0,
                None,
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                LogAwareness::Hidden,
                0,
            );
        })
        .unwrap();
        let txt = buffer_text(&t);
        assert!(
            txt.contains("+123 ctx"),
            "expected `+123 ctx` segment: {txt}"
        );
    }

    // ── Story 19.16g — the transparency-log reminder segment ────────────────

    /// Render one real status bar row and return its cells.
    fn draw_reminder_bar(
        width: u16,
        model: &str,
        session_title: Option<&str>,
        hint: Option<&str>,
        awareness: LogAwareness,
    ) -> ratatui::buffer::Buffer {
        let mut t = Terminal::new(TestBackend::new(width, 1)).unwrap();
        let theme = Theme::dark();
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                model,
                Some("provider-with-a-long-id"),
                &StatusState::Streaming,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                None,
                200_000,
                true,
                session_title,
                true,
                false,
                0,
                hint,
                3,
                Some("a-very-long-agent-name-that-exceeds"),
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                awareness,
                0,
            );
        })
        .unwrap();
        t.backend().buffer().clone()
    }

    fn row_text(buffer: &ratatui::buffer::Buffer) -> String {
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, 0)).unwrap().symbol())
            .collect()
    }

    /// Story 21.3 A10: the default status tail, one gap cell plus `^X menu`.
    const TAIL: &str = " ^X menu";

    /// The last `segment.len()` cells, read cell by cell.
    fn right_edge(buffer: &ratatui::buffer::Buffer, cells: u16) -> String {
        let width = buffer.area.width;
        (width.saturating_sub(cells)..width)
            .map(|x| buffer.cell((x, 0)).unwrap().symbol())
            .collect()
    }

    #[test]
    fn unseen_count_is_bounded_and_hidden_at_zero() {
        // K01 / M01: exact, capped, unavailable, hidden — at the right edge.
        for (awareness, expected) in [
            (LogAwareness::Unseen(1), Some("log: 1")),
            (LogAwareness::Unseen(99), Some("log: 99")),
            (LogAwareness::Unseen(100), Some("log: 99+")),
            (LogAwareness::Unseen(150), Some("log: 99+")),
            (LogAwareness::Unavailable, Some("log: ?")),
            (LogAwareness::Unseen(0), None),
            (LogAwareness::Hidden, None),
        ] {
            let buffer = draw_reminder_bar(200, "sonnet-4-6", None, None, awareness);
            let row = row_text(&buffer);
            match expected {
                Some(segment) => {
                    assert_eq!(
                        right_edge(&buffer, segment.len() as u16 + 1 + TAIL.len() as u16),
                        format!(" {segment}{TAIL}"),
                        "{awareness:?}: {row}"
                    );
                    assert_eq!(row.matches("log:").count(), 1, "{row}");
                }
                None => assert!(!row.contains("log:"), "{awareness:?}: {row}"),
            }
        }
    }

    #[test]
    fn log_reminder_is_passive() {
        // AC2: muted meta styling on the status background, no added emphasis.
        let theme = Theme::dark();
        let expected = theme.typography.meta.fg(theme.colors.fg_muted);
        let buffer = draw_reminder_bar(120, "sonnet-4-6", None, None, LogAwareness::Unseen(7));
        assert_eq!(right_edge(&buffer, 6), "log: 7");
        assert!(!row_text(&buffer).contains("^X menu"));
        for x in 114..120 {
            let cell = buffer.cell((x, 0)).unwrap();
            assert_eq!(cell.fg, expected.fg.unwrap());
            assert_eq!(cell.bg, theme.colors.status_bg);
            assert_eq!(
                cell.modifier, expected.add_modifier,
                "no emphasis beyond the meta token"
            );
        }
    }

    #[test]
    fn unseen_segment_survives_narrow_and_unicode_prefixes() {
        // K07 / M07: the whole segment stays visible at every width, however
        // long (or wide) the left content; the optional hint yields first.
        let long_model = "claude-sonnet-4-6-with-an-extremely-long-model-identifier";
        let cjk_session = "한국어 세션 제목이 매우 길다 中文会话名称也很长";
        for width in [40u16, 60, 80, 120, 200] {
            for (awareness, segment) in [
                (LogAwareness::Unseen(7), "log: 7"),
                (LogAwareness::Unseen(150), "log: 99+"),
                (LogAwareness::Unavailable, "log: ?"),
            ] {
                for (model, session) in [(long_model, None), ("m", Some(cjk_session))] {
                    let buffer =
                        draw_reminder_bar(width, model, session, Some("^X d detach"), awareness);
                    let row = row_text(&buffer);
                    let tail = if row.contains("^X menu") { TAIL } else { "" };
                    assert!(
                        row.ends_with(&format!(" {segment}{tail}")),
                        "width {width}, {awareness:?}, {model}: {row}"
                    );
                }
            }
        }
        // Exactly the segment's width: the segment alone, no separator.
        let exact = draw_reminder_bar(6, long_model, None, None, LogAwareness::Unseen(7));
        assert_eq!(row_text(&exact), "log: 7");
        // Narrower than the segment: omitted whole, never a partial number.
        let narrow = draw_reminder_bar(5, "m", None, None, LogAwareness::Unseen(7));
        assert!(!row_text(&narrow).contains('7'), "{}", row_text(&narrow));
        assert!(!row_text(&narrow).contains("log"), "{}", row_text(&narrow));
    }

    // ── Story 21.11 AC4/K4: display-width correctness ──────────────────────
    // A minimal real status row: the left side is ` {model} │ Normal │
    // Ready` (18 cells + the model's cells), the hint is right-aligned in what
    // remains after the optional log reservation.

    const C: &str = "界";
    const G: &str = "👨\u{200d}👩\u{200d}👧";

    fn draw_minimal(
        width: u16,
        model: &str,
        hint: Option<&str>,
        agent: Option<&str>,
        awareness: LogAwareness,
    ) -> ratatui::buffer::Buffer {
        let mut t = Terminal::new(TestBackend::new(width, 1)).unwrap();
        let theme = Theme::dark();
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                model,
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                None,
                0,
                false,
                None,
                false,
                true,
                0,
                hint,
                0,
                agent,
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                awareness,
                0,
            );
        })
        .unwrap();
        t.backend().buffer().clone()
    }

    /// The row as painted glyphs; wide-glyph continuation cells are skipped.
    fn glyph_row(buffer: &ratatui::buffer::Buffer) -> String {
        let mut out = String::new();
        let mut x = 0u16;
        while x < buffer.area.width {
            let symbol = buffer.cell((x, 0)).unwrap().symbol();
            out.push_str(symbol);
            x += u16::try_from(geom::cells(symbol).max(1)).unwrap();
        }
        out
    }

    #[test]
    fn display_width_status_hint_respects_the_log_reservation_edge() {
        // 60 columns, `^X menu` reserved with its gap (8 cells) and `log: 7`
        // reserved with its gap (7 cells): the left region is 45 cells; beside
        // `模型` (22) that leaves 22 hint cells.
        let cases: Vec<(String, bool)> = vec![
            ("h".repeat(22), true),
            ("h".repeat(23), false),
            (format!("{G}{}", "h".repeat(20)), true),
            (format!("{G}{}", "h".repeat(21)), false),
            (format!("{C}{}", "h".repeat(20)), true),
            (format!("{C}{}", "h".repeat(21)), false),
        ];
        for (hint, fits) in cases {
            let buffer = draw_minimal(60, "模型", Some(&hint), None, LogAwareness::Unseen(7));
            let row = glyph_row(&buffer);
            let trimmed = row.trim_end();
            assert_eq!(geom::cells(&row), 60, "{hint:?}: {row:?}");
            assert!(
                trimmed.ends_with(" log: 7 ^X menu"),
                "reserved segment intact: {row:?}"
            );
            if fits {
                assert!(
                    trimmed.ends_with(&format!("{hint} log: 7 ^X menu")),
                    "{hint:?} must end one gap before the segment: {row:?}"
                );
            } else {
                assert!(!row.contains("hh"), "{hint:?} must be omitted: {row:?}");
                assert!(!row.contains(G), "{hint:?}: {row:?}");
            }
        }
    }

    // ── Story 21.1 — YOLO status fact and the `Log !N` notice badge ────────

    /// Render one real row with an explicit permission mode, status and unseen
    /// notice count.
    fn draw_notice_bar(
        width: u16,
        status: &StatusState,
        mode: PermissionMode,
        hint: Option<&str>,
        awareness: LogAwareness,
        unseen_notices: u64,
    ) -> String {
        let mut t = Terminal::new(TestBackend::new(width, 1)).unwrap();
        let theme = Theme::dark();
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "m",
                None,
                status,
                &theme,
                0,
                &[],
                0,
                20,
                mode,
                None,
                0,
                false,
                None,
                false,
                true,
                0,
                hint,
                0,
                None,
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                awareness,
                unseen_notices,
            );
        })
        .unwrap();
        row_text(t.backend().buffer())
    }

    #[test]
    fn story21_1_yolo_is_a_status_fact_of_the_permission_mode() {
        // A12: the fact comes from `permission_mode`, never from a producer's
        // sticky flash — it shows while idle and yields to specific statuses.
        let idle = StatusState::Idle;
        let row = draw_notice_bar(
            120,
            &idle,
            PermissionMode::Yolo,
            None,
            LogAwareness::Hidden,
            0,
        );
        // Story 23.1: unset (no sandbox established) reads as NO SANDBOX.
        assert!(row.contains(YOLO_FACT_UNCONFINED), "{row}");
        assert_eq!(yolo_fact(true), YOLO_FACT_CONFINED);
        assert_eq!(yolo_fact(false), YOLO_FACT_UNCONFINED);
        assert!(YOLO_FACT_CONFINED.starts_with("⚠ YOLO confined to the workspace"));
        assert!(YOLO_FACT_UNCONFINED.starts_with("⚠ YOLO NO SANDBOX"));
        assert!(!row.contains("Ready"), "{row}");

        let row = draw_notice_bar(
            120,
            &idle,
            PermissionMode::Normal,
            None,
            LogAwareness::Hidden,
            0,
        );
        assert!(!row.contains("YOLO"), "{row}");
        assert!(row.contains("Ready"), "{row}");

        let row = draw_notice_bar(
            120,
            &StatusState::Streaming,
            PermissionMode::Yolo,
            None,
            LogAwareness::Hidden,
            0,
        );
        assert!(row.contains("Streaming..."), "{row}");
        assert!(!row.contains("auto-approved"), "{row}");
    }

    /// Story 23.1 review CR231-02: at 80 columns, with a long model name, real
    /// token counters, a context window and a session title, the bound (NO
    /// SANDBOX / confined) is still on the row in both states.
    #[test]
    fn yolo_bound_survives_eighty_columns() {
        let usage = UsageInfo {
            input_tokens: 123_456,
            output_tokens: 7_890,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: true,
        };
        for (enforced, bound) in [(false, "NO SANDBOX"), (true, "YOLO confined")] {
            TEST_SANDBOX_ENFORCED.with(|c| c.set(Some(enforced)));
            let mut t = Terminal::new(TestBackend::new(80, 1)).unwrap();
            let theme = Theme::dark();
            t.draw(|frame| {
                render(
                    frame,
                    frame.area(),
                    "claude-sonnet-4-6-20250929",
                    Some("anthropic"),
                    &StatusState::Idle,
                    &theme,
                    0,
                    &[],
                    0,
                    20,
                    PermissionMode::Yolo,
                    Some(&usage),
                    200_000,
                    true,
                    Some("Refactor the sandbox resolver and its tests"),
                    false,
                    true,
                    0,
                    None,
                    0,
                    None,
                    None,
                    None,
                    false,
                    None,
                    None,
                    false,
                    None,
                    LogAwareness::Hidden,
                    3,
                );
            })
            .unwrap();
            let row = row_text(t.backend().buffer());
            assert!(
                row.contains(bound),
                "{bound} must survive 80 columns: {row:?}"
            );
        }
        TEST_SANDBOX_ENFORCED.with(|c| c.set(None));
    }

    #[test]
    fn story21_1_notice_badge_is_bounded_and_hidden_at_zero() {
        // AC5: `Log !N`, capped `99+`, absent while nothing is unseen.
        for (unseen, expected) in [
            (0u64, None),
            (1, Some("Log !1")),
            (99, Some("Log !99")),
            (100, Some("Log !99+")),
            (5_000, Some("Log !99+")),
        ] {
            let row = draw_notice_bar(
                120,
                &StatusState::Idle,
                PermissionMode::Normal,
                None,
                LogAwareness::Hidden,
                unseen,
            );
            match expected {
                Some(segment) => {
                    assert_eq!(row.matches("Log !").count(), 1, "{unseen}: {row}");
                    assert!(
                        row.trim_end().ends_with(&format!("{segment}{TAIL}")),
                        "{unseen}: {row}"
                    );
                }
                None => assert!(!row.contains("Log !"), "{unseen}: {row}"),
            }
        }
    }

    #[test]
    fn story21_1_notice_badge_sits_beside_the_log_reminder_and_yields_before_the_hint() {
        // The `log: N` reminder keeps the right edge; the badge is admitted
        // beside it and the hint, and is the first thing dropped when the
        // hint alone fits but the hint plus the badge would not.
        let row = draw_notice_bar(
            120,
            &StatusState::Idle,
            PermissionMode::Normal,
            Some("^X d detach"),
            LogAwareness::Unseen(7),
            3,
        );
        assert!(row.trim_end().ends_with(" log: 7 ^X menu"), "{row}");
        assert!(row.contains("Log !3 ^X d detach"), "{row}");

        // 80 columns: the `^X menu` tail leaves 72 cells and the left side is
        // ~19 cells, a 50-cell hint fits alone (70) but not beside the
        // 6-cell badge (77).
        let hint = "h".repeat(50);
        let row = draw_notice_bar(
            80,
            &StatusState::Idle,
            PermissionMode::Normal,
            Some(&hint),
            LogAwareness::Hidden,
            3,
        );
        assert!(
            row.trim_end().ends_with(&format!("{hint}{TAIL}")),
            "hint stays: {row}"
        );
        assert!(!row.contains("Log !"), "badge yields first: {row}");
    }

    // ── Story 21.3 A10 — the status tail ───────────────────────────────────

    fn draw_tail_bar(width: u16, awareness: LogAwareness, badges: NoticeBadges) -> String {
        let mut t = Terminal::new(TestBackend::new(width, 1)).unwrap();
        let theme = Theme::dark();
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                "m",
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                None,
                0,
                false,
                None,
                false,
                true,
                0,
                None,
                0,
                None,
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                awareness,
                badges,
            );
        })
        .unwrap();
        row_text(t.backend().buffer())
    }

    fn effort_chip(limit_requested: crate::domain::models::reasoning::Reasoning) -> NoticeBadges {
        use crate::adapters::tui::effort::{EffortView, ViewFacts};
        use crate::domain::models::reasoning::{Adjustment, ResolvedReasoning};
        let mut view = EffortView::default();
        view.store(
            ViewFacts {
                conversation: "c".into(),
                own: Some(limit_requested),
                configured: Default::default(),
                provider: "p".into(),
                model: "m".into(),
                sent: None,
                running: false,
            },
            ResolvedReasoning {
                requested: limit_requested,
                effective: limit_requested,
                adjustment: Some(Adjustment::Unverified),
            },
            None,
        );
        NoticeBadges {
            effort: view.chip(),
            ..Default::default()
        }
    }

    /// Story 22.2: the chip reads `effort H?` at 80 columns, spells itself out at 120, never
    /// paints a marker alone and goes whole when the facts that must stay need the row.
    #[test]
    fn story22_2_the_effort_chip_is_compact_at_80_words_at_120_and_whole_or_absent() {
        use crate::domain::models::reasoning::{Effort, Reasoning};
        let high = Reasoning::Effort(Effort::High);
        let row = draw_tail_bar(80, LogAwareness::Hidden, effort_chip(high));
        assert!(row.contains(" │ effort H? │ "), "{row}");
        assert!(!row.contains("effort high"), "{row}");
        let wide = draw_tail_bar(130, LogAwareness::Hidden, effort_chip(high));
        assert!(wide.contains("effort high selected, unverified"), "{wide}");
        // No resolution, no chip: the default layout is untouched.
        let none = draw_tail_bar(80, LogAwareness::Hidden, NoticeBadges::default());
        assert!(!none.contains("effort"), "{none}");
        // Narrow: the chip yields whole, never `effort`, `H` or `?` cut off.
        for width in 14..=40 {
            let row = draw_tail_bar(width, LogAwareness::Hidden, effort_chip(high));
            let painted = row.contains("effort");
            let whole = row.contains("effort H?");
            assert!(!painted || whole, "{width}: a half-clipped chip: {row}");
            assert!(
                !row.contains(" H?") || whole,
                "{width}: a lone marker: {row}"
            );
        }
    }

    /// Story 22.2 (D5): the chip is the lowest-priority fact. The real 80x24 default session
    /// (model, token counts, profile, a model that offers no tier so the chip reads `effort D`)
    /// must still paint the `Log !N` badge and the `^X menu` tail: the chip yields first.
    #[test]
    fn story22_2_the_effort_chip_yields_before_the_log_badge_and_the_menu_tail_at_80() {
        use crate::adapters::tui::effort::{EffortView, ViewFacts};
        use crate::domain::models::profile::ProfileIdentityColor;
        use crate::domain::models::reasoning::{Adjustment, ResolvedReasoning};
        let mut view = EffortView::default();
        view.store(
            ViewFacts {
                conversation: "c".into(),
                own: None,
                configured: Default::default(),
                provider: "anthropic".into(),
                model: "claude-sonnet-4-6".into(),
                sent: None,
                running: false,
            },
            ResolvedReasoning {
                requested: Default::default(),
                effective: Default::default(),
                adjustment: None,
            },
            Some(Adjustment::NotYetSupported),
        );
        let usage = UsageInfo {
            input_tokens: 190,
            output_tokens: 8,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        let profile = ActiveProfileSnapshot {
            name: "coding".into(),
            identity_color: ProfileIdentityColor(4),
            preview: false,
        };
        let draw = |unseen: u64, turned: bool, chip: bool| {
            let mut t = Terminal::new(TestBackend::new(80, 1)).unwrap();
            let theme = Theme::dark();
            t.draw(|frame| {
                render(
                    frame,
                    frame.area(),
                    "anthropic/claude-sonnet-4-6",
                    None,
                    &StatusState::Idle,
                    &theme,
                    0,
                    &[],
                    0,
                    20,
                    PermissionMode::Normal,
                    turned.then_some(&usage),
                    0,
                    false,
                    None,
                    false,
                    true,
                    0,
                    None,
                    0,
                    None,
                    None,
                    None,
                    false,
                    None,
                    Some(&profile),
                    false,
                    None,
                    LogAwareness::Hidden,
                    NoticeBadges {
                        unseen,
                        effort: if chip { view.chip() } else { None },
                        ..Default::default()
                    },
                );
            })
            .unwrap();
            row_text(t.backend().buffer())
        };
        // J21 `notify`: a fresh session with one unseen warning keeps its badge and tail.
        let control = draw(1, false, false);
        assert!(control.contains("Log !1"), "control, badge fits: {control}");
        assert!(
            control.trim_end().ends_with("^X menu"),
            "control: {control}"
        );
        let row = draw(1, false, true);
        assert!(row.contains("Log !1"), "badge kept: {row}");
        assert!(row.trim_end().ends_with("^X menu"), "tail kept: {row}");
        // J21 `keys`: after a turn (token counts) the tail is still the rightmost segment.
        let control = draw(0, true, false);
        assert!(
            control.trim_end().ends_with("^X menu"),
            "control: {control}"
        );
        let row = draw(0, true, true);
        assert!(row.trim_end().ends_with("^X menu"), "tail kept: {row}");
        // ... even while an unseen warning (whose badge cannot fit beside it) is counted.
        let row = draw(1, true, true);
        assert!(row.trim_end().ends_with("^X menu"), "tail kept: {row}");
    }

    /// One status row of `width` cells with a model name of `model_len` cells.
    fn draw_fit(
        width: u16,
        model: &dyn Fn(usize) -> String,
        model_len: usize,
        hint: Option<&str>,
        unseen: u64,
        effort: Option<NoticeBadges>,
    ) -> String {
        let mut t = Terminal::new(TestBackend::new(width, 1)).unwrap();
        let theme = Theme::dark();
        let model = model(model_len);
        let badges = NoticeBadges {
            unseen,
            ..effort.unwrap_or_default()
        };
        t.draw(|frame| {
            render(
                frame,
                frame.area(),
                &model,
                None,
                &StatusState::Idle,
                &theme,
                0,
                &[],
                0,
                20,
                PermissionMode::Normal,
                None,
                0,
                false,
                None,
                false,
                true,
                0,
                hint,
                0,
                None,
                None,
                None,
                false,
                None,
                None,
                false,
                None,
                LogAwareness::Hidden,
                badges,
            );
        })
        .unwrap();
        row_text(t.backend().buffer())
    }

    /// Story 22.2 (D5): over every model length, at both chip widths, with and without a
    /// contextual hint (the focused tool's `[Enter] Inspect` and a plain one), the chip never
    /// costs the row the `^X menu` tail or the `Log !N` badge the chip-free row paints.
    /// Returns, per (width, hint, unseen), the model lengths where the chip-free row paints
    /// the tail and the badge and the chip row painted `form`.
    fn chip_priority_sweep(
        width: u16,
        model: &dyn Fn(usize) -> String,
        hint: Option<&str>,
        unseen: u64,
        form: &str,
    ) -> (Vec<usize>, Vec<usize>) {
        use crate::domain::models::reasoning::{Effort, Reasoning};
        let chip = effort_chip(Reasoning::Effort(Effort::High));
        let (mut chipped, mut badge_only) = (Vec::new(), Vec::new());
        for len in 1..usize::from(width) {
            let bare = draw_fit(width, model, len, hint, unseen, None);
            let with = draw_fit(width, model, len, hint, unseen, Some(chip.clone()));
            let (tail, badge) = (bare.contains("^X menu"), bare.contains("Log !"));
            assert!(
                !tail || with.contains("^X menu"),
                "{width} {hint:?} {unseen} len {len}: chip cost the tail\n{bare}\n{with}"
            );
            assert!(
                !badge || with.contains("Log !"),
                "{width} {hint:?} {unseen} len {len}: chip cost the badge\n{bare}\n{with}"
            );
            let painted = with.contains("effort");
            assert!(
                !painted
                    || with.contains(" │ effort H? │")
                    || with.contains("effort high selected, unverified"),
                "{width} len {len}: a half-clipped chip\n{with}"
            );
            // The status fact outranks every optional segment: a chip never costs the row it.
            assert!(
                !bare.contains("Ready") || with.contains("Ready"),
                "{width} {hint:?} {unseen} len {len}: chip cost the status\n{bare}\n{with}"
            );
            if tail && badge && with.contains(form) {
                chipped.push(len);
            }
            if badge && !tail {
                badge_only.push(len);
                assert!(with.contains("Log !"), "badge-only boundary\n{with}");
            }
        }
        (chipped, badge_only)
    }

    #[test]
    fn story22_2_the_chip_never_displaces_the_tail_or_badge_with_or_without_a_hint() {
        let inspect = crate::adapters::tui::keymap::render_tips::inspect_tip().unwrap();
        for hint in [None, Some(inspect.as_str()), Some("^X d detach · i type")] {
            for unseen in [0, 1] {
                chip_priority_sweep(80, &|n| "m".repeat(n), hint, unseen, "effort H?");
                chip_priority_sweep(120, &|n| "m".repeat(n), hint, unseen, "effort H?");
            }
        }
    }

    /// The renderer clips the model to a whole-grapheme prefix that can be narrower than its
    /// budget; the fit prediction must measure that prefix, not assume the budget is used
    /// (RTL ligature pairs, CJK and combining sequences, at the narrowest bars too).
    #[test]
    fn story22_2_the_chip_budget_measures_the_clipped_model_of_wide_glyphs() {
        for unit in ["لا", "界", "e\u{301}", "👨\u{200d}👩"] {
            for width in [36, 44, 80, 120] {
                for unseen in [0, 1] {
                    chip_priority_sweep(width, &|n| unit.repeat(n), None, unseen, "effort H?");
                }
            }
        }
    }

    /// Ratatui paints one grapheme at a time, so a mixed-script model (Arabic lam-alef pairs
    /// are one cell as a string but two as graphemes) consumes more cells than its string
    /// width. At 120 columns `لا`×10 + `m`×59 with a spelled-out chip used to leave the paint
    /// 10 cells short: the predictor admitted the wide chip and the tail, and ` │ Ready` was cut.
    #[test]
    fn story22_2_the_chip_fit_uses_the_painters_grapheme_cell_accounting() {
        use crate::domain::models::reasoning::{Effort, Reasoning};
        let mixed = |n: usize| "لا".repeat(n.min(10)) + &"m".repeat(n.saturating_sub(10));
        let chip = effort_chip(Reasoning::Effort(Effort::High));
        let row = draw_fit(120, &mixed, 69, None, 0, Some(chip));
        assert!(row.contains("Ready"), "{row}");
        assert!(row.trim_end().ends_with("^X menu"), "{row}");
        for width in [60, 80, 120] {
            for unseen in [0, 1] {
                chip_priority_sweep(width, &mixed, None, unseen, "effort H?");
            }
        }
    }

    /// At 120 columns the spelled-out chip may not cost the tail or badge: a row the chip-free
    /// form fits with both, whose spelled-out chip would not, takes the compact code instead
    /// of dropping them (or clipping the model).
    #[test]
    fn story22_2_a_wide_chip_that_would_cost_the_tail_falls_back_to_the_compact_code() {
        let (compact, _) = chip_priority_sweep(120, &|n| "m".repeat(n), None, 1, " │ effort H? │");
        assert!(!compact.is_empty(), "no compact fallback row at 120");
        let (wide, _) = chip_priority_sweep(
            120,
            &|n| "m".repeat(n),
            None,
            1,
            "effort high selected, unverified",
        );
        assert!(
            !wide.is_empty(),
            "the wide chip must still show where there is room"
        );
        assert!(
            compact.iter().all(|len| !wide.contains(len)),
            "{compact:?} {wide:?}"
        );
    }

    /// With the focused tool's `[Enter] Inspect` cue the hint, tail and badge together fit a
    /// row exactly; the chip must give way to that budget, not to the later reservation.
    #[test]
    fn story22_2_the_chip_budget_includes_the_inspect_hint() {
        let inspect = crate::adapters::tui::keymap::render_tips::inspect_tip().unwrap();
        let (chipped, _) =
            chip_priority_sweep(80, &|n| "m".repeat(n), Some(&inspect), 1, "effort H?");
        let (tight, _) =
            chip_priority_sweep(80, &|n| "m".repeat(n), Some(&inspect), 1, "[Enter] Inspect");
        assert!(!tight.is_empty(), "hint, tail and badge never fit at 80");
        assert!(
            !chipped.is_empty(),
            "the chip still shows where there is room"
        );
    }

    /// When only the badge fits beside the row (the tail cannot), the chip yields to the badge.
    #[test]
    fn story22_2_a_badge_only_row_keeps_its_badge_over_the_chip() {
        let (_, badge_only) = chip_priority_sweep(80, &|n| "m".repeat(n), None, 1, "effort H?");
        assert!(!badge_only.is_empty(), "no badge-only boundary row at 80");
    }

    /// The hosted 120x30 row (model, Normal, ctx 0/1m, Ready, `coding` profile): the
    /// chip-free row is 82 cells, the tail 8, the spelled-out chip 34 (124 in all), so the
    /// tail wins at 120 and the chip takes the compact code; at exactly 124 it spells out.
    #[test]
    fn story22_2_the_spelled_out_chip_appears_exactly_when_it_fits_beside_the_tail() {
        use crate::domain::models::profile::ProfileIdentityColor;
        use crate::domain::models::reasoning::{Effort, Reasoning};
        let profile = ActiveProfileSnapshot {
            name: "coding".into(),
            identity_color: ProfileIdentityColor(4),
            preview: false,
        };
        let draw = |width: u16, effort: Option<NoticeBadges>| {
            let mut t = Terminal::new(TestBackend::new(width, 1)).unwrap();
            let theme = Theme::dark();
            t.draw(|frame| {
                render(
                    frame,
                    frame.area(),
                    "openrouter/anthropic/claude-opus-4.7",
                    None,
                    &StatusState::Idle,
                    &theme,
                    0,
                    &[],
                    0,
                    20,
                    PermissionMode::Normal,
                    None,
                    1_000_000,
                    false,
                    None,
                    false,
                    true,
                    0,
                    None,
                    0,
                    None,
                    None,
                    None,
                    false,
                    None,
                    Some(&profile),
                    false,
                    None,
                    LogAwareness::Hidden,
                    effort.unwrap_or_default(),
                );
            })
            .unwrap();
            row_text(t.backend().buffer())
        };
        let low = effort_chip(Reasoning::Effort(Effort::Low));
        let bare = draw(120, None);
        assert_eq!(
            geom::cells(bare.split("^X menu").next().unwrap().trim_end()),
            82,
            "{bare}"
        );
        let row = draw(120, Some(low.clone()));
        assert!(row.contains(" │ effort L? │ ctx: 0/1m (0%)"), "{row}");
        assert!(row.trim_end().ends_with("^X menu"), "{row}");
        let row = draw(123, Some(low.clone()));
        assert!(row.contains(" │ effort L? │ "), "{row}");
        assert!(row.trim_end().ends_with("^X menu"), "{row}");
        let row = draw(124, Some(low));
        assert!(
            row.contains(" │ effort low selected, unverified │ "),
            "{row}"
        );
        assert!(row.trim_end().ends_with("^X menu"), "{row}");
    }

    #[test]
    fn story21_4_model_budget_keeps_whole_graphemes_and_state() {
        let model = G.repeat(20);
        let buffer = draw_minimal(60, &model, None, None, LogAwareness::Unseen(7));
        let row = glyph_row(&buffer);
        assert_eq!(geom::cells(&row), 60, "{row}");
        assert_eq!(row.matches(G).count(), 17, "{row}");
        assert!(row.contains(" │ Normal │ Ready"), "{row}");
        assert!(row.trim_end().ends_with("log: 7"), "{row}");
        assert!(!row.contains("^X menu"), "{row}");
    }

    #[test]
    fn a_replayed_pane_says_replay_next_to_its_attachment_and_a_person_s_does_not() {
        let draw = |replay: bool| {
            let info = crate::adapters::tui::state::AttachInfo {
                replay,
                ..Default::default()
            };
            let mut terminal = Terminal::new(TestBackend::new(80, 1)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        frame.area(),
                        "(daemon)",
                        None,
                        &StatusState::Idle,
                        &Theme::dark(),
                        0,
                        &[],
                        0,
                        20,
                        PermissionMode::Normal,
                        None,
                        0,
                        false,
                        None,
                        false,
                        true,
                        0,
                        None,
                        0,
                        None,
                        None,
                        None,
                        false,
                        None,
                        None,
                        false,
                        Some(&info),
                        LogAwareness::Unseen(0),
                        NoticeBadges::default(),
                    );
                })
                .unwrap();
            row_text(terminal.backend().buffer())
        };
        assert!(draw(true).contains("attached REPLAY"), "{}", draw(true));
        assert!(!draw(false).contains("REPLAY"), "{}", draw(false));
    }

    #[test]
    fn story21_3_state_and_counters_take_priority_over_whole_hint_tails() {
        let usage = UsageInfo {
            input_tokens: 109,
            output_tokens: 19,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        for width in [60u16, 80, 130] {
            for attached in [
                None,
                Some(crate::adapters::tui::state::AttachInfo::default()),
            ] {
                for hint in [None, Some("^X d detach · i type · ? help")] {
                    let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
                    terminal
                        .draw(|frame| {
                            render(
                                frame,
                                frame.area(),
                                "(daemon)",
                                None,
                                &StatusState::Idle,
                                &Theme::dark(),
                                0,
                                &[],
                                0,
                                20,
                                PermissionMode::Normal,
                                Some(&usage),
                                0,
                                false,
                                None,
                                false,
                                true,
                                0,
                                hint,
                                0,
                                None,
                                None,
                                None,
                                false,
                                None,
                                None,
                                false,
                                attached.as_ref(),
                                LogAwareness::Unseen(5),
                                NoticeBadges::default(),
                            );
                        })
                        .unwrap();
                    let row = row_text(terminal.backend().buffer());
                    let core = if attached.is_some() {
                        " (daemon) │ attached │ Normal │ ↑109 ↓19 │ Ready"
                    } else {
                        " (daemon) │ Normal │ ↑109 ↓19 │ Ready"
                    };
                    assert!(row.starts_with(core), "{width}: {row}");
                    assert!(row.contains("log: 5"), "{width}: {row}");
                    let menu_fits = geom::cells(core) + 7 + TAIL.len() <= width as usize;
                    assert_eq!(row.contains("^X menu"), menu_fits, "{width}: {row}");
                    let hint_fits = hint.is_some_and(|text| {
                        geom::cells(core) + 7 + TAIL.len() + 1 + geom::cells(text) <= width as usize
                    });
                    assert_eq!(row.contains("^X d detach"), hint_fits, "{width}: {row}");
                    assert_eq!(
                        row.matches('^').count(),
                        usize::from(menu_fits) + usize::from(hint_fits),
                        "no partial hint: {width}: {row}"
                    );
                    if width == 130 {
                        assert!(menu_fits, "{row}");
                        assert_eq!(hint_fits, hint.is_some(), "{row}");
                    }
                }
            }
        }
    }

    #[test]
    fn story21_3_tail_is_rightmost_and_covers_no_neighbour_at_60_80_130() {
        let cue = decision_queue::status_cue(2).unwrap();
        for width in [60u16, 80, 130] {
            // cue + reminder + tail: the tail owns the edge, the others sit beside it.
            let badges = NoticeBadges {
                unseen: 0,
                decisions: 2,
                ..Default::default()
            };
            let row = draw_tail_bar(width, LogAwareness::Unseen(7), badges);
            assert!(
                row.trim_end().ends_with(&format!("{cue} log: 7{TAIL}")),
                "{width}: {row}"
            );
            // badge + reminder + tail.
            let badges = NoticeBadges {
                unseen: 3,
                decisions: 0,
                ..Default::default()
            };
            let row = draw_tail_bar(width, LogAwareness::Unseen(7), badges);
            assert!(
                row.trim_end().ends_with(&format!("Log !3 log: 7{TAIL}")),
                "{width}: {row}"
            );
            assert_eq!(row.matches("^X menu").count(), 1, "{width}: {row}");
        }
        // All four segments where the row has room for the badge.
        for width in [80u16, 130] {
            let badges = NoticeBadges {
                unseen: 3,
                decisions: 2,
                ..Default::default()
            };
            let row = draw_tail_bar(width, LogAwareness::Unseen(7), badges);
            assert!(
                row.trim_end()
                    .ends_with(&format!("Log !3 {cue} log: 7{TAIL}")),
                "{width}: {row}"
            );
        }
    }

    #[test]
    fn story21_3_tail_shows_pending_prefix_and_hides_when_unavailable() {
        use crate::adapters::tui::keymap::render::{PendingPrefix, StatusTail};
        for (tail, text) in [
            (StatusTail::Pending(PendingPrefix::Z), "z…"),
            (StatusTail::Pending(PendingPrefix::BracketOpen), "[…"),
            (StatusTail::Pending(PendingPrefix::BracketClose), "]…"),
            (StatusTail::Pending(PendingPrefix::Leader), "^X…"),
        ] {
            let badges = NoticeBadges {
                tail,
                ..Default::default()
            };
            let row = draw_tail_bar(80, LogAwareness::Hidden, badges);
            assert!(row.trim_end().ends_with(&format!(" {text}")), "{row}");
            assert!(!row.contains("^X menu"), "{row}");
        }
        let hidden = NoticeBadges {
            tail: StatusTail::Hidden,
            ..Default::default()
        };
        let row = draw_tail_bar(80, LogAwareness::Unseen(7), hidden);
        assert!(!row.contains("^X"), "{row}");
        assert!(row.trim_end().ends_with(" log: 7"), "{row}");
    }

    #[test]
    fn story21_3_tail_yields_whole_when_status_facts_need_the_space() {
        // The boundary moved four cells narrower with the density chip (31/30 before 7-F): the
        // tail fits at 27 and yields whole at 26.
        let fits = draw_tail_bar(27, LogAwareness::Hidden, NoticeBadges::default());
        assert!(fits.ends_with(TAIL) && fits.contains("Ready"), "{fits}");
        let narrow = draw_tail_bar(26, LogAwareness::Hidden, NoticeBadges::default());
        assert!(
            !narrow.contains('^') && !narrow.contains("menu"),
            "{narrow}"
        );
        assert!(narrow.contains("Ready"), "{narrow}");
    }
}
