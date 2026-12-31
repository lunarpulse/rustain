//! Story 26.7 slice 1: the inert scene catalog, validator and page renderer
//! (ADR-26-7-01). Everything enters through `rustain::adapters::try_pack`, the
//! library front door the replay runner will consume in slice 4.

use std::collections::BTreeSet;

use rustain::adapters::cli::commands::{CliParseFailure, Command, parse_cli_from};
use rustain::adapters::try_pack::{
    ALLOWED_KEYS, AWAIT_KINDS, COMMAND_KINDS, Catalog, EMBEDDED_ROOM_SCENES, EMBEDDED_SCENES,
    INPUT_KINDS, MAX_SCENE_ID, MAX_TIMEOUT_MS, ROOM_ACTORS, ROOM_AWAIT_KINDS, ROOM_INPUT_KINDS,
    ROOM_KEYS, ROOM_SCENE_EXAMPLE_V2, ROOM_SCENE_SCHEMA_V2, ROOM_SCENE_VERSION, ROOM_SIDES,
    RoomCatalog, RoomPlan, RoomTryError, SCENE_EXAMPLE_V1, SCENE_SCHEMA_V1, SIDES, SceneSource,
    Selection, UnknownScene, try_room,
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
fn shipped_pack_is_scenes_0_to_8_with_their_prerequisites() {
    let catalog = Catalog::embedded().expect("shipped scenes validate");
    assert_eq!(
        catalog.scenes().map(|s| s.id).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5, 6, 7, 8],
        "ship 0-8, no placeholders"
    );
    let requires = |id: u8| catalog.get(id).unwrap().requires.clone();
    assert_eq!(requires(0), Vec::<u8>::new());
    assert_eq!(requires(1), [0]);
    assert_eq!(requires(2), [1]);
    assert_eq!(requires(3), [2]);
    // Scene 3 leaves a cleanup write waiting on srv: scene 4 settles it, so a scene that talks
    // to the srv agent after 3 starts from 4.
    assert_eq!(requires(4), [3]);
    assert_eq!(requires(5), [4]);
    assert_eq!(requires(6), [5]);
    for id in [7, 8] {
        assert!(
            catalog.scenes().all(|s| !s.requires.contains(&id)),
            "stranger and revocation checks are not implicit prerequisites"
        );
    }
}

/// Scene 4 is the notice: hq's writer launches a worker and approves it, the worker's own model
/// request is held while the draft is typed and srv's ask arrives, one hq screen shows the notice
/// and the working worker together, only then is the worker released; the draft is typed and
/// never sent, the ask is on srv's side before hq is told, the jump comes after the notice and
/// the reply after the jump, and srv is waited on for that one reply last.
#[test]
fn scene_4_notices_the_ask_jumps_to_it_and_leaves_the_draft_unsent() {
    let file = EMBEDDED_SCENES
        .iter()
        .find(|s| s.file == "04-notice.json")
        .expect("scene 4 is embedded");
    let scene: Value = serde_json::from_str(file.json).unwrap();
    let steps = scene["steps"].as_array().unwrap();
    let at = |pred: &dyn Fn(&Value) -> bool| steps.iter().position(pred).unwrap();
    let typed = |side: &'static str, text: &'static str| {
        move |s: &Value| {
            s["side"] == side && s["input"]["kind"] == "text" && s["input"]["value"] == text
        }
    };
    let draft = at(&typed("hq", "Remind me to check the digest figures"));
    let asked = at(&|s| s["side"] == "srv" && s["await"]["kind"] == "ask");
    let launch = at(&|s| s["side"] == "hq" && s["await"]["kind"] == "permission_decision");
    let allowed = at(&|s| {
        s["side"] == "hq" && s["input"]["kind"] == "decide" && s["input"]["ref"] == "worker_launch"
    });
    let held = at(&|s| s["side"] == "hq" && s["await"]["kind"] == "held");
    let notice = at(&|s| {
        s["side"] == "hq"
            && s["await"]["kind"] == "overlap"
            && s["await"]["ref"] == "worker_hold"
            && s["await"]["texts"]
                .as_array()
                .is_some_and(|texts| texts.iter().any(|text| text == "Needs you (1)"))
    });
    let finished = sees_at(
        &scene,
        "hq",
        "The worker says the digest figures look consistent.",
    )
    .expect("hq sees the worker's result reach its own turn");
    assert!(
        launch < allowed && allowed < held && held < draft && draft < asked,
        "the launch is approved and the worker's request held before the draft and the ask"
    );
    assert!(
        asked < notice && notice < finished,
        "the worker is released only by the overlap, after srv's ask"
    );
    let jump = press_at(&scene, "hq", "ctrl_x_j").expect("hq jumps");
    assert!(finished < jump, "the jump follows the finished worker");
    let reply = at(&typed("hq", "Yes, send the weekly digest today."));
    let send = press_at(&scene, "hq", "ctrl_x_enter").expect("hq sends the reply");
    let answered = at(&|s| s["side"] == "srv" && s["await"]["kind"] == "answered");
    let kept = sees_at(&scene, "hq", "Remind me to check the digest figures")
        .expect("hq sees the draft again");
    assert!(notice < jump && jump < reply && reply < send && send < answered);
    assert!(
        draft < asked && answered < kept,
        "the draft outlives the jump"
    );
    // The draft is never submitted: no enter on hq between typing it and the jump.
    assert!(
        steps[draft..jump]
            .iter()
            .all(|s| !(s["side"] == "hq" && s["input"]["value"] == "enter")),
        "the draft must stay unsent"
    );
    // The srv reply the model sees is exactly the operator's answer (its last scripted turn;
    // the first answers the denied cleanup write scene 3 left waiting).
    let turns = scene["personas"]["srv"]["turns"].as_array().unwrap();
    assert_eq!(turns[0]["expect"], "Permission denied by user");
    assert_eq!(
        turns.last().unwrap()["expect"],
        "Yes, send the weekly digest today."
    );
}

/// Scene 4's recorded worker: hq's own `task` of exactly a description and a prompt, one turn
/// for the worker held until the overlap, and nothing else that could start a process.
#[test]
fn scene_4_records_one_plain_task_and_one_held_worker_turn() {
    let file = EMBEDDED_SCENES
        .iter()
        .find(|s| s.file == "04-notice.json")
        .expect("scene 4 is embedded");
    let scene: Value = serde_json::from_str(file.json).unwrap();
    assert!(
        scene["personas"]["srv"]["turns"]
            .as_array()
            .unwrap()
            .iter()
            .all(|turn| turn.get("hold").is_none())
    );
    let hq = scene["personas"]["hq"]["turns"].as_array().unwrap();
    let held: Vec<&Value> = hq
        .iter()
        .filter(|turn| turn.get("hold").is_some())
        .collect();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["hold"], "worker_hold");
    let calls: Vec<&Value> = hq
        .iter()
        .flat_map(|turn| turn["content"].as_array().unwrap())
        .filter(|block| block["type"] == "tool_use")
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "one delegation and no other tool in hq's script"
    );
    assert_eq!(calls[0]["name"], "task");
    let mut keys: Vec<&str> = calls[0]["input"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["description", "prompt"]);
}

/// The shipped pack with scene 4 replaced by `text` must be rejected, with `needle` in the message.
fn rejects_notice(text: &str, needle: &str) {
    let mut files: Vec<SceneSource<'_>> = embedded()
        .into_iter()
        .filter(|source| source.file != "04-notice.json")
        .collect();
    files.push(source("04-notice.json", text));
    let message = Catalog::from_sources(&files)
        .expect_err("the pack must be rejected")
        .to_string();
    assert!(
        message.contains(needle),
        "expected `{needle}` in:\n{message}"
    );
}

