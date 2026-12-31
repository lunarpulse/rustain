//! The three pairing verbs of `rustain relay` (Story 26.2, ADR-26-2-01): their
//! flags, their dispatch, and the operator copy they print.
//!
//! None of them runs by default. A relay started with `relay serve` alone, with
//! `--admission-workspace` or with `--open`, exposes no registrar; each verb here
//! is a separate, explicitly started process:
//!
//! * `relay pair-register` — the unprivileged registrar behind the operator's TLS
//!   origin;
//! * `relay pair-publish` — the root publisher on a Unix socket;
//! * `relay pair-local` — the **LOCAL ONLY** single-user run.
//!
//! A build without the relay server and the peer transport (or off Linux) parses
//! them and says what it lacks; it never serves them.

use std::path::PathBuf;

use clap::Args;

/// `relay pair-register` flags.
#[derive(Args, Debug, Clone)]
pub struct PairRegisterArgs {
    /// The https origin pair links name: the operator's existing TLS origin, which
    /// forwards `/pair/v1/` to this service. No path, query or credentials.
    #[arg(long, value_name = "ORIGIN")]
    pub relay: String,
    /// The one server identity (64 hex characters of its public endpoint ID) this
    /// registrar lets mint. Delegation is a deployment decision, never inferred.
    #[arg(long, value_name = "ENDPOINT_ID")]
    pub issuer: String,
    /// Loopback address this service listens on, in plain HTTP, for the TLS
    /// terminator in front of it. Ignored with `--systemd-socket`.
    #[arg(long, default_value = "127.0.0.1:8480")]
    pub listen: String,
    /// Serve the loopback listener the service manager passed in (socket
    /// activation, `rustain-pair-register.socket`) instead of binding one. The
    /// manager holds that address for the whole life of the unit, so no other
    /// account can take it while this service is down and receive the claims the
    /// TLS terminator forwards.
    #[arg(long)]
    pub systemd_socket: bool,
    /// The publisher's Unix socket.
    #[arg(long, value_name = "PATH")]
    pub publisher_socket: PathBuf,
    /// This service's private state directory (absolute, mode 0700, its own).
    #[arg(long, value_name = "DIR")]
    pub state_dir: PathBuf,
}

/// `relay pair-publish` flags.
#[derive(Args, Debug, Clone)]
pub struct PairPublishArgs {
    /// The relay's admission workspace: the directory whose `.rustain/p2p.json`
    /// the relay reads. Must hold a root-owned, mode 0644 roster already.
    #[arg(long, value_name = "DIR")]
    pub admission_workspace: PathBuf,
    /// The one server identity this publisher accepts invitations for.
    #[arg(long, value_name = "ENDPOINT_ID")]
    pub issuer: String,
    /// The https origin this deployment serves: provisioned here, independently of
    /// the registrar, so evidence signed for any other origin is refused.
    #[arg(long, value_name = "ORIGIN")]
    pub relay: String,
    /// The Unix socket to listen on (the only listener this service has).
    #[arg(long, value_name = "PATH")]
    pub socket: PathBuf,
    /// This service's private state directory (absolute, mode 0700, root's).
    #[arg(long, value_name = "DIR")]
    pub state_dir: PathBuf,
    /// The unprivileged account the registrar runs as; only it may use the socket.
    #[arg(long, value_name = "USER")]
    pub registrar_user: String,
}

/// `relay pair-local` flags.
#[derive(Args, Debug, Clone)]
pub struct PairLocalArgs {
    /// A directory that does not exist yet. It is created 0700 and removed when
    /// the run stops.
    #[arg(long, value_name = "DIR")]
    pub run_dir: PathBuf,
    /// The one server identity (64 hex characters of its public endpoint ID) that
    /// may mint in this run.
    #[arg(long, value_name = "ENDPOINT_ID")]
    pub issuer: String,
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod live {
    use std::sync::Arc;

    use super::{PairLocalArgs, PairPublishArgs, PairRegisterArgs};
    use crate::adapters::cli::relay::pair_local::{self, LocalArgs};
    use crate::adapters::cli::relay::pair_publish::{
        Publisher, PublisherConfig, RosterPolicy, bind_socket, check_private_dir, serve_socket,
    };
    use crate::adapters::cli::relay::pair_register::{Registrar, RegistrarConfig, SocketLink};
    use crate::adapters::pair_rendezvous::serve;
    use crate::adapters::pair_wire::canonical_origin;
    use crate::adapters::peer_authority::{BoottimeClock, RegistrarStore};
    use crate::domain::services::pairing::{Hex, PublicKey};

    fn issuer(text: &str) -> Result<PublicKey, String> {
        hex::decode(text.trim())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .map(Hex)
            .ok_or_else(|| {
                "--issuer must be the server's public endpoint ID: 64 hex characters".to_owned()
            })
    }

    async fn until_stopped() {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return;
        };
        tokio::select! {
            _ = term.recv() => {},
            _ = int.recv() => {},
        }
    }

