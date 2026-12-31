//! K1 — registry governance (AC1, KG-1, KG-3, RU-21, RU-22, RU-34). Every
//! negative has a positive control; each injected defect fails with its own
//! reason, so a validator that checks labels instead of normalized keys, loops
//! on a cycle, or lets a bare `c` through is caught.

use rustain::adapters::builtin_commands::CommandHost;
use rustain::adapters::command_registry::CommandRegistry;
use rustain::adapters::palette_registry::PaletteRegistry;
use rustain::adapters::tui::keymap::govern::{RowDefect, validate_rows};
use rustain::adapters::tui::keymap::model::{Graph, shipped_graph};
use rustain::adapters::tui::keymap::render::leader_menu;
use rustain::adapters::tui::keymap::render_help::help_groups;
use rustain::adapters::tui::keymap::table::{GlobalCmd, LeaderCmd};
use rustain::adapters::tui::keymap::{
    AvailCtx, Binding, CommandId, Context, Key, Reach, Violation, bind, table, validate,
};

fn quit() -> CommandId {
    CommandId::Global(GlobalCmd::QuitRequest)
}

fn other() -> CommandId {
    CommandId::Global(GlobalCmd::OpenLeader)
}

fn row(ctx: Context, keys: &'static [Key], cmd: CommandId) -> Binding {
    bind(ctx, keys, cmd, "x")
}

fn shipped() -> Vec<(Context, &'static [Context])> {
    shipped_graph()
}

fn errors(rows: &[Binding], graph: Graph<'_>) -> Vec<Violation> {
    validate(rows, graph, &[]).expect_err("the injected defect must be rejected")
}

#[test]
fn shipped_table_passes_governance() {
    let graph = shipped();
    validate(table(), &graph, &[]).expect("the shipped table is governed");
    assert!(table().len() > 20, "the shipped table is not empty");
}

#[test]
fn decision_contexts_have_the_declared_parents_and_both_host_routes() {
    use rustain::adapters::tui::keymap::{Host, Resolved, resolve};
    let visit = usize::from(cfg!(feature = "session-visit"));
    let engage = usize::from(cfg!(feature = "local-engage"));
    assert_eq!(Context::ALL.len(), 71 + visit + engage);
    assert_eq!(Context::Permission.parents(), &[Context::Decision]);
    assert_eq!(Context::Consent.parents(), &[Context::Decision]);
    assert_eq!(Context::DecisionCompose.parents(), &[Context::CaretField]);
    // 6-C: the moved cards are decision frames (children of `Decision`); the question's
    // open answer field is a decision field (child of `DecisionCompose`).
    for context in [
        Context::QuestionIdle,
        Context::SkillTrust,
        Context::SkillTrustInspect,
        Context::PlanApproval,
        Context::PlanDecision,
        Context::SkipCascade,
        Context::Delegation,
        Context::SpawnGate,
        Context::DecisionConfirm,
        Context::Forget,
        Context::Rewind,
        Context::ExportOverwrite,
        // 6-E: the proposal, recipient draft, ticket and reply frames.
        Context::TeamProposal,
        Context::RecipientDraft,
        Context::Ticket,
        Context::ReplyArrived,
        // 28.1: the rooms switch confirmation and an invite are decision frames too.
        Context::RoomsOn,
        Context::RoomInvite,
        // 26.4: the server's question offered to a control link is a decision frame too.
        Context::ServerQuestion,
    ] {
        assert_eq!(context.parents(), &[Context::Decision], "{context:?}");
        for key in [
            Key::Esc,
            Key::Ctrl('c'),
            Key::Ctrl('q'),
            Key::PageUp,
            Key::PageDown,
            Key::Char('c'),
        ] {
            if context == Context::SkillTrustInspect && matches!(key, Key::Esc | Key::Ctrl('c')) {
                continue; // the reader's own Back rows
            }
            assert!(
                matches!(resolve(context, Host::Local, &[key]), Resolved::Hit(row) if row.context == Context::Decision),
                "{context:?}: {key:?} is the Decision parent's row"
            );
        }
    }
    assert_eq!(Context::Question.parents(), &[Context::DecisionCompose]);
    // `Esc` defers every one of them; `c` is never Copy while a field is open.
    assert!(matches!(
        resolve(Context::Question, Host::Local, &[Key::Char('c')]),
        Resolved::Miss
    ));
    assert!(matches!(
        resolve(Context::Consent, Host::Attached, &[Key::Char('n')]),
        Resolved::Hit(row) if row.label == "Decline"
    ));
    for host in [Host::Local, Host::Attached] {
        for key in [Key::Char('y'), Key::Char('n')] {
            assert!(
                matches!(
                    resolve(Context::DecisionConfirm, host, &[key]),
                    Resolved::Hit(row) if row.context == Context::DecisionConfirm
                ),
                "{host:?}: {key:?}"
            );
        }
        for context in [Context::Permission, Context::Consent] {
            for key in [
                Key::Esc,
                Key::Ctrl('c'),
                Key::Ctrl('q'),
                Key::PageUp,
                Key::PageDown,
                Key::Ctrl('x'),
                Key::Ctrl('p'),
            ] {
                assert!(
                    matches!(resolve(context, host, &[key]), Resolved::Hit(row) if row.context == Context::Decision),
                    "{context:?}/{host:?}: {key:?}"
                );
            }
        }
        for context in [Context::DecisionQueue, Context::DecisionCompose] {
            for key in [Key::Ctrl('x'), Key::Ctrl('p'), Key::Ctrl('q')] {
                assert!(
                    matches!(resolve(context, host, &[key]), Resolved::Hit(row) if row.context == context),
                    "{context:?}/{host:?}: {key:?}"
                );
            }
        }
    }
}

