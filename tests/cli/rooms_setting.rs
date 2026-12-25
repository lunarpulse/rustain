//! Story 28.1 S1 — the effective `rooms.enabled` switch, seen through the real binary:
//! `-c` > environment > explicit config file > user config > default (off), the highest layer
//! that sets the key wins even with `false`, and a workspace file, local override or profile
//! can neither turn rooms on nor override the operator.
use std::process::{Command, Output};

use tempfile::TempDir;

const SENTINEL: &str = "ROOMS-MALFORMED-SENTINEL";
const EXPOSED: &str = "use a path outside it";
/// Set as the process's `USER` and `LOGNAME`: the operator label must not come from them.
const ENV_USER: &str = "env-user-not-the-account";
const ON: &str = "[rooms]\nenabled = true\n";
const OFF: &str = "[rooms]\nenabled = false\n";
const ON_JSON: &str = r#"{"rooms":{"enabled":true}}"#;
const OFF_JSON: &str = r#"{"rooms":{"enabled":false}}"#;
const ON_PROFILE: &str = "[overrides.rooms]\nenabled = true\n";
const OFF_PROFILE: &str = "[overrides.rooms]\nenabled = false\n";

/// One isolated run: operator state under the real home (a temp directory is
/// agent-writable and would be refused), the workspace under the temp directory.
#[derive(Default)]
struct Setup<'a> {
    user: Option<&'a str>,
    workspace: Option<&'a str>,
    local: Option<&'a str>,
    profile: Option<&'a str>,
    env: Option<&'a str>,
    flag: Option<&'a str>,
    file: Option<&'a str>,
    vars: Vec<(&'a str, &'a str)>,
    flags: Vec<String>,
}

impl<'a> Setup<'a> {
    fn new() -> Self {
        Self::default()
    }

    /// The user config file.
    fn user(mut self, content: &'a str) -> Self {
        self.user = Some(content);
        self
    }

    /// `.rustain/config.toml` in the workspace.
    fn workspace(mut self, content: &'a str) -> Self {
        self.workspace = Some(content);
        self
    }

    /// `.claude/rustain-settings.json` in the workspace.
    fn local(mut self, content: &'a str) -> Self {
        self.local = Some(content);
        self
    }

    /// The body of the selected profile's file after its header.
    fn profile(mut self, body: &'a str) -> Self {
        self.profile = Some(body);
        self
    }

    /// `RUSTAIN_ROOMS__ENABLED`.
    fn env(mut self, value: &'a str) -> Self {
        self.env = Some(value);
        self
    }

    /// `-c rooms.enabled=<value>`.
    fn flag(mut self, value: &'a str) -> Self {
        self.flag = Some(value);
        self
    }

    /// A file outside the workspace, named with `--config-file`.
    fn file(mut self, content: &'a str) -> Self {
        self.file = Some(content);
        self
    }

    /// Any other environment variable, such as `RUSTAIN_ROOMS__OPERATOR`.
    fn var(mut self, name: &'a str, value: &'a str) -> Self {
        self.vars.push((name, value));
        self
    }

    /// `-c <setting>`, such as `rooms.agent=writer`.
    fn setting(mut self, setting: &str) -> Self {
        self.flags.push(setting.to_owned());
        self
    }

    fn run(&self) -> Output {
        let config = tempfile::tempdir_in(env!("HOME")).unwrap();
        let data = tempfile::tempdir_in(env!("HOME")).unwrap();
        let operator = tempfile::tempdir_in(env!("HOME")).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write(&config, "config.toml", self.user.unwrap_or(""));
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustain"));
        if let Some(content) = self.workspace {
            write(&workspace, ".rustain/config.toml", content);
        }
        if let Some(content) = self.local {
            write(&workspace, ".claude/rustain-settings.json", content);
        }
        if let Some(body) = self.profile {
            let header = "name = \"rooms-profile\"\nextends = \"coding\"\n";
            write(
                &config,
                "profiles/rooms-profile.toml",
                &format!("{header}{body}"),
            );
            command.args(["--profile", "rooms-profile"]);
        }
        if let Some(value) = self.flag {
            command.args(["-c", &format!("rooms.enabled={value}")]);
        }
        for setting in &self.flags {
            command.args(["-c", setting]);
        }
        if let Some(content) = self.file {
            write(&operator, "explicit.toml", content);
            command
                .arg("--config-file")
                .arg(operator.path().join("explicit.toml"));
        }
        command
            .current_dir(workspace.path())
            .env("RUSTAIN_CONFIG_DIR", config.path())
            .env("RUSTAIN_DATA_DIR", data.path())
            .env_remove("RUSTAIN_PROFILE")
            .env_remove("RUSTAIN_ROOMS__ENABLED")
            .env_remove("RUSTAIN_ROOMS__OPERATOR")
            .env_remove("RUSTAIN_ROOMS__AGENT")
            .env_remove("RUSTAIN_ROOMS__DOMAIN")
            // The default operator label is the account's, never the environment's.
            .env("USER", ENV_USER)
            .env("LOGNAME", ENV_USER);
        for (name, value) in &self.vars {
            command.env(name, value);
        }
        if let Some(value) = self.env {
            command.env("RUSTAIN_ROOMS__ENABLED", value);
        }
        command.args(["config", "show", "--json"]).output().unwrap()
    }

