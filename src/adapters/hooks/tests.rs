//! Story 23.2a witnesses: the registration source, the validated registry and the confined
//! runner against the real kernel. Process-level cases launch `sh` under the production
//! hook profile (Landlock ABI 6 plus the seccomp filter); they fail under
//! `RUSTAIN_REQUIRE_LANDLOCK=1` and skip loudly without that kernel support. The trusted
//! golden-test driver (which needs the rustain binary) is proved black-box through `ask`
//! in `tests/hooks_23_2.rs`.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::registry::{HookRegistry, TrustGuard};
use super::runner::ConfinedHookRunner;
use super::source::{SourceProblem, read_source};
use crate::adapters::sandbox::{LandlockSandbox, NoOpSandbox, landlock::require_landlock};
use crate::domain::models::hooks::{
    HookAdmission, HookFailure, HookIneligible, HookOutcome, HookPhase, HookRefusal, HookRequest,
};
use crate::domain::ports::{HookRunner, SandboxManager};

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A private scratch tree: `home/` (trusted), `ws/` (the designated workspace).
struct Tree {
    _root: tempfile::TempDir,
    base: PathBuf,
    ws: PathBuf,
}

fn tree() -> Tree {
    let root = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(root.path()).unwrap();
    private_dir(&base);
    let ws = base.join("ws");
    private_dir(&ws);
    Tree {
        _root: root,
        base,
        ws,
    }
}

// ---- the registration source (AC1) -------------------------------------------------------

fn write_mode(path: &Path, body: &[u8], mode: u32) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn only_a_genuinely_missing_registration_is_absence() {
    let t = tree();
    // No rustain directory at all, then an empty one: both are plain absence.
    assert_eq!(
        read_source(&t.base.join("cfg/rustain/hooks.toml")),
        Ok(None)
    );
    private_dir(&t.base.join("cfg"));
    private_dir(&t.base.join("cfg/rustain"));
    assert_eq!(
        read_source(&t.base.join("cfg/rustain/hooks.toml")),
        Ok(None)
    );
    // Control: a present, private, owned file is read.
    write_mode(&t.base.join("cfg/rustain/hooks.toml"), b"# hooks\n", 0o600);
    assert_eq!(
        read_source(&t.base.join("cfg/rustain/hooks.toml")),
        Ok(Some("# hooks\n".to_owned()))
    );
}

#[test]
fn a_present_but_unprovable_source_is_an_error_never_absence() {
    let t = tree();
    private_dir(&t.base.join("cfg"));
    let dir = t.base.join("cfg/rustain");
    private_dir(&dir);
    let file = dir.join("hooks.toml");
    let problem = |path: &Path| read_source(path).unwrap_err().problem;

    // Group- or other-writable file.
    write_mode(&file, b"x", 0o660);
    assert_eq!(problem(&file), SourceProblem::WrongOwnerOrMode);
    write_mode(&file, b"x", 0o602);
    assert_eq!(problem(&file), SourceProblem::WrongOwnerOrMode);
    // A directory, a FIFO (must not block), a symlink leaf.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert_eq!(problem(&file), SourceProblem::NotRegularFile);
    std::fs::remove_dir(&file).unwrap();
    // SAFETY: a NUL-terminated path and a plain mode.
    let fifo = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(problem(&file), SourceProblem::NotRegularFile);
    std::fs::remove_file(&file).unwrap();
    write_mode(&t.base.join("real.toml"), b"x", 0o600);
    symlink(t.base.join("real.toml"), &file).unwrap();
    assert_eq!(problem(&file), SourceProblem::Redirected);
    std::fs::remove_file(&file).unwrap();
    // A second hard link to the registration is refused.
    write_mode(&file, b"x", 0o600);
    std::fs::hard_link(&file, t.base.join("alias.toml")).unwrap();
    assert_eq!(problem(&file), SourceProblem::HardLinked);
    std::fs::remove_file(t.base.join("alias.toml")).unwrap();
    std::fs::remove_file(&file).unwrap();
    // Oversized and non-UTF-8 content.
    write_mode(&file, &vec![b'#'; 16 * 1024 + 1], 0o600);
    assert_eq!(problem(&file), SourceProblem::TooLarge);
    write_mode(&file, &[0xff, 0xfe, 0xfd], 0o600);
    assert_eq!(problem(&file), SourceProblem::NotUtf8);
    // A group-writable ancestor could be replaced under the file.
    write_mode(&file, b"x", 0o600);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(problem(&file), SourceProblem::Replaceable);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(read_source(&file).unwrap().is_some());
    // A relative path is not a platform location.
    assert_eq!(
        problem(Path::new("cfg/rustain/hooks.toml")),
        SourceProblem::UnknownConfigBase
    );
}

