//! Operator-named config sources that cannot be trusted or opened end startup (exit 2,
//! one fixed message), while an ordinary workspace config alone never does.
use std::process::{Command, Output};

const EXPOSED: &str = "use a path outside it";
const MISSING: &str = "could not be opened";

struct World {
    config: tempfile::TempDir,
    data: tempfile::TempDir,
    workspace: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let config = tempfile::tempdir_in(env!("HOME")).unwrap();
        // A named config directory must hold a config.toml.
        std::fs::write(config.path().join("config.toml"), "").unwrap();
        Self {
            // Operator state lives under the real home; the workspace under /tmp.
            config,
            data: tempfile::tempdir_in(env!("HOME")).unwrap(),
            workspace: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rustain"))
            .current_dir(self.workspace.path())
            .env("RUSTAIN_CONFIG_DIR", self.config.path())
            .env("RUSTAIN_DATA_DIR", self.data.path())
            .env_remove("RUSTAIN_PROFILE")
            .args(args)
            .output()
            .unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn an_explicit_config_file_the_agent_can_write_exits_2_with_the_fixed_message() {
    let world = World::new();
    // Inside the temp dir: agent-writable.
    let file = world.workspace.path().join("explicit.toml");
    std::fs::write(&file, "log_level = \"SECRET-SENTINEL\"\n").unwrap();
    let output = world.run(&[
        "--config-file",
        file.to_str().unwrap(),
        "config",
        "validate",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let text = stderr(&output);
    assert!(text.contains(EXPOSED), "{text}");
    assert!(!text.contains("SECRET-SENTINEL"), "{text}");
}

#[test]
fn an_explicit_config_file_that_cannot_be_opened_exits_2_never_an_absent_layer() {
    let world = World::new();
    for name in ["typo.toml", "~/unexpanded.toml"] {
        let missing = world.config.path().join(name);
        let output = world.run(&[
            "--config-file",
            missing.to_str().unwrap(),
            "config",
            "validate",
        ]);
        assert_eq!(output.status.code(), Some(2), "{name}: {}", stderr(&output));
        assert!(
            stderr(&output).contains(MISSING),
            "{name}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn a_workspace_config_alone_never_ends_startup() {
    let world = World::new();
    let dir = world.workspace.path().join(".rustain");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "log_level = \"debug\"\n").unwrap();
    let output = world.run(&["config", "validate", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    // With no config at all, too.
    let bare = World::new();
    assert!(bare.run(&["config", "validate", "--json"]).status.success());
}

#[test]
fn a_mistyped_config_dir_exits_2_and_is_never_created() {
    let world = World::new();
    let typo = world.config.path().join("typo-dir");
    let output = Command::new(env!("CARGO_BIN_EXE_rustain"))
        .current_dir(world.workspace.path())
        .env("RUSTAIN_CONFIG_DIR", &typo)
        .env("RUSTAIN_DATA_DIR", world.data.path())
        .args(["config", "validate"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("must name an existing"),
        "{}",
        stderr(&output)
    );
    assert!(
        !typo.exists(),
        "an explicitly named directory is not created"
    );
}

#[test]
fn the_default_config_location_is_still_created_on_first_run() {
    let world = World::new();
    let xdg = world.config.path().join("fresh-xdg");
    let output = Command::new(env!("CARGO_BIN_EXE_rustain"))
        .current_dir(world.workspace.path())
        .env_remove("RUSTAIN_CONFIG_DIR")
        .env("XDG_CONFIG_HOME", &xdg)
        .env("HOME", world.config.path())
        .env("RUSTAIN_DATA_DIR", world.data.path())
        .args(["config", "validate", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(xdg.join("rustain").is_dir());
}

#[cfg(unix)]
#[test]
fn an_unreadable_explicit_config_file_exits_2() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    let file = world.config.path().join("locked.toml");
    std::fs::write(&file, "log_level = \"debug\"\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o0)).unwrap();
    if std::fs::File::open(&file).is_ok() {
        return; // running as a user that ignores permissions
    }
    let output = world.run(&[
        "--config-file",
        file.to_str().unwrap(),
        "config",
        "validate",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains(MISSING), "{}", stderr(&output));
}

#[test]
fn an_existing_but_empty_config_dir_exits_2_too() {
    let world = World::new();
    std::fs::remove_file(world.config.path().join("config.toml")).unwrap();
    let output = world.run(&["config", "validate"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("holds a config.toml"),
        "{}",
        stderr(&output)
    );
    assert!(!world.config.path().join("config.toml").exists());
}
