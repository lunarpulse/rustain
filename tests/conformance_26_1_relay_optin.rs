//! Story 26.1, AC7 — default-build half: the shipped default build cannot serve
//! a relay, and starting a relay is only ever the explicit `relay serve` verb.
//!
//! The relay-build half is `relay_serving_remains_opt_in_in_a_relay_build` in
//! `conformance_p2p_relay_admission.rs`. The NFR9 shipped-size ceiling is
//! measured at the release boundary (`nightly-proofs`), not by a per-story
//! release build, and this story's code adds no dependency to the default tree.

#![cfg(not(feature = "relay-server"))]

use std::process::{Command, Stdio};

fn rustain(args: &[&str], cwd: &std::path::Path, data: &std::path::Path) -> std::process::Output {
    std::fs::write(data.join("config.toml"), "").expect("config.toml");
    Command::new(env!("CARGO_BIN_EXE_rustain"))
        .args(args)
        .current_dir(cwd)
        .env("RUSTAIN_DATA_DIR", data)
        .env("RUSTAIN_CONFIG_DIR", data)
        .env("RUSTAIN_LOG_PATH", data.join("rustain.log"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run rustain")
}

/// A build without the `relay-server` feature cannot serve, whatever the
/// operator chose, and says why; the text-only unit still renders and its open
/// variant still carries the warning.
#[test]
fn relay_serving_remains_opt_in() {
    let workspace = tempfile::tempdir().expect("workspace");
    let data = tempfile::tempdir_in(std::env::var("HOME").expect("HOME")).expect("data");
    for choice in [
        vec!["--open"],
        vec!["--admission-workspace", workspace.path().to_str().unwrap()],
    ] {
        let mut args = vec!["relay", "serve", "--dev"];
        args.extend(choice.iter().copied());
        let out = rustain(&args, workspace.path(), data.path());
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{args:?}: {text}");
        assert!(text.contains("relay-server"), "{args:?}: {text}");
        assert!(!text.contains("relay listening"), "{args:?}: {text}");
    }
    // Nothing starts a relay without the verb.
    for args in [vec!["--version"], vec!["peer", "list"]] {
        let out = rustain(&args, workspace.path(), data.path());
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("relay listening"),
            "{args:?}"
        );
    }
    // The unit renders in every build and keeps the explicit choice.
    let out = rustain(
        &[
            "relay",
            "serve",
            "--print-service-unit",
            "--http-addr",
            "0.0.0.0:80",
            "--https-addr",
            "0.0.0.0:443",
            "--hostname",
            "relay.example",
            "--cert",
            "/etc/rustain/relay.crt",
            "--key",
            "/etc/rustain/relay.key",
            "--open",
        ],
        workspace.path(),
        data.path(),
    );
    assert!(out.status.success());
    let unit = String::from_utf8_lossy(&out.stdout);
    assert!(unit.contains("# WARNING: open relay"), "{unit}");
    assert!(
        unit.lines()
            .any(|line| line.starts_with("ExecStart=") && line.ends_with(" --open")),
        "{unit}"
    );
}