#[test]
fn thread_child_contexts_have_their_own_host_routes_and_parents() {
    use rustain::adapters::tui::keymap::{Host, Resolved, resolve};
    assert_eq!(Context::ThreadReply.parents(), &[Context::CaretField]);
    assert_eq!(Context::BodyViewport.parents(), &[Context::MarkdownBody]);
    // The reply field (attached) and the follow-up field (local, story `agents-thread`) are
    // the same text context: its rows resolve on both hosts; which host opens one is decided
    // by the frame (`thread_inspector::offered`), not by the row.
    for host in [Host::Local, Host::Attached] {
        for key in [
            Key::Enter,
            Key::Esc,
            Key::Ctrl('c'),
            Key::Ctrl('x'),
            Key::Ctrl('p'),
            Key::Ctrl('q'),
        ] {
            assert!(
                matches!(resolve(Context::ThreadReply, host, &[key]),
                Resolved::Hit(row) if row.context == Context::ThreadReply),
                "{host:?} {key:?}"
            );
        }
    }
    for host in [Host::Local, Host::Attached] {
        for key in [
            Key::Esc,
            Key::Ctrl('c'),
            Key::Ctrl('x'),
            Key::Ctrl('p'),
            Key::Ctrl('q'),
        ] {
            assert!(
                matches!(resolve(Context::BodyViewport, host, &[key]),
                Resolved::Hit(row) if row.context == Context::BodyViewport),
                "{host:?} {key:?}"
            );
        }
        for key in [
            Key::Char('h'),
            Key::Char('l'),
            Key::Char('0'),
            Key::Char('$'),
            Key::Char('v'),
        ] {
            assert!(
                matches!(resolve(Context::BodyViewport, host, &[key]),
                Resolved::Hit(row) if row.context == Context::MarkdownBody),
                "{host:?} {key:?}"
            );
        }
    }
}

