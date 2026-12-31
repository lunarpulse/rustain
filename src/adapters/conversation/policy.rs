//! Operator-owned conversation policy (Story 26.3, ADR-26-3-01 §1; RR-263-7).
//!
//! Per-peer accept/hold/refuse, the interrupt permission (a paired peer's rule only; a local
//! session never interrupts) and the wake allowances come from the *resolved user profile* only
//! (`[tools.config.conversation]` of the profile file under the user's config
//! directory), the same seam that carries A2A authority (D-133). A file in the
//! workspace can neither enable conversation, nor accept a peer, nor grant
//! `CanInterrupt`, nor raise a quota: the loader never reads one for policy, and
//! when it finds one it says so in a fixed notice that carries none of its text.
//! A policy that cannot be parsed is disabled, never partly applied.
//!
//! One operator-owned addition sits under the profile: the peers the operator opted in at
//! pairing ([`super::opt_in`]). It only adds a rule for a peer the profile does not list, and
//! enables conversation only where the profile says nothing about `enabled`.
//!
//! ```toml
//! [tools.config.conversation]
//! enabled = true            # default false: nothing is received
//! peer_wakes = 5            # optional, per peer per 60 s
//! session_wakes = 20        # optional, per session per 60 s
//! [tools.config.conversation.peers.<peer id>]
//! accept = "allow"          # "hold" (default) | "allow" | "refuse"
//! can_interrupt = false     # true: this peer's interrupt stops the exact running step first
//! agent_sends = false       # default false: this host's agent may send to this peer
//! ```

use std::collections::HashMap;
use std::path::Path;

use super::opt_in::OptInStore;
use crate::domain::models::conversation_delivery::PrincipalKey;
use crate::domain::models::{PeerId, PortDimension, ResolvedProfile};
use crate::domain::services::conversation_mailbox::{IngestPolicy, MailboxLimits};

/// What the operator decided for unsolicited content from one peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Accept {
    /// Park it for the local writer (the default).
    #[default]
    Hold,
    /// Let it queue without a manual release.
    Allow,
    /// Refuse it before any prompt.
    Refuse,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerRule {
    pub accept: Accept,
    /// What the profile wrote for `can_interrupt`: this peer's interrupt may stop the step
    /// it arrived in ([`ConversationPolicy::can_interrupt`]).
    pub can_interrupt: bool,
    /// Target-scoped permission for this host's *agent* to send to the peer (ADR §1).
    /// Independent of what the peer may send here, and never implied by it: an
    /// incoming request is not permission to send to anyone. The operator's own
    /// `peer send` is the operator, and does not need it.
    pub agent_sends: bool,
}

/// Why a profile's conversation table was not applied. Carries key names only.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the conversation policy in the user profile is invalid ({0}); conversation stays off")]
pub struct PolicyError(String);

#[derive(Clone, Debug, Default)]
pub struct ConversationPolicy {
    enabled: bool,
    /// What the profile wrote for `enabled`, if it wrote anything: an explicit value is the
    /// operator's own decision and a pairing opt-in never overrides it.
    profile_enabled: Option<bool>,
    peers: HashMap<PeerId, PeerRule>,
    /// The operator's pairing-time opt-ins, read at every lookup ([`OptInStore`]).
    opt_in: Option<OptInStore>,
    peer_wakes: Option<usize>,
    session_wakes: Option<usize>,
}

/// The policy and the notices the operator should see about how it was loaded.
#[derive(Clone, Debug)]
pub struct LoadedPolicy {
    pub policy: ConversationPolicy,
    pub notices: Vec<String>,
    /// `false` when the profile's conversation table could not be parsed: `policy` is then
    /// the disabled one, and no kind of conversation may be composed from it.
    pub valid: bool,
}

/// Fixed text: a workspace file tried to set policy. It names no path content.
pub const WORKSPACE_POLICY_IGNORED: &str = "A workspace file tries to set conversation policy; it was ignored. Conversation policy comes from your user profile only.";