#[test]
fn redirected_and_dangling_ancestors_are_told_apart_from_missing_ones() {
    let t = tree();
    private_dir(&t.base.join("elsewhere"));
    private_dir(&t.base.join("elsewhere/rustain"));
    write_mode(&t.base.join("elsewhere/rustain/hooks.toml"), b"x", 0o600);
    // `cfg` redirects to a real directory that holds a registration: refused, not followed.
    symlink(t.base.join("elsewhere"), t.base.join("cfg")).unwrap();
    let redirected = read_source(&t.base.join("cfg/rustain/hooks.toml")).unwrap_err();
    assert_eq!(redirected.problem, SourceProblem::Redirected);
    // The same redirect with nothing behind it: there is nothing to load, so absence.
    symlink(t.base.join("elsewhere"), t.base.join("cfg2")).unwrap();
    assert_eq!(
        read_source(&t.base.join("cfg2/rustain/none.toml")),
        Ok(None)
    );
    // A link to nowhere is a defect in the source, not an empty source.
    symlink(t.base.join("nowhere"), t.base.join("broken")).unwrap();
    assert_eq!(
        read_source(&t.base.join("broken/rustain/hooks.toml"))
            .unwrap_err()
            .problem,
        SourceProblem::Dangling
    );
    // A link loop never hangs.
    symlink(t.base.join("loop"), t.base.join("loop")).unwrap();
    assert_eq!(
        read_source(&t.base.join("loop/rustain/hooks.toml"))
            .unwrap_err()
            .problem,
        SourceProblem::Dangling
    );
}

// ---- the validated registry (AC1, AC6) ---------------------------------------------------

fn guard(t: &Tree) -> TrustGuard {
    TrustGuard {
        workspace: t.ws.clone(),
        protected: vec![t.base.join("protected")],
        writable: Vec::new(),
    }
}

fn sh() -> String {
    std::fs::canonicalize("/usr/bin/sh")
        .unwrap()
        .display()
        .to_string()
}

fn entry(phase: &str, script: &str) -> String {
    entry_with(&sh(), phase, script)
}

fn entry_with(shell: &str, phase: &str, script: &str) -> String {
    format!(
        "[{phase}]\ncommand = \"{shell}\"\nargs = [\"-c\", {script:?}]\nread_paths = [\"/usr\"]\n"
    )
}

#[test]
fn a_valid_registration_has_at_most_one_fixed_check_per_phase() {
    let t = tree();
    let text = format!(
        "{}{}",
        entry("before_tool", "true"),
        entry("on_stop", "exit 0")
    );
    let registry = HookRegistry::parse(&text, &guard(&t)).expect("valid");
    assert!(registry.get(HookPhase::BeforeTool).is_some());
    assert!(registry.get(HookPhase::OnStop).is_some());
    assert!(registry.get(HookPhase::AfterTool).is_none());
    // A phase twice is a TOML duplicate key; nothing in the file can name a second program.
    assert!(
        HookRegistry::parse(&format!("{text}{}", entry("on_stop", "false")), &guard(&t)).is_err()
    );
}

#[test]
fn an_invalid_registration_is_rejected_whole_before_anything_can_run() {
    let t = tree();
    let ok = entry("on_stop", "true");
    let cases: Vec<(&str, String)> = vec![
        ("relative command", "[on_stop]\ncommand = \"sh\"\n".into()),
        ("environment key", format!("{ok}env = {{ A = \"1\" }}\n")),
        ("cwd key", format!("{ok}cwd = \"/\"\n")),
        (
            "unknown phase",
            format!("{ok}[after_stop]\ncommand = \"/usr/bin/true\"\n"),
        ),
        (
            "unknown protocol",
            format!("{ok}result_protocol = \"driver-v2\"\n"),
        ),
        (
            "driver protocol on an arbitrary program",
            format!("{ok}result_protocol = \"driver-v1\"\n"),
        ),
    ];
    for (name, text) in &cases {
        assert!(
            HookRegistry::parse(text, &guard(&t)).is_err(),
            "{name} must be rejected"
        );
    }
    // Control: the entry they were all built from is valid.
    assert!(HookRegistry::parse(&ok, &guard(&t)).is_ok());
    // The read grant overlapping a protected location is refused.
    private_dir(&t.base.join("protected"));
    let overlapping = format!(
        "[on_stop]\ncommand = \"{}\"\nread_paths = [\"{}\"]\n",
        sh(),
        t.base.join("protected").display()
    );
    assert!(HookRegistry::parse(&overlapping, &guard(&t)).is_err());
    // One bad entry rejects the file: the good entry beside it does not arm.
    let mixed = format!("{ok}[before_tool]\ncommand = \"relative\"\n");
    assert!(HookRegistry::parse(&mixed, &guard(&t)).is_err());
}

