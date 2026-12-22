//! Story 26.7 slice 1: the inert scene catalog, validator and page renderer
//! (ADR-26-7-01). Everything enters through `rustain::adapters::try_pack`, the
//! library front door the replay runner will consume in slice 4.

use std::collections::BTreeSet;

use rustain::adapters::try_pack::{
    ALLOWED_KEYS, AWAIT_KINDS, Catalog, EMBEDDED_SCENES, INPUT_KINDS, MAX_SCENE_ID, MAX_TIMEOUT_MS,
    SCENE_EXAMPLE_V1, SCENE_SCHEMA_V1, SIDES, SceneSource, Selection, UnknownScene,
};
use serde_json::{Value, json};

const SCENES_DIR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/try-it/control-centre/scenes"
);

fn embedded() -> Vec<SceneSource<'static>> {
    EMBEDDED_SCENES.to_vec()
}

fn source<'a>(file: &'a str, json: &'a str) -> SceneSource<'a> {
    SceneSource { file, json }
}

fn ids(plan: &[&rustain::adapters::try_pack::Scene]) -> Vec<u8> {
    plan.iter().map(|scene| scene.id).collect()
}

/// A scene file as JSON text, built from the documented example with `edit` applied.
fn example_with(edit: impl FnOnce(&mut Value)) -> String {
    let mut scene: Value = serde_json::from_str(SCENE_EXAMPLE_V1).unwrap();
    edit(&mut scene);
    scene.to_string()
}

/// A scene `id` named `slug` with the given prerequisites, steps and personas.
fn scene(id: u8, slug: &str, requires: Value, steps: Value, personas: Value) -> (String, String) {
    let json = json!({
        "version": 1, "id": id, "scene": slug, "requires": requires,
        "playbook": {"type": "Do it.", "expect": "See it.", "proves": "It works."},
        "steps": steps, "personas": personas,
    });
    (format!("{id:02}-{slug}.json"), json.to_string())
}

fn visible(side: &str, text: &str) -> Value {
    json!({"side": side, "await": {"kind": "visible", "text": text, "timeout_ms": 1000}})
}

/// Reject one scene file added to the embedded pack; return the whole message.
fn rejection_of(file: &str, text: &str) -> String {
    let mut files = embedded();
    files.push(source(file, text));
    Catalog::from_sources(&files)
        .expect_err("the pack must be rejected")
        .to_string()
}

fn assert_rejects(file: &str, text: &str, needle: &str) {
    let message = rejection_of(file, text);
    assert!(
        message.contains(needle),
        "expected `{needle}` in:\n{message}"
    );
}

#[test]
fn shipped_pack_is_scenes_0_to_3_7_and_8_with_their_prerequisites() {
    let catalog = Catalog::embedded().expect("shipped scenes validate");
    assert_eq!(
        catalog.scenes().map(|s| s.id).collect::<Vec<_>>(),
        [0, 1, 2, 3, 7, 8],
        "ship 0-3 and 7-8; 4-6 belong to the roster and session-share stories, no placeholders"
    );
    let requires = |id: u8| catalog.get(id).unwrap().requires.clone();
    assert_eq!(requires(0), Vec::<u8>::new());
    assert_eq!(requires(1), [0]);
    assert_eq!(requires(2), [1]);
    assert_eq!(requires(3), [2]);
    for id in [7, 8] {
        assert!(
            catalog.scenes().all(|s| !s.requires.contains(&id)),
            "stranger and revocation checks are not implicit prerequisites"
        );
    }
}

#[test]
fn embedded_list_matches_the_scenes_folder() {
    let mut on_disk = BTreeSet::new();
    for entry in std::fs::read_dir(SCENES_DIR).unwrap() {
        on_disk.insert(entry.unwrap().file_name().into_string().unwrap());
    }
    let listed: BTreeSet<String> = EMBEDDED_SCENES.iter().map(|s| s.file.to_owned()).collect();
    assert_eq!(
        listed, on_disk,
        "a scene file must be listed in EMBEDDED_SCENES"
    );
}

#[test]
fn documented_example_validates_and_is_the_shipped_scene_zero() {
    let alone = [source("00-set-up.json", SCENE_EXAMPLE_V1)];
    let catalog = Catalog::from_sources(&alone).expect("the documented example validates");
    assert_eq!(catalog.scenes().count(), 1);
    let shipped = Catalog::embedded().unwrap();
    assert_eq!(catalog.get(0), shipped.get(0));
}

#[test]
fn every_variant_of_the_example_is_rejected() {
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit, &str); 12] = [
        (
            "unknown field",
            |s| s["extra"] = json!(1),
            "unknown field `extra`",
        ),
        (
            "unknown version",
            |s| s["version"] = json!(2),
            "unsupported scene version 2",
        ),
        (
            "version as text",
            |s| s["version"] = json!("1"),
            "`version` must be the number 1",
        ),
        (
            "third operation on a step",
            |s| {
                s["steps"][0]["input"] = json!({"kind": "key", "value": "enter"});
                s["steps"][0]["transfer"] = json!({"ref": "x", "to": "hq"});
            },
            "exactly one of input, await, transfer; found more than one",
        ),
        (
            "second operation on a step",
            |s| s["steps"][0]["input"] = json!({"kind": "key", "value": "enter"}),
            "exactly one of input, await, transfer; found more than one",
        ),
        (
            "unrecognised operand",
            |s| s["steps"][0]["await"]["selector"] = json!("#hq"),
            "unknown field `selector`",
        ),
        (
            "operand of another kind",
            |s| s["steps"][0]["await"]["as"] = json!("shown"),
            "unknown field `as`",
        ),
        (
            "unknown await kind",
            |s| s["steps"][0]["await"]["kind"] = json!("shell"),
            "unknown variant `shell`",
        ),
        (
            "non-earlier dependency",
            |s| s["requires"] = json!([0]),
            "which is not an earlier scene",
        ),
        (
            "wait too long",
            |s| s["steps"][0]["await"]["timeout_ms"] = json!(30_001),
            "outside 1..=30000",
        ),
        (
            "wait of zero",
            |s| s["steps"][0]["await"]["timeout_ms"] = json!(0),
            "outside 1..=30000",
        ),
        (
            "unknown side",
            |s| s["steps"][0]["side"] = json!("operator"),
            "unknown variant `operator`",
        ),
    ];
    for (name, edit, needle) in cases {
        let text = example_with(edit);
        let message = Catalog::from_sources(&[source("00-set-up.json", &text)])
            .expect_err(name)
            .to_string();
        assert!(
            message.contains(needle),
            "{name}: expected `{needle}` in:\n{message}"
        );
    }
}

