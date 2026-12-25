//! Panes: an interactive rustain child on a pseudo-terminal of its own (story 26.7,
//! slice 4b).
//!
//! A [`Pane`] is one actor's writer terminal. It owns the pseudo-terminal, the child on it
//! (started with the actor's home and its allowlisted environment, joined to the run like
//! the actor's daemon), the thread that reads the child's output into a [`Hub`], and the
//! [`Mirror`] that shows the hub to read-only viewers. Everything it makes ends with it:
//! the child's process group, the reader thread, every viewer's thread, the mirror socket.
//! [`Panes`] keeps a run's panes by actor name, for any number of actors.
//!
//! The only way bytes reach the child is [`Pane::send_input`], which the run's runner
//! calls for the writer. Viewers have no path to it (see `mirror`).
//!
//! Like the actors' daemons, a pane's child carries `PR_SET_PDEATHSIG(SIGKILL)`, so it
//! must be started from the process's main thread, and a launcher that is killed leaves
//! no running pane. Descendants that start a session of their own are in neither the
//! group nor the signal's reach (the gap register F267B-1 names for tool children).

use std::ffi::OsString;
use std::io::Write as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::child::{ChildState, Keep, child_state, on_main_thread, open_ca, prepare, signal_group};
use super::mirror::{Hub, Mirror, MirrorConfig, mirror_socket, valid_name};
use super::run::ActorHome;
use crate::adapters::run_port::{self, PortClient};

/// How long [`Pane::send_input`] waits for a child that does not read its terminal.
const INPUT_BOUND: Duration = Duration::from_secs(2);

/// How long a pane's child gets to end after SIGTERM before it is killed.
const STOP_BOUND: Duration = Duration::from_secs(3);

/// The size of a pane, in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneSize {
    /// Rows.
    pub rows: u16,
    /// Columns.
    pub cols: u16,
}

impl PaneSize {
    /// Wide enough for the TUI's side column (the harness of the native tests uses it).
    pub const TUI: Self = Self {
        rows: 30,
        cols: 130,
    };
}

/// What to run in an actor's pane: `rustain <args>`, joined to the run.
#[derive(Clone, Copy, Debug)]
pub struct PaneSpec<'a> {
    /// The rustain executable.
    pub binary: &'a Path,
    /// The run's join directory (`OwnedRun::join_dir`).
    pub join_dir: &'a Path,
    /// The run's public CA (`OwnedRun::ca_path`).
    pub ca_path: &'a Path,
    /// The subcommand and its arguments, for example `["daemon", "attach"]`.
    pub args: &'a [&'a str],
    /// The size of the terminal.
    pub size: PaneSize,
    /// The pane's own name when the actor has more than one terminal (srv's `pair`, beside
    /// its writer); the actor's name when `None`. A lowercase letter, then lowercase
    /// letters and digits, at most eight: it names the pane's mirror socket and its viewer.
    pub name: Option<&'a str>,
    /// Variables added to the actor's own environment, such as where its model is.
    pub extra_env: &'a [(&'a str, &'a str)],
}

fn io_error(message: &str) -> std::io::Error {
    std::io::Error::other(message.to_owned())
}

/// The name a pane goes by: its spec's, or its actor's.
fn pane_name<'a>(home: &'a ActorHome, spec: &PaneSpec<'a>) -> std::io::Result<&'a str> {
    let name = spec.name.unwrap_or(&home.name);
    if !valid_name(name) {
        return Err(io_error(
            "a pane's name is a lowercase letter, then lowercase letters and digits, at most 8",
        ));
    }
    Ok(name)
}

// ─── the pseudo-terminal ────────────────────────────────────────────────────