/// Fixed text: the profile permits interrupt for at least one peer, so such a peer's
/// interrupt stops the exact running step it arrived in. It names no peer, alias or path.
pub const INTERRUPT_PERMITTED: &str = "A profile sets can_interrupt for a peer. That peer's interrupt now stops the exact running step it arrives in, if the peer is paired and its rule is not refuse; without that permission an interrupt is refused and the step finishes.";

fn bad(what: &str) -> PolicyError {
    PolicyError(what.to_owned())
}

fn count(table: &toml::Table, key: &str) -> Result<Option<usize>, PolicyError> {
    match table.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_integer()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=10_000).contains(n))
            .map(Some)
            .ok_or_else(|| bad(&format!("{key} must be an integer from 1 to 10000"))),
    }
}

impl ConversationPolicy {
    /// Nothing is received: the state of every profile that does not opt in.
    #[must_use]
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Parse the active profile's tools config. Unknown keys fail closed.
    pub fn from_tools_config(tools: Option<&toml::Value>) -> Result<Self, PolicyError> {
        let Some(section) = tools.and_then(|tools| tools.get("conversation")) else {
            return Ok(Self::disabled());
        };
        let table = section
            .as_table()
            .ok_or_else(|| bad("conversation must be a table"))?;
        if let Some(unknown) = table.keys().find(|k| {
            !matches!(
                k.as_str(),
                "enabled" | "peer_wakes" | "session_wakes" | "peers"
            )
        }) {
            return Err(bad(&format!("unknown key {unknown}")));
        }
        let profile_enabled = match table.get("enabled") {
            None => None,
            Some(value) => Some(
                value
                    .as_bool()
                    .ok_or_else(|| bad("enabled must be true or false"))?,
            ),
        };
        let enabled = profile_enabled == Some(true);
        let mut peers = HashMap::new();
        if let Some(listed) = table.get("peers") {
            let listed = listed
                .as_table()
                .ok_or_else(|| bad("peers must be a table"))?;
            for (id, rule) in listed {
                let peer =
                    PeerId::parse(id.as_str()).map_err(|_| bad("a peer key is not a peer id"))?;
                let rule = rule
                    .as_table()
                    .ok_or_else(|| bad("a peer entry must be a table"))?;
                if rule
                    .keys()
                    .any(|k| !matches!(k.as_str(), "accept" | "can_interrupt" | "agent_sends"))
                {
                    return Err(bad("unknown key in a peer entry"));
                }
                let accept = match rule.get("accept").map(|v| v.as_str()) {
                    None => Accept::Hold,
                    Some(Some("hold")) => Accept::Hold,
                    Some(Some("allow")) => Accept::Allow,
                    Some(Some("refuse")) => Accept::Refuse,
                    Some(_) => return Err(bad("accept must be hold, allow or refuse")),
                };
                let can_interrupt = match rule.get("can_interrupt") {
                    None => false,
                    Some(value) => value
                        .as_bool()
                        .ok_or_else(|| bad("can_interrupt must be true or false"))?,
                };
                let agent_sends = match rule.get("agent_sends") {
                    None => false,
                    Some(value) => value
                        .as_bool()
                        .ok_or_else(|| bad("agent_sends must be true or false"))?,
                };
                peers.insert(
                    peer,
                    PeerRule {
                        accept,
                        can_interrupt,
                        agent_sends,
                    },
                );
            }
        }
        Ok(Self {
            enabled,
            profile_enabled,
            peers,
            opt_in: None,
            peer_wakes: count(table, "peer_wakes")?,
            session_wakes: count(table, "session_wakes")?,
        })
    }

    /// The policy of the resolved user profile; never a workspace file.
    pub fn from_profile(profile: &ResolvedProfile) -> Result<Self, PolicyError> {
        Self::from_selection(&profile.selection)
    }

    /// The policy of a profile selection (what a running daemon carries); never a
    /// workspace file.
    pub fn from_selection(
        selection: &crate::domain::models::profile::ProfileSelection,
    ) -> Result<Self, PolicyError> {
        Self::from_tools_config(
            selection
                .dimensions
                .get(&PortDimension::Tools)
                .and_then(|reference| reference._config.as_ref()),
        )
    }