#[test]
fn a_decision_borrowed_from_another_scene_is_rejected() {
    // Scene 1 binds `hq_vote`; bindings are never shared, even with a prerequisite.
    let (file, text) = scene(
        2,
        "borrow",
        json!([1]),
        json!([{"side": "hq", "input": {"kind": "decide", "ref": "hq_vote", "choice": "confirm"}}]),
        json!({}),
    );
    // Same pack, but the scene named 02-ask is replaced so the number is free.
    let mut files: Vec<_> = embedded()
        .into_iter()
        .filter(|s| s.file != "02-ask.json" && s.file != "03-reply-and-steer.json")
        .collect();
    files.push(source(&file, &text));
    let message = Catalog::from_sources(&files).unwrap_err().to_string();
    assert!(
        message.contains("`hq_vote` is not bound by an earlier step of this scene"),
        "{message}"
    );
}

#[test]
fn a_model_turn_with_an_opaque_ref_is_rejected_but_a_fact_ref_is_accepted() {
    let turn = |reference: &str| {
        json!({"srv": {"turns": [{
            "expect": {"ref": reference},
            "content": [{"type": "text", "text": "Got it."}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}
        }]}})
    };
    let steps = json!([
        {"side": "srv", "await": {"kind": "pair_link", "as": "link", "timeout_ms": 1000}},
        {"side": "srv", "await": {"kind": "fact", "as": "fact", "timeout_ms": 1000}},
    ]);
    let (file, opaque) = scene(9, "opaque", json!([]), steps.clone(), turn("link"));
    assert_rejects(&file, &opaque, "`link` is an opaque pair_link");
    let (file, unbound) = scene(9, "opaque", json!([]), steps.clone(), turn("nothing"));
    assert_rejects(&file, &unbound, "`nothing` is not bound in this scene");
    let (file, fine) = scene(9, "opaque", json!([]), steps, turn("fact"));
    let mut files = embedded();
    files.push(source(&file, &fine));
    Catalog::from_sources(&files).expect("a fact may be matched by a model turn");
}

