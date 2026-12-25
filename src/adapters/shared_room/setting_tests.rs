//! Tests of `set_rooms`: they drive the real operation on real files; the last one reads the
//! value back through the production configuration resolver.

use std::cell::Cell;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::sync::mpsc;

use clap::Parser as _;
use serde_json::json;

use super::*;
use crate::adapters::cli::commands::Cli;
use crate::adapters::cli::config_cmd::LayerDescriptor;
use crate::adapters::profile_resolver::noop::NoopProfileResolver;
use crate::infrastructure::config::{
    ACTIVE_PROFILE_PRIORITY, BUILT_IN_DEFAULTS_PRIORITY, CLI_FLAGS_PRIORITY, ENV_VARS_PRIORITY,
    LOCAL_OVERRIDE_PRIORITY, USER_GLOBAL_CONFIG_PRIORITY, WORKSPACE_CONFIG_PRIORITY,
    load_from_explicit_layers,
};

/// A scratch directory holding `config.toml` with `body` (absent when `None`).
fn config(body: Option<&[u8]>) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("scratch dir");
    let path = dir.path().join("config.toml");
    if let Some(body) = body {
        std::fs::write(&path, body).expect("write the file");
    }
    (dir, path)
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read the file")
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("list the directory")
        .map(|entry| entry.expect("entry").file_name().to_string_lossy().into())
        .collect();
    names.sort();
    names
}

/// Turn rooms on or off from the default source with no membership.
fn turn(path: &Path, enable: bool) -> Result<RoomsSettingSource, SettingRefusal> {
    set_rooms(path, &RoomsSettingSource::Default, enable, || false)
}

#[test]
fn an_absent_file_is_created_private_with_the_table() {
    let (dir, path) = config(None);
    let nested = dir.path().join("nested").join("config.toml");

    assert_eq!(turn(&path, true), Ok(RoomsSettingSource::User));
    assert_eq!(text(&path), "[rooms]\nenabled = true\n");
    assert_eq!(
        std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    assert_eq!(turn(&nested, false), Ok(RoomsSettingSource::User));
    assert_eq!(text(&nested), "[rooms]\nenabled = false\n");
}

#[test]
fn an_absent_table_is_appended_and_every_other_byte_stays() {
    let original = "# my config\nmodel = \"x\" # keep\n\n[provider.a]\nk = 1";
    let (_dir, path) = config(Some(original.as_bytes()));

    assert_eq!(turn(&path, true), Ok(RoomsSettingSource::User));

    assert_eq!(
        text(&path),
        format!("{original}\n\n[rooms]\nenabled = true\n")
    );
}

#[test]
fn an_existing_table_gets_the_key_beside_its_header_and_keeps_its_comments() {
    let cases = [
        (
            "# top\n[rooms] # mine\n# note\n\n[other]\na = 1\n",
            "# top\n[rooms] # mine\nenabled = true\n# note\n\n[other]\na = 1\n",
        ),
        ("[rooms]\r\n", "[rooms]\r\nenabled = true\r\n"),
        ("[rooms]", "[rooms]\nenabled = true\n"),
        ("  [ rooms ]   # x\n", "  [ rooms ]   # x\nenabled = true\n"),
        ("[\"rooms\"]\n", "[\"rooms\"]\nenabled = true\n"),
    ];
    for (before, after) in cases {
        let (_dir, path) = config(Some(before.as_bytes()));
        assert_eq!(
            turn(&path, true),
            Ok(RoomsSettingSource::User),
            "{before:?}"
        );
        assert_eq!(text(&path), after, "{before:?}");
    }
}

#[test]
fn the_key_is_replaced_in_place_in_every_form_it_can_take() {
    let cases = [
        (
            "[rooms]\nenabled = false\n",
            true,
            "[rooms]\nenabled = true\n",
        ),
        (
            "[rooms]\nenabled=false # why\n",
            true,
            "[rooms]\nenabled=true # why\n",
        ),
        (
            "[ rooms ]\n  \"enabled\"   =   false\n",
            true,
            "[ rooms ]\n  \"enabled\"   =   true\n",
        ),
        (
            "rooms.enabled = false\nother = 1\n",
            true,
            "rooms.enabled = true\nother = 1\n",
        ),
        (
            "rooms = { enabled = false }\n",
            true,
            "rooms = { enabled = true }\n",
        ),
        (
            "[rooms]\r\nenabled = false\r\n",
            true,
            "[rooms]\r\nenabled = true\r\n",
        ),
        (
            "[rooms]\n'enabled' = true",
            false,
            "[rooms]\n'enabled' = false",
        ),
        (
            "[other]\nenabled = true\n[rooms]\nenabled = true # on\n",
            false,
            "[other]\nenabled = true\n[rooms]\nenabled = false # on\n",
        ),
        (
            "note = \"\"\"\n[rooms]\nenabled = false\n\"\"\"\n",
            true,
            "note = \"\"\"\n[rooms]\nenabled = false\n\"\"\"\n\n[rooms]\nenabled = true\n",
        ),
    ];
    for (before, enable, after) in cases {
        let (_dir, path) = config(Some(before.as_bytes()));
        assert_eq!(
            turn(&path, enable),
            Ok(RoomsSettingSource::User),
            "{before:?}"
        );
        assert_eq!(text(&path), after, "{before:?}");
    }
}

#[test]
fn a_value_already_in_place_is_not_rewritten() {
    let before = "[rooms]\nenabled = true\n  # keep\n";
    let (dir, path) = config(Some(before.as_bytes()));
    let inode = std::fs::metadata(&path).expect("metadata");

    assert_eq!(turn(&path, true), Ok(RoomsSettingSource::User));

    assert_eq!(text(&path), before);
    let after = std::fs::metadata(&path).expect("metadata");
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&inode),
        std::os::unix::fs::MetadataExt::ino(&after)
    );
    assert_eq!(
        names(dir.path()),
        ["config.toml"],
        "no temporary and no lock file is left behind"
    );
}