    pub(super) async fn register(args: &PairRegisterArgs) -> Result<i32, String> {
        let origin = canonical_origin(&args.relay).ok_or_else(|| {
            "--relay must be a bare https origin, for example https://relay.example".to_owned()
        })?;
        let issuer = issuer(&args.issuer)?;
        let listener = if args.systemd_socket {
            inherited_listener()?
        } else {
            let listen: std::net::SocketAddr = args
                .listen
                .parse()
                .map_err(|_| "--listen must be host:port".to_owned())?;
            // Plain HTTP is for a terminator on this machine; anything else is
            // refused rather than served in the clear to a network.
            if !listen.ip().is_loopback() {
                return Err(
                    "--listen must be a loopback address: this service speaks plain HTTP \
                            to the TLS terminator in front of it"
                        .to_owned(),
                );
            }
            std::net::TcpListener::bind(listen)
                .map_err(|error| format!("binding {listen}: {error}"))?
        };
        let listen = listener
            .local_addr()
            .map_err(|error| format!("the listener has no address: {error}"))?;
        if !args.state_dir.is_absolute() {
            return Err("--state-dir must be an absolute path".to_owned());
        }
        check_private_dir(&args.state_dir)?;
        let clock = Arc::new(BoottimeClock::new()?);
        let registrar = Registrar::open(
            RegistrarConfig {
                origin: origin.clone(),
                issuer,
            },
            clock,
            RegistrarStore::new(args.state_dir.join("registrar.json")),
            Box::new(SocketLink(args.publisher_socket.clone())),
        )?;
        let _server = serve(listener, None, Arc::new(registrar))
            .map_err(|error| format!("serving: {error}"))?;
        println!(
            "pairing registrar for {origin} listening on {listen} (plain HTTP behind your TLS origin)"
        );
        until_stopped().await;
        Ok(0)
    }

    /// The one descriptor systemd's socket activation passes (`sd_listen_fds(3)`):
    /// fd 3 when `LISTEN_PID` names this process and `LISTEN_FDS` is exactly 1.
    pub(super) fn activation_fd(
        listen_pid: Option<&str>,
        listen_fds: Option<&str>,
        pid: u32,
    ) -> Result<i32, String> {
        let named = listen_pid.and_then(|text| text.parse::<u32>().ok());
        let count = listen_fds.and_then(|text| text.parse::<u32>().ok());
        if named != Some(pid) || count != Some(1) {
            return Err(
                "--systemd-socket needs exactly one listener passed in by the service \
                 manager for this process (LISTEN_PID / LISTEN_FDS); run it from \
                 rustain-pair-register.socket"
                    .to_owned(),
            );
        }
        Ok(3)
    }

    fn inherited_listener() -> Result<std::net::TcpListener, String> {
        use std::os::fd::FromRawFd as _;
        let fd = activation_fd(
            crate::infrastructure::utils::env_var_trimmed("LISTEN_PID").as_deref(),
            crate::infrastructure::utils::env_var_trimmed("LISTEN_FDS").as_deref(),
            std::process::id(),
        )?;
        // SAFETY: the service manager passed descriptor 3 to this process alone
        // (checked against LISTEN_PID above) and nothing else in this process owns
        // it; it is taken over exactly once, here.
        let listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
        let address = listener
            .local_addr()
            .map_err(|_| "the inherited descriptor is not a TCP listener".to_owned())?;
        if !address.ip().is_loopback() {
            return Err(
                "the inherited listener must be a loopback address: this service speaks \
                 plain HTTP to the TLS terminator in front of it"
                    .to_owned(),
            );
        }
        Ok(listener)
    }