#[test]
fn model_content_never_carries_a_reference_or_template() {
    let steps =
        json!([{"side": "srv", "await": {"kind": "fact", "as": "fact", "timeout_ms": 1000}}]);
    let persona = |input: Value, text: &str| {
        json!({"srv": {"turns": [{
            "expect": "go",
            "content": [{"type": "text", "text": text}, {"type": "tool_use", "name": "Read", "input": input}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
        }]}})
    };
    let (file, text) = scene(
        9,
        "refs",
        json!([]),
        steps.clone(),
        persona(json!({"file_path": {"ref": "fact"}}), "ok"),
    );
    assert_rejects(
        &file,
        &text,
        "a reference is not allowed inside model content",
    );
    let (file, text) = scene(
        9,
        "refs",
        json!([]),
        steps.clone(),
        persona(json!({"file_path": "a"}), "say {{fact}}"),
    );
    assert_rejects(&file, &text, "template syntax `{{`");
}

#[test]
fn binding_types_owners_and_single_use_are_enforced() {
    let decide = |side: &str, name: &str, choice: &str| json!({"side": side, "input": {"kind": "decide", "ref": name, "choice": choice}});
    let pair_vote =
        json!({"side": "hq", "await": {"kind": "pair_decision", "as": "vote", "timeout_ms": 1000}});
    let permission = json!({"side": "srv", "await": {"kind": "permission_decision", "as": "perm", "timeout_ms": 1000}});
    let link =
        json!({"side": "srv", "await": {"kind": "view_link", "as": "link", "timeout_ms": 1000}});
    let fact = json!({"side": "srv", "await": {"kind": "fact", "as": "fact", "timeout_ms": 1000}});
    let ask = json!({"side": "hq", "await": {"kind": "ask", "as": "ask", "timeout_ms": 1000}});

    let cases: Vec<(Vec<Value>, &str)> = vec![
        (
            vec![pair_vote.clone(), decide("srv", "vote", "confirm")],
            "is a decision of hq; srv cannot decide it",
        ),
        (
            vec![pair_vote.clone(), decide("hq", "vote", "allow_once")],
            "`allow_once` does not answer a pair_decision",
        ),
        (
            vec![permission.clone(), decide("srv", "perm", "confirm")],
            "`confirm` does not answer a permission_decision",
        ),
        (
            vec![
                pair_vote.clone(),
                decide("hq", "vote", "confirm"),
                decide("hq", "vote", "deny"),
            ],
            "was already used",
        ),
        (
            vec![fact.clone(), decide("srv", "fact", "deny")],
            "`fact` is a fact, not a decision",
        ),
        (
            vec![
                link.clone(),
                json!({"side": "srv", "transfer": {"ref": "link", "to": "srv"}}),
            ],
            "not back to its own",
        ),
        (
            vec![
                link.clone(),
                json!({"side": "hq", "transfer": {"ref": "link", "to": "srv"}}),
            ],
            "is a link issued by srv; hq cannot hand it over",
        ),
        (
            vec![
                link.clone(),
                json!({"side": "srv", "transfer": {"ref": "link", "to": "hq"}}),
                json!({"side": "srv", "transfer": {"ref": "link", "to": "hq"}}),
            ],
            "was already used",
        ),
        (
            vec![
                fact.clone(),
                json!({"side": "srv", "transfer": {"ref": "fact", "to": "hq"}}),
            ],
            "`fact` is a fact, not a link",
        ),
        (
            vec![
                link.clone(),
                json!({"side": "hq", "input": {"kind": "text", "value": {"ref": "link"}}}),
            ],
            "only a public fact may be typed",
        ),
        (
            vec![
                ask.clone(),
                json!({"side": "srv", "await": {"kind": "answered", "ref": "ask", "timeout_ms": 1000}}),
            ],
            "is an ask of hq, not of srv",
        ),
        (
            vec![
                fact.clone(),
                json!({"side": "srv", "await": {"kind": "answered", "ref": "fact", "timeout_ms": 1000}}),
            ],
            "is a fact, not an ask",
        ),
        (
            vec![pair_vote.clone(), pair_vote.clone()],
            "`vote` is already bound",
        ),
        (
            vec![
                json!({"side": "hq", "await": {"kind": "fact", "as": "1bad", "timeout_ms": 1000}}),
            ],
            "is not an identifier",
        ),
        (
            vec![
                json!({"side": "relay", "await": {"kind": "fact", "as": "f", "timeout_ms": 1000}}),
            ],
            "side `relay` has none",
        ),
        (
            vec![json!({"side": "relay", "input": {"kind": "key", "value": "enter"}})],
            "the relay takes no input",
        ),
        (
            vec![json!({"side": "hq", "input": {"kind": "key", "value": "y"}})],
            "`y` is not an allowed key",
        ),
        (
            vec![json!({"side": "hq", "input": {"kind": "text", "value": "run ${HOME}"}})],
            "template syntax",
        ),
        (
            vec![json!({"side": "hq", "input": {"kind": "text", "value": "  "}})],
            "must not be blank",
        ),
    ];
    for (steps, needle) in cases {
        let (file, text) = scene(9, "case", json!([]), Value::Array(steps), json!({}));
        assert_rejects(&file, &text, needle);
    }
}

#[test]
fn a_whole_valid_binding_chain_is_accepted() {
    let (file, text) = scene(
        9,
        "chain",
        json!([1]),
        json!([
            {"side": "srv", "await": {"kind": "view_link", "as": "link", "timeout_ms": 1000}},
            {"side": "srv", "transfer": {"ref": "link", "to": "hq"}},
            {"side": "hq", "await": {"kind": "ask", "as": "q", "timeout_ms": 1000}},
            {"side": "hq", "await": {"kind": "answered", "ref": "q", "timeout_ms": 1000}},
            {"side": "srv", "await": {"kind": "permission_decision", "as": "perm", "timeout_ms": 1000}},
            {"side": "srv", "input": {"kind": "decide", "ref": "perm", "choice": "allow_once"}},
            {"side": "srv", "await": {"kind": "fact", "as": "fact", "timeout_ms": 30_000}},
            {"side": "hq", "input": {"kind": "text", "value": {"ref": "fact"}}},
            {"side": "hq", "input": {"kind": "key", "value": "ctrl_x_enter"}},
        ]),
        json!({}),
    );
    let mut files = embedded();
    files.push(source(&file, &text));
    Catalog::from_sources(&files).expect("a well-bound scene validates");
}

#[test]
fn pack_level_duplicates_names_and_missing_prerequisites_are_rejected() {
    let ok = |id, slug, requires| scene(id, slug, requires, json!([visible("hq", "x")]), json!({}));
    // Duplicate number: another scene 2 under a different slug.
    let (file, text) = ok(2, "again", json!([1]));
    assert_rejects(&file, &text, "scene number 2 is also used by 02-ask.json");
    // Duplicate slug on another number.
    let (file, text) = ok(9, "pair", json!([]));
    assert_rejects(&file, &text, "slug `pair` is also used by 01-pair.json");
    // A prerequisite that is lower but absent from the pack.
    let (file, text) = ok(6, "lonely", json!([5]));
    assert_rejects(&file, &text, "scene 5 is required but not in the pack");
    // Later and self prerequisites.
    let (file, text) = ok(9, "later", json!([10]));
    assert_rejects(
        &file,
        &text,
        "scene 9 requires scene 10, which is not an earlier scene",
    );
    let (file, text) = ok(9, "selfish", json!([9]));
    assert_rejects(&file, &text, "which is not an earlier scene");
    let (file, text) = ok(9, "twice", json!([1, 1]));
    assert_rejects(&file, &text, "scene 1 is listed twice");
    // The file name must carry the number and slug it holds.
    let (_, text) = ok(9, "misfiled", json!([]));
    assert_rejects(
        "08-misfiled.json",
        &text,
        "file name must be `09-misfiled.json`",
    );
    assert_rejects(
        "9-misfiled.json",
        &text,
        "file name must be `09-misfiled.json`",
    );
    // Number range, slug shape, shape of the file.
    let (_, text) = ok(100, "huge", json!([]));
    assert_rejects("100-huge.json", &text, "above 99");
    let (_, text) = ok(9, "Bad_Slug", json!([]));
    assert_rejects("09-Bad_Slug.json", &text, "is not a slug");
    assert_rejects("09-array.json", "[]", "exactly one JSON object");
    assert_rejects("09-broken.json", "{", "not valid JSON");
    assert_rejects(
        "09-empty.json",
        &example_with(|s| s["steps"] = json!([])),
        "at least one step",
    );
}

#[test]
fn one_pass_reports_every_problem_in_the_pack() {
    let bad_a = example_with(|s| s["extra"] = json!(1));
    let bad_b = example_with(|s| s["steps"][0]["await"]["timeout_ms"] = json!(0));
    let message = Catalog::from_sources(&[
        source("00-set-up.json", &bad_a),
        source("01-pair.json", &bad_b),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        message.contains("00-set-up.json") && message.contains("unknown field `extra`"),
        "{message}"
    );
    assert!(
        message.contains("01-pair.json") && message.contains("outside 1..=30000"),
        "{message}"
    );
}

#[test]
fn selecting_a_scene_runs_each_transitive_prerequisite_once_in_numeric_order() {
    let catalog = Catalog::embedded().unwrap();
    assert_eq!(
        ids(&catalog.plan(Selection::Journey).unwrap()),
        [0, 1, 2, 3, 7, 8]
    );
    assert_eq!(ids(&catalog.plan(Selection::Scene(0)).unwrap()), [0]);
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(3)).unwrap()),
        [0, 1, 2, 3]
    );
    assert_eq!(ids(&catalog.plan(Selection::Scene(7)).unwrap()), [0, 7]);
    assert_eq!(ids(&catalog.plan(Selection::Scene(8)).unwrap()), [0, 1, 8]);
    assert_eq!(
        catalog.plan(Selection::Scene(5)).unwrap_err(),
        UnknownScene(5)
    );
}

#[test]
fn a_diamond_of_prerequisites_runs_the_shared_scene_once() {
    let steps = json!([visible("hq", "x")]);
    let a = scene(4, "left", json!([2]), steps.clone(), json!({}));
    let b = scene(5, "right", json!([2, 3]), steps.clone(), json!({}));
    let c = scene(6, "join", json!([4, 5]), steps, json!({}));
    let mut files = embedded();
    files.extend([source(&a.0, &a.1), source(&b.0, &b.1), source(&c.0, &c.1)]);
    let catalog = Catalog::from_sources(&files).unwrap();
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(6)).unwrap()),
        [0, 1, 2, 3, 4, 5, 6]
    );
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(4)).unwrap()),
        [0, 1, 2, 4]
    );
}