    /// The `rooms` table `config show` prints; the run must succeed. Only the switch and the
    /// three labels are displayed.
    fn rooms(&self) -> serde_json::Map<String, serde_json::Value> {
        let output = self.run();
        assert!(output.status.success(), "{}", text(&output));
        let shown: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let rooms = shown["rooms"].as_object().expect("a rooms table").clone();
        let mut keys: Vec<_> = rooms.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["agent", "domain", "enabled", "operator"]);
        rooms
    }

    /// The `rooms.enabled` value `config show` prints; the run must succeed.
    fn enabled(&self) -> bool {
        self.rooms()["enabled"].as_bool().expect("a boolean")
    }

    /// The three labels `config show` prints, as (operator, agent, domain).
    fn labels(&self) -> (String, String, String) {
        let rooms = self.rooms();
        let label = |key: &str| rooms[key].as_str().expect("a string").to_owned();
        (label("operator"), label("agent"), label("domain"))
    }
}

fn write(root: &TempDir, relative: &str, content: &str) {
    let path = root.path().join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn text(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    format!("{stdout}{}", String::from_utf8_lossy(&output.stderr))
}

#[test]
fn rooms_are_off_when_no_layer_sets_the_key() {
    assert!(!Setup::new().enabled());
}

#[test]
fn each_trusted_source_alone_turns_rooms_on() {
    for (name, setup) in [
        ("user", Setup::new().user(ON)),
        ("environment", Setup::new().env("true")),
        ("-c", Setup::new().flag("true")),
        ("explicit file", Setup::new().file(ON)),
    ] {
        assert!(setup.enabled(), "{name}");
    }
}

#[test]
fn the_highest_trusted_layer_wins_in_both_directions_false_included() {
    let cases = [
        (
            "env off over user on",
            Setup::new().user(ON).env("false"),
            false,
        ),
        (
            "env on over user off",
            Setup::new().user(OFF).env("true"),
            true,
        ),
        (
            "file off over user on",
            Setup::new().user(ON).file(OFF),
            false,
        ),
        (
            "file on over user off",
            Setup::new().user(OFF).file(ON),
            true,
        ),
        (
            "env off over file on",
            Setup::new().file(ON).env("false"),
            false,
        ),
        (
            "env on over file off",
            Setup::new().file(OFF).env("true"),
            true,
        ),
        (
            "-c off over env on",
            Setup::new().env("true").flag("false"),
            false,
        ),
        (
            "-c on over env off",
            Setup::new().env("false").flag("true"),
            true,
        ),
        (
            "-c off over every other layer on",
            Setup::new().user(ON).file(ON).env("true").flag("false"),
            false,
        ),
        (
            "a file without the key leaves the user's choice",
            Setup::new().user(ON).file("log_level = \"info\"\n"),
            true,
        ),
    ];
    for (name, setup, expected) in cases {
        assert_eq!(setup.enabled(), expected, "{name}");
    }
}

#[test]
fn untrusted_layers_alone_cannot_turn_rooms_on() {
    for (name, setup) in [
        ("workspace", Setup::new().workspace(ON)),
        ("local override", Setup::new().local(ON_JSON)),
        ("profile", Setup::new().profile(ON_PROFILE)),
    ] {
        assert!(!setup.enabled(), "{name}");
    }
}

#[test]
fn untrusted_layers_cannot_override_the_operators_choice() {
    let cases = [
        (
            "workspace off vs user on",
            Setup::new().user(ON).workspace(OFF),
            true,
        ),
        (
            "local off vs user on",
            Setup::new().user(ON).local(OFF_JSON),
            true,
        ),
        (
            "profile off vs user on",
            Setup::new().user(ON).profile(OFF_PROFILE),
            true,
        ),
        (
            "workspace on vs user off",
            Setup::new().user(OFF).workspace(ON),
            false,
        ),
        (
            "local on vs user off",
            Setup::new().user(OFF).local(ON_JSON),
            false,
        ),
        (
            "profile on vs user off",
            Setup::new().user(OFF).profile(ON_PROFILE),
            false,
        ),
        (
            "workspace on vs env off",
            Setup::new().env("false").workspace(ON),
            false,
        ),
        (
            "two on vs env off",
            Setup::new().env("false").workspace(ON).local(ON_JSON),
            false,
        ),
    ];
    for (name, setup, expected) in cases {
        assert_eq!(setup.enabled(), expected, "{name}");
    }
}

#[test]
fn an_explicitly_named_workspace_file_is_refused_and_a_safe_copy_is_accepted() {
    let config = tempfile::tempdir_in(env!("HOME")).unwrap();
    let data = tempfile::tempdir_in(env!("HOME")).unwrap();
    write(&config, "config.toml", "");
    let workspace = tempfile::tempdir().unwrap();
    write(&workspace, "rooms.toml", ON);
    let run = |file: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_rustain"))
            .current_dir(workspace.path())
            .env("RUSTAIN_CONFIG_DIR", config.path())
            .env("RUSTAIN_DATA_DIR", data.path())
            .env_remove("RUSTAIN_PROFILE")
            .env_remove("RUSTAIN_ROOMS__ENABLED")
            .arg("--config-file")
            .arg(file)
            .args(["config", "show", "--json"])
            .output()
            .unwrap()
    };

    let inside = workspace.path().join("rooms.toml");
    let refused = run(&inside);
    assert_eq!(refused.status.code(), Some(2), "{}", text(&refused));
    assert!(text(&refused).contains(EXPOSED));
    assert!(!String::from_utf8_lossy(&refused.stdout).contains("rooms"));

    let safe = tempfile::tempdir_in(env!("HOME")).unwrap();
    let copy = safe.path().join("rooms.toml");
    std::fs::copy(&inside, &copy).unwrap();
    let accepted = run(&copy);
    assert!(accepted.status.success(), "{}", text(&accepted));
    let shown: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
    assert_eq!(shown["rooms"]["enabled"], true);
}