    /// [`Self::load`] for a daemon, which holds the profile's selection. A workspace
    /// file that tries to set policy is reported by its fixed notice and never read for
    /// a value; an invalid profile table disables conversation.
    #[must_use]
    pub fn load_selection(
        selection: &crate::domain::models::profile::ProfileSelection,
        workspace: &Path,
    ) -> LoadedPolicy {
        let mut notices = Vec::new();
        let mut valid = true;
        let policy = Self::from_selection(selection)
            .and_then(Self::with_operator_opt_in)
            .unwrap_or_else(|error| {
                notices.push(error.to_string());
                valid = false;
                Self::disabled()
            });
        if workspace_attempts_policy(workspace) {
            notices.push(WORKSPACE_POLICY_IGNORED.to_owned());
        }
        notices.extend(policy.interrupt_notice());
        LoadedPolicy {
            policy,
            notices,
            valid,
        }
    }

    /// Load for a session: the profile decides, an invalid profile table disables
    /// conversation, and a workspace file that tries to set policy is reported (and
    /// otherwise ignored; its content is never read for a value).
    #[must_use]
    pub fn load(profile: &ResolvedProfile, workspace: &Path) -> LoadedPolicy {
        let mut notices = Vec::new();
        let mut valid = true;
        let policy = Self::from_profile(profile)
            .and_then(Self::with_operator_opt_in)
            .unwrap_or_else(|error| {
                notices.push(error.to_string());
                valid = false;
                Self::disabled()
            });
        if workspace_attempts_policy(workspace) {
            notices.push(WORKSPACE_POLICY_IGNORED.to_owned());
        }
        notices.extend(policy.interrupt_notice());
        LoadedPolicy {
            policy,
            notices,
            valid,
        }
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The operator's rule for `peer`: hold with no interrupt unless listed.
    /// `None` when conversation is off.
    #[must_use]
    pub fn rule(&self, peer: &PeerId) -> Option<PeerRule> {
        self.enabled.then(|| {
            self.peers
                .get(peer)
                .copied()
                .or_else(|| self.opt_in.as_ref().and_then(|store| store.rule(peer)))
                .unwrap_or_default()
        })
    }

    /// [`Self::with_opt_in`] with the operator's own file; a host with no config directory
    /// has no opt-ins.
    fn with_operator_opt_in(self) -> Result<Self, PolicyError> {
        match OptInStore::in_config_dir() {
            Ok(store) => self.with_opt_in(store),
            Err(_) => Ok(self),
        }
    }

    /// Put the operator's pairing opt-ins under this policy: they add rules for peers the
    /// profile does not list, and switch conversation on only when the profile says nothing
    /// about it. An opt-in file that cannot be read is an invalid policy: nothing is applied.
    fn with_opt_in(mut self, store: OptInStore) -> Result<Self, PolicyError> {
        let peers = store
            .peers()
            .map_err(|why| PolicyError(format!("the conversation opt-in file: {why}")))?;
        if !peers.is_empty() && self.profile_enabled.is_none() {
            self.enabled = true;
        }
        self.opt_in = Some(store);
        Ok(self)
    }

    /// The mailbox verdict inputs for one arrival, or `None` when it must be
    /// refused outright (off, or the operator refuses this peer).
    #[must_use]
    pub fn ingest_policy(&self, peer: &PeerId) -> Option<IngestPolicy> {
        let rule = self
            .rule(peer)
            .filter(|rule| rule.accept != Accept::Refuse)?;
        Some(IngestPolicy {
            allow_unsolicited: rule.accept == Accept::Allow,
            deny: false,
            can_interrupt: self.can_interrupt(&PrincipalKey::Peer(peer.clone())),
            hold_expected: false,
        })
    }

    /// The interrupt gate, the one authorization point: asked at ingest, at activation and
    /// again at a held release, never answered from message content. Only a paired peer
    /// whose own rule sets `can_interrupt` and does not refuse it may interrupt; a local
    /// session never does (D-165), and neither does a peer the profile does not list or
    /// when conversation is off. Expiry and revocation are re-checked at the cancellation
    /// commit (`ConversationReceiver::commit_cancel`).
    #[must_use]
    pub fn can_interrupt(&self, principal: &PrincipalKey) -> bool {
        match principal {
            PrincipalKey::Peer(peer) => self
                .rule(peer)
                .is_some_and(|rule| rule.can_interrupt && rule.accept != Accept::Refuse),
            PrincipalKey::Local(_) => false,
        }
    }

    /// The fixed notice owed when a profile permits interrupt for any peer.
    fn interrupt_notice(&self) -> Option<String> {
        (self.enabled && self.peers.values().any(|rule| rule.can_interrupt))
            .then(|| INTERRUPT_PERMITTED.to_owned())
    }

    #[must_use]
    pub fn limits(&self) -> MailboxLimits {
        let base = MailboxLimits::default();
        MailboxLimits {
            peer_wakes: self.peer_wakes.unwrap_or(base.peer_wakes),
            session_wakes: self.session_wakes.unwrap_or(base.session_wakes),
            ..base
        }
    }
}

/// Whether the workspace carries a file that *tries* to set conversation policy.
/// It looks at names only: a dedicated policy file, or a `conversation` key in
/// the pin roster. Nothing it contains is read as policy or echoed.
fn workspace_attempts_policy(workspace: &Path) -> bool {
    let dir = workspace.join(".rustain");
    if ["conversation.json", "conversation.toml"]
        .iter()
        .any(|name| dir.join(name).exists())
    {
        return true;
    }
    crate::adapters::peer_authority::roster_has_root_key(workspace, "conversation")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u8) -> PeerId {
        PeerId::from_public_key(&[n; 32]).unwrap()
    }

