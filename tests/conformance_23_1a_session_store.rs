//! D-44: exercise the installed `session` commands rather than the resolver.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rustain::adapters::filesystem::FileSystemStorage;
use rustain::domain::{models::Conversation, ports::StoragePort};

fn session(home: &Path, workspace: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustain"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("RUSTAIN_CONFIG_DIR", {
            // An explicitly named config directory must exist and hold a config.toml.
            let __dir = {
                // An explicitly named config directory must already exist.
                let dir = home.join("config");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
            std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
            if !__dir.join("config.toml").exists() {
                std::fs::write(__dir.join("config.toml"), "").unwrap();
            }
            __dir
        })
        .env("RUSTAIN_DATA_DIR", home.join("data"))
        .current_dir(workspace)
        .args(["--sandbox-adapter", "noop", "session"])
        .args(args)
        .output()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

async fn seed(workspace: &Path, title: &str) -> PathBuf {
    let root = workspace.join(".claude/sessions");
    let store = FileSystemStorage::with_workspace_root(root.clone(), workspace.to_path_buf());
    let conv = Conversation {
        id: "-stable-session".into(),
        title: title.into(),
        messages: vec![rustain::domain::models::conversation::ChatMessage {
            id: rustain::domain::models::conversation::generate_message_id(),
            role: rustain::domain::models::MessageRole::User,
            content: "A saved user turn.".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    store.save_conversation(&conv).await.unwrap();
    root.join("-stable-session.meta.json")
}

#[tokio::test]
async fn d44_upgrade_preserves_ids_scope_and_inactive_source_across_processes() {
    // The external path must live on an owner-controlled local filesystem. A
    // default /tmp fixture cannot witness this production precondition.
    let outer = tempfile::tempdir_in(env!("HOME")).unwrap();
    let home = outer.path().join("home");
    let a = outer.path().join("first/project");
    let b = outer.path().join("second/project");
    for dir in [&home, &a, &b] {
        fs::create_dir_all(dir).unwrap();
    }
    let alias = outer.path().join("alias");
    symlink(&a, &alias).unwrap();
    let a_legacy = seed(&a, "first saved history").await;
    let b_legacy = seed(&b, "second saved history").await;
    let a_before = fs::read(&a_legacy).unwrap();
    let b_before = fs::read(&b_legacy).unwrap();

    let not_active = session(&home, &a, &["list", "--json"]);
    assert!(!not_active.status.success());
    assert!(String::from_utf8_lossy(&not_active.stderr).contains("upgrade-store"));
    assert!(!home.join("data/session-stores").exists());
    assert!(!session(&home, &a, &["upgrade-store"]).status.success());
    assert!(!home.join("data/session-stores").exists());

    success(session(&home, &alias, &["upgrade-store", "--ack-offline"]));
    success(session(&home, &b, &["upgrade-store", "--ack-offline"]));
    assert_eq!(fs::read(&a_legacy).unwrap(), a_before);
    assert_eq!(fs::read(&b_legacy).unwrap(), b_before);
    let a_list = success(session(&home, &a, &["list", "--json"]));
    let alias_list = success(session(&home, &alias, &["list", "--json"]));
    let b_list = success(session(&home, &b, &["list", "--json"]));
    assert!(a_list.contains("-stable-session") && a_list.contains("first saved history"));
    assert!(
        alias_list.contains("first saved history") && !alias_list.contains("second saved history")
    );
    assert!(b_list.contains("-stable-session") && b_list.contains("second saved history"));
    let all = success(session(&home, &a, &["list", "--all", "--json"]));
    assert!(all.contains("first saved history") && all.contains("second saved history"));

    // Reopening after confirmed deletion must not rescan the retained source.
    success(session(
        &home,
        &a,
        &["delete", "-stable-session", "--force"],
    ));
    success(session(&home, &alias, &["upgrade-store", "--ack-offline"]));
    let a_empty = success(session(&home, &a, &["list", "--json"]));
    assert!(!a_empty.contains("-stable-session"));
    assert_eq!(fs::read(&a_legacy).unwrap(), a_before);
    assert!(success(session(&home, &b, &["list", "--json"])).contains("second saved history"));
}

#[tokio::test]
async fn d44_list_all_keeps_workspaces_with_the_same_lossy_label_separate() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let outer = tempfile::tempdir_in(env!("HOME")).unwrap();
    let home = outer.path().join("home");
    let a = outer.path().join(OsStr::from_bytes(b"project-\xfe"));
    let b = outer.path().join(OsStr::from_bytes(b"project-\xff"));
    for dir in [&home, &a, &b] {
        fs::create_dir_all(dir).unwrap();
    }
    seed(&a, "first non-UTF-8 workspace").await;
    seed(&b, "second non-UTF-8 workspace").await;
    for workspace in [&a, &b] {
        success(session(
            &home,
            workspace,
            &["upgrade-store", "--ack-offline"],
        ));
    }

    for (cwd, title) in [
        (&a, "first non-UTF-8 workspace"),
        (&b, "second non-UTF-8 workspace"),
    ] {
        let list = success(session(&home, cwd, &["list", "--all", "--json"]));
        let value: serde_json::Value = serde_json::from_str(&list).unwrap();
        let rows = value["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{list}");
        assert_eq!(rows[0]["workspace"], rows[1]["workspace"], "{list}");
        for row in rows {
            assert_eq!(row["is_default_resume"], row["title"] == title, "{list}");
        }
    }
}

#[tokio::test]
async fn d44_mixed_layout_preserves_bookmarks_and_deletes_all_active_data() {
    let outer = tempfile::tempdir_in(env!("HOME")).unwrap();
    let home = outer.path().join("home");
    let workspace = outer.path().join("workspace");
    for dir in [&home, &workspace] {
        fs::create_dir_all(dir).unwrap();
    }
    let flat_transcript = seed(&workspace, "mixed layout").await;
    let legacy = flat_transcript.parent().unwrap();
    let id = "-stable-session";
    let flat_store = FileSystemStorage::new(legacy.to_path_buf());
    let mut meta = flat_store.load_session_meta(id).await.unwrap().unwrap();
    meta.bookmarks.push(0);
    flat_store.save_session_meta(id, &meta).await.unwrap();
    let directory = legacy.join(id);
    fs::create_dir(&directory).unwrap();
    fs::copy(&flat_transcript, directory.join("conversation.json")).unwrap();

    let output = success(session(
        &home,
        &workspace,
        &["upgrade-store", "--ack-offline"],
    ));
    let active = output
        .trim()
        .strip_prefix("Session store active at ")
        .unwrap();
    let reopened = FileSystemStorage::new(PathBuf::from(active));
    assert_eq!(
        reopened
            .load_session_meta(id)
            .await
            .unwrap()
            .unwrap()
            .bookmarks,
        vec![0]
    );
    assert!(!directory.join("meta.json").exists());
    let original_transcript = fs::read(&flat_transcript).unwrap();
    success(session(&home, &workspace, &["delete", id, "--force"]));
    let listed = success(session(&home, &workspace, &["list", "--json"]));
    assert!(!listed.contains(id), "{listed}");
    let active = Path::new(active);
    for entry in [
        id,
        "-stable-session.meta.json",
        "-stable-session.session.json",
    ] {
        assert!(
            !active.join(entry).exists(),
            "active {entry} survived deletion"
        );
    }
    assert_eq!(fs::read(&flat_transcript).unwrap(), original_transcript);
    assert!(directory.join("conversation.json").is_file());
}

#[tokio::test]
async fn d44_ask_dry_run_reports_upgrade_required_in_json_without_activating() {
    let outer = tempfile::tempdir_in(env!("HOME")).unwrap();
    let home = outer.path().join("home");
    let workspace = outer.path().join("workspace");
    for dir in [&home, &workspace] {
        fs::create_dir_all(dir).unwrap();
    }
    let transcript = seed(&workspace, "legacy history").await;
    let before = fs::read(&transcript).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rustain"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("RUSTAIN_CONFIG_DIR", {
            // An explicitly named config directory must exist and hold a config.toml.
            let __dir = {
                // An explicitly named config directory must already exist.
                let dir = home.join("config");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
            std::fs::create_dir_all(AsRef::<std::path::Path>::as_ref(&__dir)).unwrap();
            if !__dir.join("config.toml").exists() {
                std::fs::write(__dir.join("config.toml"), "").unwrap();
            }
            __dir
        })
        .env("RUSTAIN_DATA_DIR", home.join("data"))
        .env("RUSTAIN_LOG_PATH", home.join("test.log"))
        .current_dir(&workspace)
        .args([
            "--sandbox-adapter",
            "noop",
            "--session=-stable-session",
            "ask",
            "inspect the session",
            "--dry-run",
            "--output-format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(result["dry_run"], true);
    assert!(
        result["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upgrade-store")
    );
    assert_eq!(fs::read(transcript).unwrap(), before);
    assert!(!home.join("data/session-stores").exists());
    assert!(!home.join("data/workspaces.json").exists());
}

#[tokio::test]
async fn d44_concurrent_upgrade_opens_the_same_published_history() {
    use std::sync::Barrier;

    let outer = tempfile::tempdir_in(env!("HOME")).unwrap();
    let home = outer.path().join("home");
    let workspace = outer.path().join("workspace");
    for dir in [&home, &workspace] {
        fs::create_dir_all(dir).unwrap();
    }
    let transcript = seed(&workspace, "one published history").await;
    let before = fs::read(&transcript).unwrap();
    let ready = Barrier::new(2);
    let upgrade = || {
        ready.wait();
        success(session(
            &home,
            &workspace,
            &["upgrade-store", "--ack-offline"],
        ))
    };
    let (first, second) = std::thread::scope(|threads| {
        let first = threads.spawn(upgrade);
        let second = threads.spawn(upgrade);
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_eq!(first, second);
    let list = success(session(&home, &workspace, &["list", "--json"]));
    assert_eq!(list.matches("-stable-session").count(), 1, "{list}");
    assert!(list.contains("one published history"), "{list}");
    assert_eq!(fs::read(transcript).unwrap(), before);
}
