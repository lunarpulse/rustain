use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use super::modal::{ModalPart, fit_modal, wrapped};
use crate::adapters::tui::state::ModelSelectorState;
use crate::adapters::tui::theme::Theme;
use crate::domain::models::provider::{DiscoveryStatus, ModelCapability};

pub fn render(frame: &mut Frame, area: Rect, state: &ModelSelectorState, theme: &Theme) {
    frame.render_widget(Clear, area);

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.colors.accent))
        .title(Span::styled(" Select Model ", theme.typography.heading));
    let inner = block.inner(area);

    let muted = Style::default().fg(theme.colors.fg_muted);
    let accent = Style::default()
        .fg(theme.colors.accent)
        .add_modifier(Modifier::BOLD);
    let width = inner.width as usize;
    let mut parts = Vec::new();
    let mut footer = Vec::new();

    if let Some(col) = state.columns.get(state.selected_provider) {
        let status = if col.locked_hint.is_some() {
            "· not signed in"
        } else if col.discovery == Some(DiscoveryStatus::Unauthenticated) {
            "⚠ sign in again"
        } else if col.healthy {
            "✓ connected"
        } else {
            "✗ unavailable"
        };
        let mut header = wrapped(
            &format!(
                "◄ {} {} · {}/{} ►",
                col.display_name,
                status,
                state.selected_provider + 1,
                state.columns.len()
            ),
            accent,
            width,
        );
        header.push(Line::from(Span::styled("─".repeat(width), muted)));

        if let Some(hint) = &col.locked_hint {
            parts.push(ModalPart::Header(header));
            parts.push(ModalPart::Notice(wrapped(
                &format!("{} has no credentials configured", col.display_name),
                muted,
                width,
            )));
            parts.push(ModalPart::Notice(wrapped(hint, muted, width)));
            parts.push(ModalPart::Notice(wrapped(
                &format!("{} models in catalog:", col.models.len()),
                muted,
                width,
            )));
            let mut rows = Vec::new();
            let mut selected = (0, 0);
            for (i, model) in col.models.iter().enumerate() {
                if i == state.selected_model {
                    selected.0 = rows.len();
                }
                rows.extend(wrapped(&model.model_id, muted, width));
                if i == state.selected_model {
                    selected.1 = rows.len();
                }
            }
            parts.push(ModalPart::Rows {
                lines: rows,
                selected,
            });
            let keys = {
                use crate::adapters::tui::keymap::{render::key_text, table_overlay::OverlayCmd};
                let close = key_text(OverlayCmd::ModelBack);
                if state.sign_in.contains_key(&col.provider_id) {
                    format!(
                        "{} sign in · ←→ provider · {close} close",
                        key_text(OverlayCmd::ModelSelect)
                    )
                } else {
                    format!("←→ provider · {close} close")
                }
            };
            footer = wrapped(&keys, muted, width);
        } else {
            if state.search_active && col.models.len() > 10 {
                header.extend(wrapped(
                    &format!("/{} ▏", state.search_query),
                    accent,
                    width,
                ));
            }
            parts.push(ModalPart::Header(header));
            let mut rows = Vec::new();
            let mut selected = (0, 0);
            let filtered = state.search_active && !state.search_query.is_empty();
            if filtered && state.filtered_indices.is_empty() {
                rows.extend(wrapped(
                    &format!("No models match \"{}\"", state.search_query),
                    muted,
                    width,
                ));
            } else if col.models.is_empty() && col.discovery != Some(DiscoveryStatus::Empty) {
                rows.extend(wrapped(
                    &format!("No models match your filter for {}.", col.display_name),
                    muted,
                    width,
                ));
                rows.extend(wrapped(
                    &format!(
                        "Edit {} → [provider.{}] model_filter",
                        crate::infrastructure::paths::config_file_path()
                            .unwrap_or_else(|_| std::path::PathBuf::from("config.toml"))
                            .display(),
                        col.provider_id
                    ),
                    muted,
                    width,
                ));
            } else {
                let count = if filtered {
                    state.filtered_indices.len()
                } else {
                    col.models.len()
                };
                for position in 0..count {
                    let index = if filtered {
                        state.filtered_indices[position]
                    } else {
                        position
                    };
                    let Some(model) = col.models.get(index) else {
                        continue;
                    };
                    let chosen = position == state.selected_model;
                    if chosen {
                        selected.0 = rows.len();
                    }
                    let mut style = if chosen {
                        accent
                    } else {
                        Style::default().fg(Color::Cyan)
                    };
                    if model.stale {
                        style = style
                            .fg(theme.colors.fg_muted)
                            .add_modifier(Modifier::CROSSED_OUT);
                    }
                    let mut badges = String::new();
                    for (capability, label) in [
                        (ModelCapability::Vision, " vis"),
                        (ModelCapability::ToolUse, " tool"),
                        (ModelCapability::Thinking, " think"),
                        (ModelCapability::ParallelToolCalls, " par"),
                    ] {
                        if model.capabilities.contains(&capability) {
                            badges.push_str(label);
                        }
                    }
                    rows.extend(wrapped(
                        &format!(
                            "{}{} · {} ctx{}",
                            if chosen { "▸ " } else { "  " },
                            model.display_name,
                            humanize_ctx(model.context_window),
                            badges
                        ),
                        style,
                        width,
                    ));
                    if chosen {
                        selected.1 = rows.len();
                    }
                }
            }
            parts.push(ModalPart::Rows {
                lines: rows,
                selected,
            });

            let discovery = match col.discovery {
                Some(DiscoveryStatus::Unauthenticated) => Some(format!(
                    "Provider requires authentication before models can be discovered. {}",
                    col.sign_in_hint
                        .clone()
                        .unwrap_or_else(|| format!("Run `rustain auth login {}`", col.provider_id))
                )),
                Some(DiscoveryStatus::Cached) => {
                    Some("Using cached model list; live refresh failed.".into())
                }
                Some(DiscoveryStatus::Unavailable) => {
                    Some("Provider unavailable — showing bundled models.".into())
                }
                Some(DiscoveryStatus::Empty) => {
                    Some("Discovery succeeded but returned 0 models.".into())
                }
                _ => None,
            };
            if let Some(status) = discovery {
                parts.push(ModalPart::Notice(wrapped(&status, muted, width)));
            }
            if let Some(preview) = state.selected().and_then(|(provider, model)| {
                state
                    .effort_preview
                    .get(&(provider.to_owned(), model.model_id.clone()))
            }) {
                parts.push(ModalPart::Notice(wrapped(preview, muted, width)));
            }
            if state.selected().is_some_and(|(_, model)| model.stale) {
                parts.push(ModalPart::Notice(wrapped(
                    "Credential rejected — requests will fail until you sign in again.",
                    muted,
                    width,
                )));
            }
            if let Some((_, line)) = state
                .bloom
                .as_ref()
                .filter(|(column, _)| *column == col.provider_id)
            {
                parts.push(ModalPart::Notice(wrapped(line, muted, width)));
            }
            let (esc, enter) = {
                use crate::adapters::tui::keymap::{render::key_text, table_overlay::OverlayCmd};
                (
                    key_text(OverlayCmd::ModelBack),
                    key_text(OverlayCmd::ModelSelect),
                )
            };
            let mut keys = if filtered {
                format!("{esc} clear · {esc} {esc} close")
            } else if col.models.is_empty() {
                format!("←→ provider · {esc} close")
            } else {
                format!("↑↓ navigate · {enter} select · {esc} close")
            };
            if !filtered && col.models.len() > 10 {
                keys.push_str(" · / search");
            }
            footer = wrapped(&keys, muted, width);
        }
        if state.refreshing.contains(&col.provider_id) {
            parts.push(ModalPart::Notice(wrapped(
                &format!("↻ Discovering models for {}...", col.display_name),
                muted,
                width,
            )));
        }
    }
    if let Some(provider) = &state.connecting {
        parts.push(ModalPart::Notice(wrapped(
            &format!("● Connecting to {}...", provider),
            Style::default().fg(theme.colors.warning),
            width,
        )));
    }
    if let Some(warning) = &state.pending_context_warning {
        // Keep the question and answer keys even when only one body row fits.
        let yes = crate::adapters::tui::keymap::render::key_text(
            crate::adapters::tui::keymap::table_overlay::OverlayCmd::ModelWarnYes,
        );
        let no = crate::adapters::tui::keymap::render::key_text(
            crate::adapters::tui::keymap::table_overlay::OverlayCmd::ModelWarnNo,
        );
        let question = format!(
            "⚠ Current context ({} tokens) exceeds {} limit ({}). Compact context? [{yes}/{no}]",
            humanize_ctx(warning.current_tokens),
            warning.model_display_name,
            humanize_ctx(warning.context_window),
        );
        let mut prompt = wrapped(&question, Style::default().fg(theme.colors.warning), width);
        if prompt.len() + footer.len() + 2 > inner.height as usize {
            let mut rail = Line::from(Span::styled(format!("[{yes}/{no}] "), muted));
            for line in &mut footer {
                rail.spans.append(&mut line.spans);
                rail.spans.push(Span::raw(" "));
            }
            block = block.title_bottom(rail);
            footer = vec![Line::from(Span::styled(
                format!("⚠ Compact context? [{yes}/{no}]"),
                Style::default().fg(theme.colors.warning),
            ))];
        } else {
            prompt.append(&mut footer);
            footer = prompt;
        }
    }
    parts.push(ModalPart::Footer(footer));

    frame.render_widget(block, area);
    // Keep chrome and the selected catalogue row inside the caller's sheet.
    let lines = fit_modal(parts, inner.height as usize, width);
    frame.render_widget(
        Paragraph::new(lines).style(
            Style::default()
                .fg(theme.colors.fg_primary)
                .bg(theme.colors.bg_surface),
        ),
        inner,
    );
}