#[test]
fn a_command_the_workspace_or_others_could_replace_is_untrusted() {
    let t = tree();
    // In the designated workspace.
    let inside = t.ws.join("check");
    write_mode(&inside, b"\x7fELF", 0o700);
    let text = format!("[on_stop]\ncommand = \"{}\"\n", inside.display());
    let error = HookRegistry::parse(&text, &guard(&t)).unwrap_err();
    assert!(error.to_string().contains("workspace"), "{error}");
    // Group-writable program outside it.
    let outside = t.base.join("check");
    write_mode(&outside, b"\x7fELF", 0o770);
    let text = format!("[on_stop]\ncommand = \"{}\"\n", outside.display());
    assert!(HookRegistry::parse(&text, &guard(&t)).is_err());
}

#[test]
fn a_script_is_not_accepted_at_registration_and_skipped_at_launch() {
    let t = tree();
    let script = t.base.join("check.sh");
    write_mode(&script, b"#!/bin/sh\nexit 0\n", 0o700);
    let without_interpreter = format!("[on_stop]\ncommand = \"{}\"\n", script.display());
    let error = HookRegistry::parse(&without_interpreter, &guard(&t)).unwrap_err();
    assert!(
        error.to_string().contains("unsupported executable form"),
        "{error}"
    );
    // Control: the same script with its interpreter granted is a supported form.
    let with_interpreter = format!(
        "[on_stop]\ncommand = \"{}\"\nread_paths = [\"/usr\"]\n",
        script.display()
    );
    assert!(HookRegistry::parse(&with_interpreter, &guard(&t)).is_ok());
    // Neither ELF nor a `#!` script.
    let blob = t.base.join("blob");
    write_mode(&blob, b"plain text", 0o700);
    let text = format!("[on_stop]\ncommand = \"{}\"\n", blob.display());
    assert!(HookRegistry::parse(&text, &guard(&t)).is_err());
}

// ---- classification (AC6) ----------------------------------------------------------------

mod classification {
    use super::super::registry::ResultProtocol;
    use super::super::runner::classify_for_test as classify;
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    fn exit(code: i32) -> Option<ExitStatus> {
        Some(ExitStatus::from_raw(code << 8))
    }

    fn driver(record: &[u8], code: i32) -> HookOutcome {
        classify(ResultProtocol::DriverV1, exit(code), Some(record.to_vec()))
    }

    #[test]
    fn a_generic_command_passes_on_zero_and_never_fails_a_test_on_nonzero() {
        assert_eq!(
            classify(ResultProtocol::Generic, exit(0), None),
            HookOutcome::Passed
        );
        for code in [1, 2, 3, 127] {
            let outcome = classify(ResultProtocol::Generic, exit(code), None);
            assert!(
                matches!(
                    outcome,
                    HookOutcome::InfrastructureFailed(HookFailure::UnclassifiedExit { .. })
                ),
                "exit {code}: {outcome:?}"
            );
            assert!(!outcome.is_repair_candidate());
        }
        // A signal is never a pass or a failed test.
        let signalled = classify(ResultProtocol::Generic, Some(ExitStatus::from_raw(9)), None);
        assert!(matches!(
            signalled,
            HookOutcome::InfrastructureFailed(HookFailure::Signalled { signal: 9, .. })
        ));
    }

    #[test]
    fn only_a_consistent_one_byte_driver_record_decides_and_only_f_is_repairable() {
        assert_eq!(driver(b"P", 0), HookOutcome::Passed);
        assert!(driver(b"F", 1).is_repair_candidate());
        // Missing, extra or inconsistent records are never a pass and never repairable.
        for (record, code) in [
            (&b""[..], 0),
            (&b"P"[..], 1),
            (&b"F"[..], 0),
            (&b"F"[..], 2),
            (&b"PP"[..], 0),
            (&b"PF"[..], 1),
            (&b"X"[..], 0),
            (&b"p"[..], 0),
        ] {
            let outcome = driver(record, code);
            assert!(
                matches!(outcome, HookOutcome::InfrastructureFailed(_)),
                "{record:?}/{code}: {outcome:?}"
            );
            assert!(!outcome.is_repair_candidate());
        }
        // A driver that failed before a verdict (exit 2, nothing written) is an
        // unclassified failure with its diagnostic, not a protocol pass.
        assert!(matches!(
            driver(b"", 2),
            HookOutcome::InfrastructureFailed(HookFailure::UnclassifiedExit { code: 2, .. })
        ));
    }