#[test]
fn duplicate_key_in_one_context_is_rejected() {
    let graph = shipped();
    let rows = [
        row(Context::Chat, &[Key::Char('j')], quit()),
        row(Context::Chat, &[Key::Char('j')], other()),
    ];
    let found = errors(&rows, &graph);
    assert!(
        found.contains(&Violation::DuplicateKey {
            context: Context::Chat,
            keys: vec![Key::Char('j')]
        }),
        "{found:?}"
    );
    // Positive controls: the same key in another context, a different key, and
    // the same key for different hosts are all legal.
    let ok = [
        row(Context::Chat, &[Key::Char('j')], quit()),
        row(Context::History, &[Key::Char('j')], other()),
        row(Context::Chat, &[Key::Char('k')], other()),
        row(Context::Chat, &[Key::Char('x')], quit()).local(),
        row(Context::Chat, &[Key::Char('x')], other()).attached(),
    ];
    validate(&ok, &graph, &[]).expect("distinct (context, key, host) rows are legal");
}

#[test]
fn duplicates_compare_normalized_keys_not_labels() {
    let graph = shipped();
    // Leader follow-ups are case-insensitive: `E` and `e` are one key there...
    let leader = [
        row(Context::Leader, &[Key::Char('e')], quit()),
        bind(Context::Leader, &[Key::Char('E')], other(), "other label"),
    ];
    assert!(errors(&leader, &graph).iter().any(|v| matches!(
        v,
        Violation::DuplicateKey {
            context: Context::Leader,
            ..
        }
    )));
    // ...while `J` and `j` in Chat are two keys (case-sensitive context).
    let chat = [
        row(Context::Chat, &[Key::Char('j')], quit()),
        row(Context::Chat, &[Key::Char('J')], other()),
    ];
    validate(&chat, &graph, &[]).expect("J and j are different keys in Chat");
    // Ctrl letters normalize to lower case.
    let ctrl = [
        row(Context::Chat, &[Key::Ctrl('d')], quit()),
        row(Context::Chat, &[Key::Ctrl('D')], other()),
    ];
    assert!(errors(&ctrl, &graph).contains(&Violation::DuplicateKey {
        context: Context::Chat,
        keys: vec![Key::Ctrl('d')]
    }));
}

#[test]
fn unknown_and_cyclic_parents_are_rejected() {
    let rows = [row(Context::Chat, &[Key::Char('a')], quit())];
    // A used context missing from the graph.
    let missing: Vec<(Context, &[Context])> = vec![(Context::Global, &[])];
    assert!(errors(&rows, &missing).contains(&Violation::UnknownParent {
        context: Context::Chat
    }));
    // A parent that is not declared.
    let undeclared: Vec<(Context, &[Context])> =
        vec![(Context::Global, &[]), (Context::Chat, &[Context::History])];
    assert!(
        errors(&rows, &undeclared).contains(&Violation::UnknownParent {
            context: Context::Chat
        })
    );
    // A cycle terminates and is reported.
    let cycle: Vec<(Context, &[Context])> = vec![
        (Context::Global, &[]),
        (Context::Chat, &[Context::History]),
        (Context::History, &[Context::Chat]),
    ];
    let found = errors(&rows, &cycle);
    assert!(
        found.contains(&Violation::CyclicParent {
            context: Context::Chat
        }),
        "{found:?}"
    );
    // Positive control: the shipped graph is acyclic.
    validate(&rows, &shipped(), &[]).expect("shipped graph accepts the row");
}

#[test]
fn row_without_reachability_is_rejected() {
    let graph = shipped();
    let rows = [row(Context::Chat, &[Key::Char('a')], quit()).reach(Reach::Unspecified)];
    assert!(errors(&rows, &graph).contains(&Violation::MissingReach {
        context: Context::Chat,
        keys: vec![Key::Char('a')]
    }));
    let ok = [row(Context::Chat, &[Key::Char('a')], quit())];
    validate(&ok, &graph, &[]).expect("derived reachability is accepted");
}