/// The working-file witness: a new scene exists only as a file, is read back from
/// disk, and the unchanged catalog code renders its page and plans its replay.
#[test]
fn a_scene_added_as_a_file_renders_its_page_and_plans_its_replay() {
    let dir = tempfile::tempdir().unwrap();
    let added = json!({
        "version": 1, "id": 9, "scene": "disk-report", "requires": [2],
        "playbook": {
            "type": "Ask srv for a short disk report.",
            "expect": "srv replies with the report in the thread.",
            "proves": "A scene added as one file reaches the page."
        },
        "steps": [
            {"side": "hq", "input": {"kind": "text", "value": "Ask srv for a disk report."}},
            {"side": "srv", "await": {"kind": "fact", "as": "report", "timeout_ms": 5000}}
        ],
        "personas": {
            "hq": {"turns": [{
                "expect": "Ask srv for a disk report",
                "content": [{"type": "text", "text": "Asking srv now."}],
                "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 4}
            }]},
            "srv": {"turns": [{
                "expect": {"ref": "report"},
                "content": [{"type": "tool_use", "name": "Read", "input": {"file_path": "report.txt"}}],
                "stop_reason": "tool_use", "usage": {"input_tokens": 20, "output_tokens": 9}
            }]}
        }
    });
    let path = dir.path().join("09-disk-report.json");
    std::fs::write(&path, added.to_string()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();

    let mut files = embedded();
    files.push(source(name, &text));
    let catalog = Catalog::from_sources(&files).expect("the added file joins the pack");

    let page = catalog.render_page(9).unwrap();
    assert!(page.starts_with("Scene 9 · disk-report\n"), "{page}");
    assert!(
        page.contains(
            "Runs first, once each, in this order: scene 0 set-up, scene 1 pair, scene 2 ask."
        ),
        "{page}"
    );
    assert!(
        page.contains("What to do\n  Ask srv for a short disk report."),
        "{page}"
    );
    assert!(
        page.contains("What you should see\n  srv replies with the report in the thread."),
        "{page}"
    );
    assert!(
        page.contains("What it proves\n  A scene added as one file reaches the page."),
        "{page}"
    );
    assert!(page.contains("  hq (control centre)\n    1. When the request has \"Ask srv for a disk report\":\n         says: Asking srv now."), "{page}");
    assert!(page.contains("  srv (server)\n    1. When the request has the value of fact `report`:\n         calls Read {\"file_path\":\"report.txt\"}"), "{page}");
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(9)).unwrap()),
        [0, 1, 2, 9]
    );
    // Without the file the page does not exist.
    assert_eq!(
        Catalog::embedded().unwrap().render_page(9).unwrap_err(),
        UnknownScene(9)
    );
}

#[test]
fn shipped_pages_show_instructions_and_actor_specific_model_turns() {
    let catalog = Catalog::embedded().unwrap();
    let set_up = catalog.render_page(0).unwrap();
    assert!(set_up.contains("Runs first: nothing"), "{set_up}");
    assert!(
        set_up.contains("Start the pack and open both terminals."),
        "{set_up}"
    );
    assert!(
        set_up.contains("None: this scene needs no model reply."),
        "{set_up}"
    );

    let ask = catalog.render_page(2).unwrap();
    assert!(ask.contains("scene 0 set-up, scene 1 pair."), "{ask}");
    let hq = ask.find("hq (control centre)").unwrap();
    let srv = ask.find("srv (server)").unwrap();
    assert!(hq < srv);
    assert!(
        ask[hq..srv].contains("converse_with_peer"),
        "hq asks through the conversation tool"
    );
    assert!(ask[srv..].contains("calls Read"), "srv reads its own file");
    assert!(ask.contains("the value of fact `disk_free`"), "{ask}");

    for scene in catalog.scenes() {
        let page = catalog.render_page(scene.id).unwrap();
        assert!(
            page.contains(&scene.playbook.instruction),
            "scene {}",
            scene.id
        );
        assert!(page.contains(&scene.playbook.proves), "scene {}", scene.id);
    }
}

#[test]
fn the_published_schema_agrees_with_the_validator() {
    let schema: Value = serde_json::from_str(SCENE_SCHEMA_V1).expect("schema is JSON");
    let defs = &schema["$defs"];
    let strings = |value: &Value| -> BTreeSet<String> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let owned =
        |names: &[&str]| -> BTreeSet<String> { names.iter().map(|s| (*s).to_owned()).collect() };

    assert_eq!(strings(&defs["side"]["enum"]), owned(&SIDES));
    assert_eq!(strings(&defs["key"]["enum"]), owned(&ALLOWED_KEYS));
    assert_eq!(defs["timeout_ms"]["maximum"], json!(MAX_TIMEOUT_MS));
    assert_eq!(schema["properties"]["id"]["maximum"], json!(MAX_SCENE_ID));
    assert_eq!(schema["properties"]["version"]["const"], json!(1));

    let mut await_kinds = BTreeSet::new();
    for variant in defs["await"]["oneOf"].as_array().unwrap() {
        let kind = &variant["properties"]["kind"];
        match kind.get("const") {
            Some(one) => drop(await_kinds.insert(one.as_str().unwrap().to_owned())),
            None => await_kinds.extend(strings(&kind["enum"])),
        }
    }
    assert_eq!(await_kinds, owned(&AWAIT_KINDS));
    let input_kinds: BTreeSet<String> = defs["input"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            v["properties"]["kind"]["const"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(input_kinds, owned(&INPUT_KINDS));

    // Closed: every object schema forbids extra properties, except the one tool `input` bag.
    fn open_objects(path: &str, value: &Value, open: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                let is_object = map.get("type") == Some(&json!("object"));
                let has_shape = map.contains_key("properties") || map.contains_key("required");
                if is_object && has_shape && map.get("additionalProperties") != Some(&json!(false))
                {
                    open.push(path.to_owned());
                }
                for (key, child) in map {
                    open_objects(&format!("{path}/{key}"), child, open);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    open_objects(&format!("{path}/{index}"), child, open);
                }
            }
            _ => {}
        }
    }
    let mut open = Vec::new();
    open_objects("#", &schema, &mut open);
    assert!(
        open.is_empty(),
        "schema objects that allow unknown fields: {open:?}"
    );
}

