//! `rustain pair` — the server's half of first contact (Story 26.2).
//!
//! One command mints a single-use link, prints it **on this terminal and nowhere
//! else**, waits for the control centre to read it, shows the three words, and asks
//! the operator whether they match. Nothing is trusted until both operators have
//! said yes; this command never answers for its operator: it needs an interactive
//! terminal for the question and refuses to start without one.
//!
//! The one exception is a try-it run (story 26.7): in a terminal that the run started,
//! the run's script may answer through its decision port, after the same 500 ms, and the
//! terminal says REPLAY at the start and at every answer it gave. Nowhere else is there
//! a way to answer but typing.
//!
//! The words printed here are the ones the contract names (`EXPERIENCE.md`,
//! composition 3): the link block, the words row, and the `[y] Words match   [n]
//! They differ` question. Every ending prints [`PairEnding::statement`], the same
//! sentence the TUI shows.
//!
//! A build without the relay server and the peer transport (or off Linux) parses
//! the command and says what it lacks; it mints nothing.

use crate::domain::models::{PairReceipt, PairStage, PairView};

/// The copy a build with no pairing prints.
pub const UNAVAILABLE: &str = "rustain pair needs Linux and a build with the relay-server and \
    p2p features. This build cannot pair. Nothing was made.";

/// Said when stdin or stdout is not a terminal.
pub const NEEDS_TERMINAL: &str = "rustain pair needs an interactive terminal: the question \
    \"do the three words match?\" is answered by a person, never by a script. Nothing was made.";

/// Said after the link when the operator started with `--talk`.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
const TALK_NOTE: &str = "Conversation: ON for this pairing (--talk). If you both confirm the words, \
    your agent and this peer may talk; `rustain peer revoke` takes it back. Nothing is written \
    until you confirm.";

/// The block that carries the link (the only place it is ever shown).
#[must_use]
pub fn link_block(link: &str, relay: &str) -> String {
    format!(
        "Pairing link (works once; expires in 10:00), through {relay}:\n\n  {link}\n\nOn the \
         control centre, paste this link (or run /pair, then paste). It is kept out of the \
         composer, the transcript and history.\n\nWaiting for the other side..."
    )
}

/// The lines to print when `view` becomes `stage`. Empty when nothing new is said.
#[must_use]
pub fn lines_for(view: &PairView) -> Vec<String> {
    let peer = view.peer_label();
    match &view.stage {
        PairStage::Contacting => vec![format!(
            "Another rustain reached this link through {}.\nIts name: {peer} (taken from its \
             key, not verified)",
            view.relay
        )],
        PairStage::WaitingForPeer { .. } => Vec::new(),
        PairStage::Comparing {
            words,
            voted: false,
            ..
        } => vec![
            format!("Words:     {}", words.join("  ")),
            "Are the same three words on the other screen?   Type y if they match, n if they differ."
                .to_owned(),
            format!(
                "Type t instead of y if they match and you also want your agent and {peer} to be \
                 able to talk (recorded in your config directory; `rustain peer revoke` takes it \
                 back)."
            ),
            "Compare in another channel (call or chat). Nothing is trusted until both say y."
                .to_owned(),
        ],
        PairStage::Comparing { voted: true, .. } => {
            vec![format!("You confirmed. Waiting for {peer} to confirm...")]
        }
        PairStage::Cancelling => vec!["Cancellation requested.".to_owned()],
        PairStage::Finalizing => vec![
            "Both of you confirmed. Saving the pairing and checking reach through the relay..."
                .to_owned(),
        ],
        PairStage::Paired(receipt) => receipt_lines(receipt),
        PairStage::Ended(ending) => vec![ending.statement(peer)],
    }
}

