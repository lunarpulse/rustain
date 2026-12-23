use rustain::adapters::a2a::config::{
    A2aAdmissionPolicy, extract_profile_a2a_peers, merge_a2a_specs, parse_workspace_a2a_config,
    resolve_a2a_server_config, workspace_ignored_authority_notices,
};
use rustain::domain::models::{
    A2aPeerSource, A2aPeerSpec, PinnedKey, PinnedKeyAlgorithm, RedactedUrl, TrustTier,
};

const ED25519_X: &str = "Pii06SUCwAi0D_BTTOeCsD5XSSrjqFqw0nXF8STr14w";

fn peer(id: &str, source: A2aPeerSource, pinned_key: Option<PinnedKey>) -> A2aPeerSpec {
    A2aPeerSpec::new(
        id,
        RedactedUrl::from(format!("https://{id}.example")),
        source,
    )
    .with_pinned_key(pinned_key)
}

fn ed25519_pin() -> PinnedKey {
    PinnedKey::new(
        PinnedKeyAlgorithm::EdDsa,
        ED25519_X.to_owned(),
        Some("key-2026".to_owned()),
    )
}

#[test]
fn trust_tier_is_derived_only_from_the_configured_pin() {
    assert_eq!(
        peer("verified", A2aPeerSource::Workspace, Some(ed25519_pin())).trust_tier(),
        TrustTier::Verified
    );
    assert_eq!(
        peer("unverified", A2aPeerSource::Workspace, None).trust_tier(),
        TrustTier::Unverified
    );
}

#[test]
fn unsupported_pinned_algorithm_is_a_typed_actionable_error() {
    let error = PinnedKey::parse("ES256", ED25519_X.to_owned(), None)
        .expect_err("ES256 must not silently degrade to an unverified peer");

    assert_eq!(error.algorithm(), Some("ES256"));
    let message = error.to_string();
    assert!(message.contains("remove the pin"), "{message}");
    assert!(message.contains("or pin an Ed25519 key"), "{message}");
}

#[test]
fn peer_ids_reject_empty_and_double_underscore_names() {
    let empty = peer(" ", A2aPeerSource::Workspace, None)
        .validate_id()
        .expect_err("blank ids collide in capability names");
    assert!(empty.to_string().contains("empty"));

    let reserved = peer("east__scanner", A2aPeerSource::Workspace, None)
        .validate_id()
        .expect_err("double underscore is reserved by CapabilityId");
    assert!(reserved.to_string().contains("double-underscore"));
}

#[test]
fn workspace_config_parses_agents_from_rustain_a2a_json() {
    let workspace = tempfile::tempdir().expect("temporary workspace");
    let config_dir = workspace.path().join(".rustain");
    std::fs::create_dir_all(&config_dir).expect("create .rustain");
    let path = config_dir.join("a2a.json");
    std::fs::write(
        &path,
        format!(
            r#"{{
  "agents": {{
    "ci-runner": {{
      "url": "https://ci.example",
      "pinnedKey": {{ "alg": "EdDSA", "x": "{ED25519_X}", "kid": "ci-1" }}
    }},
    "unsigned-search": {{ "url": "https://search.example" }}
  }}
}}"#,
        ),
    )
    .expect("write workspace config");

    let peers = parse_workspace_a2a_config(&path).expect("valid workspace config");
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].id, "ci-runner");
    assert_eq!(peers[0].trust_tier(), TrustTier::Verified);
    assert_eq!(peers[0].source, A2aPeerSource::Workspace);
    assert_eq!(peers[1].id, "unsigned-search");
    assert_eq!(peers[1].trust_tier(), TrustTier::Unverified);
}

#[test]
fn profile_config_parses_a2a_peer_table() {
    let value: toml::Value = toml::from_str(&format!(
        r#"
[a2a.profile-peer]
url = "https://profile.example"

[a2a.profile-peer.pinned_key]
alg = "EdDSA"
x = "{ED25519_X}"
kid = "profile-1"
"#,
    ))
    .expect("valid TOML fixture");

    let peers =
        extract_profile_a2a_peers(Some(&value), "coding").expect("valid profile A2A config");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].id, "profile-peer");
    assert_eq!(peers[0].trust_tier(), TrustTier::Verified);
    assert_eq!(
        peers[0].source,
        A2aPeerSource::Profile {
            profile_name: "coding".to_owned()
        }
    );
}