    fn user_ids(name: &str) -> Result<(u32, u32), String> {
        let name = std::ffi::CString::new(name)
            .map_err(|_| "--registrar-user is not a name".to_owned())?;
        // SAFETY: an all-zero `passwd` is a valid out-parameter for `getpwnam_r`.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buffer = vec![0_u8; 4096];
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the stated length for the whole call.
        let status = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                &mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if status != 0 || found.is_null() {
            return Err("--registrar-user does not name an account on this host".to_owned());
        }
        Ok((entry.pw_uid, entry.pw_gid))
    }

    pub(super) async fn publish(args: &PairPublishArgs) -> Result<i32, String> {
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return Err(
                "the publisher runs as root: it must write a roster the unprivileged \
                        relay account can read and nobody else can change"
                    .to_owned(),
            );
        }
        let issuer = issuer(&args.issuer)?;
        let origin = canonical_origin(&args.relay).ok_or_else(|| {
            "--relay must be a bare https origin, for example https://relay.example".to_owned()
        })?;
        for (flag, path) in [
            ("--admission-workspace", &args.admission_workspace),
            ("--state-dir", &args.state_dir),
            ("--socket", &args.socket),
        ] {
            if !path.is_absolute() {
                return Err(format!("{flag} must be an absolute path"));
            }
        }
        let (registrar_uid, registrar_gid) = user_ids(&args.registrar_user)?;
        let publisher = Arc::new(Publisher::open(
            PublisherConfig {
                root: args.admission_workspace.clone(),
                issuer,
                state_dir: args.state_dir.clone(),
                policy: RosterPolicy::Installed,
                origin,
            },
            Arc::new(BoottimeClock::new()?),
        )?);
        let listener = bind_socket(&args.socket, 0o660)?;
        std::os::unix::fs::chown(&args.socket, Some(0), Some(registrar_gid))
            .map_err(|error| format!("restricting the socket: {error}"))?;
        let _handle = serve_socket(publisher, listener, args.socket.clone(), registrar_uid);
        println!(
            "pairing publisher for {} on {} (registrar account {})",
            args.admission_workspace.display(),
            args.socket.display(),
            args.registrar_user
        );
        until_stopped().await;
        Ok(0)
    }

    pub(super) fn join(
        run_dir: Option<&std::path::Path>,
        ca_fd: Option<i32>,
    ) -> Result<(), String> {
        pair_local::activate_process(run_dir, ca_fd)
            .map(|_| ())
            .map_err(|refusal| refusal.statement())
    }

    pub(super) async fn local(args: &PairLocalArgs) -> Result<i32, String> {
        let issuer = issuer(&args.issuer)?;
        pair_local::run(&LocalArgs {
            run_dir: args.run_dir.clone(),
            issuer,
        })
        .await
        .map_err(|refusal| refusal.statement())
    }
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
mod live {
    use super::{PairLocalArgs, PairPublishArgs, PairRegisterArgs};

    fn missing() -> Result<i32, String> {
        Err(
            "this build cannot run pairing services: they need Linux and a build with the \
             relay-server and p2p features. Nothing was started."
                .to_owned(),
        )
    }

    pub(super) fn join(_: Option<&std::path::Path>, _: Option<i32>) -> Result<(), String> {
        missing().map(|_| ())
    }

    pub(super) async fn register(_: &PairRegisterArgs) -> Result<i32, String> {
        missing()
    }

    pub(super) async fn publish(_: &PairPublishArgs) -> Result<i32, String> {
        missing()
    }

    pub(super) async fn local(_: &PairLocalArgs) -> Result<i32, String> {
        missing()
    }
}