/// The completed pairing, as the terminal prints it.
#[must_use]
pub fn receipt_lines(receipt: &PairReceipt) -> Vec<String> {
    receipt.rows()
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod live {
    use std::io::{BufRead as _, IsTerminal as _, Write as _};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{NEEDS_TERMINAL, TALK_NOTE, lines_for, link_block};
    use crate::adapters::pair_session::{Command, Session, relay_label};
    use crate::adapters::run_port::{self, Answer, Decision, Pending, RunPort};
    use crate::domain::models::PairStage;
    use crate::infrastructure::runtime::pair_host::{IpcOwner, issuer_env};

    /// A key pressed before the words had been on screen this long is dropped:
    /// nothing typed ahead of the question can answer it.
    const INERT: Duration = Duration::from_millis(500);

    pub(super) fn print_id() -> i32 {
        match crate::infrastructure::runtime::pair_host::host_public_id() {
            Ok(id) => {
                println!("{id}");
                0
            }
            Err(message) => {
                eprintln!("rustain pair: {message}");
                1
            }
        }
    }

    pub(super) async fn run(talk: bool) -> i32 {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            eprintln!("rustain pair: {NEEDS_TERMINAL}");
            return 2;
        }
        let workspace = match crate::infrastructure::paths::workspace_dir() {
            Ok(workspace) => workspace,
            Err(error) => {
                eprintln!("rustain pair: no workspace ({error}). Nothing was made.");
                return 1;
            }
        };
        if let Some(notice) = crate::adapters::peer_authority::legacy_notice(&workspace) {
            eprintln!("rustain pair: {notice}");
        }
        let runtime = tokio::runtime::Handle::current();
        let owner = Arc::new(IpcOwner::new(workspace.clone(), runtime));
        let env = match issuer_env(&workspace, owner, talk) {
            Ok(env) => env,
            Err(message) => {
                eprintln!("rustain pair: {message}");
                return 1;
            }
        };
        let relay = relay_label(env.rendezvous.origin());
        let minted = tokio::task::spawn_blocking(move || Session::issue(env)).await;
        let (session, link) = match minted {
            Ok(Ok(made)) => made,
            Ok(Err(ending)) => {
                eprintln!("rustain pair: {}", ending.statement("the other side"));
                return 1;
            }
            Err(error) => {
                eprintln!("rustain pair: could not start ({error}). Nothing was made.");
                return 1;
            }
        };
        println!("{}", link_block(&link.encode(), &relay));
        if talk {
            println!("{TALK_NOTE}");
        }
        drop(link);
        drive(session).await
    }

    /// What the words on screen offer a replayed decision, with the guard a typed line
    /// meets.
    fn offer(stage: &PairStage, armed_at: Option<Instant>) -> Option<Decision> {
        let PairStage::Comparing {
            words,
            decision,
            voted,
            ..
        } = stage
        else {
            return None;
        };
        let armed = armed_at.is_some_and(|armed| Instant::now() >= armed);
        let answers = if *voted {
            vec![Answer::No]
        } else {
            vec![Answer::Yes, Answer::No]
        };
        Some(run_port::pair_decision(words, *decision, armed, answers))
    }

    /// The operator's answer to the comparison on screen, typed or replayed.
    fn vote(session: &Session, stage: &PairStage, yes: bool, talk: bool) {
        match stage {
            PairStage::Comparing {
                voted: false,
                decision,
                ..
            } if yes => {
                session.send(if talk {
                    Command::YesTalk {
                        decision: *decision,
                    }
                } else {
                    Command::Yes {
                        decision: *decision,
                    }
                });
            }
            PairStage::Comparing { decision, .. } if !yes => {
                session.send(Command::No {
                    decision: *decision,
                });
            }
            _ => {}
        }
    }

    /// The next request of the run's launcher; never ready without a port.
    async fn next_request(port: &mut Option<RunPort>) -> Option<Pending> {
        match port {
            Some(port) => port.next().await,
            None => std::future::pending().await,
        }
    }

    async fn drive(session: Session) -> i32 {
        let mut views = session.subscribe();
        let mut port = run_port::adopt(true);
        if port.is_some() {
            println!("REPLAY: this run's script answers for this terminal.");
            let _ = std::io::stdout().flush();
        }
        // Lines typed at the terminal, stamped when they arrived.
        let (typed_tx, mut typed) = tokio::sync::mpsc::unbounded_channel::<(Instant, String)>();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            let mut lines = stdin.lock().lines();
            while let Some(Ok(line)) = lines.next() {
                if typed_tx.send((Instant::now(), line)).is_err() {
                    break;
                }
            }
        });
        let mut armed_at: Option<Instant> = None;
        let mut asked = false;
        let mut last = None;
        loop {
            let view = views.borrow_and_update().clone();
            if last.as_ref() != Some(&view.stage) {
                for line in lines_for(&view) {
                    println!("{line}");
                }
                let _ = std::io::stdout().flush();
                if matches!(view.stage, PairStage::Comparing { voted: false, .. }) && !asked {
                    asked = true;
                    armed_at = Some(Instant::now() + INERT);
                }
                last = Some(view.stage.clone());
            }
            match &view.stage {
                PairStage::Paired(_) => return 0,
                PairStage::Ended(_) => return 1,
                _ => {}
            }
            tokio::select! {
                changed = views.changed() => {
                    if changed.is_err() {
                        return 1;
                    }
                }
                typed_line = typed.recv() => {
                    let Some((at, line)) = typed_line else { continue };
                    let live = armed_at.is_some_and(|armed| at >= armed);
                    let answer = line.trim().to_lowercase();
                    if live && matches!(view.stage, PairStage::Comparing { .. }) {
                        match answer.as_str() {
                            "y" | "yes" => vote(&session, &view.stage, true, false),
                            "t" | "talk" => vote(&session, &view.stage, true, true),
                            "n" | "no" => vote(&session, &view.stage, false, false),
                            _ => {}
                        }
                    }
                }
                request = next_request(&mut port) => {
                    let Some(request) = request else {
                        port = None;
                        continue;
                    };
                    let offered = offer(&view.stage, armed_at);
                    let queued = usize::from(offered.is_some());
                    let answered = port
                        .as_mut()
                        .and_then(|port| port.serve(request, offered, queued));
                    if let Some(answer) = answered {
                        println!("REPLAY: the script answered {}.", answer.name());
                        let _ = std::io::stdout().flush();
                        vote(&session, &view.stage, answer == Answer::Yes, false);
                    }
                }
            }
        }
    }
}