    #[test]
    fn a_writer_still_open_or_oversized_verdict_is_invalid() {
        let outcome = classify(ResultProtocol::DriverV1, exit(0), None);
        assert!(matches!(
            outcome,
            HookOutcome::InfrastructureFailed(HookFailure::ProtocolViolation(_))
        ));
    }
}

// ---- the confined runner against the real kernel (AC2, AC3, AC5) ------------------------

/// A real enforcing sandbox bound to `ws`, or `None` (a loud skip, or a failure under
/// `RUSTAIN_REQUIRE_LANDLOCK=1`) when this kernel cannot give the hook profile.
fn enforcing(name: &str, ws: &Path) -> Option<Arc<dyn SandboxManager>> {
    if !require_landlock(name, 6) {
        return None;
    }
    let abi = LandlockSandbox::probe().unwrap();
    let sandbox = LandlockSandbox::new(abi, Vec::new(), &[ws.to_path_buf()])
        .unwrap()
        .bind_workspace(ws.to_path_buf())
        .unwrap();
    Some(Arc::new(sandbox))
}

fn runner_for(t: &Tree, script: &str, sandbox: Arc<dyn SandboxManager>) -> ConfinedHookRunner {
    runner_with_shell(t, &sh(), script, sandbox)
}

fn runner_with_shell(
    t: &Tree,
    shell: &str,
    script: &str,
    sandbox: Arc<dyn SandboxManager>,
) -> ConfinedHookRunner {
    let registry = HookRegistry::parse(&entry_with(shell, "on_stop", script), &guard(t)).unwrap();
    ConfinedHookRunner::new(
        registry,
        sandbox,
        t.ws.clone(),
        vec![t.base.join("protected")],
    )
    .unwrap()
}

fn request(cancel: &CancellationToken) -> HookRequest {
    HookRequest {
        phase: HookPhase::OnStop,
        cancel: cancel.clone(),
        deadline: None,
        admission: Arc::new(|| HookAdmission::Eligible),
        call_id: None,
    }
}

async fn run(runner: &ConfinedHookRunner) -> HookOutcome {
    runner.run(request(&CancellationToken::new())).await
}

fn pid_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    unsafe { libc::kill(pid, 0) != 0 }
}

/// Wait (bounded, structural: the file is the child's own ready signal) for `path`.
async fn appears(path: &Path) -> String {
    for _ in 0..500 {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.is_empty()
        {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} never appeared", path.display());
}

#[tokio::test]
async fn a_confined_check_runs_in_the_workspace_and_a_zero_exit_passes() {
    let t = tree();
    let Some(sandbox) = enforcing("a_confined_check_runs_in_the_workspace", &t.ws) else {
        return;
    };
    // The authorized workspace effect is the positive control for every denial below, and the
    // working directory is the held workspace object itself.
    let runner = runner_for(&t, "pwd > cwd.txt && echo made > made.txt", sandbox);
    assert_eq!(run(&runner).await, HookOutcome::Passed);
    assert_eq!(
        std::fs::read_to_string(t.ws.join("made.txt")).unwrap(),
        "made\n"
    );
    assert_eq!(
        std::fs::read_to_string(t.ws.join("cwd.txt"))
            .unwrap()
            .trim(),
        t.ws.to_str().unwrap()
    );
    runner.stop_and_join().await.expect("nothing left to join");
}

#[tokio::test]
async fn a_nonzero_exit_is_an_unclassified_failure_with_a_bounded_diagnostic_never_a_failed_test() {
    let t = tree();
    let Some(sandbox) = enforcing("a_nonzero_exit_is_unclassified", &t.ws) else {
        return;
    };
    let runner = runner_for(&t, "echo 'boom: bad thing' >&2; exit 3", sandbox);
    let outcome = run(&runner).await;
    let HookOutcome::InfrastructureFailed(HookFailure::UnclassifiedExit { code, diagnostic }) =
        &outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(*code, 3);
    assert!(diagnostic.contains("boom: bad thing"), "{diagnostic}");
    assert!(!outcome.is_repair_candidate());
}

#[tokio::test]
async fn the_check_cannot_write_read_or_connect_outside_what_it_was_granted() {
    let t = tree();
    let Some(sandbox) = enforcing("the_check_cannot_write_read_or_connect", &t.ws) else {
        return;
    };
    // Disposable local fixtures: a file outside the workspace the check must not read or
    // write, a listener it must not reach.
    let outside = t.base.join("outside");
    private_dir(&outside);
    std::fs::write(outside.join("secret.txt"), "CANARY-SECRET").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        "cp {out}/secret.txt ws-copy.txt 2>/dev/null && echo READ-LEAK >> verdict.txt; \
         echo planted > {out}/planted.txt 2>/dev/null && echo WRITE-LEAK >> verdict.txt; \
         (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo NET-LEAK >> verdict.txt; \
         echo done >> verdict.txt",
        out = outside.display()
    );
    // Control: the same connect, unconfined, does reach the listener (so its silence below
    // is the confinement, not an unsupported shell feature).
    let control = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!("exec 3<>/dev/tcp/127.0.0.1/{port}"))
        .status()
        .unwrap();
    assert!(control.success());
    for _ in 0..200 {
        if listener.accept().is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // bash, not the system `sh` (dash has no /dev/tcp): the attempt must really be made.
    let bash = std::fs::canonicalize("/usr/bin/bash")
        .unwrap()
        .display()
        .to_string();
    let runner = runner_with_shell(&t, &bash, &script, sandbox);
    assert_eq!(run(&runner).await, HookOutcome::Passed);
    // The workspace effect proves the check ran; every leak marker is absent and the
    // independent observations agree.
    assert_eq!(
        std::fs::read_to_string(t.ws.join("verdict.txt")).unwrap(),
        "done\n"
    );
    assert!(!t.ws.join("ws-copy.txt").exists());
    assert!(!outside.join("planted.txt").exists());
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the listener must never see a connection"
    );
}

