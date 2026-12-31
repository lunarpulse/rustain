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
//! One operator decision sits beside the profile: the `t` answer at a pairing's words. It is
//! recorded in that pairing's own record in the peer authority store (never a file a tool could
//! write) and says only that this workspace's agent and that one peer may talk. It adds a rule
//! for that peer when the profile does not list it, and lets conversation compose where the
//! profile says nothing about `enabled`; it changes nothing for any other peer, and an explicit
//! `enabled = false` always wins.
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
    /// The operator's conversation consent, asked of the pairing record at every lookup.
    consent: Option<Consent>,
    peer_wakes: Option<usize>,
    session_wakes: Option<usize>,
}

/// Where the operator's per-pairing conversation consent is read from: the tool-protected
/// consent record, matched to the promoted grant of the journal. Asked afresh at each lookup, so
/// a revoke or a re-pair is seen at once and nothing is cached.
#[derive(Clone)]
pub struct Consent {
    peer: std::sync::Arc<dyn Fn(&PeerId) -> bool + Send + Sync>,
    /// Whether the `t` of that peer's pairing still stands (not withdrawn): only this lets the
    /// sender-consent card be skipped.
    standing: std::sync::Arc<dyn Fn(&PeerId) -> bool + Send + Sync>,
    /// Whether that peer's consent record cannot be read: its messages are held and the writer
    /// is asked, as for a peer the profile lists with no rule (never refused unseen, never
    /// widened).
    unreadable: std::sync::Arc<dyn Fn(&PeerId) -> bool + Send + Sync>,
    exists: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
}

impl std::fmt::Debug for Consent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Consent")
    }
}

impl Consent {
    /// The consent recorded in `workspace`'s pairings.
    #[must_use]
    pub fn of_workspace(workspace: &Path) -> Self {
        let for_peer = workspace.to_path_buf();
        let for_standing = workspace.to_path_buf();
        let for_unreadable = workspace.to_path_buf();
        let any = workspace.to_path_buf();
        Self {
            peer: std::sync::Arc::new(move |peer| {
                super::consent::ConsentStore::standard().is_some_and(|store| {
                    crate::adapters::peer_authority::talk_consent(&for_peer, peer, &store)
                })
            }),
            standing: std::sync::Arc::new(move |peer| {
                super::consent::ConsentStore::standard().is_some_and(|store| {
                    crate::adapters::peer_authority::talk_standing(&for_standing, peer, &store)
                })
            }),
            unreadable: std::sync::Arc::new(move |peer| {
                // With no store at all nothing was recorded; with one, an unreadable record is
                // the question.
                super::consent::ConsentStore::standard().is_some_and(|store| {
                    crate::adapters::peer_authority::talk_unreadable(&for_unreadable, peer, &store)
                })
            }),
            exists: std::sync::Arc::new(move || {
                super::consent::ConsentStore::standard().is_some_and(|store| {
                    crate::adapters::peer_authority::talk_consent_exists(&any, &store)
                })
            }),
        }
    }

    /// Consent from three functions (a test's).
    #[must_use]
    pub fn from_fns(
        peer: impl Fn(&PeerId) -> bool + Send + Sync + 'static,
        standing: impl Fn(&PeerId) -> bool + Send + Sync + 'static,
        exists: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            peer: std::sync::Arc::new(peer),
            standing: std::sync::Arc::new(standing),
            unreadable: std::sync::Arc::new(|_| false),
            exists: std::sync::Arc::new(exists),
        }
    }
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