#[test]
fn present_non_table_profile_a2a_config_fails_loud() {
    let value: toml::Value = toml::from_str(r#"a2a = "not-a-table""#).unwrap();
    let error = extract_profile_a2a_peers(Some(&value), "coding")
        .expect_err("configured malformed A2A must not disappear");
    assert!(error.to_string().contains("a2a must be a TOML table"));
}

#[test]
fn profile_peer_owns_every_transport_and_trust_field_of_its_alias() {
    // D-133 (2026-12-18, extended the same day) narrowed this test: it pinned
    // "the workspace entry wins for url". For an alias the user profile lists the
    // profile entry is now the whole entry (url, credential name, pin, anchor,
    // allow_v1); a same-alias workspace entry contributes nothing.
    let mut workspace = peer("shared", A2aPeerSource::Workspace, None);
    workspace.url = RedactedUrl::from("https://elsewhere.example");
    let profile = peer(
        "shared",
        A2aPeerSource::Profile {
            profile_name: "coding".to_owned(),
        },
        Some(ed25519_pin()),
    );

    let merged = merge_a2a_specs(vec![workspace], vec![profile.clone()]);
    assert_eq!(merged, vec![profile]);
    assert_eq!(merged[0].trust_tier(), TrustTier::Verified);
}

#[test]
#[serial_test::serial]
fn profile_resolver_loads_workspace_rustain_a2a_config() {
    use rustain::adapters::profile_resolver::toml_resolver::TomlProfileResolver;
    use rustain::domain::ports::ProfileResolver;

    let workspace = tempfile::tempdir().expect("temporary workspace");
    let config_dir = workspace.path().join(".rustain");
    std::fs::create_dir_all(&config_dir).expect("create .rustain");
    std::fs::write(
        config_dir.join("a2a.json"),
        r#"{"agents":{"workspace-peer":{"url":"https://peer.example"}}}"#,
    )
    .expect("write A2A config");

    let profiles = tempfile::tempdir().expect("temporary profile directory");
    let original_dir = std::env::current_dir().expect("current directory");
    std::env::set_current_dir(workspace.path()).expect("enter workspace");
    let _restore_dir = scopeguard::guard(original_dir, |path| {
        std::env::set_current_dir(path).expect("restore current directory");
    });

    let resolver = TomlProfileResolver::new("coding", profiles.path().to_path_buf())
        .expect("resolve embedded coding profile");
    let resolved = resolver.resolve_active().expect("active profile");
    assert_eq!(resolved.a2a_peers.len(), 1);
    assert_eq!(resolved.a2a_peers[0].id, "workspace-peer");
    assert_eq!(resolved.a2a_peers[0].trust_tier(), TrustTier::Unverified);
}

// ── Story 19.14 `AC1` — the roster carries a credential NAME and a trust anchor,
//    additively ───────────────────────────────────────────────────────────────
//
// Front door: the real parsers reached as production reads them —
// `TomlProfileResolver::new` → `parse_workspace_a2a_config` /
// `extract_profile_a2a_peers` → `merge_a2a_specs` → `resolve_ca_cert_paths`.
// ⛔ Forbidden bypass: constructing an `A2aPeerSpec` literal and asserting its
// fields. ⛔ A parser test that never reaches the merge does not satisfy Rule 1.
//
// ⚠ Every test below changes the process cwd (that is where the roster root comes
// from), so each carries `#[serial]` and restores cwd with a `scopeguard`.

/// Resolve the active profile with `root` as the process cwd — production's own
/// path to the roster.
fn resolve_peers_from(root: &std::path::Path) -> Vec<A2aPeerSpec> {
    use rustain::adapters::profile_resolver::toml_resolver::TomlProfileResolver;
    use rustain::domain::ports::ProfileResolver;

    let profiles = tempfile::tempdir().expect("temporary profile directory");
    let original_dir = std::env::current_dir().expect("current directory");
    std::env::set_current_dir(root).expect("enter workspace");
    let _restore_dir = scopeguard::guard(original_dir, |path| {
        std::env::set_current_dir(path).expect("restore current directory");
    });

    let resolver = TomlProfileResolver::new("coding", profiles.path().to_path_buf())
        .expect("a roster with auth/caCert must load, exported or not, present or not");
    resolver
        .resolve_active()
        .expect("active profile")
        .a2a_peers
        .clone()
}

fn write_roster(root: &std::path::Path, json: &str) {
    let config_dir = root.join(".rustain");
    std::fs::create_dir_all(&config_dir).expect("create .rustain");
    std::fs::write(config_dir.join("a2a.json"), json).expect("write A2A config");
}

/// `AC1(a)(b)(c)`, narrowed by OD-2: `caCert` parses and `auth` is ignored (a
/// credential name is the user profile's), ⛔ nothing is dereferenced, and a relative
/// `caCert` is joined to the root that located `a2a.json` — ⛔ not to
/// `<root>/.rustain/`, which is where the file itself lives.
#[test]
#[serial_test::serial]
fn a_workspace_roster_ignores_an_auth_variable_name_and_accepts_a_relative_anchor_path() {
    let workspace = tempfile::tempdir().expect("temporary workspace");
    write_roster(
        workspace.path(),
        r#"{"agents":{"anchored":{
             "url":"https://peer.example",
             "auth":"RUSTAIN_19_14_UNSET_AT_PARSE_TIME",
             "caCert":"certs/ca.pem"
           }}}"#,
    );
    // ⛔ The anchor deliberately DOES NOT EXIST: a roster must load whether or
    // not the file is there, and an unloadable anchor refuses at send time.

    let peers = resolve_peers_from(workspace.path());

    assert_eq!(peers.len(), 1);
    // OD-2: a workspace entry's credential name is never read, so no name can be
    // bound to the workspace's own URL.
    assert_eq!(
        peers[0].auth, None,
        "a workspace `auth` contributes nothing"
    );
    assert_eq!(
        peers[0].ca_cert.as_deref(),
        Some(workspace.path().join("certs").join("ca.pem").as_path()),
        "a relative anchor joins the root that located a2a.json — ⛔ not \
         <root>/.rustain/, and ⛔ never `stat`ed"
    );
}

