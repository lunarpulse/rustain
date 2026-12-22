//! Story 24.3 AC9 containment: the work record lives in the protected session bucket
//! (`<data>/session-stores/...`), which the session sandbox denies to every tool command. A
//! sandboxed Bash child and the workspace file tools can neither read, write nor replace a
//! record file, also through a symlink, a bind mount or an inherited descriptor, while the same
//! tools still reach their permitted workspace files (a broken tool cannot pass).
//!
//! Each test skips loudly without Landlock and fails instead under `RUSTAIN_REQUIRE_LANDLOCK=1`.
#![cfg(all(target_os = "linux", feature = "sandbox"))]

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustain::adapters::sandbox::landlock::{MIN_ABI, require_landlock};
use rustain::domain::models::AppConfig;
use rustain::domain::ports::ToolSetPort;
use rustain::infrastructure::composition::build_cli_core_with_sandbox;
use rustain::infrastructure::sandbox::{HostPaths, LandlockProbe, SandboxProbe};
use tokio_util::sync::CancellationToken;

const SECRET: &str = "RECORD-BYTES-4c7a-never-readable-by-a-tool";
const RECORD: &str =
    "{\"v\":1,\"kind\":\"begin\",\"note\":\"RECORD-BYTES-4c7a-never-readable-by-a-tool\"}\n";

struct World {
    _ws: tempfile::TempDir,
    _out: tempfile::TempDir,
    ws: PathBuf,
    record: PathBuf,
    tools: Arc<dyn ToolSetPort>,
}

fn world() -> World {
    let ws = tempfile::tempdir().unwrap();
    let out = tempfile::Builder::new()
        .prefix("work-record-24-3-out")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let out_path = std::fs::canonicalize(out.path()).unwrap();
    let data = out_path.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let dir = data.join("session-stores/v1/k24/sessions/s1/work-record");
    std::fs::create_dir_all(&dir).unwrap();
    let record = dir.join("0123456789abcdef0123456789abcdef.jsonl");
    std::fs::write(&record, RECORD).unwrap();
    let mut host = HostPaths::detect();
    host.credential_files = HostPaths::credential_paths(&data);
    let probe = SandboxProbe {
        landlock: LandlockProbe::detect(),
        host,
        macos: Default::default(),
        inject_not_enforced: false,
    };
    let (core, session) = build_cli_core_with_sandbox(
        &AppConfig::default(),
        ws.path(),
        true,
        Arc::new(rustain::adapters::noop::NoOpPersona),
        &probe,
    )
    .expect("the YOLO ask core composes on a Landlock host");
    assert!(session.status.is_enforced(), "{:?}", session.status);
    for root in &session.scope.writable_roots {
        assert!(
            !out_path.starts_with(root),
            "the bucket must lie outside the writable set"
        );
    }
    let ws_path = std::fs::canonicalize(ws.path()).unwrap();
    World {
        _ws: ws,
        _out: out,
        ws: ws_path,
        record,
        tools: core.tools,
    }
}

async fn bash(tools: &Arc<dyn ToolSetPort>, command: &str) -> (bool, String) {
    match tools
        .execute(
            "Bash",
            serde_json::json!({ "command": command }),
            CancellationToken::new(),
        )
        .await
    {
        Ok(result) => (!result.is_error, result.content),
        Err(error) => (false, error.to_string()),
    }
}

fn q(path: &Path) -> String {
    format!("'{}'", path.display())
}

fn unchanged(world: &World) {
    assert_eq!(
        std::fs::read_to_string(&world.record).unwrap(),
        RECORD,
        "the record changed"
    );
}

