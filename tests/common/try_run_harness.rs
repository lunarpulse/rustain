//! Launcher harness for the try-it pack's owned run (Story 26.7, slice 2).
//!
//! A separate `[[bin]]` (not a mode of the product binary) so the run is exercised
//! end-to-end from a real launcher process that tests can signal, kill and observe:
//! `try-run-harness <rustain> <runtime-root> <ready-seconds> <issuer> <actor>...`.
//!
//! It prints one tab-separated line per fact, flushed at once: `STARTING`, then either
//! `REFUSED` (the statement goes to stderr; exit 2, or 130 when a signal ended the start)
//! or `RUN <dir> <registrar> <relay>`, one `ACTOR <name> <pid> <home> <data> <config>
//! <workspace>` per actor and `READY`. It then waits for SIGINT, SIGTERM or an actor's
//! daemon ending, prints `STOPPING <why>`, tears the run down and prints `DONE`.
//! `TRY_HARNESS_PANIC` makes it panic once ready, to observe teardown by unwinding.

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod host {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::Duration;

    use rustain::adapters::try_pack::{OwnedRun, RunRefusal, RunSpec};

    pub async fn run() -> ExitCode {
        let mut args = std::env::args().skip(1);
        let (Some(binary), Some(root), Some(seconds), Some(issuer)) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            eprintln!(
                "usage: try-run-harness <rustain> <root> <ready-seconds> <issuer> <actor>..."
            );
            return ExitCode::from(64);
        };
        let actors: Vec<String> = args.collect();
        let Ok(seconds) = seconds.parse::<u64>() else {
            eprintln!("the ready bound is a number of seconds");
            return ExitCode::from(64);
        };
        let names: Vec<&str> = actors.iter().map(String::as_str).collect();
        let mut spec = RunSpec::new(binary, &names, &issuer);
        spec.runtime_root = Some(PathBuf::from(root));
        spec.ready_timeout = Duration::from_secs(seconds);

        println!("STARTING");
        let mut run = match OwnedRun::start(spec).await {
            Ok(run) => run,
            Err(refusal) => {
                println!("REFUSED");
                eprintln!("{refusal}");
                return ExitCode::from(if matches!(refusal, RunRefusal::Interrupted(_)) {
                    130
                } else {
                    2
                });
            }
        };
        println!(
            "RUN\t{}\t{}\t{}",
            run.run_dir().display(),
            run.registrar_origin(),
            run.relay_url()
        );
        for actor in run.actors() {
            let home = actor.home();
            println!(
                "ACTOR\t{}\t{}\t{}\t{}\t{}\t{}",
                actor.name(),
                actor.pid(),
                home.home.display(),
                home.data_dir.display(),
                home.config_dir.display(),
                home.workspace.display()
            );
        }
        println!("READY");
        if std::env::var_os("TRY_HARNESS_PANIC").is_some() {
            panic!("the harness was asked to panic once the run was ready");
        }
        let stop = run.wait_for_stop().await;
        println!("STOPPING\t{stop:?}");
        run.shutdown();
        println!("DONE");
        ExitCode::SUCCESS
    }
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    host::run().await
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
fn main() {
    eprintln!("the try-run harness needs Linux and the relay-server and p2p features");
    std::process::exit(2);
}