#[test]
fn a_higher_layer_refuses_and_leaves_the_directory_as_it_was() {
    let before = "# mine\n[rooms]\nenabled = false\n";
    let (dir, path) = config(Some(before.as_bytes()));
    let listing = names(dir.path());
    let explicit = RoomsSettingSource::ExplicitFile(dir.path().join("explicit.toml"));
    let cases = [
        (
            RoomsSettingSource::Override,
            DecidingLayer::Override,
            "a -c override",
        ),
        (
            RoomsSettingSource::Environment,
            DecidingLayer::Environment,
            "RUSTAIN_ROOMS__ENABLED",
        ),
        (explicit, DecidingLayer::ExplicitFile, "--config-file"),
    ];
    for (source, layer, words) in cases {
        for enable in [true, false] {
            let asked = Cell::new(false);
            let refusal = set_rooms(&path, &source, enable, || {
                asked.set(true);
                false
            })
            .expect_err("a higher layer decides");
            assert_eq!(refusal, SettingRefusal::HigherLayer(layer));
            let message = refusal.to_string();
            assert!(message.contains(words), "{message}");
            assert!(message.contains("rooms.enabled"), "{message}");
            assert!(
                !message.contains(&dir.path().display().to_string()),
                "{message}"
            );
            assert!(!asked.get(), "the projection is not asked");
            assert_eq!(text(&path), before);
            assert_eq!(names(dir.path()), listing);
        }
    }
}

#[test]
fn a_file_that_does_not_parse_is_refused_unchanged() {
    let cases: [&[u8]; 4] = [
        b"[rooms\nenabled = true\n",
        b"rooms = 3\n",
        b"[rooms]\nenabled = true\nenabled = false\n",
        &[0xff, 0xfe, b'\n'],
    ];
    for before in cases {
        for enable in [true, false] {
            let (dir, path) = config(Some(before));
            let refusal = turn(&path, enable).expect_err("not valid configuration");
            assert_eq!(refusal, SettingRefusal::Malformed, "{before:?}");
            assert_eq!(std::fs::read(&path).expect("read"), before);
            assert!(
                !refusal
                    .to_string()
                    .contains(&dir.path().display().to_string()),
                "{refusal}"
            );
        }
    }
}