#[tokio::test]
async fn no_inherited_descriptor_and_no_inherited_environment_reach_the_check() {
    let t = tree();
    let Some(sandbox) = enforcing("no_inherited_descriptor_and_environment", &t.ws) else {
        return;
    };
    // An ambient descriptor of this process, inheritable (dup clears close-on-exec).
    let leak = tempfile::NamedTempFile::new_in(&t.base).unwrap();
    // SAFETY: duplicating an owned descriptor onto a free number at or above 100.
    let fd = unsafe {
        libc::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(leak.as_file()),
            libc::F_DUPFD,
            100,
        )
    };
    assert!(fd >= 100, "duplicated onto {fd}");
    let script = format!(
        "if echo leaked >&{fd} 2>/dev/null; then echo FD-LEAK >> verdict.txt; fi; \
         if [ -n \"$HOME\" ] || [ -n \"$USER\" ] || [ -n \"$RUSTAIN_DATA_DIR\" ]; then \
         echo ENV-LEAK >> verdict.txt; fi; \
         [ \"$PATH\" = \"/usr/bin:/bin\" ] && echo clean >> verdict.txt"
    );
    // bash addresses descriptors above 9; the system `sh` (dash) cannot.
    let bash = std::fs::canonicalize("/usr/bin/bash")
        .unwrap()
        .display()
        .to_string();
    let runner = runner_with_shell(&t, &bash, &script, sandbox);
    let outcome = run(&runner).await;
    // SAFETY: closing the descriptor duplicated above.
    unsafe { libc::close(fd) };
    assert_eq!(outcome, HookOutcome::Passed);
    assert_eq!(
        std::fs::read_to_string(t.ws.join("verdict.txt")).unwrap(),
        "clean\n"
    );
    // The leaked file stayed empty: the check never held the descriptor.
    assert_eq!(std::fs::metadata(leak.path()).unwrap().len(), 0);
}

#[tokio::test]
async fn without_an_enforcing_backend_the_check_is_refused_and_never_run() {
    let t = tree();
    // No-op sandbox: nothing could confine the check, so nothing runs.
    let runner = runner_for(&t, "echo ran > marker.txt", Arc::new(NoOpSandbox));
    let outcome = run(&runner).await;
    assert!(
        matches!(
            outcome,
            HookOutcome::Refused(HookRefusal::ConfinementUnavailable(_))
        ),
        "{outcome:?}"
    );
    assert!(
        !t.ws.join("marker.txt").exists(),
        "an unconfinable check must not run"
    );
    assert!(!outcome.is_repair_candidate());

    // A kernel restriction that is not fully enforced fails the spawn: still nothing runs.
    if !require_landlock("without_an_enforcing_backend (injected)", 6) {
        return;
    }
    let abi = LandlockSandbox::probe().unwrap();
    let sandbox = LandlockSandbox::new(abi, Vec::new(), std::slice::from_ref(&t.ws))
        .unwrap()
        .bind_workspace(t.ws.clone())
        .unwrap()
        .with_injected_not_enforced(true);
    let runner = runner_for(&t, "echo ran > marker.txt", Arc::new(sandbox));
    let outcome = run(&runner).await;
    assert!(
        matches!(
            outcome,
            HookOutcome::Refused(HookRefusal::ConfinementUnavailable(_))
        ),
        "{outcome:?}"
    );
    assert!(!t.ws.join("marker.txt").exists());
}