// ---------------------------------------------------------------------------
// The published schema, applied to instances (26.8 review F2, F3, F5).
//
// No JSON-Schema engine is in the tree and adding one is a new dependency, so this is
// a small evaluator for exactly the keywords `scene-v1.schema.json` uses. An unknown
// keyword or `pattern` panics, so a schema change forces this evaluator to follow it.
//
// The Rust loader is deliberately stricter than the schema in these ways, all pinned by
// `the_loader_is_only_stricter_than_the_schema_where_documented`:
//   * string length is counted in UTF-8 bytes (schema `maxLength` counts characters);
//   * `id`/`requires` must fit `u8` and token counts `u32` (the schema's integers are
//     unbounded above);
//   * a number written with a fraction or exponent is refused (`9.0`, `1e1`), while the
//     schema's `integer` accepts any integral value, `9.0` included (Draft 2020-12);
//   * tool-input object keys and nested strings get the text rules (a schema cannot
//     reach them), and every string refuses the C1 controls the schema also lists.
// ---------------------------------------------------------------------------

const TEXT_PATTERN: &str = r"^(?!.*(\{\{|\{%|\$\{))(?=.*\S)[^\u0000-\u001f\u007f-\u009f]+$";

fn pattern_matches(pattern: &str, text: &str) -> bool {
    match pattern {
        TEXT_PATTERN => {
            !text.is_empty()
                && !text.chars().any(|c| {
                    ('\u{0}'..='\u{1f}').contains(&c) || ('\u{7f}'..='\u{9f}').contains(&c)
                })
                && text.chars().any(|c| !c.is_whitespace())
                && !["{{", "{%", "${"].iter().any(|m| text.contains(m))
        }
        "^[a-z0-9]+(-[a-z0-9]+)*$"
        | "^[A-Za-z][A-Za-z0-9_]{0,31}$"
        | "^[A-Za-z][A-Za-z0-9_]{0,63}$" => regex::Regex::new(pattern).unwrap().is_match(text),
        other => panic!("schema pattern `{other}` is not implemented by the test evaluator"),
    }
}

/// Draft 2020-12: a number is an `integer` when its value is integral, however written.
fn is_integer(value: &Value) -> bool {
    value.as_f64().is_some_and(|v| v.fract() == 0.0)
}

/// Draft 2020-12 equality: numbers are equal by value (`1.0` equals `1`).
fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

fn schema_errors(root: &Value, schema: &Value, instance: &Value, at: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let matching = |sub: &Value| schema_errors(root, sub, instance, at).is_empty();
    let object = instance.as_object();
    for (keyword, rule) in schema.as_object().expect("schema nodes are objects") {
        match keyword.as_str() {
            "$schema" | "$id" | "title" | "description" | "$defs" => {}
            "$ref" => {
                let name = rule.as_str().unwrap().strip_prefix("#/$defs/").unwrap();
                errors.extend(schema_errors(root, &root["$defs"][name], instance, at));
            }
            "type" => {
                let ok = match rule.as_str().unwrap() {
                    "object" => instance.is_object(),
                    "string" => instance.is_string(),
                    "array" => instance.is_array(),
                    "integer" => is_integer(instance),
                    other => panic!("schema type `{other}` is not implemented"),
                };
                if !ok {
                    errors.push(format!("{at}: not of type {rule}"));
                }
            }
            "const" if !json_equal(instance, rule) => errors.push(format!("{at}: not {rule}")),
            "const" => {}
            "enum"
                if !rule
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| json_equal(v, instance)) =>
            {
                errors.push(format!("{at}: not one of {rule}"));
            }
            "enum" => {}
            "minimum" | "maximum" if instance.is_number() => {
                let (value, bound) = (instance.as_f64().unwrap(), rule.as_f64().unwrap());
                let bad = if keyword == "minimum" {
                    value < bound
                } else {
                    value > bound
                };
                if bad {
                    errors.push(format!("{at}: outside {keyword} {bound}"));
                }
            }
            "minimum" | "maximum" => {}
            "minLength" | "maxLength" => {
                if let Some(text) = instance.as_str() {
                    let (len, bound) = (text.chars().count(), rule.as_u64().unwrap() as usize);
                    if (keyword == "minLength" && len < bound)
                        || (keyword == "maxLength" && len > bound)
                    {
                        errors.push(format!("{at}: length {len} breaks {keyword} {bound}"));
                    }
                }
            }
            "pattern" => {
                if let Some(text) = instance.as_str()
                    && !pattern_matches(rule.as_str().unwrap(), text)
                {
                    errors.push(format!("{at}: does not match the pattern"));
                }
            }
            "required" => {
                if let Some(map) = object {
                    for name in rule.as_array().unwrap() {
                        if !map.contains_key(name.as_str().unwrap()) {
                            errors.push(format!("{at}: missing `{name}`"));
                        }
                    }
                }
            }
            "properties" => {
                if let Some(map) = object {
                    for (name, sub) in rule.as_object().unwrap() {
                        if let Some(child) = map.get(name) {
                            errors.extend(schema_errors(root, sub, child, &format!("{at}.{name}")));
                        }
                    }
                }
            }
            "additionalProperties" => {
                assert_eq!(rule, &json!(false), "only closed objects are implemented");
                if let Some(map) = object {
                    let known = schema.get("properties").and_then(Value::as_object);
                    for name in map.keys() {
                        if !known.is_some_and(|k| k.contains_key(name)) {
                            errors.push(format!("{at}: unknown member `{name}`"));
                        }
                    }
                }
            }
            "items" => {
                if let Some(items) = instance.as_array() {
                    for (index, child) in items.iter().enumerate() {
                        errors.extend(schema_errors(root, rule, child, &format!("{at}[{index}]")));
                    }
                }
            }
            "minItems" | "maxItems" => {
                if let Some(items) = instance.as_array() {
                    let bound = rule.as_u64().unwrap() as usize;
                    if (keyword == "minItems" && items.len() < bound)
                        || (keyword == "maxItems" && items.len() > bound)
                    {
                        errors.push(format!(
                            "{at}: {} items breaks {keyword} {bound}",
                            items.len()
                        ));
                    }
                }
            }
            "uniqueItems" => {
                if let Some(items) = instance.as_array() {
                    let distinct: BTreeSet<String> = items.iter().map(Value::to_string).collect();
                    if distinct.len() != items.len() {
                        errors.push(format!("{at}: items are not unique"));
                    }
                }
            }
            "oneOf" => {
                let hits = rule
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|s| matching(s))
                    .count();
                if hits != 1 {
                    errors.push(format!("{at}: matches {hits} of the oneOf alternatives"));
                }
            }
            "anyOf" => {
                if !rule.as_array().unwrap().iter().any(matching) {
                    errors.push(format!("{at}: matches none of the anyOf alternatives"));
                }
            }
            "not" if matching(rule) => errors.push(format!("{at}: matches a forbidden shape")),
            "not" => {}
            other => panic!("schema keyword `{other}` is not implemented by the test evaluator"),
        }
    }
    errors
}

