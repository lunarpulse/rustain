//! The daemon's own composition (`build_daemon_core`, then the first activity) gives its
//! approval runtime the operator's standing grants and saves an `a`. Composing the daemon
//! writes its session store under the data directory, so the scenario runs in a child process
//! that owns `RUSTAIN_DATA_DIR`. Without the `a2a` feature (the egress it needs is composed
//! elsewhere).

use std::path::Path;
use std::sync::Arc;

const DIR: &str = "RUSTAIN_DAEMON_GRANTS_DIR";

#[test]
fn the_daemon_composition_loads_the_user_config_and_saves_an_always() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("cfg");
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(workspace.join(".rustain")).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[permissions]\nalways_tools = [\"Bash\"]\n",
    )
    .unwrap();
    // A file in the workspace is not the operator's: it must not become a grant.
    std::fs::write(
        workspace.join(".rustain/permissions.toml"),
        "[[rules]]\npattern = \"Edit:*\"\naction = \"allow\"\nscope = \"tool\"\n",
    )
    .unwrap();
    // The session store wants a supported local filesystem, as the product's own data
    // directory is: the home directory, not a temp mount.
    let data = tempfile::Builder::new()
        .prefix(".rtc_daemon_grants_")
        .tempdir_in(dirs::home_dir().expect("a home directory"))
        .unwrap();
    // The sandbox refuses a writable root that holds the configuration directory, so the
    // child's home is not under a temp mount either.
    let home = tempfile::Builder::new()
        .prefix(".rtc_daemon_grants_home_")
        .tempdir_in(dirs::home_dir().expect("a home directory"))
        .unwrap();
    let helper = format!("{}::child", module_path!().split_once("::").unwrap().1);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &helper, "--nocapture"])
        // No provider key or host setting reaches the child: no provider is built, so no model
        // discovery starts, and nothing is read from or written to the real home.
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env(DIR, tmp.path())
        .env("RUSTAIN_DATA_DIR", data.path())
        .output()
        .expect("run the composition child");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        tmp.path().join("completed").is_file(),
        "the child did not finish"
    );
    let saved = std::fs::read_to_string(config.join("config.toml")).unwrap();
    assert!(saved.contains("Write"), "the `a` was saved: {saved}");
}

#[test]
fn child() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    let dir = Path::new(&dir);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(scenario(dir));
    std::fs::write(dir.join("completed"), "").unwrap();
}

async fn scenario(dir: &Path) {
    use crate::domain::models::{
        ApprovalOutcome, ApprovalScope, ApprovalSource, PermissionResolution, ToolRisk,
    };
    let (config, workspace) = (dir.join("cfg"), dir.join("ws"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let journal = Arc::new(
        crate::infrastructure::subagent::NodeJournal::open_workspace(&workspace)
            .await
            .unwrap(),
    );
    let core = super::build_daemon_core(
        &workspace,
        &config,
        Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::domain::models::AppConfig::default(),
        )),
        crate::domain::models::profile::ProfileSelection::default(),
        "noop",
        tx,
        None,
        Default::default(),
        journal,
        Arc::new(crate::adapters::daemon::team_proposal::TeamProposalRegistry::new()),
        super::DaemonMcpTools {
            mcp_servers: Vec::new(),
            include_builtin: true,
        },
        None,
        None,
    )
    .expect("the daemon composes");
    let rt = core
        .ensure_runtime()
        .await
        .expect("the first activity builds");
    let session = rt.approval.snapshot_session().await;
    assert!(session.always_tools.contains("Bash"), "{session:?}");
    assert!(!session.always_tools.contains("Edit"), "{session:?}");
    // An `a` on a card is saved to the user config.
    let (id, _rx) = rt
        .approval
        .request(
            ApprovalSource::ForegroundTurn {
                conversation_id: "c".into(),
            },
            "Write".into(),
            serde_json::json!({"file_path": "a"}),
            ToolRisk::Standard,
            None,
            None,
        )
        .await;
    rt.approval
        .resolve(
            &id.expect("a card"),
            ApprovalOutcome::AlwaysAndSave {
                scope: ApprovalScope::Tool("Write".into()),
            },
            PermissionResolution::Operator,
        )
        .await;
}
