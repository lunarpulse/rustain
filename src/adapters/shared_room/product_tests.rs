use super::*;

fn paths(patch: &str) -> Vec<String> {
    touched_paths(patch.as_bytes()).expect("a readable patch")
}

#[test]
fn the_limit_is_inclusive_and_the_chunk_is_not_the_limit() {
    assert_eq!(MAX_PRODUCT_BYTES, 16_777_216);
    assert_eq!(check_size(MAX_PRODUCT_BYTES), Ok(()));
    assert_eq!(
        check_size(MAX_PRODUCT_BYTES + 1),
        Err(ProductError::TooLarge)
    );
    assert_eq!(check_size(0), Ok(()));
    assert_ne!(u64::try_from(MAX_CHUNK_BYTES).unwrap(), MAX_PRODUCT_BYTES);
}

#[test]
fn a_git_patch_names_its_files_sorted_and_once() {
    let patch = "diff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1,2 +1,2 @@\n x\n-y\n+z\ndiff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1 @@\n+hi\n";
    assert_eq!(paths(patch), ["a.txt", "src/b.rs"]);
}

#[test]
fn a_hunk_line_that_reads_like_a_header_is_content() {
    // The removed line is `-- evil` (written `--- evil`), the added one `++ worse`.
    let patch = "--- a/real.rs\n+++ b/real.rs\n@@ -1,2 +1,2 @@\n--- evil\n+++ worse\n context\n";
    assert_eq!(paths(patch), ["real.rs"]);
}

#[test]
fn renames_copies_and_binary_changes_are_named() {
    let patch = "diff --git a/old.rs b/new.rs\nsimilarity index 90%\nrename from old.rs\nrename to new.rs\ndiff --git a/img.png b/img.png\nBinary files a/img.png and b/img.png differ\n";
    assert_eq!(paths(patch), ["img.png", "new.rs", "old.rs"]);
}

#[test]
fn a_deleted_file_is_named_by_its_old_path() {
    let patch = "--- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n";
    assert_eq!(paths(patch), ["gone.rs"]);
}

#[test]
fn paths_are_normalised() {
    let patch = "--- a/./src//x.rs\t2026-01-01\n+++ b/./src//x.rs\n@@ -1 +1 @@\n-a\n+b\n";
    assert_eq!(paths(patch), ["src/x.rs"]);
}

#[test]
fn a_quoted_path_is_decoded() {
    let patch = "--- \"a/caf\\303\\251.rs\"\n+++ \"b/caf\\303\\251.rs\"\n@@ -1 +1 @@\n-a\n+b\n";
    assert_eq!(paths(patch), ["café.rs"]);
}

#[test]
fn a_path_that_leaves_the_repository_is_refused() {
    for patch in [
        "--- a/../etc/passwd\n+++ b/../etc/passwd\n",
        "--- /etc/passwd\n+++ /etc/passwd\n",
        "rename to ../x\n",
        "--- a/x/../../y\n+++ b/y\n",
    ] {
        assert_eq!(
            touched_paths(patch.as_bytes()),
            Err(ProductError::UnsafePath),
            "{patch}"
        );
    }
    assert_eq!(
        touched_paths(b"--- a/\xff.rs\n+++ b/\xff.rs\n"),
        Err(ProductError::UnsafePath)
    );
}

#[test]
fn at_most_256_paths() {
    let patch = |count: usize| {
        (0..count)
            .map(|n| format!("rename to f{n}.rs\n"))
            .collect::<String>()
    };
    assert_eq!(paths(&patch(MAX_TOUCHED_PATHS)).len(), MAX_TOUCHED_PATHS);
    assert_eq!(
        touched_paths(patch(MAX_TOUCHED_PATHS + 1).as_bytes()),
        Err(ProductError::TooManyPaths)
    );
}

#[test]
fn bytes_that_are_no_patch_name_nothing() {
    assert!(paths("a plain report\nwith lines\n").is_empty());
    assert!(touched_paths(&[0xff, 0xfe, 0x00]).unwrap().is_empty());
    assert!(touched_paths(b"").unwrap().is_empty());
}

#[test]
fn a_product_is_lowercase_on_the_wire() {
    assert_eq!(
        serde_json::to_string(&Product::Position).unwrap(),
        "\"position\""
    );
    assert_eq!(
        serde_json::from_str::<Product>("\"patch\"").unwrap(),
        Product::Patch
    );
    assert!(serde_json::from_str::<Product>("\"Patch\"").is_err());
}