/// A new pseudo-terminal of `rows` by `cols`: the master and the slave, both close-on-exec.
pub(super) fn open_pty(rows: u16, cols: u16) -> std::io::Result<(OwnedFd, OwnedFd)> {
    // SAFETY: plain calls on a descriptor this function has just opened and owns; the name
    // buffer is valid for its length.
    unsafe {
        let raw = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let master = OwnedFd::from_raw_fd(raw);
        if libc::grantpt(raw) != 0 || libc::unlockpt(raw) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut name: [libc::c_char; 128] = [0; 128];
        let code = libc::ptsname_r(raw, name.as_mut_ptr(), name.len());
        if code != 0 {
            return Err(std::io::Error::from_raw_os_error(code));
        }
        let slave = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if slave < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let slave = OwnedFd::from_raw_fd(slave);
        set_size(raw, rows, cols)?;
        Ok((master, slave))
    }
}

fn set_size(fd: RawFd, rows: u16, cols: u16) -> std::io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `size` is a valid `winsize` for the call.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

// ─── the pane ───────────────────────────────────────────────────────────────

/// Everything a pane's child is started with.
struct Launch<'a> {
    name: &'a str,
    program: &'a Path,
    args: Vec<OsString>,
    cwd: &'a Path,
    env: Vec<(OsString, OsString)>,
    keep: Keep,
    /// The launcher's end of the pane's decision port; the child's end is in `keep`.
    port: Option<PortClient>,
    size: PaneSize,
    socket: &'a Path,
    mirror: MirrorConfig,
}

/// One actor's writer terminal and its mirror.
pub struct Pane {
    name: String,
    child: Child,
    exit: Option<String>,
    master: std::fs::File,
    reader: Option<JoinHandle<()>>,
    /// Asks the reader to stop even if a stray descendant still holds the terminal open.
    stopping: Arc<AtomicBool>,
    hub: Arc<Hub>,
    mirror: Option<Mirror>,
    socket: PathBuf,
    port: Option<PortClient>,
}

impl Pane {
    /// Start `rustain <args>` for the actor `home`, joined to the run, with its mirror at
    /// `socket`. Refuses unless it runs on the process's main thread.
    ///
    /// # Errors
    /// The terminal, the child or the mirror could not be made; nothing is left behind.
    pub fn spawn(home: &ActorHome, spec: &PaneSpec<'_>, socket: &Path) -> std::io::Result<Self> {
        // The port's descriptor first: the CA's number is then chosen around it.
        let (port, child_port) = run_port::launcher_pair()?;
        let name = pane_name(home, spec)?;
        let ca = open_ca(spec.ca_path)?;
        let mut args: Vec<OsString> = vec![
            "--pair-local-run".into(),
            spec.join_dir.into(),
            "--pair-local-ca-fd".into(),
            ca.as_raw_fd().to_string().into(),
        ];
        args.extend(spec.args.iter().map(OsString::from));
        // The actor's own environment, with the one thing a terminal program needs to
        // know about this terminal.
        let env = home
            .environment()
            .into_iter()
            .filter(|(name, _)| *name != "TERM")
            .map(|(name, value)| (OsString::from(name), value))
            .chain([("TERM".into(), "xterm-256color".into())])
            .chain(
                spec.extra_env
                    .iter()
                    .map(|(name, value)| (OsString::from(name), OsString::from(value))),
            )
            .collect();
        launch(
            &Launch {
                name,
                program: spec.binary,
                args,
                cwd: &home.workspace,
                env,
                keep: Keep::new(&[ca.as_raw_fd(), child_port.as_raw_fd()])?,
                port: Some(port),
                size: spec.size,
                socket,
                mirror: MirrorConfig::default(),
            },
            false,
        )
    }

    /// The pane's decision port, from the launcher's side. Present for a pane started
    /// by [`Pane::spawn`], which is joined to the run.
    #[must_use]
    pub fn port(&self) -> Option<&PortClient> {
        self.port.as_ref()
    }

    /// The actor's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The child's process id.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The mirror's socket.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The pane's screen as plain text.
    #[must_use]
    pub fn screen_text(&self) -> String {
        self.hub.text()
    }

    /// How many viewers are connected.
    #[must_use]
    pub fn viewers(&self) -> usize {
        self.hub.viewers()
    }