fn published_schema_errors(instance: &Value) -> Vec<String> {
    let schema: Value = serde_json::from_str(SCENE_SCHEMA_V1).unwrap();
    schema_errors(&schema, &schema, instance, "$")
}

/// A scene that uses every operation, binding type and persona shape once, valid on its own.
fn rich_scene() -> Value {
    json!({
        "version": 1, "id": 9, "scene": "rich", "requires": [],
        "playbook": {"type": "Do it.", "expect": "See it.", "proves": "It works."},
        "steps": [
            {"side": "srv", "await": {"kind": "view_link", "as": "link", "timeout_ms": 1000}},
            {"side": "srv", "transfer": {"ref": "link", "to": "hq"}},
            {"side": "hq", "await": {"kind": "pair_decision", "as": "vote", "timeout_ms": 1000}},
            {"side": "hq", "input": {"kind": "decide", "ref": "vote", "choice": "confirm"}},
            {"side": "srv", "await": {"kind": "fact", "as": "fact", "timeout_ms": 1000}},
            {"side": "hq", "input": {"kind": "text", "value": {"ref": "fact"}}},
            {"side": "hq", "input": {"kind": "key", "value": "enter"}},
            {"side": "hq", "await": {"kind": "ask", "as": "q", "timeout_ms": 1000}},
            {"side": "hq", "await": {"kind": "answered", "ref": "q", "timeout_ms": 1000}},
            {"side": "srv", "await": {"kind": "visible", "text": "Done", "timeout_ms": 1000}}
        ],
        "personas": {
            "hq": {"turns": [{
                "expect": "go",
                "content": [{"type": "text", "text": "Asking."}],
                "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}
            }]},
            "srv": {"turns": [{
                "expect": {"ref": "fact"},
                "content": [{"type": "tool_use", "name": "Read", "input": {"file_path": "a"}}],
                "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
            }]}
        }
    })
}

fn load_alone(file: &str, text: &str) -> Result<Catalog, String> {
    Catalog::from_sources(&[source(file, text)]).map_err(|e| e.to_string())
}

#[test]
fn every_shipped_scene_and_the_example_satisfy_the_published_schema() {
    let example: Value = serde_json::from_str(SCENE_EXAMPLE_V1).unwrap();
    assert_eq!(published_schema_errors(&example), Vec::<String>::new());
    assert_eq!(EMBEDDED_SCENES.len(), 6);
    for scene in EMBEDDED_SCENES {
        let value: Value = serde_json::from_str(scene.json).unwrap();
        assert_eq!(
            published_schema_errors(&value),
            Vec::<String>::new(),
            "{}",
            scene.file
        );
    }
    // The evaluator is not vacuous, and the rich scene is valid for both layers.
    let rich = rich_scene();
    assert_eq!(published_schema_errors(&rich), Vec::<String>::new());
    load_alone("09-rich.json", &rich.to_string()).expect("the rich scene validates");
    let mut broken = rich;
    broken["version"] = json!(2);
    assert!(!published_schema_errors(&broken).is_empty());
}

#[test]
fn shapes_the_schema_rejects_are_rejected_at_the_load_boundary() {
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit, &str); 27] = [
        (
            "null operation sibling",
            |s| s["steps"][0]["input"] = Value::Null,
            "found null",
        ),
        (
            "null input on an input step",
            |s| s["steps"][3]["await"] = Value::Null,
            "found null",
        ),
        (
            "null transfer sibling",
            |s| s["steps"][6]["transfer"] = Value::Null,
            "found null",
        ),
        (
            "null hq persona",
            |s| s["personas"]["hq"] = Value::Null,
            "found null",
        ),
        (
            "null srv persona",
            |s| s["personas"]["srv"] = Value::Null,
            "found null",
        ),
        (
            "null scene slug",
            |s| s["scene"] = Value::Null,
            "found null",
        ),
        (
            "playbook as a positional array",
            |s| s["playbook"] = json!(["a", "b", "c"]),
            "must be a JSON object",
        ),
        (
            "step as a positional array",
            |s| s["steps"][6] = json!(["hq"]),
            "must be a JSON object",
        ),
        (
            "transfer as a positional array",
            |s| s["steps"][1]["transfer"] = json!(["link", "hq"]),
            "must be a JSON object",
        ),
        (
            "persona as a positional array",
            |s| s["personas"]["srv"] = json!([[]]),
            "must be a JSON object",
        ),
        (
            "personas as a positional array",
            |s| s["personas"] = json!([null, null]),
            "must be a JSON object",
        ),
        (
            "turn as a positional array",
            |s| s["personas"]["hq"]["turns"][0] = json!(["go"]),
            "must be a JSON object",
        ),
        (
            "usage as a positional array",
            |s| s["personas"]["srv"]["turns"][0]["usage"] = json!([1, 1]),
            "must be a JSON object",
        ),
        (
            "content block as an array",
            |s| s["personas"]["hq"]["turns"][0]["content"][0] = json!(["text"]),
            "must be a JSON object",
        ),
        (
            "tool input as an array",
            |s| s["personas"]["srv"]["turns"][0]["content"][0]["input"] = json!([]),
            "must be a JSON object",
        ),
        (
            "operand as a positional array",
            |s| s["personas"]["srv"]["turns"][0]["expect"] = json!(["fact"]),
            "string or an object",
        ),
        (
            "side as an externally tagged unit enum",
            |s| s["steps"][2]["side"] = json!({"hq": null}),
            "must be a string",
        ),
        (
            "choice as an externally tagged unit enum",
            |s| s["steps"][3]["input"]["choice"] = json!({"confirm": null}),
            "must be a string",
        ),
        (
            "transfer target as a tagged unit enum",
            |s| s["steps"][1]["transfer"]["to"] = json!({"hq": null}),
            "must be a string",
        ),
        (
            "stop reason as a tagged unit enum",
            |s| s["personas"]["hq"]["turns"][0]["stop_reason"] = json!({"end_turn": null}),
            "must be a string",
        ),
        (
            "playbook field of the wrong type",
            |s| s["playbook"]["type"] = json!(5),
            "must be a string",
        ),
        (
            "await kind of the wrong type",
            |s| s["steps"][0]["await"]["kind"] = json!(["view_link"]),
            "must be a string",
        ),
        (
            "wait as text",
            |s| s["steps"][0]["await"]["timeout_ms"] = json!("1000"),
            "must be a number",
        ),
        (
            "requires as text",
            |s| s["requires"] = json!("0"),
            "must be an array",
        ),
        (
            "tool name as a number",
            |s| s["personas"]["srv"]["turns"][0]["content"][0]["name"] = json!(5),
            "must be a string",
        ),
        (
            "usage as text",
            |s| s["personas"]["hq"]["turns"][0]["usage"]["input_tokens"] = json!("1"),
            "must be a number",
        ),
        (
            "closed object with an extra member",
            |s| s["playbook"]["extra"] = json!(1),
            "unknown field `extra`",
        ),
    ];
    for (name, edit, needle) in cases {
        let mut scene = rich_scene();
        edit(&mut scene);
        assert!(
            !published_schema_errors(&scene).is_empty(),
            "{name}: the published schema must reject this shape"
        );
        let message = load_alone("09-rich.json", &scene.to_string()).expect_err(name);
        assert!(
            message.contains(needle),
            "{name}: expected `{needle}` in:\n{message}"
        );
    }
}