#[test]
fn a_malformed_ignored_value_neither_breaks_startup_nor_appears_in_output() {
    let table = format!("[rooms]\nenabled = \"{SENTINEL}\"\nbogus = \"{SENTINEL}\"\n");
    let scalar = format!("rooms = \"{SENTINEL}\"\n");
    let local = format!(r#"{{"rooms":{{"enabled":"{SENTINEL}"}}}}"#);
    let profile = format!("[overrides.rooms]\nenabled = \"{SENTINEL}\"\n");
    for (name, ignored) in [
        ("workspace table", Setup::new().workspace(&table)),
        ("workspace scalar", Setup::new().workspace(&scalar)),
        ("local override", Setup::new().local(&local)),
        ("profile", Setup::new().profile(&profile)),
    ] {
        let output = ignored.run();
        assert!(output.status.success(), "{name}: {}", text(&output));
        assert!(!text(&output).contains(SENTINEL), "{name}");
        assert!(!ignored.enabled(), "{name}");
    }
}

#[test]
fn a_malformed_winning_trusted_value_fails_safely_without_echoing_it() {
    let user = format!("[rooms]\nenabled = \"{SENTINEL}\"\n");
    let flag = format!("\"{SENTINEL}\"");
    for (name, setup) in [
        ("user", Setup::new().user(&user)),
        ("environment", Setup::new().env(SENTINEL)),
        ("-c", Setup::new().flag(&flag)),
    ] {
        let output = setup.run();
        assert!(!output.status.success(), "{name}: {}", text(&output));
        assert!(!text(&output).contains(SENTINEL), "{name}");
    }
}

/// What the system reports as the account of the effective user (the process runs as it).
fn account() -> String {
    match Command::new("id").arg("-un").output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => "operator".to_owned(),
    }
}

fn labels(operator: &str, agent: &str, domain: &str) -> (String, String, String) {
    (operator.to_owned(), agent.to_owned(), domain.to_owned())
}

#[test]
fn the_labels_default_to_the_account_agent_and_general() {
    let account = account();
    assert_ne!(
        account, ENV_USER,
        "the fixture would not tell the sources apart"
    );
    assert_eq!(Setup::new().labels(), labels(&account, "agent", "general"));
}