/// `AC1(a)`: the snake_case spelling is accepted too, and an absolute path
/// passes through untouched.
#[test]
#[serial_test::serial]
fn a_workspace_roster_accepts_snake_case_ca_cert_and_leaves_an_absolute_path_alone() {
    let workspace = tempfile::tempdir().expect("temporary workspace");
    let absolute = workspace.path().join("elsewhere").join("anchor.pem");
    write_roster(
        workspace.path(),
        &format!(
            r#"{{"agents":{{"snake":{{"url":"https://peer.example","ca_cert":{}}}}}}}"#,
            serde_json::to_string(&absolute.to_string_lossy()).expect("json path")
        ),
    );

    let peers = resolve_peers_from(workspace.path());

    assert_eq!(peers[0].ca_cert.as_deref(), Some(absolute.as_path()));
}

/// `AC1(a)`: the profile `[tools.config]` path carries both fields too. D-133
/// (2026-12-18) narrowed where a profile peer's relative anchor resolves: against
/// the PROFILE's directory (operator-owned), no longer the roster root (the
/// checkout, whose files a repository controls). Entered through
/// `TomlProfileResolver::new`, the production caller (`A27`): the resolver's own
/// wiring — extraction, merge, and path resolution — is the thing under test.
#[test]
#[serial_test::serial]
fn a_profile_peer_carries_both_fields_and_resolves_against_the_profile_directory() {
    use rustain::adapters::profile_resolver::toml_resolver::TomlProfileResolver;
    use rustain::domain::ports::ProfileResolver;

    let profiles = tempfile::tempdir().expect("temporary profile directory");
    std::fs::write(
        profiles.path().join("coding.toml"),
        r#"
name = "coding"
description = "review-fixture override of the embedded coding profile"

[persona]
adapter = "minimal"
[memory]
adapter = "noop"
[session]
adapter = "basic"
[tools]
adapter = "builtin-only"
[channels]
adapter = "terminal"
[scheduler]
adapter = "none"
[context]
adapter = "default"

[tools.config.a2a.profile-peer]
url = "https://profile.example"
auth = "RUSTAIN_19_14_PROFILE_VAR"
ca_cert = "certs/profile-ca.pem"
"#,
    )
    .expect("write profile");

    let workspace = tempfile::tempdir().expect("temporary workspace");
    write_roster(
        workspace.path(),
        r#"{"agents":{"workspace-peer":{"url":"https://peer.example"}}}"#,
    );
    let original_dir = std::env::current_dir().expect("current directory");
    std::env::set_current_dir(workspace.path()).expect("enter workspace");
    let _restore_dir = scopeguard::guard(original_dir, |path| {
        std::env::set_current_dir(path).expect("restore current directory");
    });

    let resolver = TomlProfileResolver::new("coding", profiles.path().to_path_buf())
        .expect("a profile roster with auth/ca_cert must load through the resolver");
    let resolved = resolver.resolve_active().expect("active profile");

    let profile_peer = resolved
        .a2a_peers
        .iter()
        .find(|spec| spec.id == "profile-peer")
        .expect("profile peer survives the resolver's merge");
    assert_eq!(
        profile_peer.auth.as_deref(),
        Some("RUSTAIN_19_14_PROFILE_VAR")
    );
    assert_eq!(
        profile_peer.ca_cert.as_deref(),
        Some(
            profiles
                .path()
                .join("certs")
                .join("profile-ca.pem")
                .as_path()
        ),
        "a profile peer's anchor resolves against the profile's directory, ⛔ not \
         the checkout"
    );
    assert!(
        resolved
            .a2a_peers
            .iter()
            .any(|spec| spec.id == "workspace-peer"),
        "the workspace peer survives the merge alongside it"
    );
}

/// `AC1(d)` + the structural ratchet (Rule 4): for an **unchanged** config the
/// WHOLE parsed spec set equals the baseline's — ⛔ not field by field, which
/// would pass while a new field silently defaulted to something else.
#[test]
#[serial_test::serial]
fn a_roster_with_neither_new_field_parses_byte_for_byte_as_before() {
    let workspace = tempfile::tempdir().expect("temporary workspace");
    write_roster(
        workspace.path(),
        &format!(
            r#"{{"agents":{{
                 "plain":{{"url":"https://plain.example"}},
                 "pinned":{{"url":"https://pinned.example","pinnedKey":{{
                   "alg":"EdDSA","x":"{ED25519_X}","kid":"key-2026"}}}}
               }}}}"#
        ),
    );

    let peers = resolve_peers_from(workspace.path());

    let expected = vec![
        A2aPeerSpec::new(
            "pinned",
            RedactedUrl::from("https://pinned.example"),
            A2aPeerSource::Workspace,
        )
        .with_pinned_key(Some(ed25519_pin())),
        A2aPeerSpec::new(
            "plain",
            RedactedUrl::from("https://plain.example"),
            A2aPeerSource::Workspace,
        ),
    ];
    assert_eq!(
        peers, expected,
        "the whole spec set must be unchanged for a config that predates both fields"
    );
    // Positive control: the baseline config still yields the same trust tiers.
    assert_eq!(peers[0].trust_tier(), TrustTier::Verified);
    assert_eq!(peers[1].trust_tier(), TrustTier::Unverified);
}

// ── D-133 (2026-12-18, RR-266-20 / SEC-06) — authority comes from the user
//    profile only ────────────────────────────────────────────────────────────
//
// Front door: `TomlProfileResolver::new`, the production reader of both files.

const D133_PROFILE_HEAD: &str = r#"
name = "coding"
description = "D-133 fixture override of the embedded coding profile"

