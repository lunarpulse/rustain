//! The `/effort` panel (Story 22.2): requested and effective effort for the next
//! turn, when a change applies, and the supported levels to pick from. ASCII-safe
//! markers only (`>` cursor, `(*)` current), so it reads in monochrome and plain.

use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::adapters::tui::effort::{EffortPanelState, LEGEND, describe, name};
use crate::adapters::tui::theme::Theme;
use crate::domain::models::reasoning::{Adjustment, Reasoning};

pub fn render(frame: &mut Frame, area: Rect, state: &EffortPanelState, theme: &Theme) {
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.colors.accent))
        .title(Span::styled(" Effort ", theme.typography.heading))
        .title_bottom(Span::styled(
            " Up/Down: choose  Enter: apply  Esc: back ",
            Style::default().fg(theme.colors.fg_muted),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let muted = Style::default().fg(theme.colors.fg_muted);
    let unverified = state.options.as_ref().is_some_and(|options| !options.known);
    let adjusted = state
        .adjustment
        .is_some_and(|adjustment| !matches!(adjustment, Adjustment::Unverified));
    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            format!("Model: {}", state.model),
            Style::default().fg(theme.colors.fg_secondary),
        )),
        Line::from(format!(
            "Requested: {}   Effective: {}{}",
            name(state.requested),
            name(state.effective),
            if adjusted { " (adjusted)" } else { "" }
        )),
    ];
    if let Some(adjustment) = state.adjustment {
        lines.push(Line::from(Span::styled(
            format!("Why: {}.", adjustment.reason()),
            muted,
        )));
    }
    lines.push(Line::from(match state.running_turn {
        Some(current) => format!("Applies: next turn   Current turn: {}", name(current)),
        None => "Applies: next turn".to_owned(),
    }));
    lines.push(Line::from(""));
    for (index, level) in state.levels().iter().enumerate() {
        let cursor = if index == state.selected { ">" } else { " " };
        let current = if *level == state.requested {
            "(*)"
        } else {
            "( )"
        };
        // Only a provisional tier is marked `?`; `default` and `off` are never a guess.
        let guess = unverified && matches!(level, Reasoning::Effort(_));
        let text = format!(
            "{cursor} {current} {:<8}{} {}",
            name(*level),
            if guess { " ?" } else { "" },
            if guess {
                "Common provisional choice; unverified".to_owned()
            } else {
                describe(*level).to_owned()
            }
        );
        let style = if index == state.selected {
            Style::default()
                .fg(theme.colors.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(text, style)));
    }
    lines.push(Line::from(""));
    if let Some(options) = &state.options {
        if unverified {
            lines.push(Line::from(Span::styled(
                "Other values may be typed with /effort <value>.",
                muted,
            )));
        }
        if let Some(limit) = options.limit {
            lines.push(Line::from(Span::styled(
                format!("Only default: {}.", limit.reason()),
                muted,
            )));
        }
    }
    lines.push(Line::from(Span::styled(
        "Shown for the selected model; a routed or agent model resolves the same request on its own.",
        muted,
    )));
    lines.push(Line::from(Span::styled(
        "Higher effort may use more time and tokens.",
        muted,
    )));
    lines.push(Line::from(Span::styled(LEGEND, muted)));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::reasoning::Effort;
    use crate::domain::services::turn_reasoning::EffortOptions;
    use ratatui::{Terminal, backend::TestBackend};

    fn paint(width: u16, height: u16, state: &EffortPanelState) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| render(frame, frame.area(), state, &Theme::dark()))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn state(known: bool, adjustment: Option<Adjustment>) -> EffortPanelState {
        EffortPanelState {
            model: "prov/m".into(),
            requested: Reasoning::Effort(Effort::High),
            effective: Reasoning::Effort(Effort::High),
            adjustment,
            options: Some(EffortOptions {
                levels: vec![
                    Reasoning::ModelDefault,
                    Reasoning::Effort(Effort::Low),
                    Reasoning::Effort(Effort::High),
                ],
                known,
                limit: None,
            }),
            selected: 2,
            running_turn: None,
        }
    }

    #[test]
    fn story22_2_the_panel_lists_requested_effective_and_the_supported_levels_only() {
        let text = paint(80, 22, &state(true, None));
        for needle in [
            "Model: prov/m",
            "Requested: high   Effective: high",
            "Applies: next turn",
            "> (*) high",
            "( ) low",
            "( ) default",
            "Let the model choose (not off)",
            "D default; O off",
        ] {
            assert!(text.contains(needle), "`{needle}` missing:\n{text}");
        }
        for unsupported in [
            "( ) medium",
            "( ) xhigh",
            "( ) off",
            "Common provisional",
            "not known",
        ] {
            assert!(
                !text.contains(unsupported),
                "`{unsupported}` listed:\n{text}"
            );
        }
    }

    #[test]
    fn story22_2_an_unknown_model_marks_only_its_provisional_tiers_and_a_running_turn_is_named() {
        let mut unknown = state(false, Some(Adjustment::Unverified));
        unknown.running_turn = Some(Reasoning::Effort(Effort::Low));
        let text = paint(90, 22, &unknown);
        let plain = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            plain.contains("low ? Common provisional choice; unverified"),
            "{text}"
        );
        assert!(
            plain.contains("high ? Common provisional choice; unverified"),
            "{text}"
        );
        assert!(!plain.contains("default ?"), "{text}");
        assert!(
            plain.contains("Applies: next turn Current turn: low"),
            "{text}"
        );
        assert!(
            plain.contains("Other values may be typed with /effort <value>."),
            "{text}"
        );
        assert!(
            !plain.contains("(adjusted)"),
            "unverified is not adjusted: {text}"
        );
        // Inside the frame the panel is plain ASCII (the border glyphs are the frame's).
        let inner: String = text
            .lines()
            .map(|line| line.trim_matches(|c: char| !c.is_ascii()).to_owned())
            .collect();
        assert!(inner.is_ascii(), "{inner}");
    }
}