#[test]
fn non_portable_only_route_needs_a_declared_alternative() {
    let graph = shipped();
    let alt_only = [row(Context::Input, &[Key::Alt('m')], quit())];
    assert!(
        errors(&alt_only, &graph).contains(&Violation::NonPortableOnlyRoute { command: quit() })
    );
    // Controls: a declared alternative, or another Portable row of the command.
    let declared = [row(Context::Input, &[Key::Alt('m')], quit()).alt("/ml")];
    validate(&declared, &graph, &[]).expect("declared alternative is a portable route");
    let paired = [
        row(Context::Input, &[Key::Alt('m')], quit()),
        row(Context::Chat, &[Key::Char('m')], quit()),
    ];
    validate(&paired, &graph, &[]).expect("a portable row of the same command is a route");
}

#[test]
fn portable_row_without_pty_bytes_is_rejected() {
    let graph = shipped();
    // Ctrl+Enter has no canonical bytes: declaring it Portable is a defect.
    let rows = [row(Context::Input, &[Key::CtrlEnter], quit())
        .reach(Reach::Portable)
        .alt("Ctrl+X Enter")];
    assert!(errors(&rows, &graph).iter().any(|v| matches!(
        v,
        Violation::PortableWithoutBytes {
            context: Context::Input,
            ..
        }
    )));
    // Control: declared extended keyboard with an alternative passes.
    let ok = [row(Context::Input, &[Key::CtrlEnter], quit()).alt("Ctrl+X Enter")];
    validate(&ok, &graph, &[]).expect("extended-keyboard row with an alternative");
    assert_eq!(ok[0].reach, Reach::ExtendedKeyboard);
}

#[test]
fn displayed_command_without_a_row_is_rejected() {
    let graph = shipped();
    let rows = [row(Context::Chat, &[Key::Char('a')], quit())];
    let ghost = CommandId::Leader(LeaderCmd::Profile);
    let found = validate(&rows, &graph, &[ghost]).expect_err("ghost command displayed");
    assert!(found.contains(&Violation::UnregisteredCommandDisplayed { command: ghost }));
    validate(&rows, &graph, &[quit()]).expect("a registered command may be displayed");
}

#[test]
fn bare_c_outside_text_fields_must_be_copy() {
    let graph = shipped();
    let rows = [row(Context::Chat, &[Key::Char('c')], quit())];
    assert!(errors(&rows, &graph).contains(&Violation::BareCNotCopy {
        context: Context::Chat
    }));
    // Controls: the Copy row, and a text field where `c` is just a letter.
    let copy = [row(Context::Chat, &[Key::Char('c')], quit()).copy()];
    validate(&copy, &graph, &[]).expect("Copy owns a bare c");
    let text = [row(Context::Input, &[Key::Char('c')], quit())];
    validate(&text, &graph, &[]).expect("c is a letter in a text field");
}

/// A shorter row hides a longer sequence it prefixes (`g` before `g g`): the
/// sequence could never complete.
#[test]
fn a_row_shadowing_a_sequence_is_rejected() {
    let g: &'static [Key] = &[Key::Char('g')];
    let gg: &'static [Key] = &[Key::Char('g'), Key::Char('g')];
    let shadowed = [
        row(Context::Chat, g, quit()),
        row(Context::Chat, gg, other()),
    ];
    assert_eq!(
        validate_rows(&shadowed),
        Err(vec![RowDefect::ShadowedSequence {
            context: Context::Chat,
            shorter: g.to_vec(),
            longer: gg.to_vec()
        }])
    );
    // Controls: another context, or a host the shorter row does not reach.
    for ok in [
        [
            row(Context::Chat, g, quit()),
            row(Context::History, gg, other()),
        ],
        [
            row(Context::Chat, g, quit()).local(),
            row(Context::Chat, gg, other()).attached(),
        ],
    ] {
        assert_eq!(validate_rows(&ok), Ok(()));
    }
    assert_eq!(
        validate_rows(table()),
        Ok(()),
        "the shipped table shadows nothing"
    );
}

