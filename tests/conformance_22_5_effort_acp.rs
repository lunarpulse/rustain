//! Story 22.5 AC1 (row 5r) — the ACP `thought_level` option, through the real `rustain acp`
//! subprocess over JSON-RPC against a recording loopback provider, in the operator-config
//! layout of D-106/D-107 (created config dir with a `config.toml`, outside the tool-writable
//! roots).
//!
//! * A value the selected model does not offer, a string that is no effort at all, and an
//!   unknown session are each `invalid_params` (-32602) over the wire; none of them changes the
//!   session's choice, which the next provider request proves.
//! * A valid choice is acknowledged with the option's new current value and is the one the next
//!   prompt's provider request carries.

#![cfg(unix)]

use std::time::Duration;

use serde_json::{Value, json};

use crate::common::daemon_proc::{AcpProc, Env, Reply, Stub};

const TURN: Duration = Duration::from_secs(60);
const EXIT: Duration = Duration::from_secs(30);

const INVALID_PARAMS: i64 = -32602;

fn thought_level(options: &Value) -> &Value {
    options
        .as_array()
        .expect("configOptions is an array")
        .iter()
        .find(|option| option["id"] == "thought_level")
        .unwrap_or_else(|| panic!("no thought_level option in {options}"))
}

fn offered(option: &Value) -> Vec<String> {
    option["options"]
        .as_array()
        .expect("select options")
        .iter()
        .map(|o| o["value"].as_str().expect("value").to_owned())
        .collect()
}

async fn set_option(acp: &mut AcpProc, session: &str, config_id: &str, value: &str) -> Value {
    let id = acp
        .request(
            "session/set_config_option",
            json!({"sessionId": session, "configId": config_id, "value": value}),
        )
        .expect("write set_config_option");
    acp.wait_response(id, TURN).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn story22_5_acp_refuses_an_invalid_thought_level_and_keeps_the_session_choice() {
    let stub = Stub::start().await;
    stub.script(0, Reply::text("T225-ACP-DONE"));
    let env = Env::new(&stub);
    let mut acp = AcpProc::spawn(&env, &[]);
    acp.initialize(TURN).await;
    let new = acp
        .request(
            "session/new",
            json!({"cwd": env.workspace, "mcpServers": []}),
        )
        .expect("write session/new");
    let created = acp.wait_response(new, TURN).await;
    let session = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("no sessionId: {created}"))
        .to_owned();
    let option = thought_level(&created["result"]["configOptions"]).clone();
    assert_eq!(option["category"], "thought_level");
    let levels = offered(&option);
    assert!(levels.len() >= 2, "the model offers levels: {levels:?}");

    // A level this model does not offer but that is a real effort value.
    let all = [
        "default", "off", "minimal", "low", "medium", "high", "xhigh", "max",
    ];
    let unoffered = all.iter().find(|v| !levels.iter().any(|l| l == **v));

    // A valid, non-default choice first.
    let chosen = "low";
    assert!(
        levels.iter().any(|l| l == chosen),
        "the model offers {chosen}: {levels:?}"
    );
    let ok = set_option(&mut acp, &session, "thought_level", chosen).await;
    assert!(ok.get("error").is_none(), "a valid level is accepted: {ok}");
    assert_eq!(
        thought_level(&ok["result"]["configOptions"])["currentValue"],
        chosen,
        "the acknowledgement names the new current value"
    );

    // Refusals, each `invalid_params`, none changing the choice.
    let mut refusals = vec![
        (
            "not an effort",
            set_option(&mut acp, &session, "thought_level", "ludicrous").await,
        ),
        (
            "empty",
            set_option(&mut acp, &session, "thought_level", "").await,
        ),
        (
            "unknown session",
            set_option(&mut acp, "no-such-session", "thought_level", chosen).await,
        ),
    ];
    if let Some(value) = unoffered {
        refusals.push((
            "not offered by the model",
            set_option(&mut acp, &session, "thought_level", value).await,
        ));
    }
    for (what, response) in &refusals {
        assert_eq!(
            response["error"]["code"], INVALID_PARAMS,
            "{what} must be invalid_params: {response}"
        );
        assert!(response.get("result").is_none(), "{what}: {response}");
    }

    // The session's choice is still the valid one: the provider request carries it.
    let response = acp.prompt(&session, "T225-ACP-PROMPT", TURN).await;
    assert!(response.get("result").is_some(), "{response}");
    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "exactly one provider request");
    assert_eq!(
        requests[0]["output_config"]["effort"], chosen,
        "the request carries the chosen level, not a refused one: {}",
        requests[0]
    );

    acp.proc.close_stdin();
    let _ = acp.proc.wait_exit(EXIT).await;
}