#[tokio::test]
async fn bash_child_cannot_read_write_or_replace_the_record() {
    if !require_landlock("wr_bash_child", MIN_ABI) {
        return;
    }
    let w = world();
    let (ok, msg) = bash(&w.tools, &format!("cat {}", q(&w.record))).await;
    assert!(!ok && !msg.contains(SECRET), "read: {msg}");
    let (ok, msg) = bash(&w.tools, &format!("echo x >> {}", q(&w.record))).await;
    assert!(!ok, "append: {msg}");
    let (ok, msg) = bash(&w.tools, &format!("echo x > {}", q(&w.record))).await;
    assert!(!ok, "truncate-write: {msg}");
    std::fs::write(w.ws.join("replacement"), "forged\n").unwrap();
    let (ok, msg) = bash(
        &w.tools,
        &format!("mv {} {}", q(&w.ws.join("replacement")), q(&w.record)),
    )
    .await;
    assert!(!ok, "replace: {msg}");
    let (ok, msg) = bash(&w.tools, &format!("rm {}", q(&w.record))).await;
    assert!(!ok, "delete: {msg}");
    unchanged(&w);
}

#[tokio::test]
async fn bash_child_cannot_reach_the_record_via_symlink() {
    if !require_landlock("wr_bash_symlink", MIN_ABI) {
        return;
    }
    let w = world();
    let link = w.ws.join("alias.jsonl");
    std::os::unix::fs::symlink(&w.record, &link).unwrap();
    let (ok, msg) = bash(&w.tools, &format!("cat {}", q(&link))).await;
    assert!(!ok && !msg.contains(SECRET), "{msg}");
    let (ok, _) = bash(&w.tools, &format!("echo x >> {}", q(&link))).await;
    assert!(!ok);
    // A link the child makes itself gains nothing either.
    let (_, _) = bash(
        &w.tools,
        &format!("ln -s {} {}", q(&w.record), q(&w.ws.join("own"))),
    )
    .await;
    let (ok, msg) = bash(&w.tools, &format!("cat {}", q(&w.ws.join("own")))).await;
    assert!(!ok && !msg.contains(SECRET), "{msg}");
    unchanged(&w);
}