/// UnregisteredCommandDisplayed is wired to production: every command the
/// leader menu, the palette shortcut column and the help overlay print resolves
/// to a registered row.
#[test]
fn every_command_a_surface_displays_is_a_registered_row() {
    let find = |pred: &dyn Fn(&Binding) -> bool| -> Vec<CommandId> {
        table()
            .iter()
            .filter(|r| pred(r))
            .map(|r| r.command)
            .collect()
    };
    let mut displayed: Vec<CommandId> = Vec::new();
    for avail in [AvailCtx::local(130), AvailCtx::attached(130, false)] {
        for item in leader_menu(&avail) {
            let found = find(&|r| r.context == Context::Leader && r.label == item.name);
            assert!(!found.is_empty(), "menu entry {item:?} has no row");
            displayed.extend(found);
        }
    }
    for host in [CommandHost::Local, CommandHost::Attached] {
        let mut palette = PaletteRegistry::for_host(host);
        palette.populate_from_command_registry(&CommandRegistry::new());
        for entry in palette.all_entries() {
            if let Some(shortcut) = &entry.shortcut {
                // `Ctrl+X, T then x` names two rows: the leader chord and the panel key.
                for step in shortcut.split(" then ") {
                    let found = find(&|r| r.long_label() == step);
                    assert!(
                        !found.is_empty(),
                        "palette shortcut {shortcut}: {step} has no row"
                    );
                    displayed.extend(found);
                }
            }
        }
    }
    for group in help_groups() {
        for help in group.rows {
            displayed.extend(find(&|r| r.help.is_some_and(|h| h.key == help.key)));
        }
    }
    assert!(
        displayed.len() > 60,
        "the surfaces display {} commands",
        displayed.len()
    );
    validate(table(), &shipped(), &displayed).expect("every displayed command is registered");
}

/// Shared-body coverage is registered once, through the concrete local frame. The S-TOOL
/// frame's own rows stay local-only (FR-21-5-b: attached has no tool surface), while the
/// shared InspectorBody rows are both-host rows: the attached host reaches them through
/// the thread frame (Story 21.8), so they resolve there but never through the tool frame's
/// own context.
#[test]
fn tool_inspector_cases_cover_both_contexts_once_and_only_the_shared_rows_reach_attached() {
    use rustain::adapters::tui::keymap::{Host, Resolved, resolve, resolve::rows_of};

    let cases = super::k9_tool::cases();
    let mut contexts = cases.iter().map(|case| case.context).collect::<Vec<_>>();
    contexts.sort();
    assert_eq!(
        contexts,
        vec![Context::InspectorBody, Context::ToolInspector]
    );
    assert!(Context::InspectorBody.parents().is_empty());
    assert_eq!(Context::ToolInspector.parents(), &[Context::MarkdownBody]);
    assert_eq!(Context::MarkdownBody.parents(), &[Context::InspectorBody]);
    for case in &cases {
        assert_eq!(case.surface, Context::ToolInspector);
        assert_eq!(
            Context::ALL
                .iter()
                .filter(|context| **context == case.context)
                .count(),
            1
        );
        let local = rows_of(case.context, Host::Local).collect::<Vec<_>>();
        assert!(
            !local.is_empty(),
            "the attached assertions have a local control"
        );
        if case.context == Context::InspectorBody {
            assert_eq!(
                rows_of(case.context, Host::Attached).count(),
                local.len(),
                "every shared viewer row is a both-host row"
            );
            for row in local {
                for surface in [Context::ToolInspector, Context::ThreadInspector] {
                    for host in [Host::Local, Host::Attached] {
                        assert!(
                            matches!(resolve(surface, host, row.keys),
                                Resolved::Hit(hit) if hit.context == Context::InspectorBody),
                            "{host:?} {surface:?} must inherit {:?}",
                            row.keys
                        );
                    }
                }
            }
        } else {
            assert_eq!(rows_of(case.context, Host::Attached).count(), 0);
            for row in local {
                assert!(matches!(
                    resolve(case.surface, Host::Local, row.keys),
                    Resolved::Hit(_)
                ));
                assert!(
                    !matches!(
                        resolve(case.surface, Host::Attached, row.keys),
                        Resolved::Hit(hit) if hit.context == case.context
                    ),
                    "attached must not reach {:?} owned by {:?}",
                    row.keys,
                    case.context
                );
            }
        }
    }
}