#[test]
fn each_trusted_layer_sets_the_labels_and_each_key_is_resolved_on_its_own() {
    let user = "[rooms]\noperator = \"Kira\"\nagent = \"scribe\"\ndomain = \"docs\"\n";
    let file = "[rooms]\ndomain = \"ops\"\n";
    let cases = [
        (
            "user",
            Setup::new().user(user),
            labels("Kira", "scribe", "docs"),
        ),
        (
            "environment over user, one key",
            Setup::new()
                .user(user)
                .var("RUSTAIN_ROOMS__OPERATOR", "Mina"),
            labels("Mina", "scribe", "docs"),
        ),
        (
            "explicit file over user, one key",
            Setup::new().user(user).file(file),
            labels("Kira", "scribe", "ops"),
        ),
        (
            "-c over environment and file",
            Setup::new()
                .user(user)
                .file(file)
                .var("RUSTAIN_ROOMS__AGENT", "env-agent")
                .setting("rooms.agent=writer"),
            labels("Kira", "writer", "ops"),
        ),
        (
            "a layer without the key leaves the lower one",
            Setup::new().user(user).file("log_level = \"info\"\n"),
            labels("Kira", "scribe", "docs"),
        ),
    ];
    for (name, setup, expected) in cases {
        assert_eq!(setup.labels(), expected, "{name}");
    }
}

#[test]
fn untrusted_layers_cannot_set_the_labels() {
    let workspace = "[rooms]\noperator = \"ws\"\nagent = \"ws\"\ndomain = \"ws\"\n";
    let local = r#"{"rooms":{"operator":"local","agent":"local","domain":"local"}}"#;
    let profile = "[overrides.rooms]\noperator = \"profile\"\nagent = \"profile\"\n";
    let user = "[rooms]\noperator = \"Kira\"\n";
    let account = account();
    for (name, setup, operator) in [
        (
            "workspace",
            Setup::new().workspace(workspace),
            account.as_str(),
        ),
        (
            "local override",
            Setup::new().local(local),
            account.as_str(),
        ),
        ("profile", Setup::new().profile(profile), account.as_str()),
        (
            "workspace over user",
            Setup::new().user(user).workspace(workspace),
            "Kira",
        ),
        (
            "local over user",
            Setup::new().user(user).local(local),
            "Kira",
        ),
        (
            "profile over user",
            Setup::new().user(user).profile(profile),
            "Kira",
        ),
    ] {
        assert_eq!(
            setup.labels(),
            labels(operator, "agent", "general"),
            "{name}"
        );
    }
}

#[test]
fn an_invalid_label_is_a_configuration_error_naming_the_key_and_never_the_value() {
    let long = "x".repeat(41);
    let bad_toml = |key: &str, value: &str| format!("[rooms]\n{key} = {value}\n");
    let cases = [
        (
            "operator",
            "line separator",
            bad_toml("operator", &format!("\"{SENTINEL}\\u2028\"")),
        ),
        (
            "agent",
            "direction override",
            bad_toml("agent", &format!("\"{SENTINEL}\\u202e\"")),
        ),
        (
            "domain",
            "zero-width only",
            bad_toml("domain", "\"\\u200b\""),
        ),
        ("operator", "empty", bad_toml("operator", "\"\"")),
        (
            "agent",
            "over 40 bytes",
            bad_toml("agent", &format!("\"{long}{SENTINEL}\"")),
        ),
        ("domain", "a boolean", bad_toml("domain", "true")),
        (
            "operator",
            "a table",
            "[rooms.operator]\nx = 1\n".to_owned(),
        ),
    ];
    for (key, what, user) in &cases {
        let output = Setup::new().user(user).run();
        let shown = text(&output);
        assert!(!output.status.success(), "{key} {what}: {shown}");
        assert!(
            shown.contains(&format!("rooms.{key}")),
            "{key} {what}: {shown}"
        );
        assert!(!shown.contains(SENTINEL), "{key} {what}: {shown}");
        assert!(!shown.contains(&long), "{key} {what}: {shown}");
    }
    // The same through the environment and `-c`.
    // (an edge whitespace character would be trimmed by the environment reader: keep it inside)
    let unsafe_text = format!("{SENTINEL}\u{2028}x");
    let output = Setup::new()
        .var("RUSTAIN_ROOMS__OPERATOR", &unsafe_text)
        .run();
    let shown = text(&output);
    assert!(!output.status.success(), "{shown}");
    assert!(
        shown.contains("rooms.operator") && !shown.contains(SENTINEL),
        "{shown}"
    );
    let output = Setup::new().setting("rooms.agent=\"\"").run();
    assert!(!output.status.success(), "{}", text(&output));
    // The environment types its values: a number is not a text label.
    let output = Setup::new().var("RUSTAIN_ROOMS__DOMAIN", "1234").run();
    let shown = text(&output);
    assert!(!output.status.success(), "{shown}");
    assert!(
        shown.contains("rooms.domain") && !shown.contains("1234"),
        "{shown}"
    );
    // A malformed label in an ignored layer neither breaks startup nor appears.
    let ignored = format!("[rooms]\noperator = \"{SENTINEL}\\u2028\"\n");
    let output = Setup::new().workspace(&ignored).run();
    assert!(output.status.success(), "{}", text(&output));
    assert!(!text(&output).contains(SENTINEL));
}
