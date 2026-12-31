//! Seatbelt profile translation (Story 23.16, AC1-AC3).
//!
//! A pure function from a validated [`SandboxPolicy`] and the complete deny set
//! to SBPL text. It compiles and runs on every platform and carries no
//! applier: whichever mechanism Story 23.5 selects (`sandbox_init` or
//! `sandbox-exec`) is handed this text.
//!
//! # Provenance of the emitted rules
//!
//! The spike profile of Story 23.5 (`spikes/macos-sandbox/src/spike.c`
//! `build_profile`, commit a1bd34bb on `origin/verify/23-5-macos-sandbox-a1bd34bb`)
//! ran natively under:
//!
//! ```text
//! (version 1) (deny default) (allow process-exec*) (allow process-fork)
//! (allow sysctl-read) (allow mach-lookup) (allow file-map-executable)
//! (allow signal (target self)) (allow file-read*)
//! (allow file-write* (literal "/dev/null") (literal "/dev/dtracehelper"))
//! (allow file-write* (subpath W1) (subpath W2) (subpath W3))
//! (deny file-read* file-write* (literal P1) (literal P2) (literal P3))
//! (deny network*)
//! ```
//!
//! Everything in that list is **captured**. What this module adds is
//! **unverified until Story 23.5 AC2 passes on a Mac**, and the profile header
//! says so: the `(allow network*)` variant, the `ReadOnly` variant (the spike
//! never ran one), a `(subpath ...)` instead of `(literal ...)` deny, and an
//! arbitrary number of write roots.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use crate::domain::models::sandbox::SandboxPolicy;

use crate::domain::models::sandbox::{SandboxAdapterKind, SandboxError};

/// The device files a process writes when it starts, as in the captured spike
/// profile.
const DEVICE_WRITES: [&str; 2] = ["/dev/null", "/dev/dtracehelper"];

const HEADER: &str = "\
; rustain macOS Seatbelt profile (generated; mechanism-neutral SBPL).
; CAPTURED from the native spike profile: version, deny default, process-exec*,
;   process-fork, sysctl-read, mach-lookup, file-map-executable, signal (target self),
;   file-read*, the two device writes, write subpaths, the deny of protected paths
;   for read and write, and (deny network*).
; UNVERIFIED until a native macOS run accepts them: the (allow network*) variant,
;   the read-only variant, (subpath ...) deny rules, any number of write subpaths.
; Network claim: outbound TCP only. UDP, DNS and Unix sockets are not claimed.
";