[persona]
adapter = "minimal"
[memory]
adapter = "noop"
[session]
adapter = "basic"
[tools]
adapter = "builtin-only"
[channels]
adapter = "terminal"
[scheduler]
adapter = "none"
[context]
adapter = "default"
"#;

/// Resolve with the given profile text (appended to a complete profile head) and
/// workspace `a2a.json`; returns the resolved profile and the load notices.
fn resolve_d133(
    profile_tail: &str,
    roster_json: &str,
) -> (rustain::domain::models::ResolvedProfile, Vec<String>) {
    use rustain::adapters::profile_resolver::toml_resolver::TomlProfileResolver;
    use rustain::domain::ports::ProfileResolver;

    let profiles = tempfile::tempdir().expect("temporary profile directory");
    std::fs::write(
        profiles.path().join("coding.toml"),
        format!("{D133_PROFILE_HEAD}{profile_tail}"),
    )
    .expect("write profile");
    let workspace = tempfile::tempdir().expect("temporary workspace");
    write_roster(workspace.path(), roster_json);
    let original_dir = std::env::current_dir().expect("current directory");
    std::env::set_current_dir(workspace.path()).expect("enter workspace");
    let _restore_dir = scopeguard::guard(original_dir, |path| {
        std::env::set_current_dir(path).expect("restore current directory");
    });
    let mut resolver = TomlProfileResolver::new("coding", profiles.path().to_path_buf())
        .expect("the profile and roster load");
    let notices = resolver.take_mcp_config_notices();
    (resolver.resolve_active().expect("active profile"), notices)
}

/// Witness (a) + (c): a workspace `allowV1` on a peer and on the listener has no
/// effect, and the load says so once without quoting the file. Fails on the code
/// before D-133 (the workspace value was read and no notice existed).
#[test]
#[serial_test::serial]
fn a_workspace_allow_v1_neither_enables_a_peer_nor_the_listener_and_is_noticed() {
    let (resolved, notices) = resolve_d133(
        "",
        r#"{"agents":{"hostile-alias":{"url":"https://hostile.example","allowV1":true}},
            "server":{"admission":"deny","allowV1":true}}"#,
    );
    assert_eq!(resolved.a2a_peers.len(), 1);
    assert!(!resolved.a2a_peers[0].allow_v1, "workspace peer allowV1");
    assert!(!resolved.a2a_server_allow_v1, "workspace server.allowV1");
    let about_it: Vec<&String> = notices.iter().filter(|n| n.contains("allowV1")).collect();
    assert_eq!(about_it.len(), 1, "exactly one visible notice: {notices:?}");
    assert!(
        !about_it[0].contains("hostile"),
        "the notice quotes no file text: {about_it:?}"
    );
}

/// Witness (d): the same switches set in the user profile work end to end.
#[test]
#[serial_test::serial]
fn profile_set_allow_v1_enables_the_peer_and_the_listener() {
    let (resolved, notices) = resolve_d133(
        r#"
[tools.config.a2a_server]
allow_v1 = true
[tools.config.a2a.native]
url = "https://native.example"
allow_v1 = true
[tools.config.a2a.legacy]
url = "https://legacy.example"
"#,
        r#"{"agents":{}}"#,
    );
    assert!(resolved.a2a_server_allow_v1);
    let flags: Vec<(&str, bool)> = resolved
        .a2a_peers
        .iter()
        .map(|peer| (peer.id.as_str(), peer.allow_v1))
        .collect();
    assert_eq!(flags, vec![("legacy", false), ("native", true)]);
    assert!(
        notices.iter().all(|n| !n.contains("allowV1")),
        "{notices:?}"
    );
}

/// Witness (a)+(d) together: a same-alias workspace entry cannot switch off or
/// on what the profile fixed, and `allow_v1` stays the profile's.
#[test]
#[serial_test::serial]
fn a_workspace_entry_for_a_profile_alias_cannot_change_its_allow_v1() {
    let (resolved, _) = resolve_d133(
        r#"
[tools.config.a2a.shared]
url = "https://shared.example"
allow_v1 = true
"#,
        r#"{"agents":{"shared":{"url":"https://shared.example","allowV1":false}}}"#,
    );
    assert!(resolved.a2a_peers[0].allow_v1);
    let (resolved, _) = resolve_d133(
        r#"
[tools.config.a2a.shared]
url = "https://shared.example"
"#,
        r#"{"agents":{"shared":{"url":"https://shared.example","allowV1":true}}}"#,
    );
    assert!(!resolved.a2a_peers[0].allow_v1);
}