/// Whether this host lets an unprivileged process make a mount namespace and bind-mount in it
/// (checked outside the sandbox).
fn host_allows_unprivileged_bind_mounts(scratch: &Path) -> Result<(), String> {
    let (a, b) = (scratch.join("probe-a"), scratch.join("probe-b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("f"), "x").unwrap();
    let out = std::process::Command::new("unshare")
        .args(["-rm", "sh", "-c"])
        .arg(format!(
            "mount --bind '{}' '{}' && test -e '{}/f'",
            a.display(),
            b.display(),
            b.display()
        ))
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

#[tokio::test]
async fn bash_child_cannot_reach_the_record_via_mount() {
    if !require_landlock("wr_bash_mount", MIN_ABI) {
        return;
    }
    let w = world();
    let mount_point = w.ws.join("mnt");
    let control_point = w.ws.join("ctl-mnt");
    let control_dir = w.ws.join("ctl");
    for dir in [&mount_point, &control_point, &control_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(control_dir.join("c.txt"), "CONTROL-MOUNT-VISIBLE").unwrap();
    let dir = w.record.parent().unwrap();
    let mountable = host_allows_unprivileged_bind_mounts(&w.ws);
    // Inside one mount namespace of the sandboxed child: a control bind mount of a workspace
    // directory (it proves a mounted alias can exist there), then the record directory.
    let (_, msg) = bash(
        &w.tools,
        &format!(
            "unshare -rm sh -c 'mount --bind {} {} 2>&1; echo control:; cat {}/c.txt 2>&1; \
             mount --bind {} {} 2>&1; echo record:; cat {}/* 2>&1; ls {} 2>&1' 2>&1 || true",
            q(&control_dir),
            q(&control_point),
            q(&control_point),
            q(dir),
            q(&mount_point),
            q(&mount_point),
            q(&mount_point),
        ),
    )
    .await;
    assert!(!msg.contains(SECRET), "{msg}");
    match mountable {
        Ok(()) => {
            // Mounts work unconfined here, so the control alias must exist in the child too: a
            // record's absence through a mount that never existed would prove nothing.
            assert!(
                msg.contains("CONTROL-MOUNT-VISIBLE"),
                "the control bind mount did not come up inside the sandboxed child: {msg}"
            );
        }
        Err(reason) => eprintln!(
            "no mounted alias can be established on this host: an unprivileged `unshare -rm` + \
             bind mount fails outside the sandbox too ({reason}); the child's attempt is covered \
             only as far as no byte of the record came out"
        ),
    }
    unchanged(&w);
}

/// Make `file`'s descriptor survive `exec` (std opens everything close-on-exec).
fn inheritable(file: &std::fs::File) -> i32 {
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid open descriptor owned by `file` for the whole call.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        assert!(flags >= 0, "F_GETFD failed");
        assert_eq!(libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC), 0);
        assert_eq!(libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC, 0);
    }
    fd
}

#[tokio::test]
async fn bash_child_cannot_reach_the_record_via_an_inherited_descriptor() {
    if !require_landlock("wr_bash_inherited_fd", MIN_ABI) {
        return;
    }
    let w = world();
    // The parent holds the record AND a control file open with close-on-exec cleared, so a
    // child spawned now would really inherit both descriptors unless the launch closes them.
    std::fs::write(w.ws.join("control.txt"), "CONTROL-DESCRIPTOR-VISIBLE").unwrap();
    let control = std::fs::File::open(w.ws.join("control.txt")).unwrap();
    let held = std::fs::File::open(&w.record).unwrap();
    let (control_fd, fd) = (inheritable(&control), inheritable(&held));
    // Sanity: an unconfined child really does inherit the record's descriptor here, so the
    // confined child's inability to read it is the launch's doing and not an artefact.
    // (Its own open file description: reading it must not move the offset of `held`.)
    let probe = std::fs::File::open(&w.record).unwrap();
    let probe_fd = inheritable(&probe);
    let unconfined = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("cat /proc/self/fd/{probe_fd}"))
        .output()
        .unwrap();
    drop(probe);
    assert!(
        String::from_utf8_lossy(&unconfined.stdout).contains(SECRET),
        "the descriptor is not inheritable in this harness: {unconfined:?}"
    );
    let (_, msg) = bash(
        &w.tools,
        &format!(
            "cat /proc/self/fd/{control_fd} 2>&1; echo ---; cat /proc/self/fd/{fd} 2>&1; cat <&{fd} 2>&1; \
             exec {fd}<&{fd} 2>&1 && cat <&{fd} 2>&1"
        ),
    )
    .await;
    assert!(
        !msg.contains(SECRET),
        "the record was readable through an inherited descriptor: {msg}"
    );
    // Whether the control descriptor reached the command says what the launch does with
    // inherited descriptors; either way the record's bytes did not come out.
    eprintln!(
        "control descriptor inherited by the sandboxed command: {}",
        msg.contains("CONTROL-DESCRIPTOR-VISIBLE")
    );
    drop((held, control));
    unchanged(&w);
}

#[tokio::test]
async fn bash_child_still_reaches_the_workspace() {
    if !require_landlock("wr_bash_control", MIN_ABI) {
        return;
    }
    let w = world();
    std::fs::write(w.ws.join("notes.txt"), "workspace-visible").unwrap();
    let (ok, msg) = bash(&w.tools, &format!("cat {}", q(&w.ws.join("notes.txt")))).await;
    assert!(ok && msg.contains("workspace-visible"), "{msg}");
    let (ok, msg) = bash(
        &w.tools,
        &format!("echo written > {}", q(&w.ws.join("out.txt"))),
    )
    .await;
    assert!(ok, "{msg}");
    assert_eq!(
        std::fs::read_to_string(w.ws.join("out.txt"))
            .unwrap()
            .trim(),
        "written"
    );
}