pub(crate) fn humanize_ctx(tokens: u32) -> String {
    if tokens >= 1_000_000 {
        format!("{}m", tokens / 1_000_000)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        format!("{}", tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::tui::presentation::geometry::frame_rect;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn make_theme() -> Theme {
        Theme::dark()
    }

    fn make_state() -> ModelSelectorState {
        ModelSelectorState::new()
    }

    #[test]
    fn test_shared_standard_area_wide() {
        let area = frame_rect(Rect::new(0, 0, 120, 40));
        assert_eq!(area, Rect::new(6, 3, 108, 34));
    }

    #[test]
    fn test_shared_standard_area_min() {
        let region = Rect::new(0, 0, 60, 5);
        assert_eq!(frame_rect(region), region);
    }

    #[test]
    fn test_render_no_crash_80x24() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let state = make_state();
        let theme = make_theme();
        terminal
            .draw(|frame| {
                render(frame, frame.area(), &state, &theme);
            })
            .unwrap();
    }

    #[test]
    fn test_render_no_crash_120x40() {
        let backend = TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        let state = make_state();
        let theme = make_theme();
        terminal
            .draw(|frame| {
                render(frame, frame.area(), &state, &theme);
            })
            .unwrap();
    }

    // Story 7.6 AC9 — render tests
    use crate::adapters::tui::state::{ModelSelectorState, ProviderColumn};
    use crate::domain::models::provider::ModelDescriptor;

    fn theme() -> Theme {
        Theme::dark()
    }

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
    fn empty_catalog_renders_hint() {
        let backend = TestBackend::new(120, 24);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = ModelSelectorState::new();
        state.initialize(
            vec![ProviderColumn {
                provider_id: "openrouter".to_string(),
                display_name: "OpenRouter".to_string(),
                healthy: true,
                locked_hint: None,
                sign_in_hint: None,
                discovery: None,
                models: vec![],
            }],
            "openrouter",
            "",
        );
        term.draw(|frame| {
            render(frame, frame.area(), &state, &theme());
        })
        .unwrap();
        let txt = buffer_text(&term);
        assert!(
            txt.contains("No models match your filter"),
            "empty catalog should show 'No models' hint: {}",
            txt
        );
        assert!(
            txt.contains("config.toml"),
            "empty catalog should reference config path: {}",
            txt
        );
    }

    #[test]
    fn rejected_credential_row_strikethrough() {
        let backend = TestBackend::new(80, 24);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = ModelSelectorState::new();
        state.initialize(
            vec![ProviderColumn {
                provider_id: "openrouter".to_string(),
                display_name: "OpenRouter".to_string(),
                healthy: true,
                locked_hint: None,
                sign_in_hint: None,
                discovery: None,
                models: vec![
                    // Kept visible after credential rejection, not a removed live ID.
                    ModelDescriptor {
                        model_id: "live-model".to_string(),
                        display_name: "Live Model".to_string(),
                        provider_id: "openrouter".to_string(),
                        context_window: 128_000,
                        capabilities: Default::default(),
                        pricing_tier: None,
                        stale: false,
                        wire_model_id: None,
                        reasoning: None,
                    },
                    ModelDescriptor {
                        model_id: "ghost-model".to_string(),
                        display_name: "Ghost Model".to_string(),
                        provider_id: "openrouter".to_string(),
                        context_window: 128_000,
                        capabilities: Default::default(),
                        pricing_tier: None,
                        stale: true,
                        wire_model_id: None,
                        reasoning: None,
                    },
                ],
            }],
            "openrouter",
            "live-model",
        );
        term.draw(|frame| {
            render(frame, frame.area(), &state, &theme());
        })
        .unwrap();
        let buf = term.backend().buffer();
        // A rejected credential keeps its models visibly stale.
        let mut found_ghost = false;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    if cell.symbol() == "G" && cell.style().add_modifier == Modifier::CROSSED_OUT {
                        found_ghost = true;
                    }
                }
            }
        }
        assert!(
            found_ghost,
            "rejected-credential model row should have CROSSED_OUT modifier"
        );
    }

    fn catalog_column(id: &str, display: &str, count: usize) -> ProviderColumn {
        ProviderColumn {
            provider_id: id.into(),
            display_name: display.into(),
            healthy: true,
            locked_hint: None,
            sign_in_hint: None,
            discovery: None,
            models: (0..count)
                .map(|i| ModelDescriptor {
                    model_id: format!("catalog-model-{i}"),
                    display_name: format!("Catalog Model {i}"),
                    provider_id: id.into(),
                    context_window: 128_000,
                    capabilities: Default::default(),
                    pricing_tier: None,
                    stale: false,
                    wire_model_id: None,
                    reasoning: None,
                })
                .collect(),
        }
    }

    fn inner_text(term: &Terminal<TestBackend>) -> String {
        let modal = Rect::new(0, 0, 80, 24);
        let inner = modal.inner(Margin::new(1, 1));
        let buffer = term.backend().buffer();
        let mut text = String::new();
        for y in inner.y..inner.bottom() {
            for x in inner.x..inner.right() {
                text.push_str(buffer.cell((x, y)).unwrap().symbol());
            }
            text.push('\n');
            assert_eq!(buffer.cell((modal.x, y)).unwrap().symbol(), "│");
            assert_eq!(buffer.cell((modal.right() - 1, y)).unwrap().symbol(), "│");
        }
        text
    }

    /// Story 22.2: the highlighted model's "effort if selected" line shows beside the picker's
    /// rows, only for the model that is highlighted, and not at all when none was computed.
    #[test]
    fn story22_2_the_picker_shows_the_effort_for_the_highlighted_model_only() {
        let mut state = ModelSelectorState::new();
        state.initialize(
            vec![catalog_column("prov", "Prov", 2)],
            "prov",
            "catalog-model-0",
        );
        let draw = |state: &ModelSelectorState| {
            let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
            term.draw(|frame| render(frame, frame.area(), state, &theme()))
                .unwrap();
            inner_text(&term)
        };
        assert!(!draw(&state).contains("Effort if selected"));
        for (model, text) in [
            ("catalog-model-0", "Effort if selected: high"),
            (
                "catalog-model-1",
                "Effort if selected: default (high asked; the model does not reason)",
            ),
        ] {
            state
                .effort_preview
                .insert(("prov".to_string(), model.to_string()), text.to_string());
        }
        let first = draw(&state);
        let plain = first.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(plain.contains("Effort if selected: high"), "{first}");
        assert!(!plain.contains("does not reason"), "{first}");
        state.navigate_model(crate::adapters::tui::state::Direction::Down);
        let second = draw(&state)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            second.contains("Effort if selected: default (high asked; the model does not reason)"),
            "{second}"
        );
    }

    #[test]
    fn locked_hint_catalog_and_single_header_are_fully_visible_at_80x24() {
        let mut state = ModelSelectorState::new();
        let mut locked = catalog_column("anthropic", "Anthropic", 5);
        locked.locked_hint = Some(
            "Set ANTHROPIC_AUTH_TOKEN or ANTHROPIC_API_KEY or run `rustain auth login anthropic`"
                .into(),
        );
        locked.discovery = Some(DiscoveryStatus::Unauthenticated);
        state.initialize(
            vec![
                catalog_column("available", "Other Provider", 1),
                locked,
                catalog_column("another", "Another Provider", 1),
            ],
            "anthropic",
            "catalog-model-0",
        );
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|frame| render(frame, frame.area(), &state, &theme()))
            .unwrap();
        let text = inner_text(&term);
        let plain = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "Anthropic · not signed in · 2/3 ►",
            "Anthropic has no credentials configured",
            "ANTHROPIC_AUTH_TOKEN or ANTHROPIC_API_KEY",
            "rustain auth login anthropic",
            "5 models in catalog:",
            "catalog-model-4",
            "←→ provider · Esc close",
        ] {
            assert!(plain.contains(expected), "{expected}: {text}");
        }
        assert!(!text.contains("Other Provider"));
        assert!(!text.contains("Another Provider"));
        assert!(!text.contains("sign in again"));
        assert!(!text.contains("▸"));
        assert!(!text.contains("Enter select"));
    }

    #[test]
    fn available_discovery_statuses_and_footer_survive_long_catalog_at_80x24() {
        for (status, expected) in [
            (
                DiscoveryStatus::Unauthenticated,
                "Provider requires authentication before models can be discovered.",
            ),
            (
                DiscoveryStatus::Cached,
                "Using cached model list; live refresh failed.",
            ),
            (
                DiscoveryStatus::Unavailable,
                "Provider unavailable — showing bundled models.",
            ),
            (
                DiscoveryStatus::Empty,
                "Discovery succeeded but returned 0 models.",
            ),
        ] {
            let mut column = catalog_column("openrouter", "OpenRouter", 12);
            column.discovery = Some(status);
            if status == DiscoveryStatus::Empty {
                column.models.clear();
            }
            if status == DiscoveryStatus::Unauthenticated {
                for model in &mut column.models {
                    model.stale = true;
                }
            }
            let mut state = ModelSelectorState::new();
            state.initialize(vec![column], "openrouter", "catalog-model-11");
            let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
            term.draw(|frame| render(frame, frame.area(), &state, &theme()))
                .unwrap();
            let text = inner_text(&term);
            let plain = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(plain.contains(expected), "{status:?}: {text}");
            assert!(plain.contains("· 1/1 ►"), "{text}");
            assert!(plain.contains("Esc close"), "{text}");
            if status == DiscoveryStatus::Unauthenticated {
                assert!(plain.contains("⚠ sign in again"), "{text}");
                assert!(plain.contains("rustain auth login openrouter"), "{text}");
                assert!(
                    plain.contains(
                        "Credential rejected — requests will fail until you sign in again."
                    ),
                    "{text}"
                );
            }
            if status == DiscoveryStatus::Empty {
                assert!(!text.contains("model_filter"));
                assert!(!text.contains("No models match"));
            } else {
                assert!(plain.contains("▸ Catalog Model 11"), "{text}");
            }
        }
    }

    /// The compact-context y/n question is part of the footer, so even the
    /// smallest picker with competing notices never hides it.
    #[test]
    fn a_pending_context_question_survives_the_smallest_picker() {
        let mut term = Terminal::new(TestBackend::new(60, 16)).unwrap();
        let mut state = ModelSelectorState::new();
        state.initialize(
            vec![catalog_column("anthropic", "Anthropic", 30)],
            "anthropic",
            "catalog-model-0",
        );
        state.columns[0].discovery = Some(DiscoveryStatus::Unauthenticated);
        state.connecting = Some("anthropic".into());
        state.pending_context_warning = Some(crate::adapters::tui::state::ContextWarning {
            provider_id: "anthropic".into(),
            model_id: "catalog-model-0".into(),
            model_display_name: "Catalog Model Zero With A Long Name".into(),
            context_window: 8_000,
            current_tokens: 120_000,
        });
        term.draw(|frame| render(frame, frame.area(), &state, &theme()))
            .unwrap();
        let text = buffer_text(&term);
        assert!(text.contains("Compact context? [y/n]"), "{text}");
        assert!(text.contains("[y/n]"), "{text}");
        assert!(text.contains("Esc close"), "{text}");
    }

    #[test]
    fn story21_4_model_selected_row_and_warning_fit_caller_sheet() {
        let mut state = ModelSelectorState::new();
        state.initialize(
            vec![catalog_column("anthropic", "Anthropic", 30)],
            "anthropic",
            "catalog-model-29",
        );
        state.pending_context_warning = Some(crate::adapters::tui::state::ContextWarning {
            provider_id: "anthropic".into(),
            model_id: "catalog-model-29".into(),
            model_display_name: "Catalog Model 29".into(),
            context_window: 8_000,
            current_tokens: 120_000,
        });
        let long = "Catalog Model 29 With A Very Long Descriptive Model Name";
        let wide = "Catalog Model 29 模型模型模型模型模型模型模型模型模型模型";
        for (width, height, name) in [
            (60, 16, "Catalog Model 29"),
            (60, 16, long),
            (60, 16, wide),
            (130, 30, "Catalog Model 29"),
            (130, 30, long),
            (130, 30, wide),
        ] {
            state
                .pending_context_warning
                .as_mut()
                .unwrap()
                .model_display_name = name.into();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let theme = theme();
            terminal
                .draw(|frame| {
                    let layout = crate::adapters::tui::layout::compute_layout(
                        frame.area(),
                        &theme,
                        "1\n2\n3\n4\n5\n6\n7\n8",
                        1,
                        false,
                    )
                    .unwrap();
                    let region = crate::adapters::tui::presentation::geometry::modal_region(
                        &layout,
                        frame.area(),
                    );
                    let sheet = crate::adapters::tui::presentation::geometry::frame_rect(region);
                    render(frame, sheet, &state, &theme);
                    assert_eq!(frame.buffer_mut()[(sheet.x, sheet.y)].symbol(), "┌");
                    assert_eq!(
                        frame.buffer_mut()[(sheet.right() - 1, sheet.bottom() - 1)].symbol(),
                        "┘"
                    );
                })
                .unwrap();
            let text = buffer_text(&terminal);
            let plain = text.split_whitespace().collect::<Vec<_>>().join(" ");
            for expected in [
                "Anthropic",
                "▸ Catalog Model 29",
                "Compact context?",
                "[y/n]",
                "Esc close",
                "/ search",
            ] {
                assert!(plain.contains(expected), "{expected}: {text}");
            }
            if height == 30 {
                for expected in ["Current context", "120k tokens", "8k"] {
                    assert!(plain.contains(expected), "{expected}: {text}");
                }
            }
        }
    }
}
