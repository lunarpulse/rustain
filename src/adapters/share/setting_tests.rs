//! Tests of `set_sharing` and `sharing_enabled` on real files.

use super::*;

fn config(body: Option<&str>) -> (tempfile::TempDir, PathBuf) {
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

fn turn(path: &Path, on: bool) -> Result<SharingSource, SettingRefusal> {
    set_sharing(path, on, &WriterLease::authenticated(1))
}

#[test]
fn an_absent_file_is_created_and_the_switch_reads_back_on_then_off() {
    let (_dir, path) = config(None);
    assert!(!sharing_enabled(&path), "off by default");
    assert_eq!(turn(&path, true), Ok(SharingSource::User));
    assert_eq!(text(&path), "[sharing]\nenabled = true\n");
    assert!(sharing_enabled(&path));
    assert_eq!(turn(&path, false), Ok(SharingSource::User));
    assert!(!sharing_enabled(&path));
}

#[test]
fn every_other_byte_survives_in_each_layout() {
    let (_dir, path) = config(Some("# mine\n[ui]\ntheme = \"dark\"  # keep\n"));
    turn(&path, true).unwrap();
    assert_eq!(
        text(&path),
        "# mine\n[ui]\ntheme = \"dark\"  # keep\n\n[sharing]\nenabled = true\n"
    );
    let (_dir, path) = config(Some("[sharing]\n# note\nother = 1\n[ui]\nx = 2\n"));
    turn(&path, true).unwrap();
    assert_eq!(
        text(&path),
        "[sharing]\nenabled = true\n# note\nother = 1\n[ui]\nx = 2\n"
    );
    let (_dir, path) = config(Some("[sharing]\nenabled   =   false # was off\n"));
    turn(&path, true).unwrap();
    assert_eq!(text(&path), "[sharing]\nenabled   =   true # was off\n");
}

#[test]
fn a_value_already_in_place_is_not_rewritten() {
    let (_dir, path) = config(Some("[sharing]\nenabled = true\n"));
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    turn(&path, true).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );
}

#[test]
fn a_file_that_does_not_parse_is_refused_unchanged_and_reads_as_off() {
    let (_dir, path) = config(Some("[sharing\nenabled = true"));
    assert_eq!(turn(&path, true), Err(SettingRefusal::Malformed));
    assert_eq!(text(&path), "[sharing\nenabled = true");
    assert!(!sharing_enabled(&path));
}

#[test]
fn only_a_true_boolean_turns_sharing_on() {
    for body in [
        "[sharing]\nenabled = \"true\"\n",
        "[sharing]\nenabled = 1\n",
        "sharing = true\n",
        "[sharing]\nenable = true\n",
        "[other.sharing]\nenabled = true\n",
    ] {
        let (_dir, path) = config(Some(body));
        assert!(!sharing_enabled(&path), "{body:?}");
    }
}

#[test]
fn a_directory_is_not_a_configuration_file() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(turn(dir.path(), true), Err(SettingRefusal::Unwritable));
    assert!(!sharing_enabled(dir.path()));
}