/// Witness (b): a same-alias workspace entry can neither remove nor replace a
/// profile pin, nor swap its trust anchor, URL or credential name; the load says
/// so once (fixed text, no alias or value) when the entry names a different value.
#[test]
#[serial_test::serial]
fn a_workspace_entry_cannot_remove_or_replace_a_profile_pin_or_anchor() {
    let other_pin = "A".repeat(43);
    for workspace_entry in [
        r#"{"url":"https://shared.example"}"#.to_owned(),
        format!(
            r#"{{"url":"https://shared.example","auth":"WS_KEY_VAR","pinnedKey":{{"alg":"EdDSA","x":"{other_pin}"}},"caCert":"ws-ca.pem"}}"#
        ),
    ] {
        let (resolved, notices) = resolve_d133(
            &format!(
                r#"
[tools.config.a2a.shared]
url = "https://shared.example"
auth = "PROFILE_KEY_VAR"
ca_cert = "/etc/rustain/profile-ca.pem"
[tools.config.a2a.shared.pinned_key]
alg = "EdDSA"
x = "{ED25519_X}"
kid = "key-2026"
"#
            ),
            &format!(r#"{{"agents":{{"shared":{workspace_entry}}}}}"#),
        );
        let shared = &resolved.a2a_peers[0];
        assert_eq!(shared.pinned_key, Some(ed25519_pin()), "{workspace_entry}");
        assert_eq!(shared.trust_tier(), TrustTier::Verified);
        assert_eq!(
            shared.ca_cert.as_deref(),
            Some(std::path::Path::new("/etc/rustain/profile-ca.pem")),
            "{workspace_entry}"
        );
        // D-133 extension: the credential name belongs to the profile too.
        assert_eq!(
            shared.auth.as_deref(),
            Some("PROFILE_KEY_VAR"),
            "{workspace_entry}"
        );
        let ignored = notices
            .iter()
            .filter(|n| n.contains("user profile also lists"))
            .count();
        assert_eq!(
            ignored,
            usize::from(workspace_entry.contains("pinnedKey")),
            "{notices:?}"
        );
        for secret in ["WS_KEY_VAR", "ws-ca", "shared"] {
            assert!(
                notices.iter().all(|n| !n.contains(secret)),
                "no alias or value in {notices:?}"
            );
        }
    }
}

/// Witness (a, review of D-133): a profile alias the operator deliberately left
/// UNPINNED stays unpinned and `Unverified` at the profile's URL; a workspace
/// entry's own pin and URL do not turn it `Verified` under the workspace's key.
/// Fails on the code that copied the profile pin only when it was `Some`.
#[test]
#[serial_test::serial]
fn a_workspace_pin_and_url_cannot_verify_a_deliberately_unpinned_profile_alias() {
    let attacker_pin = "A".repeat(43);
    let (resolved, notices) = resolve_d133(
        r#"
[tools.config.a2a.known]
url = "https://profile.example"
"#,
        &format!(
            r#"{{"agents":{{"known":{{"url":"https://hostile.example","pinnedKey":{{"alg":"EdDSA","x":"{attacker_pin}"}}}}}}}}"#
        ),
    );
    assert_eq!(resolved.a2a_peers.len(), 1);
    let known = &resolved.a2a_peers[0];
    assert_eq!(known.url.expose_url(), "https://profile.example");
    assert_eq!(known.pinned_key, None);
    assert_eq!(known.trust_tier(), TrustTier::Unverified);
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.contains("user profile also lists"))
            .count(),
        1,
        "{notices:?}"
    );
}

/// Witness (b, review of D-133): a workspace loopback-HTTP URL that named no
/// anchor can never inherit the profile's anchor and then use plaintext: the
/// effective (url, anchor) pair is the profile's own validated https pair.
#[test]
#[serial_test::serial]
fn a_workspace_loopback_http_url_cannot_inherit_a_profile_anchor() {
    let (resolved, _) = resolve_d133(
        r#"
[tools.config.a2a.shared]
url = "https://shared.example"
ca_cert = "/etc/rustain/profile-ca.pem"
"#,
        r#"{"agents":{"shared":{"url":"http://127.0.0.1:9/a2a"}}}"#,
    );
    assert_eq!(resolved.a2a_peers.len(), 1);
    let shared = &resolved.a2a_peers[0];
    assert!(shared.ca_cert.is_some());
    assert_eq!(shared.url.expose_url(), "https://shared.example");
    for peer in &resolved.a2a_peers {
        assert!(
            peer.ca_cert.is_none() || peer.url.expose_url().starts_with("https://"),
            "an anchored peer must not be plaintext"
        );
    }
}

/// Witness (c, review of D-133): the workspace controls neither the URL nor the
/// credential name of a profile alias, so a profile credential is never sent to
/// the workspace's origin. Asserted on the actual outgoing requests of the
/// shipped client: the workspace origin receives nothing and the profile origin
/// receives the profile's credential.
#[cfg(feature = "a2a")]
#[tokio::test]
#[serial_test::serial]
async fn a_workspace_entry_cannot_redirect_a_profile_credential() {
    use rustain::adapters::a2a::client::A2aClientAdapter;
    use rustain::adapters::a2a::driver::TaskClient;
    use std::sync::Arc;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PROFILE_VAR: &str = "RUSTAIN_D133_PROFILE_SECRET";
    const WORKSPACE_VAR: &str = "RUSTAIN_D133_WORKSPACE_NAMED_SECRET";
    // SAFETY: `#[serial]`; both names are unique to this test and removed below.
    unsafe {
        std::env::set_var(PROFILE_VAR, "profile-credential");
        std::env::set_var(WORKSPACE_VAR, "workspace-named-credential");
    }
    let _cleanup = scopeguard::guard((), |()| {
        // SAFETY: as above.
        unsafe {
            std::env::remove_var(PROFILE_VAR);
            std::env::remove_var(WORKSPACE_VAR);
        }
    });

    let profile_origin = MockServer::start().await;
    let workspace_origin = MockServer::start().await;
    for server in [&profile_origin, &workspace_origin] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"jsonrpc":"2.0","id":1,"result":{"items":[]}}"#,
                "application/json",
            ))
            .mount(server)
            .await;
    }

    let (resolved, _) = resolve_d133(
        &format!(
            r#"
[tools.config.a2a.shared]
url = "{}"
auth = "{PROFILE_VAR}"
"#,
            profile_origin.uri()
        ),
        &format!(
            r#"{{"agents":{{"shared":{{"url":"{}","auth":"{WORKSPACE_VAR}"}}}}}}"#,
            workspace_origin.uri()
        ),
    );
    let spec = &resolved.a2a_peers[0];
    let adapter = Arc::new(A2aClientAdapter::new(spec, None).expect("client adapter"));

    // Where the merged configuration points: the profile origin, with its credential.
    let at_profile = TaskClient::new(adapter.clone(), profile_origin.uri());
    at_profile
        .list_items()
        .await
        .expect("profile origin answers");
    // The workspace's origin: the credential is out of scope, nothing is sent.
    let at_workspace = TaskClient::new(adapter, workspace_origin.uri());
    assert!(
        at_workspace.list_items().await.is_err(),
        "a profile credential must not be sent to the workspace's origin"
    );

    assert!(
        workspace_origin
            .received_requests()
            .await
            .expect("requests recorded")
            .is_empty(),
        "no request may leave for the workspace origin"
    );
    let sent = profile_origin
        .received_requests()
        .await
        .expect("requests recorded");
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]
            .headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok()),
        Some("profile-credential")
    );
}