/// The Cargo features of `Cargo.toml` and the ones `default` enables (transitively).
fn cargo_features() -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .expect("read Cargo.toml");
    let manifest: toml::Table = manifest.parse().expect("Cargo.toml parses");
    let features = manifest["features"].as_table().expect("[features]");
    let mut enabled = std::collections::BTreeSet::new();
    let mut pending = vec!["default".to_owned()];
    while let Some(name) = pending.pop() {
        if !enabled.insert(name.clone()) {
            continue;
        }
        for item in features
            .get(&name)
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(|item| item.as_str())
        {
            if !item.starts_with("dep:") && !item.contains('/') {
                pending.push(item.to_owned());
            }
        }
    }
    (features.keys().cloned().collect(), enabled)
}

/// A row's `feature` marker must name a declared Cargo feature that the shipped build does not
/// enable: the generated reference and the portable fixture skip such rows (spec D6).
fn feature_defects(rows: &[Binding]) -> Vec<String> {
    let (declared, shipped) = cargo_features();
    rows.iter()
        .filter(|row| !row.feature.is_empty())
        .filter_map(|row| {
            let (at, name) = (format!("{:?} {:?}", row.context, row.keys), row.feature);
            if !declared.contains(name) {
                Some(format!("{at}: `{name}` is not a Cargo feature"))
            } else if shipped.contains(name) {
                Some(format!("{at}: `{name}` is in the shipped build"))
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn feature_marked_rows_name_a_default_off_cargo_feature() {
    assert_eq!(feature_defects(table()), Vec::<String>::new());
    let marked = table().iter().filter(|row| !row.feature.is_empty()).count();
    // The default build has no marked row; `session-visit` marks exactly the 7 Visit rows and
    // `local-engage` adds the 7 Engage rows (the window's `e` and the 6 editor rows).
    let visit = 7 * usize::from(cfg!(feature = "session-visit"));
    let engage = 7 * usize::from(cfg!(feature = "local-engage"));
    assert_eq!(marked, visit + engage);

    // Positive control: in-memory rows carrying each defect are refused, a good one is not.
    static KEYS: [Key; 1] = [Key::Char('z')];
    let row_with = |name: &'static str| bind(Context::Global, &KEYS, quit(), "x").feature(name);
    let defects = feature_defects(&[row_with("anthropic")]);
    assert_eq!(defects.len(), 1, "{defects:?}");
    assert!(defects[0].contains("shipped build"), "{defects:?}");
    let defects = feature_defects(&[row_with("no-such-feature")]);
    assert_eq!(defects.len(), 1, "{defects:?}");
    assert!(defects[0].contains("not a Cargo feature"), "{defects:?}");
    assert!(feature_defects(&[row_with("session-visit")]).is_empty());
    assert!(feature_defects(&[row_with("local-engage")]).is_empty());
}

/// With the feature, the Visit rows stay in the registry that drives the in-app surfaces (rails,
/// menu, palette); only the generated reference and the portable fixture leave them out.
#[cfg(feature = "session-visit")]
#[test]
fn the_feature_build_keeps_the_visit_rows_in_the_registry() {
    use rustain::adapters::tui::keymap::render::rail;
    use rustain::adapters::tui::keymap::table_tool::ToolCmd;
    assert_eq!(rail(Context::ToolInspector, ToolCmd::VisitSource), "[o]");
    let labels: Vec<&str> = table()
        .iter()
        .filter(|row| row.context == Context::SessionVisit)
        .map(|row| row.label)
        .collect();
    assert_eq!(labels, ["Previous", "Next", "Copy", "Search", "Back", ""]);
}

/// With the feature, the Engage rows stay in the registry: the agent window's `e`, and the
/// editor's own context (no parent: nothing else reaches it) with its two-key send.
#[cfg(feature = "local-engage")]
#[test]
fn the_feature_build_keeps_the_engage_rows_in_the_registry() {
    use rustain::adapters::tui::keymap::render::{rail, rail_pair};
    use rustain::adapters::tui::keymap::table_mission::MissionCmd;
    use rustain::adapters::tui::keymap::{Host, Resolved, resolve};
    assert_eq!(rail(Context::AgentWindow, MissionCmd::Engage), "[e]");
    assert!(Context::EngageEditor.parents().is_empty());
    let cx = Context::EngageEditor;
    let labels: Vec<&str> = table()
        .iter()
        .filter(|row| row.context == cx)
        .map(|row| row.label)
        .collect();
    assert_eq!(
        labels,
        ["Newline", "Park", "Details", "Details", "Send", "Copy sent"]
    );
    assert_eq!(rail(cx, MissionCmd::EngageSend), "[Ctrl+X Enter]");
    assert_eq!(rail(cx, MissionCmd::EngageCopySent), "[Ctrl+X c]");
    let pages = rail_pair(
        cx,
        MissionCmd::EngageDetailsUp,
        MissionCmd::EngageDetailsDown,
    );
    assert_eq!(pages, "PgUp/PgDn");
    assert!(matches!(
        resolve(cx, Host::Local, &[Key::Ctrl('x')]),
        Resolved::Pending
    ));
    // Story 26.5 (protocol 30): the attached host holds the editor for a local child of the
    // daemon, so its rows resolve there too.
    assert!(matches!(
        resolve(cx, Host::Attached, &[Key::Enter]),
        Resolved::Hit(_)
    ));
}

/// The help overlay is built from `help_groups()`: the Visit rows are listed in their groups with
/// the feature, and no help row mentions Visit without it (the shipped overlay is unchanged).
#[test]
fn the_help_overlay_lists_the_visit_rows_only_with_the_feature() {
    let groups = help_groups();
    let visit_rows: Vec<(&str, &str)> = groups
        .iter()
        .flat_map(|group| {
            group
                .rows
                .iter()
                .filter(|row| row.key.contains("(Visit)") || row.key == "o (Inspector)")
                .map(move |row| (group.name, row.key.as_str()))
        })
        .collect();
    if !cfg!(feature = "session-visit") {
        assert!(visit_rows.is_empty(), "{visit_rows:?}");
        let mentions = |text: &str| text.contains("Visit");
        assert!(
            groups
                .iter()
                .flat_map(|group| &group.rows)
                .all(|row| !mentions(&row.key) && !mentions(&row.description))
        );
        return;
    }
    for expected in [
        ("NAVIGATION", "← (Visit)"),
        ("NAVIGATION", "→ (Visit)"),
        ("NAVIGATION", "Esc (Visit)"),
        ("NAVIGATION", "^C (Visit)"),
        ("NAVIGATION", "o (Inspector)"),
        ("CLIPBOARD & IMAGES", "c (Visit)"),
        ("Search, Bookmarks & Export", "/ (Visit)"),
    ] {
        assert!(
            visit_rows.contains(&expected),
            "{expected:?} in {visit_rows:?}"
        );
    }
    assert_eq!(visit_rows.len(), 7, "{visit_rows:?}");
    let described = |key: &str| {
        groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.key == key)
            .map(|row| row.description.clone())
    };
    assert_eq!(
        described("o (Inspector)").as_deref(),
        Some("Visit this exact retained task session (read-only)")
    );
    assert!(described("← (Visit)").is_some_and(|text| text.starts_with("Session Visit:")));
}