#[test]
fn duplicate_json_members_are_rejected_before_they_can_be_overwritten() {
    let rich = rich_scene().to_string();
    let cases: [(&str, String); 6] = [
        (
            "scene member",
            rich.replacen("\"id\":9", "\"id\":9,\"id\":8", 1),
        ),
        (
            "same member through an escape",
            rich.replacen("\"id\":9", "\"id\":9,\"\\u0069d\":8", 1),
        ),
        (
            "step operation member",
            rich.replacen(
                "\"timeout_ms\":1000",
                "\"timeout_ms\":1000,\"timeout_ms\":5",
                1,
            ),
        ),
        (
            "tool input member",
            rich.replacen(
                "\"file_path\":\"a\"",
                "\"file_path\":\"a\",\"file_path\":\"b\"",
                1,
            ),
        ),
        (
            "persona member",
            rich.replacen(
                "\"hq\":{\"turns\"",
                "\"hq\":{\"turns\":[]},\"hq\":{\"turns\"",
                1,
            ),
        ),
        (
            "member inside an array element",
            rich.replacen("\"kind\":\"key\"", "\"kind\":\"key\",\"kind\":\"text\"", 1),
        ),
    ];
    for (name, text) in cases {
        assert_ne!(text, rich, "{name}: the case must edit the text");
        let message = load_alone("09-rich.json", &text).expect_err(name);
        assert!(
            message.contains("duplicate member"),
            "{name}: expected a duplicate member in:\n{message}"
        );
    }
}

#[test]
fn model_content_keys_and_values_obey_the_literal_text_rules() {
    let with_input = |input: Value, text: &str| {
        let mut scene = rich_scene();
        scene["personas"]["srv"]["turns"][0]["content"] = json!([
            {"type": "text", "text": text},
            {"type": "tool_use", "name": "Read", "input": input}
        ]);
        scene.to_string()
    };
    let cases: [(&str, String, &str); 9] = [
        (
            "control character in a key",
            with_input(json!({"a\u{1}b": "x"}), "ok"),
            "(key)",
        ),
        (
            "newline in a key",
            with_input(json!({"a\nb": "x"}), "ok"),
            "(key)",
        ),
        (
            "template marker in a key",
            with_input(json!({"{{path}}": "x"}), "ok"),
            "template syntax `{{`",
        ),
        (
            "template marker in a nested key",
            with_input(json!({"a": {"b": [{"${HOME}": 1}]}}), "ok"),
            "template syntax `${`",
        ),
        (
            "C1 control in a key",
            with_input(json!({"a\u{85}b": "x"}), "ok"),
            "(key)",
        ),
        (
            "newline in tool input text",
            with_input(json!({"content": "a\nb"}), "ok"),
            "control character",
        ),
        (
            "newline in reply text",
            with_input(json!({"file_path": "a"}), "one\ntwo"),
            "control character",
        ),
        (
            "tab in tool input text",
            with_input(json!({"content": "a\tb"}), "ok"),
            "control character",
        ),
        (
            "oversized key",
            with_input(json!({"k".repeat(5000): "x"}), "ok"),
            "bytes; at most 4096",
        ),
    ];
    for (name, text, needle) in cases {
        let message = load_alone("09-rich.json", &text).expect_err(name);
        assert!(
            message.contains(needle),
            "{name}: expected `{needle}` in:\n{message}"
        );
    }
    // Ordinary keys and values are fine, and no shipped scene needs a newline.
    load_alone(
        "09-rich.json",
        &with_input(
            json!({"file_path": "ops/a.md", "content": "one line"}),
            "ok",
        ),
    )
    .unwrap();
    for scene in EMBEDDED_SCENES {
        assert!(
            !scene.json.contains("\\n"),
            "{} carries an escaped newline",
            scene.file
        );
    }
}

#[test]
fn the_loader_is_only_stricter_than_the_schema_where_documented() {
    // Usage integers: the schema's are unbounded above, the loader's are u32.
    let mut big_usage = rich_scene();
    big_usage["personas"]["hq"]["turns"][0]["usage"]["input_tokens"] = json!(4_294_967_296_u64);
    assert!(published_schema_errors(&big_usage).is_empty());
    assert!(load_alone("09-rich.json", &big_usage.to_string()).is_err());
    // Length: the schema counts characters, the loader UTF-8 bytes.
    let mut wide = rich_scene();
    wide["playbook"]["type"] = json!("é".repeat(400));
    assert!(published_schema_errors(&wide).is_empty());
    let message = load_alone("09-rich.json", &wide.to_string()).unwrap_err();
    assert!(message.contains("800 bytes; at most 600"), "{message}");
}

/// The evaluator itself follows Draft 2020-12 for numbers: integral values are
/// integers whatever their spelling, bounds and `const` compare by value.
#[test]
fn the_schema_evaluator_treats_integral_numbers_as_draft_2020_12_does() {
    let check = |schema: Value, instance: &str| {
        schema_errors(
            &schema,
            &schema,
            &serde_json::from_str(instance).unwrap(),
            "$",
        )
    };
    let bounded = json!({"type": "integer", "minimum": 0, "maximum": 99});
    assert!(check(bounded.clone(), "9.0").is_empty(), "integer");
    assert!(
        check(bounded.clone(), "99.0").is_empty(),
        "maximum is inclusive"
    );
    assert!(
        check(bounded.clone(), "0.0").is_empty(),
        "minimum is inclusive"
    );
    assert!(
        !check(bounded.clone(), "9.5").is_empty(),
        "a fraction is not an integer"
    );
    assert!(
        !check(bounded.clone(), "100.0").is_empty(),
        "above the maximum"
    );
    assert!(!check(bounded, "-1.0").is_empty(), "below the minimum");
    assert!(
        check(json!({"const": 1}), "1.0").is_empty(),
        "const compares by value"
    );
    assert!(!check(json!({"const": 1}), "2.0").is_empty());
}