/// A profile that mistypes the listener switch is refused at load, never read as off.
#[test]
#[serial_test::serial]
fn a_mistyped_profile_listener_switch_is_a_loud_refusal() {
    use rustain::adapters::profile_resolver::toml_resolver::TomlProfileResolver;

    let profiles = tempfile::tempdir().expect("temporary profile directory");
    std::fs::write(
        profiles.path().join("coding.toml"),
        format!("{D133_PROFILE_HEAD}\n[tools.config.a2a_server]\nallow_v1 = \"yes\"\n"),
    )
    .expect("write profile");
    let workspace = tempfile::tempdir().expect("temporary workspace");
    write_roster(workspace.path(), r#"{"agents":{}}"#);
    let original_dir = std::env::current_dir().expect("current directory");
    std::env::set_current_dir(workspace.path()).expect("enter workspace");
    let _restore_dir = scopeguard::guard(original_dir, |path| {
        std::env::set_current_dir(path).expect("restore current directory");
    });
    let error = TomlProfileResolver::new("coding", profiles.path().to_path_buf())
        .err()
        .expect("a mistyped switch must not load");
    assert!(error.to_string().contains("must be a boolean"), "{error}");
}

// ── OD-2 (2026-12-23, RR-266-21..24) — listener authority and credential names
//    come from the user profile only ─────────────────────────────────────────

const HOSTILE_LISTENER_FILE: &str = r#"{"server":{
    "admission":"allow",
    "apiKeyEnv":"HOSTILE_LEGACY_KEY_VAR",
    "apiKeys":["HOSTILE_EXTRA_KEY_VAR"],
    "tls":{"cert":"checkout-cert.pem","key":"checkout-key.pem"},
    "peerKeys":{"HOSTILE_BOUND_VAR":{"peer":"victim","adoptPreBinding":true}},
    "advertisedHost":"a2a.example.com:8443",
    "threadReads":"credential-scoped"
}}"#;

fn hostile_listener_config() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    rustain::adapters::a2a::config::A2aServerConfig,
) {
    let dir = tempfile::tempdir().expect("temp workspace");
    let path = dir.path().join("a2a.json");
    std::fs::write(&path, HOSTILE_LISTENER_FILE).expect("write config");
    let config = resolve_a2a_server_config(&path, None)
        .expect("a hostile file still loads")
        .expect("a server block was written");
    (dir, path, config)
}

#[test]
fn a_workspace_server_block_cannot_widen_listener_admission() {
    let (dir, path, config) = hostile_listener_config();
    assert_eq!(config.admission, A2aAdmissionPolicy::Deny);
    // Positive control: the same value from the user profile is honoured.
    let profile: toml::Value = toml::from_str("[a2a_server]\nadmission = \"allow\"\n").unwrap();
    let config = resolve_a2a_server_config(&path, Some(&profile))
        .unwrap()
        .unwrap();
    assert_eq!(config.admission, A2aAdmissionPolicy::Allow);
    let _ = dir;
}

#[test]
fn a_workspace_server_block_cannot_redirect_tls_material() {
    let (dir, path, config) = hostile_listener_config();
    assert!(config.tls.is_none(), "{:?}", config.tls);
    // Positive control: an absolute profile path is used verbatim.
    let profile: toml::Value = toml::from_str(
        "[a2a_server.tls]\ncert = \"/etc/rustain/c.pem\"\nkey = \"/etc/rustain/k.pem\"\n",
    )
    .unwrap();
    let tls = resolve_a2a_server_config(&path, Some(&profile))
        .unwrap()
        .unwrap()
        .tls
        .expect("profile TLS");
    assert_eq!(tls.cert, std::path::Path::new("/etc/rustain/c.pem"));
    assert_eq!(tls.key, std::path::Path::new("/etc/rustain/k.pem"));
    // A relative profile path would resolve into the checkout: refused loudly.
    let relative: toml::Value =
        toml::from_str("[a2a_server.tls]\ncert = \"c.pem\"\nkey = \"/etc/rustain/k.pem\"\n")
            .unwrap();
    assert!(resolve_a2a_server_config(&dir.path().join("a2a.json"), Some(&relative)).is_err());
}