/// The pack admits one delegation shape. Any other (a key, a caller, a hold nothing releases, a
/// release of nothing) is rejected when the pack is read, naming what is wrong.
#[test]
fn a_task_of_any_other_shape_and_a_hold_without_its_release_are_rejected() {
    let edit = |change: &dyn Fn(&mut Value)| {
        let file = EMBEDDED_SCENES
            .iter()
            .find(|s| s.file == "04-notice.json")
            .unwrap();
        let mut scene: Value = serde_json::from_str(file.json).unwrap();
        change(&mut scene);
        scene.to_string()
    };
    for key in [
        "subagent_type",
        "task_id",
        "tier_hint",
        "model",
        "backend",
        "resume",
        "background",
        "tasks",
        "isolation",
        "worktree",
    ] {
        let text = edit(&|scene| {
            scene["personas"]["hq"]["turns"][0]["content"][0]["input"][key] = json!("x");
        });
        rejects_notice(&text, &format!("`{key}` is refused"));
    }
    // Only hq's agent delegates.
    let text = edit(&|scene| {
        let call = scene["personas"]["hq"]["turns"][0]["content"][0].clone();
        scene["personas"]["srv"]["turns"][0]["content"] = json!([call]);
        scene["personas"]["srv"]["turns"][0]["stop_reason"] = json!("tool_use");
    });
    rejects_notice(&text, "hq's agent only");
    // A hold nothing releases, and a release of a turn that is not held.
    let text = edit(&|scene| {
        let steps = scene["steps"].as_array_mut().unwrap();
        steps.retain(|step| step["await"]["kind"] != "overlap");
    });
    rejects_notice(&text, "is never released by an `overlap` step");
    let text = edit(&|scene| {
        for step in scene["steps"].as_array_mut().unwrap() {
            if step["await"]["kind"] == "overlap" {
                step["await"]["ref"] = json!("nothing_held");
            }
        }
    });
    rejects_notice(&text, "is not the `hold` of a model turn");
    // An overlap shows two things at least; a single text proves no overlap.
    let text = edit(&|scene| {
        for step in scene["steps"].as_array_mut().unwrap() {
            if step["await"]["kind"] == "overlap" {
                step["await"]["texts"] = json!(["Needs you (1)"]);
            }
        }
    });
    rejects_notice(&text, "at least two things");
    // An overlap needs the earlier wait for the held request; one text may not lie inside
    // another; only hq's pane is read; one name is one claimed request.
    let text = edit(&|scene| {
        let steps = scene["steps"].as_array_mut().unwrap();
        steps.retain(|step| step["await"]["kind"] != "held");
    });
    rejects_notice(&text, "needs an earlier `held` wait");
    let text = edit(&|scene| {
        for step in scene["steps"].as_array_mut().unwrap() {
            if step["await"]["kind"] == "overlap" {
                step["await"]["texts"] = json!(["Needs you (1)", "Needs you"]);
            }
        }
    });
    rejects_notice(&text, "none repeats or lies inside another");
    let text = edit(&|scene| {
        for step in scene["steps"].as_array_mut().unwrap() {
            if step["await"]["kind"] == "overlap" {
                step["side"] = json!("srv");
            }
        }
    });
    rejects_notice(&text, "only hq's pane is read for an overlap");
    let text = edit(&|scene| {
        let turns = scene["personas"]["hq"]["turns"].as_array_mut().unwrap();
        turns[2]["hold"] = json!("worker_hold");
    });
    rejects_notice(&text, "holds two turns");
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
            "exactly one of input, await, transfer, command; found more than one",
        ),
        (
            "second operation on a step",
            |s| s["steps"][0]["input"] = json!({"kind": "key", "value": "enter"}),
            "exactly one of input, await, transfer, command; found more than one",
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
    let (file, text) = ok(46, "lonely", json!([45]));
    assert_rejects(&file, &text, "scene 45 is required but not in the pack");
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
        [0, 1, 2, 3, 4, 5, 6, 7, 8]
    );
    assert_eq!(ids(&catalog.plan(Selection::Scene(0)).unwrap()), [0]);
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(3)).unwrap()),
        [0, 1, 2, 3]
    );
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(4)).unwrap()),
        [0, 1, 2, 3, 4]
    );
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(5)).unwrap()),
        [0, 1, 2, 3, 4, 5]
    );
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(6)).unwrap()),
        [0, 1, 2, 3, 4, 5, 6]
    );
    assert_eq!(ids(&catalog.plan(Selection::Scene(7)).unwrap()), [0, 7]);
    assert_eq!(ids(&catalog.plan(Selection::Scene(8)).unwrap()), [0, 1, 8]);
    assert_eq!(
        catalog.plan(Selection::Scene(15)).unwrap_err(),
        UnknownScene(15)
    );
}

#[test]
fn a_diamond_of_prerequisites_runs_the_shared_scene_once() {
    let steps = json!([visible("hq", "x")]);
    let a = scene(40, "left", json!([2]), steps.clone(), json!({}));
    let b = scene(41, "right", json!([2, 3]), steps.clone(), json!({}));
    let c = scene(42, "join", json!([40, 41]), steps, json!({}));
    let mut files = embedded();
    files.extend([source(&a.0, &a.1), source(&b.0, &b.1), source(&c.0, &c.1)]);
    let catalog = Catalog::from_sources(&files).unwrap();
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(42)).unwrap()),
        [0, 1, 2, 3, 40, 41, 42]
    );
    assert_eq!(
        ids(&catalog.plan(Selection::Scene(40)).unwrap()),
        [0, 1, 2, 40]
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
    assert_eq!(EMBEDDED_SCENES.len(), 9);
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
        "exactly one of input, await, transfer, command; found none",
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
        pack.render_page(15).unwrap_err(),
        PackUseError::Unknown(UnknownScene(15))
    );
}

// ---------------------------------------------------------------------------
// Version 2: the room pack (ADR-26-7-01, Amendment 2). A separate embedded catalogue
// with its own schema; version 1 above is untouched and pinned by its own tests.
// ---------------------------------------------------------------------------

const ROOM_SCENES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/try-it/room/scenes");

fn room_embedded() -> Vec<SceneSource<'static>> {
    EMBEDDED_ROOM_SCENES.to_vec()
}

fn room_ids(plan: &RoomPlan<'_>) -> Vec<u8> {
    plan.scenes().iter().map(|scene| scene.id).collect()
}

fn room_example_with(edit: impl FnOnce(&mut Value)) -> String {
    let mut scene: Value = serde_json::from_str(ROOM_SCENE_EXAMPLE_V2).unwrap();
    edit(&mut scene);
    scene.to_string()
}

/// A room scene file `id` named `slug`, as `(file name, text)`.
fn room_file(
    id: u8,
    slug: &str,
    requires: Value,
    steps: Value,
    personas: Value,
) -> (String, String) {
    let json = json!({
        "version": 2, "id": id, "scene": slug, "requires": requires,
        "playbook": {"type": "Do it.", "expect": "See it.", "proves": "It works."},
        "steps": steps, "personas": personas,
    });
    (format!("{id:02}-{slug}.json"), json.to_string())
}