/// What the `t` answer grants: automatic queueing from that peer and the agent's permission to
/// send to it. Never the interrupt.
fn consent_rule() -> PeerRule {
    PeerRule {
        accept: Accept::Allow,
        can_interrupt: false,
        agent_sends: true,
    }
}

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
            consent: None,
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
            .map(|policy| policy.with_consent(Consent::of_workspace(workspace)))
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
            .map(|policy| policy.with_consent(Consent::of_workspace(workspace)))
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

    /// The operator's rule for `peer`: hold with no interrupt unless listed. `None` when
    /// conversation is off for that peer.
    ///
    /// With `enabled = true` in the profile every peer has a rule (its listed one, else the
    /// one its pairing's `t` consent grants, else hold). With `enabled` unwritten, only a peer
    /// whose own pairing carries the consent has a rule, and the profile's rule for it, if any,
    /// still wins; every other peer is refused as if conversation were off, and a dormant rule
    /// the profile lists for one of them stays dormant. `enabled = false` is off for all.
    #[must_use]
    pub fn rule(&self, peer: &PeerId) -> Option<PeerRule> {
        if self.profile_enabled == Some(false) {
            return None;
        }
        let listed = self.peers.get(peer).copied();
        let consented = self
            .consent
            .as_ref()
            .is_some_and(|consent| (consent.peer)(peer));
        match (self.enabled, consented) {
            (true, _) => Some(
                listed
                    .or_else(|| consented.then(consent_rule))
                    .unwrap_or_default(),
            ),
            (false, true) => Some(listed.unwrap_or_else(consent_rule)),
            // The record that would have said `t` cannot be read: ask, do not refuse unseen.
            // Not a dormant listed rule: no `allow`, no `agent_sends`, no `can_interrupt` from a
            // state that proved nothing. The writer's card decides, and the message is held.
            (false, false) if self.consent_unreadable(peer) => Some(PeerRule::default()),
            (false, false) => None,
        }
    }

    /// Whether the `t` this host's operator gave at `peer`'s current pairing still stands: the
    /// record of that very ceremony and key, not withdrawn by `team untrust`, asked afresh. It
    /// decides only whether the writer's sender-consent card is needed for conversation
    /// content; [`Self::rule`] still decides what the content may do. `enabled = false` in the
    /// profile is off for all.
    #[must_use]
    pub fn talks(&self, peer: &PeerId) -> bool {
        self.profile_enabled != Some(false)
            && self
                .consent
                .as_ref()
                .is_some_and(|consent| (consent.standing)(peer))
    }

    /// Whether conversation should be composed at all: the profile enables it, or, with the
    /// profile silent, a pairing of this workspace carries the operator's consent. This is the
    /// machinery, not a permission: [`Self::rule`] decides, peer by peer.
    #[must_use]
    pub fn composes(&self) -> bool {
        self.enabled
            || (self.profile_enabled.is_none()
                && self
                    .consent
                    .as_ref()
                    .is_some_and(|consent| (consent.exists)()))
    }

    /// What the profile wrote for `enabled`, if anything.
    #[must_use]
    pub fn profile_enabled(&self) -> Option<bool> {
        self.profile_enabled
    }

    /// The rule the profile itself lists for `peer`.
    #[must_use]
    pub fn listed_rule(&self, peer: &PeerId) -> Option<PeerRule> {
        self.peers.get(peer).copied()
    }

    /// Whether the operator's consent record for `peer` cannot be read (see [`Consent`]).
    fn consent_unreadable(&self, peer: &PeerId) -> bool {
        self.consent
            .as_ref()
            .is_some_and(|consent| (consent.unreadable)(peer))
    }

    /// Put the operator's conversation consent under this policy.
    #[must_use]
    pub fn with_consent(mut self, consent: Consent) -> Self {
        self.consent = Some(consent);
        self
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

    fn consenting(peers: &[PeerId], exists: bool) -> Consent {
        let peers: Vec<PeerId> = peers.to_vec();
        let standing = peers.clone();
        Consent::from_fns(
            move |peer| peers.contains(peer),
            move |peer| standing.contains(peer),
            move || exists,
        )
    }

    /// 26.7 AC6: consent for one peer changes nothing for any other. With the profile silent
    /// the consenting peer is allowed, an unconsenting peer is refused as if conversation were
    /// off, and a rule the profile lists for it stays dormant.
    #[test]
    fn consent_for_one_peer_switches_nothing_on_for_another() {
        let off = parse("").unwrap().with_consent(consenting(&[], false));
        assert!(
            !off.composes() && off.rule(&peer(1)).is_none(),
            "no consent: as today"
        );

        let dormant = format!(
            "[tools.config.conversation.peers.{}]\naccept = \"allow\"\ncan_interrupt = true\n\
             agent_sends = true\n",
            peer(2).as_str()
        );
        let on = parse(&dormant)
            .unwrap()
            .with_consent(consenting(&[peer(1)], true));
        assert!(
            on.composes(),
            "the machinery exists for the consenting pairing"
        );
        let rule = on.rule(&peer(1)).unwrap();
        assert_eq!((rule.accept, rule.agent_sends), (Accept::Allow, true));
        assert!(!rule.can_interrupt, "consent never grants the interrupt");
        assert!(on.ingest_policy(&peer(1)).unwrap().allow_unsolicited);
        assert!(
            on.rule(&peer(2)).is_none(),
            "another peer is refused, its dormant rule too"
        );
        assert!(on.ingest_policy(&peer(2)).is_none());
        assert!(!on.can_interrupt(&PrincipalKey::Peer(peer(2))));
        assert!(on.rule(&peer(3)).is_none());
    }

    /// 26.7 AC6: a rule the operator wrote for the peer wins over consent, and an explicit
    /// `enabled = false` keeps conversation off.
    #[test]
    fn a_hand_written_rule_and_an_explicit_off_win_over_the_consent() {
        let written = format!(
            "[tools.config.conversation]\nenabled = true\n\
             [tools.config.conversation.peers.{}]\naccept = \"refuse\"\n\
             [tools.config.conversation.peers.{}]\naccept = \"hold\"\ncan_interrupt = true\n",
            peer(1).as_str(),
            peer(2).as_str()
        );
        let policy = parse(&written)
            .unwrap()
            .with_consent(consenting(&[peer(1), peer(2)], true));
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Refuse);
        assert!(policy.ingest_policy(&peer(1)).is_none(), "still refused");
        let held = policy.rule(&peer(2)).unwrap();
        assert_eq!(held.accept, Accept::Hold);
        assert!(!held.agent_sends, "the hand-written rule is the whole rule");
        // A peer the profile does not list, under `enabled = true`, takes its consent.
        assert_eq!(policy.rule(&peer(3)).unwrap().accept, Accept::Hold);

        let off = parse("[tools.config.conversation]\nenabled = false\n")
            .unwrap()
            .with_consent(consenting(&[peer(1)], true));
        assert!(!off.composes() && off.rule(&peer(1)).is_none());
    }

    /// 26.7 AC6: consent is asked of the pairing record at every lookup, so ending the pairing
    /// ends it on a running policy.
    #[test]
    fn consent_withdrawn_after_load_acts_on_the_running_policy() {
        let given = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let seen = given.clone();
        let policy = parse("[tools.config.conversation]\nenabled = true\n")
            .unwrap()
            .with_consent(Consent::from_fns(
                move |_| seen.load(std::sync::atomic::Ordering::SeqCst),
                |_| true,
                || true,
            ));
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Allow);
        given.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Hold);
    }

    /// 26.12: a withdrawn `t` ends only the card skip; the pairing's policy grant is as `t` gave
    /// it, and `enabled = false` is off for the card skip too.
    #[test]
    fn a_withdrawn_t_keeps_its_policy_grant_but_no_longer_skips_the_card() {
        let standing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let seen = standing.clone();
        let policy = parse("[tools.config.conversation]\nenabled = true\n")
            .unwrap()
            .with_consent(Consent::from_fns(
                |_| true,
                move |_| seen.load(std::sync::atomic::Ordering::SeqCst),
                || true,
            ));
        assert!(policy.talks(&peer(1)));
        standing.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!policy.talks(&peer(1)));
        assert_eq!(policy.rule(&peer(1)).unwrap().accept, Accept::Allow);
        let off = parse("[tools.config.conversation]\nenabled = false\n")
            .unwrap()
            .with_consent(consenting(&[peer(1)], true));
        assert!(!off.talks(&peer(1)));
    }
}