/// The documented "stricter than the schema" point for numbers, each side on its own:
/// the published schema accepts an integral float, the loader refuses its spelling.
#[test]
fn an_integral_float_is_valid_for_the_schema_but_refused_by_the_loader() {
    for (name, from, to, message) in [
        (
            "id (bounded integer)",
            "\"id\":9",
            "\"id\":9.0",
            "invalid type",
        ),
        (
            "version (const)",
            "\"version\":1",
            "\"version\":1.0",
            "`version` must be the number 1",
        ),
    ] {
        let text = rich_scene().to_string().replacen(from, to, 1);
        assert!(text.contains(to), "{name}: the case must edit the text");
        let instance: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            published_schema_errors(&instance),
            Vec::<String>::new(),
            "{name}: the published schema accepts the integral float"
        );
        let refusal = load_alone("09-rich.json", &text).expect_err(name);
        assert!(refusal.contains(message), "{name}: {refusal}");
    }
}

#[test]
fn a_step_with_no_operation_and_a_same_scene_forward_reference_are_rejected() {
    let (file, text) = scene(9, "empty", json!([]), json!([{"side": "hq"}]), json!({}));
    assert_rejects(
        &file,
        &text,
        "exactly one of input, await, transfer; found none",
    );

    // The binding exists, but only after the step that uses it.
    let forward_decide = json!([
        {"side": "hq", "input": {"kind": "decide", "ref": "vote", "choice": "confirm"}},
        {"side": "hq", "await": {"kind": "pair_decision", "as": "vote", "timeout_ms": 1000}},
    ]);
    let (file, text) = scene(9, "forward", json!([]), forward_decide, json!({}));
    assert_rejects(
        &file,
        &text,
        "`vote` is not bound by an earlier step of this scene",
    );
    let forward_text = json!([
        {"side": "hq", "input": {"kind": "text", "value": {"ref": "fact"}}},
        {"side": "srv", "await": {"kind": "fact", "as": "fact", "timeout_ms": 1000}},
    ]);
    let (file, text) = scene(9, "forward", json!([]), forward_text, json!({}));
    assert_rejects(
        &file,
        &text,
        "`fact` is not bound by an earlier step of this scene",
    );
    let forward_transfer = json!([
        {"side": "srv", "transfer": {"ref": "link", "to": "hq"}},
        {"side": "srv", "await": {"kind": "view_link", "as": "link", "timeout_ms": 1000}},
    ]);
    let (file, text) = scene(9, "forward", json!([]), forward_transfer, json!({}));
    assert_rejects(
        &file,
        &text,
        "`link` is not bound by an earlier step of this scene",
    );
}

#[test]
fn rendering_a_page_that_describes_a_write_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let written = dir.path().join("cleanup.md");
    let touched = dir.path().join("touched");
    let steps = json!([visible("srv", "Needs you 1")]);
    let personas = json!({"srv": {"turns": [{
        "expect": "go",
        "content": [
            {"type": "tool_use", "name": "Write", "input": {"file_path": written.to_str().unwrap(), "content": "plan"}},
            {"type": "tool_use", "name": "Bash", "input": {"command": format!("touch {}", touched.display())}}
        ],
        "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
    }]}});
    let (file, text) = scene(9, "writes", json!([]), steps, personas);
    let mut files = embedded();
    files.push(source(&file, &text));
    let catalog = Catalog::from_sources(&files).unwrap();

    let relative = std::path::Path::new("ops/cleanup.md");
    let relative_before = relative.exists();
    let page = catalog.render_page(9).unwrap();
    catalog.plan(Selection::Journey).unwrap();
    catalog.plan(Selection::Scene(9)).unwrap();
    let shipped = catalog.render_page(3).unwrap();

    assert!(
        page.contains("calls Write") && page.contains("cleanup.md"),
        "{page}"
    );
    assert!(
        page.contains("calls Bash") && page.contains("touch "),
        "{page}"
    );
    assert!(shipped.contains("ops/cleanup.md"), "{shipped}");
    assert!(!written.exists(), "rendering wrote a file");
    assert!(!touched.exists(), "rendering ran a command");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    assert_eq!(
        relative.exists(),
        relative_before,
        "rendering wrote the shipped path"
    );
}

#[test]
fn an_invalid_pack_is_refused_at_every_use_and_never_partly_served() {
    use rustain::adapters::try_pack::{PackUseError, ScenePack};
    let bad = r#"{"version": 1}"#;
    // Whole pack bad, then a pack where only one file is bad and five are fine.
    let all_bad: &'static [SceneSource<'static>] =
        Box::leak(vec![source("00-bad.json", bad)].into_boxed_slice());
    let mut mixed = embedded();
    mixed.push(source("09-bad.json", bad));
    let mixed: &'static [SceneSource<'static>] = Box::leak(mixed.into_boxed_slice());

    for sources in [all_bad, mixed] {
        let pack = ScenePack::new(sources);
        for round in 0..3 {
            assert!(pack.catalog().is_err(), "round {round}");
            for id in [0, 3, 9] {
                assert!(
                    matches!(pack.render_page(id), Err(PackUseError::Invalid(_))),
                    "round {round}: page {id} must be refused"
                );
            }
            assert!(matches!(
                pack.plan(Selection::Journey),
                Err(PackUseError::Invalid(_))
            ));
            assert!(matches!(
                pack.plan(Selection::Scene(0)),
                Err(PackUseError::Invalid(_))
            ));
        }
    }
    let message = ScenePack::new(all_bad)
        .render_page(0)
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("00-bad.json"),
        "the refusal reports the error: {message}"
    );

    // A pack that validates is validated once and then serves.
    let good: &'static [SceneSource<'static>] = Box::leak(embedded().into_boxed_slice());
    let pack = ScenePack::new(good);
    assert!(
        pack.render_page(3)
            .unwrap()
            .starts_with("Scene 3 · reply-and-steer")
    );
    assert!(std::ptr::eq(
        pack.catalog().unwrap(),
        pack.catalog().unwrap()
    ));
    assert_eq!(
        pack.render_page(5).unwrap_err(),
        PackUseError::Unknown(UnknownScene(5))
    );
}