fn room_rejection(files: &[SceneSource<'_>]) -> String {
    RoomCatalog::from_sources(files)
        .expect_err("the pack must be rejected")
        .to_string()
}

/// Reject one scene file added to the embedded room pack; return the whole message.
fn room_rejection_of(file: &str, text: &str) -> String {
    let mut files = room_embedded();
    files.push(source(file, text));
    room_rejection(&files)
}

fn room_load_alone(file: &str, text: &str) -> Result<RoomCatalog, String> {
    RoomCatalog::from_sources(&[source(file, text)]).map_err(|e| e.to_string())
}

fn room_schema_errors(instance: &Value) -> Vec<String> {
    let schema: Value = serde_json::from_str(ROOM_SCENE_SCHEMA_V2).unwrap();
    schema_errors(&schema, &schema, instance, "$")
}

#[test]
fn room_pack_is_scenes_9_and_15_and_15_needs_9() {
    let catalog = RoomCatalog::embedded().expect("shipped room scenes validate");
    assert_eq!(catalog.scenes().map(|s| s.id).collect::<Vec<_>>(), [9, 15]);
    assert!(catalog.scenes().all(|s| s.version == ROOM_SCENE_VERSION));
    assert_eq!(catalog.get(9).unwrap().requires, Vec::<u8>::new());
    assert_eq!(catalog.get(15).unwrap().requires, [9]);
    assert_eq!(catalog.get(9).unwrap().scene, "create-room");
    assert_eq!(catalog.get(15).unwrap().scene, "late-join");
}

#[test]
fn room_embedded_list_matches_the_scenes_folder() {
    let mut on_disk = BTreeSet::new();
    for entry in std::fs::read_dir(ROOM_SCENES_DIR).unwrap() {
        on_disk.insert(entry.unwrap().file_name().into_string().unwrap());
    }
    let listed: BTreeSet<String> = EMBEDDED_ROOM_SCENES
        .iter()
        .map(|s| s.file.to_owned())
        .collect();
    assert_eq!(
        listed, on_disk,
        "a room scene file must be listed in EMBEDDED_ROOM_SCENES"
    );
}

#[test]
fn planning_scene_15_runs_scene_9_first_and_planning_all_runs_both_once() {
    let catalog = RoomCatalog::embedded().unwrap();
    let fifteen = catalog.plan(Some(15)).unwrap();
    assert_eq!(room_ids(&fifteen), [9, 15]);
    assert_eq!(fifteen.selected(), Some(15));
    let nine = catalog.plan(Some(9)).unwrap();
    assert_eq!(room_ids(&nine), [9]);
    let all = catalog.plan(None).unwrap();
    assert_eq!(room_ids(&all), [9, 15]);
    assert_eq!(all.selected(), None);
    assert_eq!(catalog.plan(Some(10)).unwrap_err(), UnknownScene(10));
}

#[test]
fn a_diamond_of_room_prerequisites_runs_the_shared_scene_once() {
    let step =
        json!([{"side": "dev", "await": {"kind": "visible", "text": "Hi", "timeout_ms": 1000}}]);
    let files: Vec<(String, String)> = [
        (1, json!([])),
        (2, json!([1])),
        (3, json!([1])),
        (4, json!([2, 3])),
    ]
    .into_iter()
    .map(|(id, requires)| room_file(id, &format!("s{id}"), requires, step.clone(), json!({})))
    .collect();
    let sources: Vec<SceneSource<'_>> = files.iter().map(|(f, t)| source(f, t)).collect();
    let catalog = RoomCatalog::from_sources(&sources).unwrap();
    assert_eq!(room_ids(&catalog.plan(Some(4)).unwrap()), [1, 2, 3, 4]);
    assert_eq!(room_ids(&catalog.plan(Some(3)).unwrap()), [1, 3]);
}

#[test]
fn the_room_example_validates_alone_and_is_not_a_shipped_scene() {
    let catalog = room_load_alone("09-turn-rooms-on.json", ROOM_SCENE_EXAMPLE_V2)
        .expect("the documented room example validates");
    assert_eq!(catalog.scenes().count(), 1);
    let shipped = RoomCatalog::embedded().unwrap();
    assert!(shipped.scenes().all(|s| s.scene != "turn-rooms-on"));
}

#[test]
fn every_variant_of_the_room_example_is_rejected() {
    type Edit = fn(&mut Value);
    // Example steps: 0 key, 1 visible, 2 key, 3 rooms_switch_decision `switch_dev`,
    // 4 decide, 5 key, 6 visible.
    let cases: [(&str, Edit, &str); 22] = [
        (
            "unknown field",
            |s| s["extra"] = json!(1),
            "unknown field `extra`",
        ),
        (
            "a version 1 file",
            |s| s["version"] = json!(1),
            "unsupported scene version 1; the room pack reads version 2",
        ),
        (
            "version as text",
            |s| s["version"] = json!("2"),
            "`version` must be the number 2",
        ),
        (
            "an actor of version 1",
            |s| s["steps"][0]["side"] = json!("hq"),
            "unknown variant `hq`",
        ),
        (
            "an actor the pack does not have",
            |s| s["steps"][0]["side"] = json!("ops"),
            "unknown variant `ops`",
        ),
        (
            "a persona for an unknown actor",
            |s| s["personas"]["hq"] = json!({"turns": []}),
            "unknown field `hq`",
        ),
        (
            "a guest link operation",
            |s| s["steps"][3]["await"]["kind"] = json!("view_link"),
            "unknown variant `view_link`",
        ),
        (
            "third operation on a step",
            |s| {
                s["steps"][0]["await"] =
                    json!({"kind": "visible", "text": "x", "timeout_ms": 1000});
            },
            "found more than one",
        ),
        (
            "a letter key that could answer a decision",
            |s| s["steps"][0]["input"]["value"] = json!("y"),
            "`y` is not an allowed key",
        ),
        (
            "a missing binding",
            |s| s["steps"][4]["input"]["ref"] = json!("nope"),
            "`nope` is not bound by an earlier step of this scene",
        ),
        (
            "a decision that does not fit its type",
            |s| s["steps"][4]["input"]["choice"] = json!("accept"),
            "`accept` does not answer a rooms_switch_decision",
        ),
        (
            "a decision of another actor",
            |s| s["steps"][4]["side"] = json!("test"),
            "is a decision of dev; test cannot decide it",
        ),
        (
            "a forward reference",
            |s| {
                let decide = s["steps"][4].take();
                s["steps"][4] = s["steps"][3].take();
                s["steps"][3] = decide;
            },
            "not bound by an earlier step of this scene",
        ),
        (
            "a decision used twice",
            |s| {
                let again = s["steps"][4].clone();
                s["steps"].as_array_mut().unwrap().push(again);
            },
            "was already used",
        ),
        (
            "an input on the relay",
            |s| s["steps"][0]["side"] = json!("relay"),
            "the relay takes no input",
        ),
        (
            "a binding owned by the relay",
            |s| s["steps"][3]["side"] = json!("relay"),
            "side `relay` has none",
        ),
        (
            "template syntax",
            |s| s["steps"][1]["await"]["text"] = json!("{{room}}"),
            "template syntax `{{`",
        ),
        (
            "a wait of zero",
            |s| s["steps"][1]["await"]["timeout_ms"] = json!(0),
            "0 ms is outside 1..=30000",
        ),
        (
            "a requirement that is not earlier",
            |s| s["requires"] = json!([9]),
            "requires scene 9, which is not an earlier scene",
        ),
        (
            "null persona",
            |s| s["personas"]["dev"] = Value::Null,
            "found null",
        ),
        (
            "an empty persona",
            |s| s["personas"]["design"] = json!({"turns": []}),
            "a persona needs at least one turn",
        ),
        (
            "no steps",
            |s| s["steps"] = json!([]),
            "a scene needs at least one step",
        ),
    ];
    for (name, edit, needle) in cases {
        let text = room_example_with(edit);
        let error = room_load_alone("09-turn-rooms-on.json", &text)
            .expect_err(&format!("{name} must be rejected"));
        assert!(
            error.contains(needle),
            "{name}: expected `{needle}` in {error}"
        );
    }
}

#[test]
fn cyclic_and_missing_room_requirements_are_rejected() {
    let step =
        json!([{"side": "dev", "await": {"kind": "visible", "text": "Hi", "timeout_ms": 1000}}]);
    let (f9, t9) = room_file(9, "first", json!([15]), step.clone(), json!({}));
    let (f15, t15) = room_file(15, "second", json!([9]), step.clone(), json!({}));
    let message = room_rejection(&[source(&f9, &t9), source(&f15, &t15)]);
    assert!(
        message.contains("scene 9 requires scene 15, which is not an earlier scene"),
        "{message}"
    );

    let (f15, t15) = room_file(15, "second", json!([9]), step.clone(), json!({}));
    let message = room_rejection(&[source(&f15, &t15)]);
    assert!(
        message.contains("requires[0]: scene 9 is required but not in the pack"),
        "{message}"
    );

    let (f15, t15) = room_file(15, "second", json!([15]), step, json!({}));
    let message = room_rejection(&[source(&f15, &t15)]);
    assert!(
        message.contains("scene 15 requires scene 15, which is not an earlier scene"),
        "{message}"
    );
}

#[test]
fn a_pack_holds_one_version() {
    let v1 = &EMBEDDED_SCENES[0];
    let message = room_rejection_of(v1.file, v1.json);
    assert!(
        message.contains("unsupported scene version 1; the room pack reads version 2"),
        "{message}"
    );
    let room = &EMBEDDED_ROOM_SCENES[0];
    let message = Catalog::from_sources(&[source(room.file, room.json)])
        .expect_err("a version 2 file does not enter the version 1 pack")
        .to_string();
    assert!(
        message.contains("unsupported scene version 2; this binary reads version 1"),
        "{message}"
    );
}

#[test]
fn room_pack_level_duplicates_and_file_names_are_rejected() {
    let step =
        json!([{"side": "dev", "await": {"kind": "visible", "text": "Hi", "timeout_ms": 1000}}]);
    let (_, same_number) = room_file(9, "other", json!([]), step.clone(), json!({}));
    assert_rejects_room(
        "09-other.json",
        &same_number,
        "scene number 9 is also used by 09-create-room.json",
    );
    let (_, same_slug) = room_file(10, "create-room", json!([]), step.clone(), json!({}));
    assert_rejects_room(
        "10-create-room.json",
        &same_slug,
        "slug `create-room` is also used by 09-create-room.json",
    );
    let (_, text) = room_file(11, "named", json!([]), step, json!({}));
    assert_rejects_room(
        "12-named.json",
        &text,
        "file name must be `11-named.json` to match its `id` and `scene`",
    );
}

fn assert_rejects_room(file: &str, text: &str, needle: &str) {
    let message = room_rejection_of(file, text);
    assert!(
        message.contains(needle),
        "expected `{needle}` in:\n{message}"
    );
}

/// A scene that uses every operation, binding type and persona shape of the room pack
/// once, valid on its own.
fn rich_room_scene() -> Value {
    let timeout = 1000;
    json!({
        "version": 2, "id": 9, "scene": "rich", "requires": [],
        "playbook": {"type": "Do it.", "expect": "See it.", "proves": "It works."},
        "steps": [
            {"side": "dev", "await": {"kind": "pair_link", "as": "link", "timeout_ms": timeout}},
            {"side": "dev", "transfer": {"ref": "link", "to": "design"}},
            {"side": "test", "await": {"kind": "pair_decision", "as": "vote", "timeout_ms": timeout}},
            {"side": "test", "input": {"kind": "decide", "ref": "vote", "choice": "confirm"}},
            {"side": "docs", "await": {"kind": "permission_decision", "as": "perm", "timeout_ms": timeout}},
            {"side": "docs", "input": {"kind": "decide", "ref": "perm", "choice": "allow_once"}},
            {"side": "dev", "await": {"kind": "room_invite_decision", "as": "invite", "timeout_ms": timeout}},
            {"side": "dev", "input": {"kind": "decide", "ref": "invite", "choice": "decline"}},
            {"side": "design", "await": {"kind": "rooms_switch_decision", "as": "switch", "timeout_ms": timeout}},
            {"side": "design", "input": {"kind": "decide", "ref": "switch", "choice": "keep_off"}},
            {"side": "test", "await": {"kind": "fact", "as": "fact", "timeout_ms": timeout}},
            {"side": "docs", "input": {"kind": "text", "value": {"ref": "fact"}}},
            {"side": "dev", "await": {"kind": "ask", "as": "question", "timeout_ms": timeout}},
            {"side": "dev", "await": {"kind": "answered", "ref": "question", "timeout_ms": timeout}},
            {"side": "dev", "input": {"kind": "key", "value": "room_new"}},
            {"side": "relay", "await": {"kind": "visible", "text": "relay up", "timeout_ms": timeout}}
        ],
        "personas": {
            "dev": {"turns": [{
                "expect": "go",
                "content": [{"type": "text", "text": "Asking."}],
                "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}
            }]},
            "design": {"turns": [{
                "expect": {"ref": "fact"},
                "content": [{"type": "tool_use", "name": "Read", "input": {"file_path": "a"}}],
                "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
            }]}
        }
    })
}

#[test]
fn a_room_scene_may_use_every_operation_and_a_fact_in_a_model_turn() {
    let rich = rich_room_scene();
    room_load_alone("09-rich.json", &rich.to_string()).expect("the rich room scene validates");
    assert_eq!(room_schema_errors(&rich), Vec::<String>::new());

    // A model turn matches a public fact only.
    let mut opaque = rich.clone();
    opaque["personas"]["design"]["turns"][0]["expect"] = json!({"ref": "invite"});
    let error = room_load_alone("09-rich.json", &opaque.to_string()).unwrap_err();
    assert!(
        error.contains("`invite` is an opaque room_invite_decision"),
        "{error}"
    );

    // A link is handed over by the actor that was issued it, to another actor.
    let mut wrong_owner = rich.clone();
    wrong_owner["steps"][1]["side"] = json!("test");
    let error = room_load_alone("09-rich.json", &wrong_owner.to_string()).unwrap_err();
    assert!(
        error.contains("is a link issued by dev; test cannot hand it over"),
        "{error}"
    );
    let mut to_self = rich.clone();
    to_self["steps"][1]["transfer"]["to"] = json!("dev");
    let error = room_load_alone("09-rich.json", &to_self.to_string()).unwrap_err();
    assert!(error.contains("not back to its own"), "{error}");

    // An answered receipt belongs to the actor that asked.
    let mut other_asker = rich;
    other_asker["steps"][13]["side"] = json!("test");
    let error = room_load_alone("09-rich.json", &other_asker.to_string()).unwrap_err();
    assert!(error.contains("is an ask of dev, not of test"), "{error}");
}

#[test]
fn each_decision_type_accepts_only_its_own_choices() {
    let table: [(&str, [&str; 2]); 4] = [
        ("pair_decision", ["confirm", "deny"]),
        ("permission_decision", ["allow_once", "deny"]),
        ("room_invite_decision", ["accept", "decline"]),
        ("rooms_switch_decision", ["turn_on", "keep_off"]),
    ];
    let every = [
        "confirm",
        "deny",
        "allow_once",
        "accept",
        "decline",
        "turn_on",
        "keep_off",
    ];
    for (kind, fits) in table {
        for choice in every {
            let steps = json!([
                {"side": "dev", "await": {"kind": kind, "as": "d", "timeout_ms": 1000}},
                {"side": "dev", "input": {"kind": "decide", "ref": "d", "choice": choice}}
            ]);
            let (file, text) = room_file(9, "typed", json!([]), steps, json!({}));
            let outcome = room_load_alone(&file, &text);
            if fits.contains(&choice) {
                assert!(outcome.is_ok(), "{kind} must accept {choice}: {outcome:?}");
            } else {
                let error = outcome.expect_err(&format!("{kind} must refuse {choice}"));
                assert!(
                    error.contains(&format!("`{choice}` does not answer a {kind}")),
                    "{error}"
                );
            }
        }
    }
}

#[test]
fn room_keys_are_a_closed_set_with_no_letter_that_answers_a_decision() {
    for letter in ["y", "n", "t", "a", "d", "Y"] {
        let text = room_example_with(|s| s["steps"][0]["input"]["value"] = json!(letter));
        assert!(
            room_load_alone("09-turn-rooms-on.json", &text).is_err(),
            "key `{letter}` must not be allowed"
        );
    }
    for (name, label) in ROOM_KEYS {
        let text = room_example_with(|s| s["steps"][0]["input"]["value"] = json!(name));
        room_load_alone("09-turn-rooms-on.json", &text)
            .unwrap_or_else(|e| panic!("key `{name}` ({label}) must be allowed: {e}"));
    }
    let names: BTreeSet<&str> = ROOM_KEYS.iter().map(|(name, _)| *name).collect();
    assert_eq!(names.len(), ROOM_KEYS.len(), "key names are unique");
}

#[test]
fn the_room_schema_agrees_with_the_validator() {
    let schema: Value = serde_json::from_str(ROOM_SCENE_SCHEMA_V2).expect("schema is JSON");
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

    assert_eq!(strings(&defs["side"]["enum"]), owned(&ROOM_SIDES));
    assert_eq!(strings(&defs["actor"]["enum"]), owned(&ROOM_ACTORS));
    let key_names: Vec<&str> = ROOM_KEYS.iter().map(|(name, _)| *name).collect();
    assert_eq!(strings(&defs["key"]["enum"]), owned(&key_names));
    assert_eq!(defs["timeout_ms"]["maximum"], json!(MAX_TIMEOUT_MS));
    assert_eq!(schema["properties"]["id"]["maximum"], json!(MAX_SCENE_ID));
    assert_eq!(
        schema["properties"]["version"]["const"],
        json!(ROOM_SCENE_VERSION)
    );
    let personas: BTreeSet<String> = schema["properties"]["personas"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(personas, owned(&ROOM_ACTORS));

    let mut await_kinds = BTreeSet::new();
    for variant in defs["await"]["oneOf"].as_array().unwrap() {
        let kind = &variant["properties"]["kind"];
        match kind.get("const") {
            Some(one) => drop(await_kinds.insert(one.as_str().unwrap().to_owned())),
            None => await_kinds.extend(strings(&kind["enum"])),
        }
    }
    assert_eq!(await_kinds, owned(&ROOM_AWAIT_KINDS));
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
    assert_eq!(input_kinds, owned(&ROOM_INPUT_KINDS));
    let choices = defs["input"]["oneOf"][2]["properties"]["choice"]["enum"].clone();
    assert_eq!(
        strings(&choices),
        owned(&[
            "confirm",
            "deny",
            "allow_once",
            "accept",
            "decline",
            "turn_on",
            "keep_off"
        ])
    );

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

#[test]
fn every_shipped_room_scene_and_the_example_satisfy_the_published_schema() {
    let example: Value = serde_json::from_str(ROOM_SCENE_EXAMPLE_V2).unwrap();
    assert_eq!(room_schema_errors(&example), Vec::<String>::new());
    assert_eq!(EMBEDDED_ROOM_SCENES.len(), 2);
    for scene in EMBEDDED_ROOM_SCENES {
        let value: Value = serde_json::from_str(scene.json).unwrap();
        assert_eq!(
            room_schema_errors(&value),
            Vec::<String>::new(),
            "{}",
            scene.file
        );
    }
    // The version 1 schema refuses a room scene, and the room schema refuses version 1.
    let v1_schema: Value = serde_json::from_str(SCENE_SCHEMA_V1).unwrap();
    assert!(!schema_errors(&v1_schema, &v1_schema, &example, "$").is_empty());
    let v1: Value = serde_json::from_str(EMBEDDED_SCENES[0].json).unwrap();
    assert!(!room_schema_errors(&v1).is_empty());
}

#[test]
fn what_the_room_schema_refuses_structurally_the_loader_refuses_too() {
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit); 9] = [
        ("unknown field", |s| s["extra"] = json!(1)),
        ("version 1", |s| s["version"] = json!(1)),
        ("version as text", |s| s["version"] = json!("2")),
        ("actor of version 1", |s| {
            s["steps"][0]["side"] = json!("hq")
        }),
        ("guest link", |s| {
            s["steps"][3]["await"]["kind"] = json!("view_link");
        }),
        ("letter key", |s| {
            s["steps"][0]["input"]["value"] = json!("y")
        }),
        ("persona of version 1", |s| {
            s["personas"]["srv"] = json!({"turns": []});
        }),
        ("decision choice of no type", |s| {
            s["steps"][4]["input"]["choice"] = json!("approve");
        }),
        ("no operation", |s| {
            s["steps"][0] = json!({"side": "dev"});
        }),
    ];
    for (name, edit) in cases {
        let mut scene: Value = serde_json::from_str(ROOM_SCENE_EXAMPLE_V2).unwrap();
        edit(&mut scene);
        assert!(
            !room_schema_errors(&scene).is_empty(),
            "the schema must refuse: {name}"
        );
        assert!(
            room_load_alone("09-turn-rooms-on.json", &scene.to_string()).is_err(),
            "the loader must refuse: {name}"
        );
    }
}

/// The page of every scene in the plan, split at its `Scene N` heading.
fn scene_chunks(page: &str) -> Vec<&str> {
    page.split("\nScene ").skip(1).collect()
}

/// `(number, text)` of each step line of one scene chunk, in order.
fn step_lines(chunk: &str) -> Vec<(usize, &str)> {
    chunk
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("  ")?;
            let (number, text) = rest.split_once(". ")?;
            Some((number.parse().ok()?, text))
        })
        .collect()
}

