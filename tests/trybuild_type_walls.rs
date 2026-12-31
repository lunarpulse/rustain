//! Compile-time type walls. Each `compile_fail` case is compiled against the `rustain`
//! library this test binary links, so a case costs milliseconds, not another build of the
//! crate and its dependencies.
//!
//! Every `compile_fail` case has a `pass` twin over the same types, so the only
//! failure cause is the forbidden construct. The twins are modules of this binary, which
//! sees `rustain` from outside the crate, as the failing cases do. The walls:
//!
//! - Story 14.3 AC5 — `Window<SpokeHandle>` carries no body (E0609).
//! - Story 14.3 AC6 — `DrillBody` is opaque outside the crate (E0616).
//! - Story 14.6 AC4 — `OwnershipKind::Self_` cannot be forged (E0423).
//! - Story 14.6 AC4 / AI-12.3 — `OwnershipKind` does not implement `Deserialize`: a
//!   compile-pass assertion whose marker would turn ambiguous if it did.
//! - Story 17.1a AC1 — the `AgentId` field is sealed (E0423).
//! - Story 17.3a AC1 — `ExecutionSandbox` is a sibling of `IsolationProvider` (E0308).
//! - Story 26.2 W8 — the pairing storage is private to `peer_authority` (E0603, E0432).
//!
//! Feature independence: none of the named items, and none of the lists the
//! diagnostics print, is behind `cfg(feature)`, so the snapshots do not change with
//! the feature set.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Declares each pass twin as a module and lists it beside its `compile_fail` case
/// (`None` for a compile-pass assertion). Paths are relative to `tests/`.
macro_rules! walls {
    ($($twin:ident: $pass:literal => $fail:expr;)*) => {
        $(
            #[path = $pass]
            mod $twin;
        )*

        const WALLS: &[(&str, Option<&str>)] = &[$((concat!("tests/", $pass), $fail)),*];

        #[test]
        fn pass_twins_compile_and_run() {
            $($twin::main();)*
        }
    };
}

walls! {
    inline_body: "trybuild/orchestration/inline_body_pass.rs"
        => Some("tests/trybuild/orchestration/inline_body_fails.rs");
    drill_body: "trybuild/orchestration/drill_body_tui_pass.rs"
        => Some("tests/trybuild/orchestration/drill_body_domain_fails.rs");
    self_match: "trybuild/ownership/self_match_pass.rs"
        => Some("tests/trybuild/ownership/self_construct_fails.rs");
    domain_kind_not_deserializable: "trybuild/ownership/domain_kind_not_deserializable.rs"
        => None;
    agent_id_field_sealed: "trybuild/identity/agent_id_field_sealed_pass.rs"
        => Some("tests/trybuild/identity/agent_id_field_sealed_fails.rs");
    sandbox_sibling: "trybuild/execution_sandbox/sibling_pass.rs"
        => Some("tests/trybuild/execution_sandbox/sibling_fails.rs");
    // Story 26.2 W8 — the storage behind `peer_authority` is private: a raw storage import,
    // a renamed alias of it, a transaction called through its path, its former public path
    // and the private journal type itself all fail to compile; the exposed boundary (the
    // typed `Pairings` handle) compiles (`boundary_pass`).
    boundary: "trybuild/peer_authority/boundary_pass.rs"
        => Some("tests/trybuild/peer_authority/raw_module_import_fails.rs");
    raw_module_alias: "trybuild/peer_authority/raw_module_alias_pass.rs"
        => Some("tests/trybuild/peer_authority/raw_module_alias_fails.rs");
    raw_transaction_call: "trybuild/peer_authority/raw_transaction_call_pass.rs"
        => Some("tests/trybuild/peer_authority/raw_transaction_call_fails.rs");
    removed_public_path: "trybuild/peer_authority/removed_public_path_pass.rs"
        => Some("tests/trybuild/peer_authority/removed_public_path_fails.rs");
    journal_handle: "trybuild/peer_authority/journal_handle_pass.rs"
        => Some("tests/trybuild/peer_authority/journal_handle_fails.rs");
}

/// The `rustain` library this binary links: Cargo names it when asked for the same build.
/// A different profile, target or target directory is refused, not tested instead.
fn linked_library() -> PathBuf {
    let deps = std::env::current_exe()
        .expect("this binary's path")
        .parent()
        .expect("deps directory")
        .to_path_buf();
    let features: Vec<&str> = rustain::infrastructure::build_info::features()
        .iter()
        .filter(|feature| feature.built)
        .map(|feature| feature.name)
        .collect();
    let mut cargo = Command::new(env!("CARGO"));
    // Cargo sets these for a running test. Build scripts of dependencies watch some of them,
    // so passing them on would rebuild those dependencies and everything above them.
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text == "OUT_DIR"
            || text.starts_with("CARGO_PKG_")
            || text.starts_with("CARGO_MANIFEST_")
        {
            cargo.env_remove(&name);
        }
    }
    let out = cargo
        .args([
            "test",
            "--locked",
            "--offline",
            "--test",
            "core",
            "--no-run",
        ])
        .args(["--message-format=json", "--features", &features.join(",")])
        .args((!cfg!(feature = "default")).then_some("--no-default-features"))
        .args((!cfg!(debug_assertions)).then_some("--release"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let library = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact"
                && message["target"]["name"] == "rustain"
                && message["target"]["kind"][0] == "lib"
        })
        .flat_map(|message| message["filenames"].as_array().cloned().unwrap_or_default())
        .filter_map(|file| file.as_str().map(PathBuf::from))
        .find(|file| file.extension().is_some_and(|ext| ext == "rlib"))
        .expect("cargo reports the rustain library");
    assert_eq!(
        library.parent(),
        Some(deps.as_path()),
        "the walls must check the library this test binary links"
    );
    library
}