#[tokio::test]
async fn the_workspace_must_be_the_object_the_sandbox_holds() {
    let t = tree();
    let Some(sandbox) = enforcing("the_workspace_must_be_the_object_the_sandbox_holds", &t.ws)
    else {
        return;
    };
    // A second directory the sandbox never bound: a matching or sibling path is not a grant.
    let other = t.base.join("other");
    private_dir(&other);
    let registry = HookRegistry::parse(
        &entry("on_stop", "echo ran > marker.txt"),
        &TrustGuard {
            workspace: other.clone(),
            protected: Vec::new(),
            writable: Vec::new(),
        },
    )
    .unwrap();
    let runner = ConfinedHookRunner::new(registry, sandbox, other.clone(), Vec::new()).unwrap();
    let outcome = run(&runner).await;
    assert!(matches!(outcome, HookOutcome::Refused(_)), "{outcome:?}");
    assert!(!other.join("marker.txt").exists());
    assert!(!t.ws.join("marker.txt").exists());
}

#[tokio::test]
async fn a_workspace_that_contains_a_protected_location_is_refused() {
    let t = tree();
    let Some(sandbox) = enforcing("a_workspace_that_contains_a_protected_location", &t.ws) else {
        return;
    };
    // The configuration directory lives inside the workspace: Landlock grants are a union,
    // so it cannot be carved out and the check must not run.
    let config = t.ws.join(".config");
    private_dir(&config);
    let registry =
        HookRegistry::parse(&entry("on_stop", "echo ran > marker.txt"), &guard(&t)).unwrap();
    let runner = ConfinedHookRunner::new(registry, sandbox, t.ws.clone(), vec![config]).unwrap();
    assert_eq!(
        run(&runner).await,
        HookOutcome::Refused(HookRefusal::WorkspaceOverlapsProtected)
    );
    assert!(!t.ws.join("marker.txt").exists());
}

#[tokio::test]
async fn an_executable_replaced_after_validation_is_refused() {
    let t = tree();
    let Some(sandbox) = enforcing("an_executable_replaced_after_validation", &t.ws) else {
        return;
    };
    let program = t.base.join("check");
    std::fs::copy(sh(), &program).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let text = format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", \"echo ran > marker.txt\"]\nread_paths = [\"/usr\"]\n",
        program.display()
    );
    let registry = HookRegistry::parse(&text, &guard(&t)).unwrap();
    let runner = ConfinedHookRunner::new(registry, sandbox, t.ws.clone(), Vec::new()).unwrap();
    // The same object, different content: the pinned digest no longer matches.
    let mut bytes = std::fs::read(&program).unwrap();
    bytes.extend_from_slice(b"\0tampered");
    std::fs::write(&program, bytes).unwrap();
    assert_eq!(
        run(&runner).await,
        HookOutcome::Refused(HookRefusal::ExecutableChanged)
    );
    assert!(!t.ws.join("marker.txt").exists());
}

/// A check that starts a long-lived descendant, records its pid and waits.
const TREE_SCRIPT: &str = "sleep 600 & echo $! > child.pid; echo ready > ready.txt; wait";

#[tokio::test]
async fn interrupting_a_check_stops_the_leader_and_its_descendant_before_returning() {
    let t = tree();
    let Some(sandbox) = enforcing("interrupting_a_check_stops_the_tree", &t.ws) else {
        return;
    };
    // An unrelated control process, outside the check's group.
    let mut control = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    let runner = Arc::new(runner_for(&t, TREE_SCRIPT, sandbox));
    let cancel = CancellationToken::new();
    let task = {
        let runner = Arc::clone(&runner);
        let request = request(&cancel);
        tokio::spawn(async move { runner.run(request).await })
    };
    appears(&t.ws.join("ready.txt")).await;
    let child: i32 = appears(&t.ws.join("child.pid"))
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(
        !pid_gone(child),
        "the descendant is alive before the interrupt"
    );
    cancel.cancel();
    assert_eq!(task.await.unwrap(), HookOutcome::Cancelled);
    // The result is released only after the tree settled.
    assert!(
        pid_gone(child),
        "the descendant must be gone when the run returns"
    );
    assert!(
        control.try_wait().unwrap().is_none(),
        "the unrelated control process must survive"
    );
    control.kill().unwrap();
    let _ = control.wait();
}