#[test]
fn room_playbook_pages_are_complete_and_have_no_unresolved_binding() {
    let catalog = RoomCatalog::embedded().unwrap();
    let mut bindings = BTreeSet::new();
    for file in EMBEDDED_ROOM_SCENES {
        let value: Value = serde_json::from_str(file.json).unwrap();
        for step in value["steps"].as_array().unwrap() {
            if let Some(name) = step["await"]["as"].as_str() {
                bindings.insert(name.to_owned());
            }
        }
    }
    assert!(!bindings.is_empty());

    for selection in [Some(9), Some(15), None] {
        let page = catalog.render_playbook(selection).unwrap();
        let plan = catalog.plan(selection).unwrap();
        let chunks = scene_chunks(&page);
        assert_eq!(chunks.len(), plan.scenes().len(), "{page}");
        for (chunk, scene) in chunks.iter().zip(plan.scenes()) {
            assert!(
                chunk.starts_with(&format!("{} · {}\n", scene.id, scene.scene)),
                "{chunk}"
            );
            for text in [
                &scene.playbook.instruction,
                &scene.playbook.expect,
                &scene.playbook.proves,
            ] {
                assert!(chunk.contains(text.as_str()), "{chunk}");
            }
            // Every step, numbered from 1 with no gap, and every reference points back at
            // the step that produced it.
            let lines = step_lines(chunk);
            let numbers: Vec<usize> = lines.iter().map(|(n, _)| *n).collect();
            assert_eq!(
                numbers,
                (1..=scene.steps.len()).collect::<Vec<_>>(),
                "{chunk}"
            );
            for (number, text) in &lines {
                for (at, _) in text.match_indices("step ") {
                    let digits: String = text[at + 5..]
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect();
                    let target: usize = digits.parse().expect("a reference names a step number");
                    assert!(target < *number, "step {number} points forward: {text}");
                    assert!(
                        lines[target - 1].1.starts_with(&format!(
                            "{} waits ",
                            scene.steps[target - 1].side.as_str()
                        )),
                        "step {number} must point at a wait: {text}"
                    );
                }
            }
        }
        for name in &bindings {
            assert!(
                !page.contains(name.as_str()),
                "binding `{name}` leaks:\n{page}"
            );
        }
        assert!(!page.contains("an earlier step"), "{page}");
        assert!(!page.contains(['{', '}']), "{page}");
    }
}