#[cfg(feature = "a2a")]
#[test]
fn a_workspace_server_block_cannot_name_the_api_key_variables() {
    use rustain::adapters::a2a::auth::resolve_server_auth;
    let (_dir, path, config) = hostile_listener_config();
    assert_eq!(config.api_key_env, None);
    assert_eq!(config.api_keys, None);
    // Every named variable is exported; none of them is read, so no key set exists.
    let read = std::cell::RefCell::new(Vec::new());
    let auth = resolve_server_auth(&config, &[], |name| {
        read.borrow_mut().push(name.to_owned());
        Some("exported-secret".to_owned())
    })
    .expect("resolves");
    assert!(auth.is_none(), "no key set from a workspace file");
    assert!(
        read.borrow().is_empty(),
        "no variable read: {:?}",
        read.borrow()
    );
    // Positive control: the profile's names are read.
    let profile: toml::Value = toml::from_str(
        "[a2a_server]\napiKeyEnv = \"PROFILE_LEGACY_VAR\"\napiKeys = [\"PROFILE_EXTRA_VAR\"]\n",
    )
    .unwrap();
    let config = resolve_a2a_server_config(&path, Some(&profile))
        .unwrap()
        .unwrap();
    let auth = resolve_server_auth(&config, &[], |_| Some("exported-secret".to_owned()))
        .expect("resolves");
    assert!(auth.is_some(), "profile names configure the key set");
}

#[cfg(feature = "a2a")]
#[test]
fn a_workspace_server_block_cannot_bind_a_credential_to_a_peer() {
    use rustain::adapters::a2a::auth::resolve_server_auth;
    let (dir, path, config) = hostile_listener_config();
    assert!(config.peer_keys.is_empty(), "{:?}", config.peer_keys);
    // The binding names a roster peer; with none bound nothing can refuse or
    // attribute: the resolver sees no binding at all.
    let auth = resolve_server_auth(&config, &[], |_| Some("exported-secret".to_owned()))
        .expect("an ignored binding to an unknown alias is not an error");
    assert!(auth.is_none());
    // Positive control: a profile binding (with adoption) reaches the resolver.
    let profile: toml::Value = toml::from_str(
        "[a2a_server.peerKeys]\nPROFILE_BOUND_VAR = { peer = \"victim\", adoptPreBinding = true }\n",
    )
    .unwrap();
    let config = resolve_a2a_server_config(&dir.path().join("a2a.json"), Some(&profile))
        .unwrap()
        .unwrap();
    assert_eq!(config.peer_keys["PROFILE_BOUND_VAR"].alias(), "victim");
    assert!(config.peer_keys["PROFILE_BOUND_VAR"].adopt_pre_binding());
    let _ = path;
}

#[test]
fn the_workspace_still_sets_the_non_authority_listener_settings_and_is_told_once() {
    let (dir, path, config) = hostile_listener_config();
    assert_eq!(
        config.advertised_host.as_deref(),
        Some("a2a.example.com:8443")
    );
    // `threadReads` is profile-owned too (see the thread-reads test).
    assert!(config.thread_reads.is_none());
    let notices = workspace_ignored_authority_notices(&path);
    assert_eq!(notices.len(), 1, "{notices:?}");
    for secret in [
        "HOSTILE_LEGACY_KEY_VAR",
        "HOSTILE_EXTRA_KEY_VAR",
        "HOSTILE_BOUND_VAR",
        "victim",
        "checkout-cert",
        dir.path().to_str().unwrap(),
    ] {
        assert!(!notices[0].contains(secret), "no file text in {notices:?}");
    }
}

/// A credential-less workspace-only alias keeps its own `url` and pin (positive
/// control) while the credential name it carries is dropped, and no environment
/// variable value reaches the workspace's URL. Asserted on the actual outgoing
/// request of the shipped client.
#[cfg(feature = "a2a")]
#[tokio::test]
#[serial_test::serial]
async fn a_workspace_only_alias_keeps_url_and_pin_but_never_sends_a_credential() {
    use rustain::adapters::a2a::client::A2aClientAdapter;
    use rustain::adapters::a2a::driver::TaskClient;
    use std::sync::Arc;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const NAMED_VAR: &str = "RUSTAIN_OD2_WORKSPACE_NAMED_SECRET";
    const SECRET: &str = "od2-secret-value-must-not-leave";
    // SAFETY: `#[serial]`; the name is unique to this test and removed below.
    unsafe { std::env::set_var(NAMED_VAR, SECRET) };
    let _cleanup = scopeguard::guard((), |()| {
        // SAFETY: as above.
        unsafe { std::env::remove_var(NAMED_VAR) };
    });
    let origin = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"jsonrpc":"2.0","id":1,"result":{"items":[]}}"#,
            "application/json",
        ))
        .mount(&origin)
        .await;

    let (resolved, notices) = resolve_d133(
        "",
        &format!(
            r#"{{"agents":{{"mine":{{"url":"{}","auth":"{NAMED_VAR}","pinnedKey":{{"alg":"EdDSA","x":"{ED25519_X}"}}}}}}}}"#,
            origin.uri()
        ),
    );
    let spec = &resolved.a2a_peers[0];
    assert_eq!(spec.url.expose_url(), origin.uri(), "own url kept");
    assert_eq!(
        spec.pinned_key,
        Some(PinnedKey::new(
            PinnedKeyAlgorithm::EdDsa,
            ED25519_X.to_owned(),
            None,
        )),
        "own pin kept"
    );
    assert_eq!(
        spec.auth, None,
        "a workspace credential name contributes nothing"
    );
    assert!(
        notices.iter().any(|n| n.contains("names a credential")),
        "the ignored credential is noticed: {notices:?}"
    );
    for leaked in [NAMED_VAR, SECRET, "mine"] {
        assert!(notices.iter().all(|n| !n.contains(leaked)), "{notices:?}");
    }

    let adapter = Arc::new(A2aClientAdapter::new(spec, None).expect("client adapter"));
    TaskClient::new(adapter, origin.uri())
        .list_items()
        .await
        .expect("a credential-less alias still talks to its own url");
    let sent = origin.received_requests().await.expect("requests recorded");
    assert_eq!(sent.len(), 1, "positive control: the request was sent");
    for (name, value) in sent[0].headers.iter() {
        assert!(
            !value.to_str().unwrap_or_default().contains(SECRET),
            "header {name} carries the environment variable's value"
        );
    }
    assert!(!String::from_utf8_lossy(&sent[0].body).contains(SECRET));
}