    fn parse(text: &str) -> Result<ConversationPolicy, PolicyError> {
        let value: toml::Value = toml::from_str(text).unwrap();
        ConversationPolicy::from_tools_config(value.get("tools").and_then(|t| t.get("config")))
    }

    #[test]
    fn no_table_means_off_and_a_listed_peer_alone_enables_nothing() {
        assert!(parse("").unwrap().ingest_policy(&peer(1)).is_none());
        let listed = format!(
            "[tools.config.conversation.peers.{}]\naccept = \"allow\"\ncan_interrupt = true\n",
            peer(1).as_str()
        );
        let policy = parse(&listed).unwrap();
        assert!(!policy.enabled());
        assert!(policy.ingest_policy(&peer(1)).is_none());
        assert!(!policy.can_interrupt(&PrincipalKey::Peer(peer(1))));
    }

    #[test]
    fn the_agents_permission_to_send_is_its_own_default_off_and_never_implied_by_accepting() {
        let text = format!(
            "[tools.config.conversation]\nenabled = true\n\
             [tools.config.conversation.peers.{}]\naccept = \"allow\"\ncan_interrupt = true\n\
             [tools.config.conversation.peers.{}]\nagent_sends = true\n",
            peer(1).as_str(),
            peer(2).as_str()
        );
        let policy = parse(&text).unwrap();
        assert!(
            !policy.rule(&peer(1)).unwrap().agent_sends,
            "accept and interrupt imply nothing"
        );
        assert!(policy.rule(&peer(2)).unwrap().agent_sends);
        assert!(
            !policy.rule(&peer(3)).unwrap().agent_sends,
            "an unlisted peer gets nothing"
        );
        assert!(
            parse(&format!(
                "[tools.config.conversation]\nenabled = true\n\
             [tools.config.conversation.peers.{}]\nagent_sends = \"yes\"\n",
                peer(1).as_str()
            ))
            .is_err()
        );
    }