#[test]
fn the_playbook_points_each_decision_at_the_step_that_shows_it() {
    let catalog = RoomCatalog::embedded().unwrap();
    let page = catalog.render_playbook(Some(15)).unwrap();
    let mut answered = 0;
    for chunk in scene_chunks(&page) {
        let lines = step_lines(chunk);
        for (_, text) in &lines {
            let Some((_, rest)) = text.split_once(" answers the decision of step ") else {
                continue;
            };
            answered += 1;
            let (digits, choice) = rest.split_once(": ").unwrap();
            let shown = lines[digits.parse::<usize>().unwrap() - 1].1;
            let expected = match choice {
                "turn rooms on." => "for the \"Turn rooms on\" decision",
                "accept." => "for the room invite to appear as a decision",
                other => panic!("unexpected choice `{other}`"),
            };
            assert!(shown.contains(expected), "{text} -> {shown}");
        }
    }
    // Scene 9: dev, test and docs turn rooms on; test and docs accept. Scene 15: design does both.
    assert_eq!(answered, 5 + 2, "{page}");
}

#[test]
fn the_playbook_says_what_each_key_is_in_the_words_of_the_screen() {
    let page = RoomCatalog::embedded()
        .unwrap()
        .render_playbook(Some(9))
        .unwrap();
    for line in [
        "dev presses ^X o.",
        "dev presses [n] New room.",
        "dev presses [t] Turn on.",
        "dev presses Tab.",
        "test presses ^X j.",
        "dev types \"auth-flow\".",
        "dev waits until \"You are not in a room.\" is on screen (at most 10 s).",
        "test waits until \"Asks you: auth-flow\" is on screen (at most 15 s).",
    ] {
        assert!(
            page.contains(&format!(". {line}\n")),
            "missing `{line}` in:\n{page}"
        );
    }
}

fn shipped_room_scene(id: u8) -> Value {
    let file = EMBEDDED_ROOM_SCENES
        .iter()
        .find(|s| s.file.starts_with(&format!("{id:02}-")))
        .unwrap();
    serde_json::from_str(file.json).unwrap()
}

/// Index of the first step of `side` that decides with `choice`.
fn decide_at(scene: &Value, side: &str, choice: &str) -> Option<usize> {
    scene["steps"].as_array().unwrap().iter().position(|step| {
        step["side"] == side
            && step["input"]["kind"] == "decide"
            && step["input"]["choice"] == choice
    })
}

/// Index of the first step of `side` that presses `key`.
fn press_at(scene: &Value, side: &str, key: &str) -> Option<usize> {
    scene["steps"].as_array().unwrap().iter().position(|step| {
        step["side"] == side && step["input"]["kind"] == "key" && step["input"]["value"] == key
    })
}

/// Index of the first step of `side` that waits for `text`.
fn sees_at(scene: &Value, side: &str, text: &str) -> Option<usize> {
    scene["steps"].as_array().unwrap().iter().position(|step| {
        step["side"] == side && step["await"]["kind"] == "visible" && step["await"]["text"] == text
    })
}

#[test]
fn scene_9_turns_rooms_on_in_every_writer_before_anyone_is_invited() {
    let scene = shipped_room_scene(9);
    let create = press_at(&scene, "dev", "room_new").expect("dev opens the new room form");
    for side in ["dev", "test", "docs"] {
        let off = sees_at(&scene, side, "Rooms are off.")
            .unwrap_or_else(|| panic!("{side} must be seen with rooms off"));
        let on = decide_at(&scene, side, "turn_on")
            .unwrap_or_else(|| panic!("{side} must turn rooms on"));
        assert!(
            off < on && on < create,
            "{side}: off {off}, on {on}, create {create}"
        );
    }
    for (side, agent) in [("test", "mina-agent"), ("docs", "joon-agent")] {
        let arrived = sees_at(&scene, side, "Asks you: auth-flow").unwrap();
        let card = sees_at(
            &scene,
            side,
            &format!("invited your agent \"{agent}\" to a room."),
        )
        .unwrap();
        let limit = press_at(&scene, side, "invite_limit").unwrap();
        let accepted = decide_at(&scene, side, "accept").unwrap();
        let joined = sees_at(&scene, side, "Joined auth-flow.").unwrap();
        assert!(
            create < arrived && arrived < card && card < limit && limit < accepted,
            "{side}: the card is read and its limit set before it is accepted"
        );
        assert!(accepted < joined, "{side}");
    }
    // The creator never answers an invite, and nobody answers one for another operator.
    assert_eq!(decide_at(&scene, "dev", "accept"), None);
    assert_eq!(decide_at(&scene, "dev", "decline"), None);
}