/// Join a running local run for this process when both local flags were given.
///
/// Called once at startup, before logging, configuration or any network I/O. The
/// services and the launcher themselves never take these flags (a supervisor is
/// not a participant), and a build or platform without pairing refuses them
/// rather than ignoring them.
pub fn join_local_run(
    run_dir: Option<&std::path::Path>,
    ca_fd: Option<i32>,
    command: Option<&crate::adapters::cli::commands::Command>,
) -> Result<(), String> {
    if run_dir.is_none() && ca_fd.is_none() {
        return Ok(());
    }
    match command {
        Some(crate::adapters::cli::commands::Command::Relay { .. }) => {
            return Err(
                "--pair-local-run and --pair-local-ca-fd are for participating processes, \
                    not for the relay and pairing services themselves"
                    .to_owned(),
            );
        }
        // The launcher hosts a run of its own; it never joins another.
        Some(crate::adapters::cli::commands::Command::Try { .. }) => {
            return Err(
                "--pair-local-run and --pair-local-ca-fd are for participating processes, \
                    not for `try`, which hosts a run of its own"
                    .to_owned(),
            );
        }
        _ => {}
    }
    live::join(run_dir, ca_fd)
}

/// Run `relay pair-register`; the exit code, with errors printed.
pub async fn run_register(args: &PairRegisterArgs) -> i32 {
    report("pair-register", live::register(args).await)
}

/// Run `relay pair-publish`; the exit code, with errors printed.
pub async fn run_publish(args: &PairPublishArgs) -> i32 {
    report("pair-publish", live::publish(args).await)
}

/// Run `relay pair-local`; the exit code, with errors printed.
pub async fn run_local(args: &PairLocalArgs) -> i32 {
    report("pair-local", live::local(args).await)
}

fn report(verb: &str, outcome: Result<i32, String>) -> i32 {
    match outcome {
        Ok(code) => code,
        Err(message) => {
            eprintln!("rustain relay {verb}: {message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    const REGISTER_SERVICE: &str =
        include_str!("../../../../dist/rustain-pair-register.service.template");
    const REGISTER_SOCKET: &str =
        include_str!("../../../../dist/rustain-pair-register.socket.template");
    const PUBLISH_SERVICE: &str =
        include_str!("../../../../dist/rustain-pair-publish.service.template");

    fn exec_line(unit: &str) -> &str {
        unit.lines()
            .find(|line| line.starts_with("ExecStart="))
            .expect("an ExecStart line")
    }

    /// SEC-A04: the loopback address the TLS origin forwards to is held by the
    /// service manager, so it cannot be taken by another account while the
    /// registrar is down.
    #[test]
    fn the_registrar_listener_is_owned_by_the_service_manager() {
        assert!(REGISTER_SOCKET.contains("ListenStream=127.0.0.1:8480"));
        assert!(REGISTER_SOCKET.contains("Accept=no"));
        let exec = exec_line(REGISTER_SERVICE);
        assert!(exec.contains("--systemd-socket"), "{exec}");
        assert!(
            !exec.contains("--listen"),
            "the service must not bind its own address: {exec}"
        );
        assert!(
            REGISTER_SERVICE
                .contains("Requires=rustain-pair-publish.service rustain-pair-register.socket")
        );
    }

    /// Story 26.7 slice 2: `try` hosts a run of its own, so it never joins one.
    #[test]
    fn the_try_launcher_refuses_the_local_run_flags() {
        use crate::adapters::cli::commands::Command;
        let command = Command::Try {
            room: true,
            scene: None,
            playbook: true,
            states: false,
        };
        let refusal =
            super::join_local_run(Some(std::path::Path::new("/run")), Some(9), Some(&command))
                .expect_err("a launcher is not a participant");
        assert!(refusal.contains("`try`"), "{refusal}");
        assert_eq!(super::join_local_run(None, None, Some(&command)), Ok(()));
    }

    /// SEC-A02: the publisher is given the origin it serves by the operator.
    #[test]
    fn the_publisher_unit_provisions_the_canonical_origin() {
        assert!(exec_line(PUBLISH_SERVICE).contains("--relay {relay_origin}"));
    }

    #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
    #[test]
    fn only_a_listener_passed_to_this_process_is_inherited() {
        use super::live::activation_fd;
        assert_eq!(activation_fd(Some("42"), Some("1"), 42), Ok(3));
        for (pid, fds) in [
            (None, Some("1")),
            (Some("42"), None),
            (Some("41"), Some("1")),
            (Some("42"), Some("2")),
            (Some("42"), Some("0")),
            (Some("x"), Some("1")),
        ] {
            assert!(activation_fd(pid, fds, 42).is_err(), "{pid:?} {fds:?}");
        }
    }
}