    #[test]
    fn accept_and_interrupt_are_independent_and_default_to_hold_and_off() {
        let text = format!(
            "[tools.config.conversation]\nenabled = true\n\
             [tools.config.conversation.peers.{}]\naccept = \"allow\"\n\
             [tools.config.conversation.peers.{}]\ncan_interrupt = true\n",
            peer(1).as_str(),
            peer(2).as_str()
        );
        let policy = parse(&text).unwrap();
        let one = policy.ingest_policy(&peer(1)).unwrap();
        assert!(one.allow_unsolicited && !one.can_interrupt);
        let two = policy.ingest_policy(&peer(2)).unwrap();
        assert!(
            !two.allow_unsolicited && two.can_interrupt,
            "interrupt and accept are independent: can_interrupt grants no unsolicited accept"
        );
        assert!(policy.rule(&peer(2)).unwrap().can_interrupt);
        assert!(policy.can_interrupt(&PrincipalKey::Peer(peer(2))));
        assert!(!policy.can_interrupt(&PrincipalKey::Peer(peer(1))));
        assert_eq!(
            policy.interrupt_notice().as_deref(),
            Some(INTERRUPT_PERMITTED)
        );
        assert!(
            parse("[tools.config.conversation]\nenabled = true\n")
                .unwrap()
                .interrupt_notice()
                .is_none()
        );
        let stranger = policy.ingest_policy(&peer(3)).unwrap();
        assert!(!stranger.allow_unsolicited && !stranger.can_interrupt);
    }

    #[test]
    fn only_a_peer_rule_with_can_interrupt_grants_interrupt_and_a_local_session_never_does() {
        use crate::domain::models::conversation_delivery::LocalPrincipal;

        let text = format!(
            "[tools.config.conversation]\nenabled = true\n\
             [tools.config.conversation.peers.{}]\ncan_interrupt = true\n\
             [tools.config.conversation.peers.{}]\naccept = \"refuse\"\ncan_interrupt = true\n\
             [tools.config.conversation.peers.{}]\naccept = \"allow\"\n",
            peer(1).as_str(),
            peer(2).as_str(),
            peer(3).as_str()
        );
        let policy = parse(&text).unwrap();
        assert!(policy.can_interrupt(&PrincipalKey::Peer(peer(1))));
        assert!(
            !policy.can_interrupt(&PrincipalKey::Peer(peer(2))),
            "a refused peer never interrupts"
        );
        assert!(
            !policy.can_interrupt(&PrincipalKey::Peer(peer(3))),
            "listing and accepting is not permission"
        );
        assert!(
            !policy.can_interrupt(&PrincipalKey::Peer(peer(9))),
            "an unlisted peer gets nothing"
        );
        for session in ["session-0123456789abcdef0123456789abcdef", "laptop-a"] {
            assert!(
                !policy.can_interrupt(&PrincipalKey::Local(
                    LocalPrincipal::parse(session).unwrap()
                )),
                "a local principal never interrupts (D-165): {session}"
            );
        }
        // Conversation off: the same table grants nothing.
        let off = text.replace("enabled = true", "enabled = false");
        assert!(
            !parse(&off)
                .unwrap()
                .can_interrupt(&PrincipalKey::Peer(peer(1)))
        );
    }