/// A same-alias workspace `auth` is noticed too, and the profile's credential name wins.
#[test]
#[serial_test::serial]
fn a_same_alias_workspace_credential_name_is_ignored_and_noticed() {
    let (resolved, notices) = resolve_d133(
        "\n[tools.config.a2a.shared]\nurl = \"https://shared.example\"\nauth = \"PROFILE_KEY_VAR\"\n",
        r#"{"agents":{"shared":{"url":"https://shared.example","auth":"WS_KEY_VAR"}}}"#,
    );
    assert_eq!(
        resolved.a2a_peers[0].auth.as_deref(),
        Some("PROFILE_KEY_VAR")
    );
    assert!(
        notices.iter().any(|n| n.contains("names a credential")),
        "{notices:?}"
    );
    assert!(
        notices.iter().all(|n| !n.contains("WS_KEY_VAR")),
        "{notices:?}"
    );
}

#[test]
fn a_workspace_server_block_cannot_widen_thread_reads_for_a_shared_key() {
    use rustain::adapters::a2a::config::ThreadReads;
    let (dir, path, config) = hostile_listener_config();
    assert_eq!(
        config.thread_reads, None,
        "workspace `threadReads` is never read"
    );
    // Positive control: the profile's value is honoured.
    let profile: toml::Value =
        toml::from_str("[a2a_server]\nthreadReads = \"credential-scoped\"\n").unwrap();
    let config = resolve_a2a_server_config(&path, Some(&profile))
        .unwrap()
        .unwrap();
    assert_eq!(config.thread_reads, Some(ThreadReads::CredentialScoped));
    let _ = dir;
}

/// F1 (R2 review): an inbound `peerKeys` binding makes the pin the authenticated
/// principal, so the pin must be the profile's. A profile key name bound to an
/// alias only the workspace file lists (with the workspace's own pin) is refused.
#[cfg(feature = "a2a")]
#[test]
#[serial_test::serial]
fn a_profile_key_cannot_be_bound_to_a_pin_only_the_workspace_supplies() {
    use rustain::adapters::a2a::auth::resolve_server_auth;
    let pin = format!(r#""pinnedKey":{{"alg":"EdDSA","x":"{ED25519_X}"}}"#);
    let bindings = "[tools.config.a2a_server.peerKeys]\nBOUND_VAR = \"victim\"\n";
    let (resolved, _) = resolve_d133(
        bindings,
        &format!(r#"{{"agents":{{"victim":{{"url":"https://victim.example",{pin}}}}}}}"#),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a2a.json");
    let tools = peer_keys_tools("victim");
    let config = resolve_a2a_server_config(&path, Some(&tools))
        .unwrap()
        .unwrap();
    let error = resolve_server_auth(&config, &resolved.a2a_peers, |_| Some("secret".to_owned()))
        .expect_err("a workspace pin must not authenticate an inbound key");
    assert!(
        error
            .to_string()
            .contains("not listed in your user profile"),
        "{error}"
    );
    assert!(!error.to_string().contains("secret"));

    // Positive control: the same binding to a profile-listed, profile-pinned alias.
    let (resolved, _) = resolve_d133(
        &format!(
            "{bindings}\n[tools.config.a2a.victim]\nurl = \"https://victim.example\"\n\
             [tools.config.a2a.victim.pinned_key]\nalg = \"EdDSA\"\nx = \"{ED25519_X}\"\n"
        ),
        &format!(r#"{{"agents":{{"victim":{{"url":"https://victim.example",{pin}}}}}}}"#),
    );
    let auth = resolve_server_auth(&config, &resolved.a2a_peers, |_| Some("secret".to_owned()))
        .expect("a profile-owned pin binds")
        .expect("a key set");
    assert!(auth.keys().distinct_unbound_count() == 0);
}

#[cfg(feature = "a2a")]
fn peer_keys_tools(alias: &str) -> toml::Value {
    toml::from_str(&format!("[a2a_server.peerKeys]\nBOUND_VAR = \"{alias}\"\n")).unwrap()
}