#[test]
fn scene_15_turns_rooms_on_for_design_then_invites_and_catches_it_up() {
    let scene = shipped_room_scene(15);
    let off = sees_at(&scene, "design", "Rooms are off.").unwrap();
    let on = decide_at(&scene, "design", "turn_on").unwrap();
    let invite = press_at(&scene, "dev", "member_invite").unwrap();
    let arrived = sees_at(&scene, "design", "Asks you: auth-flow").unwrap();
    let accepted = decide_at(&scene, "design", "accept").unwrap();
    let card = sees_at(&scene, "design", "earlier entries, oldest first.").unwrap();
    assert!(off < on && on < arrived && invite < arrived && arrived < accepted);
    assert!(accepted < card, "the catch-up card is read after joining");
    // The card and the record show who said the line before Pearl joined.
    let counted = sees_at(&scene, "design", "(Kira, creator): 1 entry").unwrap();
    let line = sees_at(&scene, "design", "(Kira, creator) -> room").unwrap();
    assert!(card < counted && counted < line);
    // Kira's line is said before design is invited.
    assert!(press_at(&scene, "dev", "room_say").unwrap() < invite);
    // No summary exists in a room that did no work, so nothing is shared with design's agent.
    assert_eq!(press_at(&scene, "design", "share_summary"), None);
    assert!(sees_at(&scene, "dev", "4 members | you created it").is_some());
    assert!(sees_at(&scene, "dev", "3 members | you created it").is_some());
}

#[test]
fn a_room_scene_may_be_as_long_as_a_whole_journey_but_not_longer() {
    let steps = |count: usize| {
        Value::Array(
            (0..count)
                .map(|_| {
                    json!({"side": "dev", "await": {"kind": "visible", "text": "x", "timeout_ms": 1000}})
                })
                .collect(),
        )
    };
    let (file, text) = room_file(9, "long", json!([]), steps(128), json!({}));
    room_load_alone(&file, &text).expect("128 steps are a room scene");
    let (file, text) = room_file(9, "long", json!([]), steps(129), json!({}));
    let error = room_load_alone(&file, &text).expect_err("129 steps are too many");
    assert!(error.contains("129 steps; at most 128"), "{error}");
    // A control-centre scene keeps its own bound.
    let (file, text) = scene(
        9,
        "long",
        json!([]),
        json!(vec![visible("hq", "x"); 65]),
        json!({}),
    );
    assert_rejects(&file, &text, "65 steps; at most 64");
}