/// Run `rustain pair` (or `rustain pair --id`); the exit code. `talk` is the operator's
/// explicit conversation opt-in for this pairing (`--talk`).
pub async fn run(id_only: bool, talk: bool) -> i32 {
    #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
    {
        if id_only {
            return live::print_id();
        }
        live::run(talk).await
    }
    #[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
    {
        let _ = (id_only, talk);
        eprintln!("rustain pair: {UNAVAILABLE}");
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comparing(voted: bool) -> PairView {
        PairView {
            issuer: true,
            relay: "relay.example".into(),
            peer: Some("agent-1a2b3c4d".into()),
            stage: PairStage::Comparing {
                words: ["amber".into(), "fox".into(), "river".into()],
                expires_in_secs: Some(500),
                voted,
                decision: 7,
            },
        }
    }

    #[test]
    fn the_words_and_the_question_are_the_contracts_and_after_y_only_waiting_remains() {
        let lines = lines_for(&comparing(false)).join("\n");
        assert!(lines.contains("Words:     amber  fox  river"), "{lines}");
        assert!(
            lines.contains("Type y if they match, n if they differ."),
            "{lines}"
        );
        let after = lines_for(&comparing(true)).join("\n");
        assert_eq!(
            after,
            "You confirmed. Waiting for agent-1a2b3c4d to confirm..."
        );
        assert!(!after.contains("Type y"));
    }

    #[test]
    fn the_link_is_printed_once_in_its_own_block() {
        let block = link_block("rustain-pair-v1.x", "relay.example");
        assert!(block.contains("works once; expires in 10:00"));
        assert!(block.matches("rustain-pair-v1.x").count() == 1);
        for stage in [
            PairStage::Contacting,
            PairStage::Cancelling,
            PairStage::Finalizing,
        ] {
            let view = PairView {
                issuer: true,
                relay: "relay.example".into(),
                peer: None,
                stage,
            };
            assert!(!lines_for(&view).join("\n").contains("rustain-pair-"));
        }
    }
}
