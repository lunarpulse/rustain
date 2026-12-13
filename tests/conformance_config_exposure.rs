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
        Self {
            // Operator state lives under the real home; the workspace under /tmp.
            config: tempfile::tempdir_in(env!("HOME")).unwrap(),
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
