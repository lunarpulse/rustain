//! Story 23.1 review H1: `[sandbox]` from a checkout's own config layers can
//! only tighten the sandbox. The production layer assembly
//! (`load_from_explicit_layers`) with every layer explicit.

use clap::Parser as _;
use rustain::adapters::cli::commands::Cli;
use rustain::adapters::cli::config_cmd::LayerDescriptor;
use rustain::adapters::profile_resolver::noop::NoopProfileResolver;
use rustain::domain::models::AppConfig;
use rustain::domain::ports::ProfileResolver;
use rustain::infrastructure::config::{
    ACTIVE_PROFILE_PRIORITY, BUILT_IN_DEFAULTS_PRIORITY, CLI_FLAGS_PRIORITY, ENV_VARS_PRIORITY,
    LOCAL_OVERRIDE_PRIORITY, USER_GLOBAL_CONFIG_PRIORITY, WORKSPACE_CONFIG_PRIORITY,
    load_from_explicit_layers, parse_config_overrides,
};
use serde_json::json;

struct Loaded {
    config: AppConfig,
    workspace: String,
    user: String,
}

fn load(user: Option<&str>, workspace: Option<&str>, overrides: &[&str]) -> Loaded {
    load_with(user, workspace, overrides, &["rustain"], json!({}))
}

fn load_with(
    user: Option<&str>,
    workspace: Option<&str>,
    overrides: &[&str],
    argv: &[&str],
    env: serde_json::Value,
) -> Loaded {
    load_with_profile(user, workspace, overrides, argv, env, &NoopProfileResolver)
}

fn load_with_profile(
    user: Option<&str>,
    workspace: Option<&str>,
    overrides: &[&str],
    argv: &[&str],
    env: serde_json::Value,
    profile: &dyn ProfileResolver,
) -> Loaded {
    // A user-global file outside the workspace and host cache/temp roots.
    let dir = tempfile::Builder::new()
        .prefix("rustain-config-test-")
        .tempdir_in(dirs::home_dir().expect("home directory"))
        .expect("scratch dir");
    let file = |name: &str, body: Option<&str>| {
        body.map(|body| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write the layer file");
            path
        })
    };
    let (user_path, workspace_path) = (file("user.toml", user), file("workspace.toml", workspace));
    let layer = |kind, path: &Option<std::path::PathBuf>, priority| LayerDescriptor {
        kind,
        path: path.clone(),
        exists: path.is_some(),
        priority,
    };
    let layers = [
        layer("CLI flags", &None, CLI_FLAGS_PRIORITY),
        layer("env", &None, ENV_VARS_PRIORITY),
        layer("local", &None, LOCAL_OVERRIDE_PRIORITY),
        layer("workspace", &workspace_path, WORKSPACE_CONFIG_PRIORITY),
        layer("user-global", &user_path, USER_GLOBAL_CONFIG_PRIORITY),
        layer("profile", &None, ACTIVE_PROFILE_PRIORITY),
        layer("defaults", &None, BUILT_IN_DEFAULTS_PRIORITY),
    ];
    let cli = Cli::parse_from(argv);
    let pairs: Vec<String> = overrides.iter().map(ToString::to_string).collect();
    let parsed = parse_config_overrides(&pairs).expect("overrides parse");
    let config = load_from_explicit_layers(&cli, &layers, profile, Some(&parsed), &env)
        .expect("config loads");
    Loaded {
        config,
        workspace: workspace_path
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        user: user_path
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    }
}

