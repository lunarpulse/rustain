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
//! Once ready it reads commands from stdin, one per line: `CUT` cuts the closed relay
//! (`CUT` back, or `CUT_FAILED <sentence>`) and `RESTORE` brings it back (`RESTORED <relay
//! url>` or `NOT_RESTORED <sentence>`). Every refusal the relay reports is printed as
//! `RELAY <line>`. `TRY_HARNESS_LISTEN` seeds every actor's workspace with a peer roster
//! that asks for the listener, so each daemon binds its peer endpoint at start.
//! `TRY_HARNESS_PANIC` makes it panic once ready, to observe teardown by unwinding.
//! `TRY_HARNESS_IGNORE_SIGCHLD` starts it with SIGCHLD ignored, so the kernel reaps an
//! actor's daemon behind the run's back. `TRY_HARNESS_LEAK_FILE=<path>` makes it hold that
//! file open on an inheritable descriptor, as a launcher started with a stray `5<file` does.

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod host {
    use std::os::fd::AsRawFd as _;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::Duration;

    use rustain::adapters::try_pack::{OwnedRun, RefusalSink, RunRefusal, RunSpec, SeedFile};

    pub async fn run() -> ExitCode {
        if std::env::var_os("TRY_HARNESS_IGNORE_SIGCHLD").is_some() {
            // SAFETY: `signal` with `SIG_IGN` only sets a disposition.
            unsafe {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            }
        }
        if let Some(path) = std::env::var_os("TRY_HARNESS_LEAK_FILE") {
            let file = std::fs::File::open(path).expect("the file to leak opens");
            // SAFETY: `fcntl` on a descriptor `file` holds open; clearing the flags makes
            // it survive an `exec`.
            unsafe {
                libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0);
            }
            std::mem::forget(file);
        }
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
        spec.refusals = Some(RefusalSink::new(|line| println!("RELAY\t{line}")));
        if std::env::var_os("TRY_HARNESS_LISTEN").is_some() {
            spec.seed = actors
                .iter()
                .map(|actor| SeedFile {
                    actor: actor.clone(),
                    path: PathBuf::from(".rustain/p2p.json"),
                    contents: "{\"listen\":true,\"agents\":{}}\n".to_owned(),
                })
                .collect();
        }

        println!("STARTING");
        let mut run = match OwnedRun::start(spec).await {
            Ok(run) => run,
            Err(refusal) => {
                println!("REFUSED");
                eprintln!("{refusal}");
                return ExitCode::from(if matches!(refusal, RunRefusal::Interrupted { .. }) {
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
        let (lines, mut commands) = tokio::sync::mpsc::unbounded_channel::<String>();
        std::thread::spawn(move || {
            use std::io::BufRead as _;
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    return;
                }
            }
        });
        let stop = loop {
            let command = tokio::select! {
                stop = run.wait_for_stop() => break stop,
                command = commands.recv() => command,
            };
            let Some(command) = command else {
                // No more commands: the run only waits to be stopped.
                break run.wait_for_stop().await;
            };
            match command.trim() {
                "CUT" => match run.cut_relay().await {
                    Ok(()) => println!("CUT"),
                    Err(refusal) => println!("CUT_FAILED\t{refusal}"),
                },
                "RESTORE" => match run.restore_relay().await {
                    Ok(()) => println!("RESTORED\t{}", run.relay_url()),
                    Err(refusal) => println!("NOT_RESTORED\t{refusal}"),
                },
                _ => {}
            }
        };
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