#[test]
fn a_layout_that_cannot_be_edited_without_guessing_is_refused_unchanged() {
    for before in ["rooms = {}\n", "rooms.other = 1\n"] {
        let (_dir, path) = config(Some(before.as_bytes()));
        assert_eq!(turn(&path, true), Err(SettingRefusal::Layout), "{before:?}");
        assert_eq!(text(&path), before);
    }
}

#[test]
fn a_directory_is_not_a_configuration_file() {
    let (dir, _path) = config(None);
    assert_eq!(turn(dir.path(), true), Err(SettingRefusal::Unwritable));
}

#[test]
fn a_symlinked_configuration_file_stays_a_link_and_its_target_is_edited() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let store = dir.path().join("store");
    let home = dir.path().join("home");
    std::fs::create_dir(&store).expect("store");
    std::fs::create_dir(&home).expect("home");
    let real = store.join("real.toml");
    std::fs::write(&real, "# mine\n[rooms]\nenabled = false\n").expect("write");
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("chmod");
    let link = home.join("config.toml");
    symlink(&real, &link).expect("symlink");

    assert_eq!(turn(&link, true), Ok(RoomsSettingSource::User));

    assert!(
        std::fs::symlink_metadata(&link)
            .expect("metadata")
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_link(&link).expect("link"), real);
    assert_eq!(text(&real), "# mine\n[rooms]\nenabled = true\n");
    assert_eq!(
        std::fs::metadata(&real)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert_eq!(
        names(&home),
        ["config.toml"],
        "nothing is created beside the link"
    );
    assert_eq!(
        names(&store),
        ["real.toml"],
        "no lock file is left in the linked file's folder"
    );
}

#[test]
fn turning_off_is_refused_while_a_membership_is_current() {
    let before = "[rooms]\nenabled = true\n";
    let (_dir, path) = config(Some(before.as_bytes()));
    let asked = Cell::new(0);

    let refusal = set_rooms(&path, &RoomsSettingSource::User, false, || {
        asked.set(asked.get() + 1);
        true
    })
    .expect_err("a member exists");

    assert_eq!(refusal, SettingRefusal::MembershipCurrent);
    assert_eq!(asked.get(), 1);
    assert_eq!(text(&path), before);

    assert_eq!(
        set_rooms(&path, &RoomsSettingSource::User, false, || false),
        Ok(RoomsSettingSource::User)
    );
    assert_eq!(text(&path), "[rooms]\nenabled = false\n");
}

#[test]
fn turning_on_never_asks_for_memberships() {
    let (_dir, path) = config(None);
    let asked = Cell::new(false);
    let result = set_rooms(&path, &RoomsSettingSource::Default, true, || {
        asked.set(true);
        true
    });
    assert_eq!(result, Ok(RoomsSettingSource::User));
    assert!(!asked.get());
}

/// The lock of `path`, taken the way another rustain does: its directory, opened read-only.
fn lock_file(path: &Path) -> std::fs::File {
    std::fs::File::open(path.parent().expect("directory")).expect("open the lock")
}

fn flock(file: &std::fs::File, operation: libc::c_int) -> bool {
    // SAFETY: `file` owns a valid descriptor for the call.
    unsafe { libc::flock(file.as_raw_fd(), operation) == 0 }
}

#[test]
fn the_lock_does_not_follow_a_link_to_a_directory() {
    let dir = tempfile::tempdir().expect("scratch dir");
    let real = dir.path().join("real");
    std::fs::create_dir(&real).expect("real");
    let link = dir.path().join("link");
    symlink(&real, &link).expect("symlink");

    let refused = lock_directory(&link.join("config.toml"));
    assert!(matches!(
        refused,
        Err(SettingRefusal::Io {
            step: "opening the edit lock",
            ..
        })
    ));
    assert!(lock_directory(&real.join("config.toml")).is_ok(), "control");
    assert!(names(&real).is_empty(), "no lock file was made");
}