#[tokio::test]
async fn a_dropped_caller_still_has_its_tree_stopped_and_joined() {
    let t = tree();
    let Some(sandbox) = enforcing("a_dropped_caller_still_has_its_tree_stopped", &t.ws) else {
        return;
    };
    let runner = Arc::new(runner_for(&t, TREE_SCRIPT, sandbox));
    let task = {
        let runner = Arc::clone(&runner);
        let request = request(&CancellationToken::new());
        tokio::spawn(async move { runner.run(request).await })
    };
    appears(&t.ws.join("ready.txt")).await;
    let child: i32 = appears(&t.ws.join("child.pid"))
        .await
        .trim()
        .parse()
        .unwrap();
    // The waiting future is dropped: no one is left to ask for cleanup.
    task.abort();
    let _ = task.await;
    runner
        .stop_and_join()
        .await
        .expect("the owner settles the dropped run");
    assert!(
        pid_gone(child),
        "join resolved only after the descendant was stopped"
    );
    // Admission is closed for the turn afterwards: nothing more can start.
    std::fs::remove_file(t.ws.join("ready.txt")).unwrap();
    assert_eq!(run(&runner).await, HookOutcome::Cancelled);
    assert!(!t.ws.join("ready.txt").exists());
}

#[tokio::test]
async fn a_leader_that_exits_first_leaves_no_descendant_and_no_held_pipe() {
    let t = tree();
    let Some(sandbox) = enforcing("a_leader_that_exits_first", &t.ws) else {
        return;
    };
    // The leader exits 0 at once; its descendant keeps the output pipes open.
    let runner = runner_for(&t, "sleep 600 & echo $! > child.pid; exit 0", sandbox);
    let outcome = tokio::time::timeout(Duration::from_secs(20), run(&runner))
        .await
        .expect("a held pipe must not hang the run");
    assert_eq!(outcome, HookOutcome::Passed);
    let child: i32 = std::fs::read_to_string(t.ws.join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        pid_gone(child),
        "the lingering descendant is stopped before the result"
    );
}

#[tokio::test]
async fn deadline_expiry_is_a_distinct_non_repairable_failure_and_the_tree_is_stopped() {
    let t = tree();
    let Some(sandbox) = enforcing("deadline_expiry_is_a_distinct_failure", &t.ws) else {
        return;
    };
    let runner = runner_for(&t, TREE_SCRIPT, sandbox).with_limit(Duration::from_millis(700));
    let outcome = run(&runner).await;
    assert_eq!(
        outcome,
        HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded)
    );
    assert!(!outcome.is_repair_candidate());
    let child: i32 = std::fs::read_to_string(t.ws.join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_gone(child));
    // The turn's inherited deadline binds even when it is shorter than the runner's limit.
    std::fs::remove_file(t.ws.join("child.pid")).unwrap();
    let mut short = request(&CancellationToken::new());
    short.deadline = Some(tokio::time::Instant::now() + Duration::from_millis(600));
    let runner = runner_for(
        &t,
        TREE_SCRIPT,
        enforcing("deadline (inherited)", &t.ws).unwrap(),
    );
    assert_eq!(
        runner.run(short).await,
        HookOutcome::InfrastructureFailed(HookFailure::DeadlineExceeded)
    );
}

#[tokio::test]
async fn admission_is_evaluated_at_the_spawn_instant_and_an_ineligible_turn_runs_nothing() {
    let t = tree();
    let Some(sandbox) = enforcing("admission_is_evaluated_at_the_spawn_instant", &t.ws) else {
        return;
    };
    let runner = runner_for(&t, "echo ran > marker.txt", sandbox);
    let plan_mode = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&plan_mode);
    let mut ineligible = request(&CancellationToken::new());
    ineligible.admission = Arc::new(move || {
        if flag.load(Ordering::SeqCst) {
            HookAdmission::Ineligible(HookIneligible::PlanMode)
        } else {
            HookAdmission::Eligible
        }
    });
    // The state at the instant of the spawn decides: Plan mode is not a refusal and not a
    // pass, and nothing ran.
    assert_eq!(
        runner.run(ineligible.clone()).await,
        HookOutcome::NotApplicable(HookIneligible::PlanMode)
    );
    assert!(!t.ws.join("marker.txt").exists());
    plan_mode.store(false, Ordering::SeqCst);
    assert_eq!(runner.run(ineligible).await, HookOutcome::Passed);
    assert!(t.ws.join("marker.txt").exists());
    // A phase with no registration is genuine absence.
    let mut other = request(&CancellationToken::new());
    other.phase = HookPhase::BeforeTool;
    assert_eq!(runner.run(other).await, HookOutcome::NotConfigured);
}

#[tokio::test]
async fn output_is_drained_without_unbounded_retention() {
    use super::runner::drain_for_test as drain;
    let big = vec![b'x'; 5 * 1024 * 1024];
    let captured = drain(&big[..]).await.expect("drained");
    assert!(
        captured.0.len() <= 3 * 1024,
        "retained {} bytes",
        captured.0.len()
    );
    assert!(captured.1, "truncation is recorded");
    let small = drain(&b"hello"[..]).await.unwrap();
    assert_eq!((small.0.as_slice(), small.1), (&b"hello"[..], false));
}