    #[test]
    fn refuse_and_malformed_tables_fail_closed() {
        let refused = format!(
            "[tools.config.conversation]\nenabled = true\n\
             [tools.config.conversation.peers.{}]\naccept = \"refuse\"\n",
            peer(1).as_str()
        );
        assert!(parse(&refused).unwrap().ingest_policy(&peer(1)).is_none());
        for text in [
            "[tools.config.conversation]\nenabled = \"yes\"\n",
            "[tools.config.conversation]\nenabled = true\nsurprise = 1\n",
            "[tools.config.conversation]\nenabled = true\npeer_wakes = 0\n",
            "[tools.config.conversation]\nenabled = true\n[tools.config.conversation.peers.not-a-peer]\n",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn operator_quotas_replace_the_defaults() {
        let policy = parse(
            "[tools.config.conversation]\nenabled = true\npeer_wakes = 2\nsession_wakes = 3\n",
        )
        .unwrap();
        let limits = policy.limits();
        assert_eq!((limits.peer_wakes, limits.session_wakes), (2, 3));
        let default = ConversationPolicy::disabled().limits();
        assert_eq!((default.peer_wakes, default.session_wakes), (5, 20));
    }

    fn opted(peers: &[PeerId]) -> (tempfile::TempDir, OptInStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = OptInStore::at(dir.path().join(super::super::opt_in::FILE_NAME));
        for peer in peers {
            store.add(peer).unwrap();
        }
        (dir, store)
    }

    /// 26.7 AC6: with no opt-in the profile alone decides, exactly as before; with one, a
    /// profile that says nothing gets conversation on for that peer and for no one else.
    #[test]
    fn a_pairing_opt_in_switches_conversation_on_for_that_peer_only() {
        let (_dir, none) = opted(&[]);
        let off = parse("").unwrap().with_opt_in(none).unwrap();
        assert!(
            !off.enabled() && off.rule(&peer(1)).is_none(),
            "no opt-in: as today"
        );

        let (_dir, store) = opted(&[peer(1)]);
        let on = parse("").unwrap().with_opt_in(store).unwrap();
        assert!(on.enabled());
        let rule = on.rule(&peer(1)).unwrap();
        assert_eq!((rule.accept, rule.agent_sends), (Accept::Allow, true));
        assert!(!rule.can_interrupt, "an opt-in never grants the interrupt");
        let stranger = on.rule(&peer(2)).unwrap();
        assert_eq!(
            (stranger.accept, stranger.agent_sends),
            (Accept::Hold, false)
        );
        assert!(on.ingest_policy(&peer(1)).unwrap().allow_unsolicited);
    }

    /// 26.7 AC6: a rule the operator wrote for the peer wins, and an explicit `enabled =
    /// false` keeps conversation off: the opt-in never widens what was written by hand.
    #[test]
    fn a_hand_written_rule_and_an_explicit_off_win_over_the_opt_in() {
        let (_dir, store) = opted(&[peer(1), peer(2)]);
        let written = format!(
            "[tools.config.conversation]\nenabled = true\n\
             [tools.config.conversation.peers.{}]\naccept = \"refuse\"\n\
             [tools.config.conversation.peers.{}]\naccept = \"hold\"\ncan_interrupt = true\n",
            peer(1).as_str(),
            peer(2).as_str()
        );
        let policy = parse(&written).unwrap().with_opt_in(store.clone()).unwrap();
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Refuse);
        assert!(policy.ingest_policy(&peer(1)).is_none(), "still refused");
        let held = policy.rule(&peer(2)).unwrap();
        assert_eq!(held.accept, Accept::Hold);
        assert!(!held.agent_sends, "the hand-written rule is the whole rule");

        let off = parse("[tools.config.conversation]\nenabled = false\n")
            .unwrap()
            .with_opt_in(store)
            .unwrap();
        assert!(!off.enabled() && off.rule(&peer(1)).is_none());
    }

    /// 26.7 AC6: revoke removes what the opt-in added, on a policy that is already running:
    /// the file is read at every lookup.
    #[test]
    fn an_opt_in_added_or_removed_after_load_acts_on_the_running_policy() {
        let (_dir, store) = opted(&[]);
        let policy = parse("[tools.config.conversation]\nenabled = true\n")
            .unwrap()
            .with_opt_in(store.clone())
            .unwrap();
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Hold);
        store.add(&peer(1)).unwrap();
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Allow);
        store.remove(&peer(1)).unwrap();
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Hold);
    }

    /// A file that is not an opt-in file is an invalid policy: nothing from it applies.
    #[test]
    fn an_unreadable_opt_in_file_disables_conversation_with_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        let store = OptInStore::at(dir.path().join(super::super::opt_in::FILE_NAME));
        std::fs::write(store.path(), "enabled = true\n").unwrap();
        let error = parse("")
            .unwrap()
            .with_opt_in(store)
            .expect_err("a key an opt-in file does not have");
        assert!(
            error.to_string().contains("conversation opt-in file"),
            "{error}"
        );
    }
}