    /// Type into the pane: the writer's keys, from the run's runner. A viewer cannot.
    ///
    /// The write is bounded. A child in raw mode (every TUI) that stops reading fills the
    /// terminal's input queue, and after [`INPUT_BOUND`] this gives up rather than hold the
    /// launcher. A child in canonical mode never blocks the writer: the line discipline
    /// throws away what does not fit a line, and the write is accepted.
    ///
    /// # Errors
    /// The terminal could not be written, or did not take everything in time.
    pub fn send_input(&self, bytes: &[u8]) -> std::io::Result<()> {
        let deadline = Instant::now() + INPUT_BOUND;
        let mut rest = bytes;
        while !rest.is_empty() {
            match (&self.master).write(rest) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(count) => rest = &rest[count..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                    let mut poll = libc::pollfd {
                        fd: self.master.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let wait = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
                    // SAFETY: `poll` is one valid `pollfd`.
                    unsafe { libc::poll(&mut poll, 1, wait) };
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Resize the terminal; the child is told by the kernel, the mirror by the hub.
    ///
    /// # Errors
    /// The terminal refused the new size.
    pub fn resize(&self, size: PaneSize) -> std::io::Result<()> {
        set_size(self.master.as_raw_fd(), size.rows, size.cols)?;
        self.hub
            .resize(usize::from(size.rows), usize::from(size.cols));
        Ok(())
    }

    /// How the child ended, if it has.
    pub fn exited(&mut self) -> Option<String> {
        if self.exit.is_none() && child_state(self.child.id()) != ChildState::Running {
            self.finish();
        }
        self.exit.clone()
    }

    /// End the group and reap the leader; a child already gone is never signalled.
    fn finish(&mut self) {
        if self.exit.is_some() {
            return;
        }
        if child_state(self.child.id()) == ChildState::Gone {
            self.exit = Some("it was gone before its status was read".to_owned());
            return;
        }
        signal_group(self.child.id(), libc::SIGKILL);
        self.exit = Some(match self.child.wait() {
            Ok(status) => status.to_string(),
            Err(error) => format!("status unknown: {error}"),
        });
    }

    /// Stop the child politely, then for certain; the terminal then reports the end.
    fn stop_child(&mut self) {
        if self.exit.is_none() && child_state(self.child.id()) == ChildState::Running {
            signal_group(self.child.id(), libc::SIGTERM);
            let deadline = Instant::now() + STOP_BOUND;
            while Instant::now() < deadline && child_state(self.child.id()) == ChildState::Running {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.finish();
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.stop_child();
        // The child is gone, so the reader sees the end of the terminal and returns; the
        // flag covers a descendant in a session of its own that still holds it open.
        self.stopping.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.hub.close();
        drop(self.mirror.take());
    }
}

fn launch(launch: &Launch<'_>, any_thread: bool) -> std::io::Result<Pane> {
    // The `keep` descriptors stay open in the caller until this returns.
    if !any_thread && !on_main_thread() {
        return Err(io_error(
            "a pane must be started on the main thread: its child dies with the thread \
             that started it",
        ));
    }
    let (master, slave) = open_pty(launch.size.rows, launch.size.cols)?;
    let hub = Hub::new(usize::from(launch.size.rows), usize::from(launch.size.cols));
    let mirror = Mirror::serve(launch.socket, Arc::clone(&hub), launch.mirror)?;
    let launcher = libc::pid_t::try_from(std::process::id())
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let keep = launch.keep;
    let mut command = Command::new(launch.program);
    command
        .env_clear()
        .envs(launch.env.iter().map(|(name, value)| (name, value)))
        .current_dir(launch.cwd)
        .args(&launch.args)
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave.try_clone()?));
    // SAFETY: the closure calls only `prepare`, which is async-signal-safe and
    // allocation-free; the `keep` descriptors stay open until after the spawn.
    unsafe {
        command.pre_exec(move || prepare(launcher, keep, true));
    }
    let child = command.spawn()?;
    // Only the child holds the slave now, so the terminal reports its end to the reader.
    drop(slave);
    drop(command);
    // From here a failure drops the pane, which ends the child.
    let stopping = Arc::new(AtomicBool::new(false));
    let mut pane = Pane {
        name: launch.name.to_owned(),
        child,
        exit: None,
        master: std::fs::File::from(master),
        reader: None,
        stopping: Arc::clone(&stopping),
        hub: Arc::clone(&hub),
        mirror: Some(mirror),
        socket: launch.socket.to_path_buf(),
        port: launch.port.clone(),
    };
    // The terminal is shared with the reader (which polls before it reads) and the runner's
    // writes are bounded, so neither ever blocks on it.
    // SAFETY: `fcntl` only reads and sets flags of the descriptor `pane.master` holds.
    unsafe {
        let fd = pane.master.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    let reading = pane.master.try_clone()?;
    let feeding = Arc::clone(&hub);
    let stop = Arc::clone(&stopping);
    pane.reader = Some(
        std::thread::Builder::new()
            .name(format!("try-pane-{}", launch.name))
            .spawn(move || {
                use std::io::Read as _;
                let mut reading = reading;
                let mut buffer = [0_u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    let mut poll = libc::pollfd {
                        fd: reading.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `poll` is one valid `pollfd`.
                    let ready = unsafe { libc::poll(&mut poll, 1, 100) };
                    if ready < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if ready == 0 {
                        continue;
                    }
                    match reading.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => feeding.feed(&buffer[..count]),
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                            ) => {}
                        // `EIO`: every slave descriptor is closed, the child has ended.
                        Err(_) => break,
                    }
                }
                feeding.close();
            })?,
    );
    Ok(pane)
}

// ─── a run's panes ──────────────────────────────────────────────────────────

/// A run's panes by actor name, for any number of actors. Drop it before the run: it
/// ends every child, thread and socket it made, last started first.
pub struct Panes {
    run_dir: PathBuf,
    panes: Vec<Pane>,
}

impl Panes {
    /// The panes of the run in `run_dir`; the mirror sockets go in its `m` directory.
    ///
    /// # Errors
    /// The directory could not be made.
    pub fn open(run_dir: &Path) -> std::io::Result<Self> {
        match private_dir(&run_dir.join("m")) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        Ok(Self {
            run_dir: run_dir.to_path_buf(),
            panes: Vec::new(),
        })
    }

    /// Start the pane of `home`'s actor.
    ///
    /// # Errors
    /// The actor already has a pane, or the pane could not be started.
    pub fn spawn(&mut self, home: &ActorHome, spec: &PaneSpec<'_>) -> std::io::Result<&Pane> {
        let name = pane_name(home, spec)?;
        if self.get(name).is_some() {
            return Err(io_error("a pane of that name already exists"));
        }
        let socket = mirror_socket(&self.run_dir, name);
        self.panes.push(Pane::spawn(home, spec, &socket)?);
        self.panes
            .last()
            .ok_or_else(|| io_error("the pane was not kept"))
    }

    /// The pane of the actor called `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Pane> {
        self.panes.iter().find(|pane| pane.name == name)
    }

    /// The pane of the actor called `name`, to type into or to ask whether it ended.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|pane| pane.name == name)
    }

    /// The panes, in the order they were started.
    #[must_use]
    pub fn all(&self) -> &[Pane] {
        &self.panes
    }
}

impl Drop for Panes {
    fn drop(&mut self) {
        while let Some(pane) = self.panes.pop() {
            drop(pane);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::adapters::try_pack::mirror::{Message, read_message};

    fn sh(script: &str) -> Vec<OsString> {
        vec!["-c".into(), script.into()]
    }

    fn env() -> Vec<(OsString, OsString)> {
        vec![
            ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
            ("TERM".into(), "xterm-256color".into()),
            ("PANE_TEST".into(), "1".into()),
        ]
    }

    fn start(dir: &Path, name: &str, script: &str) -> Pane {
        let socket = dir.join(format!("{name}.sock"));
        launch(
            &Launch {
                name,
                program: Path::new("/bin/sh"),
                args: sh(script),
                cwd: dir,
                env: env(),
                keep: Keep::new(&[]).expect("no descriptor is always valid"),
                port: None,
                size: PaneSize { rows: 10, cols: 40 },
                socket: &socket,
                mirror: MirrorConfig::default(),
            },
            true,
        )
        .expect("the pane starts")
    }

    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit(')')
                .next()
                .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
        })
    }

    #[test]
    fn a_pane_shows_its_childs_output_and_takes_keys_from_its_writer_only() {
        let dir = tempfile::tempdir().expect("dir");
        let typed = dir.path().join("typed");
        let script = format!(
            "printf 'ready\\n'; while IFS= read -r line; do printf '%s\\n' \"$line\" >> {}; done",
            typed.display()
        );
        let pane = start(dir.path(), "hq", &script);
        eventually("the child's output on the screen", || {
            pane.screen_text().contains("ready")
        });
        let mut viewer = std::os::unix::net::UnixStream::connect(pane.socket()).expect("connect");
        let first = read_message(&mut viewer).expect("the current screen");
        assert!(matches!(first, Message::Frame(frame)
            if frame.lines.iter().flatten().any(|run| run.text.contains("ready"))));
        // The viewer types; then the writer does. Only the writer's line arrives.
        let _ = viewer.write_all(b"from the viewer\r");
        pane.send_input(b"from the writer\r").expect("input");
        eventually("the writer's line", || {
            std::fs::read_to_string(&typed).is_ok_and(|text| text.contains("from the writer"))
        });
        let text = std::fs::read_to_string(&typed).expect("typed");
        assert_eq!(
            text, "from the writer\n",
            "a viewer's keys reached the pane"
        );
    }

    #[test]
    fn typing_into_a_child_that_does_not_read_gives_up_instead_of_holding_the_launcher() {
        let dir = tempfile::tempdir().expect("dir");
        // A child in raw mode, as every TUI is, that then never reads: its queue fills. (In
        // canonical mode the terminal discards the overflow and the write never blocks.)
        let pane = start(
            dir.path(),
            "hq",
            "stty raw -echo; echo raw-ready; sleep 600",
        );
        eventually("the child to be in raw mode", || {
            pane.screen_text().contains("raw-ready")
        });
        let started = Instant::now();
        let outcome = pane.send_input(&vec![b'x'; 1 << 20]);
        let error = outcome.expect_err("a terminal that is never read cannot take a megabyte");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < INPUT_BOUND + Duration::from_secs(5),
            "the write was not bounded"
        );
    }

