//! Launcher harness for the try-it pack's replay (Story 26.7, slice 4d).
//!
//! A separate `[[bin]]` so the replay's cut witness, which is not a flag of the shipped
//! command, runs on a real launcher process on its main thread:
//! `try-replay-harness <rustain> <runtime-root> <plain SCENE [deny BINDING|stall HOLD]|cut>`. A
//! `stall` reaches the overlap of HOLD and never releases it (the interrupt witness). A `deny` is a
//! negative control: the decision the scene awaits as BINDING is answered `deny`. It prints what `rustain try` does (each scene's line as it ends, then the summary), then `HELD` or `NOT HELD`, and exits 0 when every
//! scene held.

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod host {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::Duration;

    use rustain::adapters::try_pack::{ReplayOptions, Selection, replay_run};

    pub async fn run() -> ExitCode {
        let mut args = std::env::args().skip(1);
        let (Some(binary), Some(root), Some(mode)) = (args.next(), args.next(), args.next()) else {
            eprintln!(
                "usage: try-replay-harness <rustain> <runtime-root> <plain SCENE [deny BINDING]|cut>"
            );
            return ExitCode::from(64);
        };
        let (selection, cut) = match (mode.as_str(), args.next()) {
            ("cut", _) => (Selection::Scene(2), true),
            ("plain", Some(scene)) => match scene.parse() {
                Ok(scene) => (Selection::Scene(scene), false),
                Err(_) => return ExitCode::from(64),
            },
            _ => return ExitCode::from(64),
        };
        let (mut deny, mut stall) = (None, None);
        match (args.next().as_deref(), args.next()) {
            (None, _) => {}
            (Some("deny"), Some(binding)) => deny = Some(binding),
            (Some("stall"), Some(hold)) => stall = Some(hold),
            _ => return ExitCode::from(64),
        }
        let options = ReplayOptions {
            binary: PathBuf::from(binary),
            selection,
            runtime_root: Some(PathBuf::from(root)),
            watch_bound: Duration::from_secs(120),
            cut,
            deny,
            stall,
        };
        match replay_run(options).await {
            Err(sentence) => {
                eprintln!("{sentence}");
                ExitCode::from(2)
            }
            Ok(ledger) => {
                for line in ledger.summary() {
                    println!("{line}");
                }
                if ledger.held() {
                    println!("HELD");
                    ExitCode::SUCCESS
                } else {
                    println!("NOT HELD");
                    ExitCode::from(1)
                }
            }
        }
    }
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    host::run().await
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
fn main() {
    eprintln!("the try-replay harness needs Linux and the relay-server and p2p features");
    std::process::exit(2);
}
