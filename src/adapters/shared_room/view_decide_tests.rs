//! Conflicts as the view shows them (Story 28.4, unit D4): read from signed markers, labelled,
//! marked on the contributions, and closed by the operator's decision. Two items of one
//! repository whose patches change the same file; the host is creator and agent at once.

use super::act_decide_tests::{SESSION, contributed_as, rig_with};
use super::view::ViewAudience;
use super::view_decide::ConflictStateView;
use super::{ConflictChoice, EntryHash, Hash32, RoomAction, RoomRefusal};

const PATCH: &[u8] = b"diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n";

/// A workspace whose repository has a root commit, so that the markers name a repository.
fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=a",
            "-c",
            "user.email=a@b.c",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "root",
        ][..],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
    dir
}

#[tokio::test(flavor = "multi_thread")]
async fn two_markers_that_name_one_file_conflict_until_the_operator_decides() {
    let rig = rig_with(6, PATCH.to_vec());
    let workspace = workspace();
    assert!(rig.host.bind_workspace(workspace.path().to_path_buf()));
    let artifact = Hash32::of(PATCH).to_hex();
    let one = contributed_as(&rig, "Retry", "patch", &artifact).await;
    assert!(
        rig.view().conflicts.is_empty(),
        "one marker conflicts with nothing"
    );
    let two = contributed_as(&rig, "Backoff", "patch", &artifact).await;

    let view = rig.view();
    let [conflict] = view.conflicts.as_slice() else {
        panic!("one conflict: {:?}", view.conflicts);
    };
    let (low, high): (EntryHash, EntryHash) = if one.contribution < two.contribution {
        (one.contribution, two.contribution)
    } else {
        (two.contribution, one.contribution)
    };
    assert_eq!(
        (conflict.a, conflict.b),
        (low, high),
        "the lower hash first"
    );
    assert_eq!(conflict.shared, vec!["src/lib.rs".to_owned()]);
    assert_eq!(conflict.state, ConflictStateView::Undecided);
    assert!(conflict.a_label.starts_with('C') && conflict.b_label.starts_with('C'));
    assert!(
        view.contributions.iter().all(|found| found.conflicting),
        "both members are marked"
    );

    // Accept needs a candidate; there is none.
    assert_eq!(
        rig.act(RoomAction::DecideConflict {
            a: high,
            b: low,
            outcome: ConflictChoice::Accept { resolution: low },
        })
        .expect_err("no candidate"),
        RoomRefusal::EntryRefused
    );
    assert!(
        rig.view().conflicts[0].decisions.is_empty(),
        "nothing was written"
    );

    // The pair may be named in either order.
    let view = rig
        .act(RoomAction::DecideConflict {
            a: high,
            b: low,
            outcome: ConflictChoice::KeepBoth,
        })
        .expect("the creator keeps both");
    let conflict = &view.conflicts[0];
    assert!(matches!(conflict.state, ConflictStateView::Resolved { .. }));
    let [decided] = conflict.decisions.as_slice() else {
        panic!("one decision: {:?}", conflict.decisions);
    };
    assert!(decided.creator);
    assert_eq!(decided.superseded_by, None);
    assert!(
        view.contributions.iter().all(|found| !found.conflicting),
        "a decided conflict marks nothing"
    );
    assert_eq!(
        view.contributions.len(),
        2,
        "both originals stay after any outcome"
    );

    assert_eq!(
        rig.act(RoomAction::DecideConflict {
            a: low,
            b: high,
            outcome: ConflictChoice::KeepBoth,
        })
        .expect_err("decided already"),
        RoomRefusal::DecisionStale
    );
    assert_eq!(
        rig.host
            .view_for(SESSION, ViewAudience::Writer)
            .expect("view")
            .notice
            .as_deref(),
        Some("That decision was already made by Kira (creator). Nothing was changed.")
    );
}