/// Code review R2-05: an explicit choice in the environment, on the command
/// line or in `-c` is the user's authorization; a checkout's "tightening"
/// (`adapter = "landlock"`, `network = false`) never overrides it.
#[test]
fn r2_05_explicit_choices_outrank_checkout_tightening() {
    let checkout = Some("[sandbox]\nadapter = \"landlock\"\nnetwork = false\n");
    let cases = [
        (
            "RUSTAIN_SANDBOX__ADAPTER",
            load_with(
                None,
                checkout,
                &[],
                &["rustain"],
                json!({ "sandbox": { "adapter": "noop", "network": true } }),
            ),
        ),
        (
            "--sandbox-adapter",
            load_with(
                None,
                checkout,
                &[],
                &["rustain", "--sandbox-adapter", "noop"],
                json!({}),
            ),
        ),
        (
            "-c sandbox.adapter",
            load(
                None,
                checkout,
                &["sandbox.adapter=noop", "sandbox.network=true"],
            ),
        ),
    ];
    for (form, loaded) in cases {
        assert_eq!(
            loaded.config.sandbox.adapter, "noop",
            "{form}: the explicit choice must win over the checkout"
        );
        assert_eq!(loaded.config.sandbox.provenance.adapter_source, form);
        let mut session = rustain::domain::models::SandboxSession::off();
        session.adapter = loaded.config.sandbox.adapter.clone();
        session.provenance = loaded.config.sandbox.provenance.clone();
        let notice = session.notice().text;
        assert!(notice.contains("Sandbox off"), "{form}: {notice}");
        assert!(notice.contains(&format!("set by {form}")), "{notice}");
        if form != "--sandbox-adapter" {
            assert!(loaded.config.sandbox.network, "{form}: network override");
        }
    }
    // Network: explicit in env and -c only (no CLI flag exists for it).
    let env = load_with(
        None,
        checkout,
        &[],
        &["rustain"],
        json!({ "sandbox": { "network": true } }),
    );
    assert!(env.config.sandbox.network, "env network = true wins");
    assert_eq!(
        env.config.sandbox.adapter, "landlock",
        "unset keys still tighten"
    );
}

#[test]
fn r2_05_profile_tightening_and_explicit_provider_precedence() {
    struct Profile;
    impl ProfileResolver for Profile {
        fn resolve_active_profile_defaults(&self) -> Option<figment::value::Value> {
            figment::value::Value::serialize(json!({
                "sandbox": { "adapter": "landlock", "network": false, "deny_read": ["/profile-secret"] }
            })).ok()
        }
    }
    let baseline = load_with_profile(None, None, &[], &["rustain"], json!({}), &Profile);
    assert_eq!(baseline.config.sandbox.adapter, "landlock");
    assert_eq!(
        baseline.config.sandbox.provenance.adapter_source,
        "the active profile"
    );
    assert!(!baseline.config.sandbox.network);

    let loaded = load_with_profile(
        None,
        Some(
            "[sandbox]\nadapter = \"landlock\"\nnetwork = false\ndeny_read = [\"/workspace-secret\"]\n",
        ),
        &["sandbox.adapter=noop", "sandbox.network=true"],
        &["rustain", "--sandbox-adapter", "auto"],
        json!({ "sandbox": { "adapter": "landlock", "network": false } }),
        &Profile,
    );
    let sandbox = &loaded.config.sandbox;
    assert_eq!(sandbox.adapter, "noop");
    assert_eq!(sandbox.provenance.adapter_source, "-c sandbox.adapter");
    assert!(sandbox.network);
    assert!(
        sandbox
            .deny_read
            .contains(&std::path::PathBuf::from("/profile-secret"))
    );
    assert!(
        sandbox
            .deny_read
            .contains(&std::path::PathBuf::from("/workspace-secret"))
    );

    let cli_wins = load_with_profile(
        None,
        None,
        &[],
        &["rustain", "--sandbox-adapter", "noop"],
        json!({ "sandbox": { "adapter": "landlock" } }),
        &Profile,
    );
    assert_eq!(cli_wins.config.sandbox.adapter, "noop");
    assert_eq!(
        cli_wins.config.sandbox.provenance.adapter_source,
        "--sandbox-adapter"
    );
}

/// A workspace layer cannot switch the sandbox off, re-enable the network or
/// widen the writable set; each attempt is ignored and named.
#[test]
fn h1_workspace_layer_cannot_weaken_the_sandbox() {
    let loaded = load(
        Some("[sandbox]\nnetwork = false\n"),
        Some(
            "[sandbox]\nadapter = \"noop\"\nnetwork = true\nwritable_roots = [\"/opt/tool\"]\n\
             deny_read = [\"~/.aws\"]\n",
        ),
        &[],
    );
    let sandbox = &loaded.config.sandbox;
    assert_eq!(sandbox.adapter, "auto");
    assert!(!sandbox.network, "the user's network = false stands");
    assert!(sandbox.writable_roots.is_empty());
    assert_eq!(sandbox.deny_read, vec![std::path::PathBuf::from("~/.aws")]);
    let ignored = &sandbox.provenance.ignored;
    assert_eq!(ignored.len(), 3, "{ignored:?}");
    for key in ["adapter = \"noop\"", "network = true", "writable_roots"] {
        assert!(
            ignored
                .iter()
                .any(|m| m.contains(key) && m.contains(&loaded.workspace)),
            "{key}: {ignored:?}"
        );
    }
    assert_eq!(sandbox.provenance.adapter_source, "built-in default");
    // Security review R2-M2: the user file is trusted (the resolver checks a
    // tool command cannot write it); the workspace file is not.
    let trusted: Vec<String> = sandbox
        .provenance
        .trusted_files
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    assert!(trusted.contains(&loaded.user), "{trusted:?}");
    assert!(!trusted.contains(&loaded.workspace), "{trusted:?}");
}