#[test]
fn a_room_page_words_a_fact_reference_by_its_step() {
    let steps = json!([
        {"side": "test", "await": {"kind": "fact", "as": "report", "timeout_ms": 5000}},
        {"side": "docs", "input": {"kind": "text", "value": {"ref": "report"}}}
    ]);
    let personas = json!({
        "dev": {"turns": [{
            "expect": "go",
            "content": [{"type": "text", "text": "Starting."}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}
        }]},
        "design": {"turns": [{
            "expect": {"ref": "report"},
            "content": [{"type": "tool_use", "name": "Read", "input": {"file_path": "r.txt"}}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
        }]}
    });
    let (file, text) = room_file(9, "fact-demo", json!([]), steps, personas);
    let catalog = room_load_alone(&file, &text).unwrap();
    let page = catalog.render_playbook(Some(9)).unwrap();
    assert!(page.starts_with("Room pack playbook for scene 9"), "{page}");
    assert!(page.contains("Needs first: nothing;"), "{page}");
    assert!(
        page.contains("  1. test waits for a tool result (at most 5 s).\n"),
        "{page}"
    );
    assert!(
        page.contains("  2. docs types the tool result of step 1.\n"),
        "{page}"
    );
    assert!(
        page.contains("  dev\n    1. When the request has \"go\":\n         says: Starting.\n"),
        "{page}"
    );
    assert!(
        page.contains(
            "  design\n    1. When the request has the tool result of step 1:\n         calls Read {\"file_path\":\"r.txt\"}\n"
        ),
        "{page}"
    );
    assert!(
        !page.contains("report"),
        "the binding name never shows: {page}"
    );
}

#[test]
fn a_scene_needing_another_names_it_on_its_page() {
    let catalog = RoomCatalog::embedded().unwrap();
    let page = catalog.render_playbook(Some(15)).unwrap();
    assert!(page.contains("Needs first: scene 9."), "{page}");
    assert!(page.contains("Needs first: nothing;"), "{page}");
    let nine = page.find("Scene 9 · create-room").unwrap();
    let fifteen = page.find("Scene 15 · late-join").unwrap();
    assert!(nine < fifteen);
    let alone = catalog.render_playbook(Some(9)).unwrap();
    assert!(!alone.contains("Scene 15"), "{alone}");
    assert_eq!(
        catalog.render_playbook(Some(10)).unwrap_err(),
        UnknownScene(10)
    );
}

#[test]
fn try_room_prints_the_page_and_refuses_what_is_not_the_room_pack() {
    let catalog = RoomCatalog::embedded().unwrap();
    assert_eq!(
        try_room(true, Some(15)).unwrap(),
        catalog.render_playbook(Some(15)).unwrap()
    );
    assert_eq!(
        try_room(true, None).unwrap(),
        catalog.render_playbook(None).unwrap()
    );
    let error = try_room(false, None).unwrap_err();
    assert_eq!(error, RoomTryError::NeedsRoom);
    assert!(error.to_string().contains("--room"));
    assert!(matches!(
        try_room(true, Some(10)),
        Err(RoomTryError::Pack(
            rustain::adapters::try_pack::PackUseError::Unknown(UnknownScene(10))
        ))
    ));
}

#[test]
fn the_try_command_takes_playbook_only_with_room_and_a_scene_with_or_without_it() {
    let parse = |args: &[&str]| {
        parse_cli_from(args.iter().copied(), "test")
            .ok()
            .and_then(|parsed| parsed.cli.command)
    };
    match parse(&["rustain", "try", "--room", "--scene", "15", "--playbook"]) {
        Some(Command::Try {
            room,
            scene,
            playbook,
            states,
        }) => assert!(room && scene == Some(15) && playbook && !states),
        other => panic!("unexpected: {other:?}"),
    }
    assert!(matches!(
        parse(&["rustain", "try", "--room"]),
        Some(Command::Try {
            room: true,
            scene: None,
            playbook: false,
            states: false
        })
    ));
    // A scene alone selects a scene of the control-centre pack; whether it exists is the
    // run's to say (`a_scene_that_is_not_in_the_pack_is_refused_before_anything_is_started`).
    assert!(matches!(
        parse(&["rustain", "try", "--scene", "15"]),
        Some(Command::Try {
            room: false,
            scene: Some(15),
            playbook: false,
            states: false
        })
    ));
    assert!(matches!(
        parse(&["rustain", "try", "--room", "--states"]),
        Some(Command::Try {
            room: true,
            scene: None,
            playbook: false,
            states: true
        })
    ));
    for refused in [
        &["rustain", "try", "--states"][..],
        &["rustain", "try", "--room", "--states", "--scene", "9"][..],
        &["rustain", "try", "--room", "--states", "--playbook"][..],
        &["rustain", "try", "--playbook"][..],
        &["rustain", "try", "--mode", "live", "--room"][..],
        &["rustain", "try", "--mode", "fast"][..],
        &["rustain", "try", "--room", "--scene", "300"][..],
        &["rustain", "try", "--room", "--scene", "x"][..],
    ] {
        assert!(
            matches!(
                parse_cli_from(refused.iter().copied(), "test"),
                Err(CliParseFailure::Clap(_))
            ),
            "{refused:?} must be a usage error"
        );
    }
}

#[test]
fn a_scene_that_is_not_in_the_pack_is_refused_before_anything_is_started() {
    let home = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
        .args(["try", "--scene", "15"])
        .env_clear()
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("RUSTAIN_DATA_DIR", home.path().join("data"))
        .env("RUSTAIN_CONFIG_DIR", home.path().join("config"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "nothing was printed on stdout");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "scene 15 is not in the pack. Nothing was started.\n"
    );
    for dir in [home.path(), runtime.path()] {
        assert_eq!(
            std::fs::read_dir(dir).unwrap().count(),
            0,
            "nothing was written under {}",
            dir.display()
        );
    }
}

/// `rustain try --scene 1` with no terminal on any standard stream: refused at once, in a build
/// that can run it, with nothing made (it would otherwise wait for windows nobody can open).
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
#[test]
fn a_run_without_any_terminal_is_refused_at_once_with_a_sentence() {
    let home = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
        .args(["try", "--scene", "1"])
        .env_clear()
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("RUSTAIN_DATA_DIR", home.path().join("data"))
        .env("RUSTAIN_CONFIG_DIR", home.path().join("config"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("a run with no terminal waited instead of refusing");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert_eq!(status.code(), Some(2));
    assert!(stderr.contains("needs a terminal") && stderr.ends_with("Nothing was started.\n"));
    for dir in [home.path(), runtime.path()] {
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    }
}

/// A closed or full output is not a crash: the refusal is still said as far as it can be, and
/// the exit is the refusal's, never a panic (which a release build turns into an abort).
#[test]
fn a_refusal_to_a_full_output_is_still_a_refusal_and_never_a_panic() {
    let full = || {
        std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap()
    };
    let home = tempfile::tempdir().unwrap();
    for (args, code) in [
        (["try", "--scene", "15"], 2),
        (["try", "--mode", "live"], 0),
    ] {
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_RUNTIME_DIR", home.path())
            .env("RUSTAIN_DATA_DIR", home.path().join("data"))
            .env("RUSTAIN_CONFIG_DIR", home.path().join("config"))
            .stdin(std::process::Stdio::null())
            .stdout(full())
            .stderr(full())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(code), "{args:?}: {status:?}");
    }
}

#[test]
fn version_1_page_text_is_unchanged() {
    let page = Catalog::embedded().unwrap().render_page(0).unwrap();
    assert_eq!(
        page,
        "Scene 0 · set-up\n\
         Runs first: nothing; this scene starts from a fresh run.\n\
         \n\
         What to do\n  Start the pack and open both terminals.\n\
         \n\
         What you should see\n  Both writer screens say REPLAY.\n\
         \n\
         What it proves\n  Both instances are running in replay mode.\n\
         \n\
         Recorded model replies\n  None: this scene needs no model reply.\n"
    );
}

// ---------------------------------------------------------------------------
// ADR-26-7-01, Amendment 3: the `command` operation, the consent decision and the
// conversation-tool bindings (RR-267-1, -2, -3). Version 1 only.
// ---------------------------------------------------------------------------

fn command_scene(side: &str, command: Value) -> Result<Catalog, String> {
    let steps = json!([{"side": side, "command": command}]);
    let (file, text) = scene(9, "cmd", json!([]), steps, json!({}));
    load_alone(&file, &text)
}

#[test]
fn a_command_is_run_for_its_own_side_and_names_only_the_other_actor() {
    for (side, command) in [
        ("srv", json!({"kind": "pair"})),
        ("stranger", json!({"kind": "join_relay"})),
        ("hq", json!({"kind": "peer_revoke", "peer": "srv"})),
        ("srv", json!({"kind": "peer_revoke", "peer": "hq"})),
        ("srv", json!({"kind": "peer_ping", "peer": "hq"})),
    ] {
        command_scene(side, command.clone())
            .unwrap_or_else(|e| panic!("{side} {command} must be accepted: {e}"));
    }
    let cases: [(&str, Value, &str); 12] = [
        (
            "hq",
            json!({"kind": "pair"}),
            "`pair` is run on srv; side `hq`",
        ),
        (
            "srv",
            json!({"kind": "join_relay"}),
            "`join_relay` is run by the stranger; side `srv`",
        ),
        (
            "stranger",
            json!({"kind": "peer_revoke", "peer": "srv"}),
            "`peer_revoke` is state of hq or srv; side `stranger` has none",
        ),
        (
            "relay",
            json!({"kind": "peer_ping", "peer": "hq"}),
            "side `relay` has none",
        ),
        (
            "hq",
            json!({"kind": "peer_revoke", "peer": "hq"}),
            "`peer_revoke` names the other actor, not hq",
        ),
        (
            "srv",
            json!({"kind": "peer_ping", "peer": "srv"}),
            "`peer_ping` names the other actor, not srv",
        ),
        (
            "srv",
            json!({"kind": "shell", "line": "rm -rf /"}),
            "unknown variant `shell`",
        ),
        (
            "srv",
            json!({"kind": "pair", "peer": "hq"}),
            "unknown field `peer`",
        ),
        ("srv", json!({"kind": "peer_ping"}), "missing field `peer`"),
        (
            "srv",
            json!({"kind": "peer_ping", "peer": "stranger"}),
            "unknown variant `stranger`",
        ),
        ("srv", Value::Null, "found null"),
        ("srv", json!("pair"), "must be a JSON object"),
    ];
    for (side, command, needle) in cases {
        let error = command_scene(side, command.clone())
            .expect_err(&format!("{side} {command} must be rejected"));
        assert!(error.contains(needle), "{side} {command}: {error}");
    }
}

#[test]
fn a_step_carrying_a_command_and_another_operation_is_rejected() {
    let steps = json!([{
        "side": "srv",
        "command": {"kind": "pair"},
        "input": {"kind": "key", "value": "enter"}
    }]);
    let (file, text) = scene(9, "two", json!([]), steps, json!({}));
    assert_rejects(
        &file,
        &text,
        "exactly one of input, await, transfer, command; found more than one",
    );
}

#[test]
fn the_schema_and_the_loader_agree_about_commands_and_consent() {
    let schema: Value = serde_json::from_str(SCENE_SCHEMA_V1).unwrap();
    let kinds: BTreeSet<String> = schema["$defs"]["command"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|variant| variant["properties"]["kind"]["enum"].as_array().unwrap())
        .map(|kind| kind.as_str().unwrap().to_owned())
        .collect();
    let expected: BTreeSet<String> = COMMAND_KINDS.iter().map(|k| (*k).to_owned()).collect();
    assert_eq!(kinds, expected);

    let valid = scene(
        9,
        "amended",
        json!([]),
        json!([
            {"side": "srv", "command": {"kind": "pair"}},
            {"side": "hq", "command": {"kind": "peer_revoke", "peer": "srv"}},
            {"side": "stranger", "command": {"kind": "join_relay"}},
            {"side": "srv", "await": {"kind": "consent_decision", "as": "consent", "timeout_ms": 1000}},
            {"side": "srv", "input": {"kind": "decide", "ref": "consent", "choice": "always_allow"}}
        ]),
        json!({}),
    );
    let value: Value = serde_json::from_str(&valid.1).unwrap();
    assert_eq!(published_schema_errors(&value), Vec::<String>::new());
    load_alone(&valid.0, &valid.1).expect("the amended vocabulary validates");

    type Edit = fn(&mut Value);
    let refused: [(&str, Edit); 5] = [
        ("an unknown verb", |s| {
            s["steps"][0]["command"]["kind"] = json!("shell");
        }),
        ("an operand on a verb with none", |s| {
            s["steps"][0]["command"]["peer"] = json!("hq");
        }),
        ("a peer that is not an actor", |s| {
            s["steps"][1]["command"]["peer"] = json!("stranger");
        }),
        ("a second operation beside the command", |s| {
            s["steps"][0]["input"] = json!({"kind": "key", "value": "enter"});
        }),
        ("a choice of no decision", |s| {
            s["steps"][4]["input"]["choice"] = json!("approve");
        }),
    ];
    for (name, edit) in refused {
        let mut scene: Value = serde_json::from_str(&valid.1).unwrap();
        edit(&mut scene);
        assert!(
            !published_schema_errors(&scene).is_empty(),
            "the schema must refuse: {name}"
        );
        assert!(
            load_alone(&valid.0, &scene.to_string()).is_err(),
            "the loader must refuse: {name}"
        );
    }
}

#[test]
fn a_consent_decision_answers_always_allow_or_deny_for_its_own_actor() {
    let chain = |side: &str, decider: &str, choice: &str| {
        let steps = json!([
            {"side": side, "await": {"kind": "consent_decision", "as": "consent", "timeout_ms": 1000}},
            {"side": decider, "input": {"kind": "decide", "ref": "consent", "choice": choice}}
        ]);
        let (file, text) = scene(9, "consent", json!([]), steps, json!({}));
        load_alone(&file, &text)
    };
    chain("srv", "srv", "always_allow").expect("always_allow answers a consent");
    chain("srv", "srv", "deny").expect("deny answers a consent");
    for choice in ["allow_once", "confirm"] {
        let error = chain("srv", "srv", choice).unwrap_err();
        assert!(
            error.contains(&format!("`{choice}` does not answer a consent_decision")),
            "{error}"
        );
    }
    let error = chain("srv", "hq", "always_allow").unwrap_err();
    assert!(error.contains("cannot decide it"), "{error}");
    // `always_allow` is no answer to a tool permission or a pairing.
    for kind in ["permission_decision", "pair_decision"] {
        let steps = json!([
            {"side": "srv", "await": {"kind": kind, "as": "d", "timeout_ms": 1000}},
            {"side": "srv", "input": {"kind": "decide", "ref": "d", "choice": "always_allow"}}
        ]);
        let (file, text) = scene(9, "wrong", json!([]), steps, json!({}));
        let error = load_alone(&file, &text).unwrap_err();
        assert!(
            error.contains(&format!("`always_allow` does not answer a {kind}")),
            "{error}"
        );
    }
}

fn conversation_persona(actor: &str, input: Value) -> Result<Catalog, String> {
    let steps = json!([visible(actor, "ready")]);
    let persona = json!({"turns": [{
        "expect": "go",
        "content": [{"type": "tool_use", "name": "converse_with_peer", "input": input}],
        "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
    }]});
    let mut personas = serde_json::Map::new();
    personas.insert(actor.to_owned(), persona);
    let (file, text) = scene(9, "talk", json!([]), steps, Value::Object(personas));
    load_alone(&file, &text)
}

#[test]
fn a_conversation_call_names_the_other_actor_and_never_writes_its_reply_handle() {
    for (actor, input) in [
        (
            "hq",
            json!({"intent": "ask_agent", "peer": "srv", "text": "Hi"}),
        ),
        (
            "srv",
            json!({"intent": "reply", "peer": "hq", "text": "Hi"}),
        ),
        ("srv", json!({"peer": "hq", "text": "Hi"})),
    ] {
        conversation_persona(actor, input.clone())
            .unwrap_or_else(|e| panic!("{actor} {input} must be accepted: {e}"));
    }
    let cases: [(&str, Value, &str); 6] = [
        (
            "hq",
            json!({"peer": "agent-1a2b3c4d", "text": "Hi"}),
            "`peer` names an actor other than hq: one of hq, srv",
        ),
        (
            "hq",
            json!({"peer": "hq", "text": "Hi"}),
            "`peer` names an actor other than hq",
        ),
        (
            "srv",
            json!({"text": "Hi"}),
            "`peer` names an actor other than srv",
        ),
        (
            "srv",
            json!({"intent": "reply", "peer": "hq", "reply_to": "t-1/m-1", "text": "Hi"}),
            "`reply_to` is filled in by the replay",
        ),
        (
            "srv",
            json!({"intent": "reply", "peer": "hq", "thread": "t-1", "text": "Hi"}),
            "a reply stays in its ask's thread",
        ),
        (
            "srv",
            json!({"intent": "ask_agent", "peer": "hq", "reply_to": "t-1/m-1", "text": "Hi"}),
            "`reply_to` is filled in by the replay",
        ),
    ];
    for (actor, input, needle) in cases {
        let error = conversation_persona(actor, input.clone())
            .expect_err(&format!("{actor} {input} must be rejected"));
        assert!(error.contains(needle), "{actor} {input}: {error}");
    }
}

#[test]
fn shipped_conversation_calls_name_actors_and_write_their_keys_sorted() {
    // The responder writes object keys sorted, as the Python fixture does for a scene written
    // this way: the served bytes agree with the fixture's only when the file's order does too.
    let key = regex::Regex::new(r#""([a-z_]+)":"#).unwrap();
    let mut calls = 0;
    for file in EMBEDDED_SCENES {
        let value: Value = serde_json::from_str(file.json).unwrap();
        for (actor, persona) in value["personas"].as_object().unwrap() {
            for turn in persona["turns"].as_array().unwrap() {
                for block in turn["content"].as_array().unwrap() {
                    if block["name"] != "converse_with_peer" {
                        continue;
                    }
                    let input = block["input"].as_object().unwrap();
                    let peer = input["peer"].as_str().unwrap();
                    assert!(
                        ["hq", "srv"].contains(&peer) && peer != actor,
                        "{}",
                        file.file
                    );
                    assert!(!input.contains_key("reply_to"), "{}", file.file);
                }
            }
        }
        for (at, _) in file.json.match_indices("\"converse_with_peer\"") {
            calls += 1;
            let line = file.json[at..].lines().next().unwrap();
            let (_, input) = line.split_once("\"input\": {").unwrap();
            let written: Vec<&str> = key
                .captures_iter(input)
                .map(|c| c.get(1).unwrap().as_str())
                .collect();
            let mut sorted = written.clone();
            sorted.sort_unstable();
            assert_eq!(
                written, sorted,
                "{}: write the input keys sorted",
                file.file
            );
        }
    }
    assert_eq!(
        calls, 5,
        "scene 2 has one ask and one reply, scene 3 two steers, scene 4 one ask"
    );
}

#[test]
fn srvs_fact_file_is_quoted_by_srvs_reply_and_expected_by_hq() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/assets/try-it/control-centre/fixtures/srv/facts/disk-free.txt"
    );
    let text = std::fs::read_to_string(fixture).unwrap();
    assert_eq!(text.lines().count(), 1, "one line: {text:?}");
    let line = text.trim_end_matches('\n');
    assert!(!line.is_empty());

    let ask: Value = serde_json::from_str(EMBEDDED_SCENES[2].json).unwrap();
    assert_eq!(ask["scene"], "ask");
    // The Read target is the fixture's path inside srv's workspace.
    let srv = &ask["personas"]["srv"]["turns"];
    assert_eq!(
        srv[0]["content"][0]["input"]["file_path"],
        "facts/disk-free.txt"
    );
    let reply = srv[1]["content"][0]["input"]["text"].as_str().unwrap();
    assert!(
        reply.contains(line),
        "srv's reply must quote the file: {reply}"
    );
    let hq_expect = ask["personas"]["hq"]["turns"][2]["expect"]
        .as_str()
        .unwrap();
    assert!(
        reply.contains(hq_expect) && hq_expect.contains(line),
        "hq must expect what srv's reply carries: {hq_expect}"
    );
}

#[test]
fn pages_print_the_by_hand_command_of_each_verb_and_other_pages_do_not() {
    let catalog = Catalog::embedded().unwrap();
    let pair = catalog.render_page(1).unwrap();
    assert!(
        pair.contains(
            "\nBy hand\n  srv: run `rustain pair`. Where the words are compared, type `t`"
        ),
        "{pair}"
    );
    let end = catalog.render_page(8).unwrap();
    assert!(
        end.contains(
            "\nBy hand\n  hq: run `rustain peer revoke <name of srv>`; `rustain peer list` shows the name.\n  srv: run `rustain peer probe <name of hq>`; `rustain peer list` shows the name.\n"
        ),
        "{end}"
    );
    let stranger = catalog.render_page(7).unwrap();
    assert!(
        stranger.contains("\nBy hand\n  stranger: start a third rustain"),
        "{stranger}"
    );
    for id in [0, 2, 3] {
        let page = catalog.render_page(id).unwrap();
        assert!(
            !page.contains("By hand"),
            "scene {id} has no command step:\n{page}"
        );
    }
    assert!(!pair.contains("{{") && !pair.contains("sh -c"), "{pair}");
}

#[test]
fn every_invitee_sets_the_own_limit_after_the_invite_shows_and_before_answering_it() {
    for (id, invitees) in [(9, vec!["test", "docs"]), (15, vec!["design"])] {
        let scene = shipped_room_scene(id);
        let steps = scene["steps"].as_array().unwrap();
        for side in invitees {
            let shown = steps
                .iter()
                .position(|s| s["side"] == side && s["await"]["kind"] == "room_invite_decision")
                .unwrap();
            let limit = press_at(&scene, side, "invite_limit").unwrap();
            let accepted = decide_at(&scene, side, "accept").unwrap();
            assert!(shown < limit && limit < accepted, "{side} in scene {id}");
            // The limit is typed and confirmed between the key and the answer.
            assert_eq!(steps[limit + 1]["input"]["kind"], "text", "{side}");
            assert_eq!(steps[limit + 2]["input"]["value"], "enter", "{side}");
        }
    }
}

#[test]
fn a_room_conversation_call_names_another_actor_of_the_room() {
    let call = |actor: &str, input: Value| {
        let persona = json!({"turns": [{
            "expect": "go",
            "content": [{"type": "tool_use", "name": "converse_with_peer", "input": input}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 1}
        }]});
        let mut personas = serde_json::Map::new();
        personas.insert(actor.to_owned(), persona);
        let steps = json!([visible(actor, "ready")]);
        let (file, text) = room_file(9, "talk", json!([]), steps, Value::Object(personas));
        room_load_alone(&file, &text)
    };
    call(
        "dev",
        json!({"intent": "ask_agent", "peer": "docs", "text": "Hi"}),
    )
    .expect("dev may name docs");
    call(
        "design",
        json!({"intent": "reply", "peer": "dev", "text": "Hi"}),
    )
    .expect("design may name dev");
    for (actor, input, needle) in [
        (
            "design",
            json!({"peer": "design", "text": "Hi"}),
            "`peer` names an actor other than design: one of dev, test, docs, design",
        ),
        (
            "dev",
            json!({"peer": "agent-1a2b3c4d", "text": "Hi"}),
            "`peer` names an actor other than dev",
        ),
        (
            "dev",
            json!({"intent": "reply", "peer": "test", "reply_to": "t-1/m-1", "text": "Hi"}),
            "`reply_to` is filled in by the replay",
        ),
    ] {
        let error = call(actor, input.clone()).unwrap_err();
        assert!(error.contains(needle), "{actor} {input}: {error}");
    }
}