/// A diagnostic without what moves when unrelated code does: the gutter, positions inside
/// `src/`, and the closing summary.
fn essence(diagnostic: &str) -> Vec<String> {
    diagnostic
        .lines()
        .take_while(|line| !line.starts_with("error: aborting due to"))
        .map(|line| {
            let line = line
                .trim_start()
                .trim_start_matches(|c: char| c.is_ascii_digit());
            let line = line.trim();
            match line
                .strip_prefix("--> src/")
                .and_then(|at| at.split_once(".rs"))
            {
                Some((file, _)) => format!("--> src/{file}.rs"),
                None => line.to_owned(),
            }
        })
        .filter(|line| !line.is_empty())
        .collect()
}

#[test]
fn compile_time_type_walls() {
    let library = linked_library();
    // Another compiler than the library's fails every case (E0514), so a wrong one is loud.
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let scratch = tempfile::tempdir().expect("scratch directory");
    let mut broken = Vec::new();
    for case in WALLS.iter().filter_map(|(_, compile_fail)| *compile_fail) {
        let out = Command::new(&rustc)
            .args([
                "--edition",
                "2024",
                "--crate-type",
                "bin",
                "--crate-name",
                "wall",
            ])
            .args([
                "--emit=metadata",
                "--diagnostic-width=140",
                "-A",
                "dead_code",
                "-o",
            ])
            .arg(scratch.path().join("wall.rmeta"))
            .arg("--extern")
            .arg(format!("rustain={}", library.display()))
            .arg("-L")
            .arg(format!(
                "dependency={}",
                library.parent().expect("deps directory").display()
            ))
            .arg(case)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("rustc runs");
        let actual = String::from_utf8_lossy(&out.stderr);
        let snapshot = case.replace(".rs", ".stderr");
        let expected =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(&snapshot))
                .unwrap_or_else(|e| panic!("{snapshot}: {e}"));
        if out.status.success() {
            broken.push(format!("{case} compiles, but must not"));
        } else if essence(&actual) != essence(&expected) {
            broken.push(format!(
                "{case} fails differently from {snapshot}:\n{actual}"
            ));
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n\n"));
}

fn collect(dir: &Path, root: &Path, rs: &mut BTreeSet<String>, stderr: &mut BTreeSet<String>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {dir:?}: {e}"));
    for entry in entries {
        let path: PathBuf = entry.expect("dir entry").path();
        if path.is_dir() {
            collect(&path, root, rs, stderr);
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .expect("under manifest dir")
            .to_string_lossy()
            .replace('\\', "/");
        match path.extension().and_then(|e| e.to_str()) {
            Some("rs") => {
                rs.insert(rel);
            }
            Some("stderr") => {
                stderr.insert(rel);
            }
            _ => panic!("unexpected file under tests/trybuild: {rel}"),
        }
    }
}

/// `WALLS` lists every `tests/trybuild/**/*.rs` exactly once, each `compile_fail`
/// has its `.stderr`, and no other `.stderr` exists (an orphan snapshot is dead weight).
#[test]
fn every_trybuild_fixture_is_listed_once() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (mut on_disk, mut snapshots) = (BTreeSet::new(), BTreeSet::new());
    collect(
        &root.join("tests/trybuild"),
        root,
        &mut on_disk,
        &mut snapshots,
    );

    let mut listed = Vec::new();
    let mut expected_snapshots = BTreeSet::new();
    for (pass, compile_fail) in WALLS {
        listed.push((*pass).to_string());
        if let Some(case) = compile_fail {
            listed.push((*case).to_string());
            expected_snapshots.insert(case.replace(".rs", ".stderr"));
        }
    }
    let unique: BTreeSet<String> = listed.iter().cloned().collect();
    assert_eq!(
        unique.len(),
        listed.len(),
        "a fixture is listed twice in WALLS: {listed:?}"
    );
    assert_eq!(unique, on_disk, "WALLS and tests/trybuild/**/*.rs differ");
    assert_eq!(
        snapshots, expected_snapshots,
        "`.stderr` files must exist for exactly the compile_fail cases"
    );
}