/// Translate `policy` and the complete, unfiltered `deny` set into profile text.
///
/// Refuses (never widens) a [`SandboxPolicy::Permissive`] policy, a read-only
/// path under a writable root, deny paths that overlap each other or equal a
/// writable root, and any path that is not an absolute, canonical-looking,
/// UTF-8 string free of characters that could end an SBPL string literal.
pub fn translate(policy: &SandboxPolicy, deny: &[PathBuf]) -> Result<String, SandboxError> {
    let (roots, read_only, network): (&[PathBuf], &[PathBuf], bool) = match policy {
        SandboxPolicy::Permissive => {
            return Err(unsupported(
                "a permissive policy is bound only with the noop adapter".into(),
            ));
        }
        SandboxPolicy::ReadOnly { network } => (&[], &[], *network),
        SandboxPolicy::WorkspaceWrite {
            writable_roots,
            read_only_paths,
            network,
        } => (writable_roots, read_only_paths, *network),
    };

    let roots = roots
        .iter()
        .map(|p| checked(p))
        .collect::<Result<Vec<_>, _>>()?;
    let read_only = read_only
        .iter()
        .map(|p| checked(p))
        .collect::<Result<Vec<_>, _>>()?;
    let deny = deny
        .iter()
        .map(|p| checked(p))
        .collect::<Result<Vec<_>, _>>()?;

    if let Some((ro, _)) = read_only.iter().find_map(|ro| {
        roots
            .iter()
            .find(|root| ro.0.starts_with(root.0))
            .map(|r| (ro, r))
    }) {
        return Err(unsupported(format!(
            "read-only path {} lies under a writable root; a write grant to the root cannot be \
             made read-only without widening or changing the policy",
            ro.0.display()
        )));
    }
    for (i, (a, _)) in deny.iter().enumerate() {
        if let Some((b, _)) = deny
            .iter()
            .skip(i + 1)
            .find(|(b, _)| a.starts_with(b) || b.starts_with(a))
        {
            return Err(unsupported(format!(
                "deny paths {} and {} overlap or are ambiguous",
                a.display(),
                b.display()
            )));
        }
        if let Some((root, _)) = roots.iter().find(|(root, _)| root == a) {
            return Err(unsupported(format!(
                "deny path {} is also a writable root ({})",
                a.display(),
                root.display()
            )));
        }
    }

    let mut out = String::from(HEADER);
    out.push_str(
        "(version 1)\n(deny default)\n(allow process-exec*)\n(allow process-fork)\n\
         (allow sysctl-read)\n(allow mach-lookup)\n(allow file-map-executable)\n\
         (allow signal (target self))\n(allow file-read*)\n",
    );
    out.push_str("(allow file-write*");
    for device in DEVICE_WRITES {
        let _ = write!(out, " (literal \"{device}\")");
    }
    out.push_str(")\n");
    let mut seen: Vec<&str> = Vec::new();
    for (_, text) in &roots {
        if !seen.contains(text) {
            seen.push(text);
        }
    }
    if !seen.is_empty() {
        out.push_str("(allow file-write*");
        for text in seen {
            let _ = write!(out, " (subpath \"{text}\")");
        }
        out.push_str(")\n");
    }
    if !deny.is_empty() {
        out.push_str("(deny file-read* file-write*");
        for (_, text) in &deny {
            let _ = write!(out, " (subpath \"{text}\")");
        }
        out.push_str(")\n");
    }
    out.push_str(if network {
        "(allow network*)\n"
    } else {
        "(deny network*)\n"
    });
    Ok(out)
}

fn unsupported(reason: String) -> SandboxError {
    SandboxError::Unsupported {
        adapter: SandboxAdapterKind::MacosSeatbelt,
        reason,
    }
}