    #[test]
    fn a_pane_name_is_plain_and_a_second_terminal_of_an_actor_has_its_own() {
        let dir = tempfile::tempdir().expect("dir");
        let here = dir.path().to_path_buf();
        let home = ActorHome {
            name: "srv".to_owned(),
            root: here.clone(),
            home: here.clone(),
            data_dir: here.clone(),
            config_dir: here.clone(),
            workspace: here.clone(),
            tmp_dir: here.clone(),
            runtime_dir: here,
        };
        let spec = |name| PaneSpec {
            binary: Path::new("/bin/true"),
            join_dir: dir.path(),
            ca_path: dir.path(),
            args: &[],
            size: PaneSize { rows: 10, cols: 40 },
            name,
            extra_env: &[],
        };
        assert_eq!(pane_name(&home, &spec(None)).expect("actor"), "srv");
        assert_eq!(pane_name(&home, &spec(Some("pair"))).expect("own"), "pair");
        for bad in ["", "../x", "a b", "Pair", "1st", "toolongname"] {
            assert!(pane_name(&home, &spec(Some(bad))).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_pane_ends_with_its_owner_and_leaves_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let grandchild = dir.path().join("grandchild");
        let script = format!("sleep 600 & echo $! > {}; wait", grandchild.display());
        let pane = start(dir.path(), "srv", &script);
        let (child, socket) = (pane.pid(), pane.socket().to_path_buf());
        eventually("the grandchild's pid", || {
            std::fs::read_to_string(&grandchild)
                .is_ok_and(|text| text.trim().parse::<u32>().is_ok())
        });
        let grandchild: u32 = std::fs::read_to_string(&grandchild)
            .expect("pid")
            .trim()
            .parse()
            .expect("number");
        assert!(alive(child) && alive(grandchild) && socket.exists());
        drop(pane);
        assert!(!alive(child), "the pane's child outlived the pane");
        eventually("the child's group to be gone", || !alive(grandchild));
        assert!(!socket.exists(), "the mirror socket outlived the pane");
    }

    #[test]
    fn a_resize_reaches_the_child_and_the_mirror() {
        let dir = tempfile::tempdir().expect("dir");
        let (go, size) = (dir.path().join("go"), dir.path().join("size"));
        let script = format!(
            "while [ ! -e {go} ]; do sleep 0.05; done; stty size > {size}",
            go = go.display(),
            size = size.display()
        );
        let pane = start(dir.path(), "hq", &script);
        pane.resize(PaneSize { rows: 12, cols: 50 })
            .expect("resize");
        std::fs::write(&go, "").expect("go");
        eventually("the child to read its size", || size.exists());
        eventually("the child's answer", || {
            std::fs::read_to_string(&size).is_ok_and(|text| text.ends_with('\n'))
        });
        assert_eq!(std::fs::read_to_string(&size).expect("size"), "12 50\n");
        let mut viewer = std::os::unix::net::UnixStream::connect(pane.socket()).expect("connect");
        let Message::Frame(frame) = read_message(&mut viewer).expect("frame") else {
            panic!("a frame")
        };
        assert_eq!((frame.rows, frame.cols), (12, 50));
    }

    #[test]
    fn a_child_gets_the_given_environment_and_nothing_inherited() {
        let dir = tempfile::tempdir().expect("dir");
        let seen = dir.path().join("env");
        let pane = start(dir.path(), "hq", &format!("env > {}", seen.display()));
        eventually("the environment to be written", || {
            std::fs::read_to_string(&seen).is_ok_and(|text| text.contains("PANE_TEST=1"))
        });
        let text = std::fs::read_to_string(&seen).expect("env");
        for line in text.lines() {
            let name = line.split('=').next().unwrap_or_default();
            assert!(
                ["PATH", "TERM", "PANE_TEST", "PWD", "OLDPWD", "SHLVL", "_"].contains(&name),
                "{name} was inherited"
            );
        }
        drop(pane);
    }

    #[test]
    fn a_pane_refuses_to_start_off_the_main_thread() {
        let dir = tempfile::tempdir().expect("dir");
        let socket = dir.path().join("hq.sock");
        let refused = launch(
            &Launch {
                name: "hq",
                program: Path::new("/bin/sh"),
                args: sh("true"),
                cwd: dir.path(),
                env: env(),
                keep: Keep::new(&[]).expect("no descriptor is always valid"),
                port: None,
                size: PaneSize { rows: 10, cols: 40 },
                socket: &socket,
                mirror: MirrorConfig::default(),
            },
            false,
        );
        let error = refused.err().expect("refused");
        assert!(error.to_string().contains("main thread"), "{error}");
        assert!(!socket.exists(), "nothing was made before the refusal");
    }

    #[test]
    fn every_pane_of_a_run_ends_with_its_set() {
        let dir = tempfile::tempdir().expect("dir");
        let mut panes = Panes::open(dir.path()).expect("open");
        assert_eq!(
            std::fs::metadata(dir.path().join("m"))
                .expect("m")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        // Spawn through the private door, as the unit tests cannot be on the main thread.
        for name in ["hq", "srv", "tap"] {
            let pane = start(dir.path(), name, "sleep 600");
            panes.panes.push(pane);
        }
        assert!(panes.get("srv").is_some() && panes.get("nobody").is_none());
        let pids: Vec<u32> = panes.all().iter().map(Pane::pid).collect();
        assert!(pids.iter().all(|pid| alive(*pid)));
        drop(panes);
        assert!(pids.iter().all(|pid| !alive(*pid)));
    }
}