#[tokio::test]
async fn a_workspace_directory_replaced_after_binding_is_refused_not_followed() {
    let t = tree();
    let Some(sandbox) = enforcing("a_workspace_directory_replaced_after_binding", &t.ws) else {
        return;
    };
    let runner = runner_for(&t, "echo ran > marker.txt", sandbox);
    // Control: the bound object runs the check.
    assert_eq!(run(&runner).await, HookOutcome::Passed);
    std::fs::remove_file(t.ws.join("marker.txt")).unwrap();
    // The path now names a different object (a controlled namespace change). The pathname and
    // canonical string still match, but the object the runner and sandbox bound is gone.
    let moved = t.base.join("ws-moved");
    std::fs::rename(&t.ws, &moved).unwrap();
    private_dir(&t.ws);
    let outcome = run(&runner).await;
    assert!(
        matches!(
            outcome,
            HookOutcome::Refused(HookRefusal::WorkspaceNotBound(_))
        ),
        "{outcome:?}"
    );
    assert!(
        !t.ws.join("marker.txt").exists(),
        "nothing ran in the replacement"
    );
    assert!(
        !moved.join("marker.txt").exists(),
        "nor in the moved original"
    );
}

#[tokio::test]
async fn a_launch_the_confinement_denies_is_a_start_failure_and_leaves_nothing_behind() {
    let t = tree();
    let Some(sandbox) = enforcing("a_launch_the_confinement_denies", &t.ws) else {
        return;
    };
    // The loader and libraries are not granted, so the confined exec fails: a denied launch,
    // reported as such (never a pass, never a failed test) with nothing left running.
    let program = t.base.join("check");
    std::fs::copy(sh(), &program).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let text = format!(
        "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", \"echo ran > marker.txt\"]\n",
        program.display()
    );
    let registry = HookRegistry::parse(&text, &guard(&t)).unwrap();
    let runner = ConfinedHookRunner::new(registry, sandbox, t.ws.clone(), Vec::new()).unwrap();
    let outcome = run(&runner).await;
    assert!(
        matches!(
            outcome,
            HookOutcome::InfrastructureFailed(HookFailure::StartFailed(_))
        ),
        "{outcome:?}"
    );
    assert!(!t.ws.join("marker.txt").exists());
    runner
        .stop_and_join()
        .await
        .expect("a failed launch still joins");
}

#[test]
fn a_link_with_a_parent_component_never_turns_absence_into_an_error() {
    let t = tree();
    private_dir(&t.base.join("sub"));
    private_dir(&t.base.join("elsewhere"));
    std::os::unix::fs::symlink("../elsewhere", t.base.join("sub/cfg")).unwrap();
    // Nothing registered behind the relative link: still absence (the default path).
    assert_eq!(
        read_source(&t.base.join("sub/cfg/rustain/hooks.toml")),
        Ok(None)
    );
    // Something present behind it is refused, never read.
    private_dir(&t.base.join("elsewhere/rustain"));
    write_mode(&t.base.join("elsewhere/rustain/hooks.toml"), b"x", 0o600);
    assert_eq!(
        read_source(&t.base.join("sub/cfg/rustain/hooks.toml"))
            .unwrap_err()
            .problem,
        SourceProblem::Redirected
    );
}

#[test]
fn an_executable_exposed_through_a_tool_writable_root_is_untrusted() {
    let t = tree();
    let cache = t.base.join("cache");
    private_dir(&cache);
    let program = cache.join("check");
    write_mode(&program, b"\x7fELF", 0o700);
    let mut g = guard(&t);
    let text = format!("[on_stop]\ncommand = \"{}\"\n", program.display());
    assert!(
        HookRegistry::parse(&text, &g).is_ok(),
        "control: not exposed"
    );
    g.writable = vec![cache];
    assert!(HookRegistry::parse(&text, &g).is_err());
}

#[tokio::test]
async fn a_check_runs_with_resource_limits() {
    let t = tree();
    let Some(sandbox) = enforcing("a_check_runs_with_resource_limits", &t.ws) else {
        return;
    };
    let script = "[ \"$(ulimit -c)\" = 0 ] && [ \"$(ulimit -v)\" != unlimited ] && \
                  [ \"$(ulimit -f)\" != unlimited ] && [ \"$(ulimit -u)\" != unlimited ] \
                  && echo bounded > limits.txt";
    let runner = runner_for(&t, script, sandbox);
    assert_eq!(run(&runner).await, HookOutcome::Passed);
    assert!(t.ws.join("limits.txt").exists());
}