/// A path that may appear in the profile: absolute, UTF-8, in normal form (no `.`,
/// `..` or empty components) and free of control characters, `"` and `\`. The text is returned
/// verbatim, so nothing in it can close a string literal or start a form.
fn checked(path: &Path) -> Result<(&Path, &str), SandboxError> {
    let shown = || path.display().to_string();
    let Some(text) = path.to_str() else {
        return Err(unsupported(format!("path {} is not valid UTF-8", shown())));
    };
    if !path.is_absolute() {
        return Err(unsupported(format!("path {text:?} is not absolute")));
    }
    if text
        .chars()
        .any(|c| c == '"' || c == '\\' || c.is_control())
    {
        return Err(unsupported(format!(
            "path {text:?} contains a quote, backslash or control character"
        )));
    }
    // `Path` drops `.` and doubled separators while iterating, so compare the
    // rebuilt path with the text: only a path already in normal form passes.
    let rebuilt: PathBuf = path.components().collect();
    if rebuilt.as_os_str() != path.as_os_str()
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return Err(unsupported(format!(
            "path {text:?} is not canonical (`.`, `..` or empty component)"
        )));
    }
    Ok((path, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::PermissionMode;
    use crate::domain::models::sandbox::SandboxScope;

    const READONLY_OFF: &str = include_str!("golden/readonly_network_off.sb");
    const READONLY_ON: &str = include_str!("golden/readonly_network_on.sb");
    const WRITE_OFF: &str = include_str!("golden/workspace_write_network_off.sb");
    const WRITE_ON: &str = include_str!("golden/workspace_write_network_on.sb");

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// The profile without its comment header.
    fn rules(profile: &str) -> String {
        profile
            .lines()
            .filter(|l| !l.starts_with(';'))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn roots() -> Vec<PathBuf> {
        vec![p("/work/ws"), p("/work/tmp"), p("/dev/null")]
    }

    fn deny() -> Vec<PathBuf> {
        vec![
            p("/work/data/auth.json"),
            p("/work/data/auth.json.tmp"),
            p("/work/ws/protected.txt"),
            p("/work/data/session-stores"),
            p("/work/data/mcp-oauth"),
        ]
    }

    fn scope(network: bool) -> SandboxScope {
        SandboxScope {
            writable_roots: roots(),
            network,
            off: false,
        }
    }

    fn workspace_write(roots: Vec<PathBuf>, network: bool) -> SandboxPolicy {
        SandboxPolicy::WorkspaceWrite {
            writable_roots: roots,
            read_only_paths: vec![],
            network,
        }
    }

    /// The grants of a profile, parsed from its lines: (writes, denies).
    fn grants(profile: &str) -> (Vec<String>, Vec<String>) {
        let quoted = |line: &str| -> Vec<String> {
            line.split('"')
                .skip(1)
                .step_by(2)
                .map(String::from)
                .collect()
        };
        let mut writes = Vec::new();
        let mut denies = Vec::new();
        for line in profile.lines().filter(|l| !l.starts_with(';')) {
            if line.starts_with("(allow file-write*") && line.contains("(subpath") {
                writes.extend(quoted(line));
            } else if line.starts_with("(deny file-read* file-write*") {
                denies.extend(quoted(line));
            }
        }
        (writes, denies)
    }

    #[test]
    fn goldens_cover_every_mode_with_network_on_and_off() {
        for network in [false, true] {
            let scope = scope(network);
            for mode in [
                PermissionMode::Normal,
                PermissionMode::AutoEdit,
                PermissionMode::Yolo,
            ] {
                let got = translate(&SandboxPolicy::from_mode(mode, &scope), &deny()).unwrap();
                assert_eq!(got, if network { WRITE_ON } else { WRITE_OFF }, "{mode:?}");
            }
            // Plan is read-only with the network blocked whatever the setting.
            let plan = translate(
                &SandboxPolicy::from_mode(PermissionMode::Plan, &scope),
                &deny(),
            );
            assert_eq!(plan.unwrap(), READONLY_OFF, "plan, network {network}");
        }
        let readonly_on = translate(&SandboxPolicy::ReadOnly { network: true }, &deny()).unwrap();
        assert_eq!(readonly_on, READONLY_ON);
    }

    #[test]
    fn yolo_yields_the_profile_of_normal() {
        let scope = scope(true);
        assert_eq!(
            translate(
                &SandboxPolicy::from_mode(PermissionMode::Yolo, &scope),
                &deny()
            )
            .unwrap(),
            translate(
                &SandboxPolicy::from_mode(PermissionMode::Normal, &scope),
                &deny()
            )
            .unwrap()
        );
    }

    #[test]
    fn writes_go_exactly_to_the_roots_and_the_deny_set_is_complete() {
        let text = translate(&workspace_write(roots(), false), &deny()).unwrap();
        let (writes, denies) = grants(&text);
        assert_eq!(writes, ["/work/ws", "/work/tmp", "/dev/null"]);
        assert_eq!(
            denies,
            deny()
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>(),
            "the in-W path and the not-yet-existing paths are denied as well"
        );
        let rules = rules(&text);
        assert!(rules.contains("(deny default)"));
        assert!(rules.contains("(deny network*)"));
        assert!(!rules.contains("(allow network"));
    }

    #[test]
    fn read_only_grants_no_write_beyond_the_device_files() {
        let text = translate(&SandboxPolicy::ReadOnly { network: false }, &[]).unwrap();
        let (writes, denies) = grants(&text);
        assert!(writes.is_empty() && denies.is_empty(), "{text}");
        assert!(text.contains(
            "(allow file-write* (literal \"/dev/null\") (literal \"/dev/dtracehelper\"))"
        ));
        assert_eq!(text.matches("file-write*").count(), 1);
    }

    #[test]
    fn network_true_allows_and_false_denies() {
        let on = rules(&translate(&workspace_write(roots(), true), &deny()).unwrap());
        assert!(on.contains("(allow network*)") && !on.contains("(deny network*)"));
        let off = rules(&translate(&workspace_write(roots(), false), &deny()).unwrap());
        assert!(off.contains("(deny network*)") && !off.contains("(allow network*)"));
    }

    #[test]
    fn a_permissive_policy_is_refused() {
        assert!(matches!(
            translate(&SandboxPolicy::Permissive, &[]),
            Err(SandboxError::Unsupported { .. })
        ));
    }

    #[test]
    fn a_read_only_path_under_a_writable_root_is_refused() {
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: roots(),
            read_only_paths: vec![p("/work/ws/.git")],
            network: false,
        };
        assert!(matches!(
            translate(&policy, &[]),
            Err(SandboxError::Unsupported { .. })
        ));
    }

    #[test]
    fn a_read_only_path_outside_every_root_adds_no_grant() {
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: roots(),
            read_only_paths: vec![p("/work/elsewhere")],
            network: false,
        };
        let text = translate(&policy, &[]).unwrap();
        assert!(!text.contains("elsewhere"), "{text}");
    }

    #[test]
    fn overlapping_or_ambiguous_deny_roots_are_refused() {
        for denies in [
            vec![p("/work/data"), p("/work/data/auth.json")],
            vec![p("/work/data/auth.json"), p("/work/data")],
            vec![p("/work/data/a"), p("/work/data/a")],
            vec![p("/work/ws")],
        ] {
            assert!(
                matches!(
                    translate(&workspace_write(roots(), false), &denies),
                    Err(SandboxError::Unsupported { .. })
                ),
                "{denies:?}"
            );
        }
        // Siblings that merely share a name prefix do not overlap.
        translate(
            &workspace_write(roots(), false),
            &[p("/work/data/auth.json"), p("/work/data/auth.json.tmp")],
        )
        .unwrap();
    }

    #[test]
    fn unsafe_paths_are_refused_wherever_they_appear() {
        let injection = "/work/x\") (allow file-write* (subpath \"/";
        let bad: Vec<PathBuf> = vec![
            p("relative/dir"),
            p(""),
            p(injection),
            p("/work/quote\""),
            p("/work/back\\slash"),
            p("/work/new\nline"),
            p("/work/nul\0byte"),
            p("/work/tab\there"),
            p("/work/../etc"),
            p("/work/./dot"),
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt as _;
                PathBuf::from(std::ffi::OsString::from_vec(b"/work/\xff".to_vec()))
            },
        ];
        for path in &bad {
            let as_root = translate(&workspace_write(vec![path.clone()], false), &[]);
            assert!(
                matches!(as_root, Err(SandboxError::Unsupported { .. })),
                "root {path:?}"
            );
            let as_deny = translate(&workspace_write(roots(), false), std::slice::from_ref(path));
            assert!(
                matches!(as_deny, Err(SandboxError::Unsupported { .. })),
                "deny {path:?}"
            );
            let as_ro = translate(
                &SandboxPolicy::WorkspaceWrite {
                    writable_roots: roots(),
                    read_only_paths: vec![path.clone()],
                    network: false,
                },
                &[],
            );
            assert!(
                matches!(as_ro, Err(SandboxError::Unsupported { .. })),
                "read-only {path:?}"
            );
        }
    }

    #[test]
    fn a_normal_canonical_path_is_emitted_verbatim() {
        let text = translate(
            &workspace_write(vec![p("/private/var/folders/ab/T/work space (1)")], false),
            &[],
        )
        .unwrap();
        assert!(text.contains("(subpath \"/private/var/folders/ab/T/work space (1)\")"));
    }

    #[test]
    fn the_only_paths_in_the_output_are_the_given_ones_and_the_device_files() {
        let text = translate(&workspace_write(roots(), false), &deny()).unwrap();
        let mut allowed: Vec<String> = roots()
            .iter()
            .chain(deny().iter())
            .map(|p| p.display().to_string())
            .collect();
        allowed.extend(DEVICE_WRITES.map(String::from));
        for line in text.lines().filter(|l| !l.starts_with(';')) {
            for path in line.split('"').skip(1).step_by(2) {
                assert!(allowed.iter().any(|a| a == path), "{path} in {line}");
            }
        }
    }
}