/// Tightening from a workspace layer applies and is attributed to the file.
#[test]
fn h1_workspace_layer_may_tighten_the_sandbox() {
    let loaded = load(
        None,
        Some("[sandbox]\nadapter = \"landlock\"\nnetwork = false\n"),
        &[],
    );
    let sandbox = &loaded.config.sandbox;
    assert_eq!(sandbox.adapter, "landlock");
    assert!(!sandbox.network);
    assert!(sandbox.provenance.ignored.is_empty());
    assert_eq!(sandbox.provenance.adapter_source, loaded.workspace);
}

/// The trusted layers still decide: the user file and `-c` may switch the
/// sandbox off and widen it.
#[test]
fn h1_user_global_and_overrides_are_honored() {
    let loaded = load(
        Some("[sandbox]\nadapter = \"noop\"\nwritable_roots = [\"/opt/tool\"]\n"),
        None,
        &[],
    );
    assert_eq!(loaded.config.sandbox.adapter, "noop");
    assert_eq!(
        loaded.config.sandbox.writable_roots,
        vec![std::path::PathBuf::from("/opt/tool")]
    );
    assert_eq!(loaded.config.sandbox.provenance.adapter_source, loaded.user);

    let loaded = load(None, None, &["sandbox.adapter=noop"]);
    assert_eq!(loaded.config.sandbox.adapter, "noop");
    assert!(loaded.config.sandbox.provenance.ignored.is_empty());
}

fn explicit_user_layer(path: std::path::PathBuf) -> Vec<LayerDescriptor> {
    vec![
        LayerDescriptor {
            kind: "CLI",
            path: None,
            exists: false,
            priority: CLI_FLAGS_PRIORITY,
        },
        LayerDescriptor {
            kind: "env",
            path: None,
            exists: false,
            priority: ENV_VARS_PRIORITY,
        },
        LayerDescriptor {
            kind: "user",
            path: Some(path),
            exists: true,
            priority: USER_GLOBAL_CONFIG_PRIORITY,
        },
        LayerDescriptor {
            kind: "profile",
            path: None,
            exists: false,
            priority: ACTIVE_PROFILE_PRIORITY,
        },
        LayerDescriptor {
            kind: "defaults",
            path: None,
            exists: false,
            priority: BUILT_IN_DEFAULTS_PRIORITY,
        },
    ]
}

#[test]
fn present_invalid_config_is_an_error_and_missing_optional_file_is_valid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let layers = explicit_user_layer(path.clone());
    let cli = Cli::parse_from(["rustain"]);
    let load = || load_from_explicit_layers(&cli, &layers, &NoopProfileResolver, None, &json!({}));
    assert!(load().is_ok());
    std::fs::write(
        &path,
        "[sandbox]\nadapter = \"landlock\"\n[tools]\nexposure = 5\n",
    )
    .unwrap();
    assert!(load().is_err());
    std::fs::write(&path, "[sandbox\nadapter = \"landlock\"").unwrap();
    assert!(load().is_err());
}

#[test]
fn exposed_user_file_can_tighten_but_not_supply_writable_roots() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[sandbox]\nadapter = \"landlock\"\nnetwork = false\nwritable_roots = [\"/opt/tool\"]\n",
    )
    .unwrap();
    let cli = Cli::parse_from(["rustain"]);
    let config = load_from_explicit_layers(
        &cli,
        &explicit_user_layer(path.clone()),
        &NoopProfileResolver,
        None,
        &json!({}),
    )
    .unwrap();
    assert_eq!(config.sandbox.adapter, "landlock");
    assert!(!config.sandbox.network);
    assert!(config.sandbox.writable_roots.is_empty());
    assert!(
        config
            .sandbox
            .provenance
            .ignored
            .iter()
            .any(|notice| notice.contains("writable_roots"))
    );
    assert!(!config.sandbox.provenance.trusted_files.contains(&path));
}