#[test]
fn the_lock_is_held_from_the_read_until_the_file_is_replaced() {
    let (_dir, path) = config(Some(b"[rooms]\nenabled = true\n"));
    let (inside, entered) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let worker = std::thread::spawn({
        let path = path.clone();
        move || {
            set_rooms(&path, &RoomsSettingSource::User, false, || {
                inside.send(()).expect("signal");
                released.recv().expect("release");
                false
            })
        }
    });
    entered.recv().expect("the worker is inside");

    let other = lock_file(&path);
    assert!(
        !flock(&other, libc::LOCK_EX | libc::LOCK_NB),
        "another rustain cannot edit now"
    );
    release.send(()).expect("release");
    assert_eq!(worker.join().expect("worker"), Ok(RoomsSettingSource::User));
    // A child that another test forked in this process may hold the lock's
    // descriptor until it execs.
    let free = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !flock(&other, libc::LOCK_EX | libc::LOCK_NB) {
        assert!(std::time::Instant::now() < free, "the lock is released");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn concurrent_changes_lose_nothing() {
    const TOGGLERS: usize = 3;
    const WRITERS: usize = 2;
    const ROUNDS: usize = 8;
    let (_dir, path) = config(Some(b"# start\n[other]\nk = 1\n"));

    std::thread::scope(|scope| {
        for toggler in 0..TOGGLERS {
            let path = &path;
            scope.spawn(move || {
                for round in 0..ROUNDS {
                    let enable = (toggler + round) % 2 == 0;
                    turn(path, enable).expect("the change succeeds");
                }
            });
        }
        // Another rustain editing the same file under the same lock.
        for writer in 0..WRITERS {
            let path = &path;
            scope.spawn(move || {
                for round in 0..ROUNDS {
                    let lock = lock_file(path);
                    assert!(flock(&lock, libc::LOCK_EX));
                    let mut body = text(path);
                    body.push_str(&format!("# marker {writer}-{round}\n"));
                    std::fs::write(path, body).expect("write under the lock");
                }
            });
        }
    });

    let body = text(&path);
    for writer in 0..WRITERS {
        for round in 0..ROUNDS {
            assert!(
                body.contains(&format!("# marker {writer}-{round}\n")),
                "{body}"
            );
        }
    }
    assert!(body.starts_with("# start\n[other]\nk = 1\n"));
    assert_eq!(body.matches("[rooms]").count(), 1, "{body}");
    let parsed: toml::Table = toml::from_str(&body).expect("still valid");
    assert!(parsed["rooms"]["enabled"].is_bool());
}

#[test]
fn the_configuration_resolver_reads_the_new_value_back() {
    // The user file must sit outside the workspace and the temp roots: the resolver refuses an
    // exposed operator file.
    let dir = tempfile::Builder::new()
        .prefix("rustain-rooms-setting-")
        .tempdir_in(dirs::home_dir().expect("home directory"))
        .expect("scratch dir");
    let path = dir.path().join("user.toml");
    std::fs::write(&path, "# mine\nmodel = \"x\"\n").expect("write");
    let load = || {
        let layer = |kind, path: Option<&Path>, priority| LayerDescriptor {
            kind,
            path: path.map(Path::to_path_buf),
            exists: path.is_some(),
            priority,
        };
        let layers = [
            layer("CLI flags", None, CLI_FLAGS_PRIORITY),
            layer("env", None, ENV_VARS_PRIORITY),
            layer("local", None, LOCAL_OVERRIDE_PRIORITY),
            layer("workspace", None, WORKSPACE_CONFIG_PRIORITY),
            layer("user-global", Some(&path), USER_GLOBAL_CONFIG_PRIORITY),
            layer("profile", None, ACTIVE_PROFILE_PRIORITY),
            layer("defaults", None, BUILT_IN_DEFAULTS_PRIORITY),
        ];
        let cli = Cli::parse_from(["rustain"]);
        load_from_explicit_layers(&cli, &layers, &NoopProfileResolver, None, &json!({}))
            .expect("config loads")
    };

    let initial = load();
    assert!(!initial.rooms.enabled);
    assert_eq!(initial.rooms_source, RoomsSettingSource::Default);

    let written = turn(&path, true).expect("turn on");
    let on = load();
    assert!(on.rooms.enabled);
    assert_eq!(on.rooms_source, written);
    assert_eq!(written, RoomsSettingSource::User);

    let written = set_rooms(&path, &written, false, || false).expect("turn off");
    let off = load();
    assert!(!off.rooms.enabled);
    assert_eq!(off.rooms_source, written);
    assert_eq!(
        text(&path),
        "# mine\nmodel = \"x\"\n\n[rooms]\nenabled = false\n"
    );
}
