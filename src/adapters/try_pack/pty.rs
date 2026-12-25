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

use super::mirror::{Hub, Mirror, MirrorConfig, mirror_socket};
use super::run::ActorHome;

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
}

fn io_error(message: &str) -> std::io::Error {
    std::io::Error::other(message.to_owned())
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

// ─── the child ──────────────────────────────────────────────────────────────

/// What a child of a pane is doing, as far as its parent can tell without reaping it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildState {
    Running,
    /// Exited and not yet reaped: its number is still reserved.
    Exited,
    /// Someone else reaped it: never signalled.
    Gone,
}

fn child_state(pid: u32) -> ChildState {
    // SAFETY: an all-zero `siginfo_t` is a valid out-parameter.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `waitid` with `WNOHANG | WNOWAIT` only inspects the child and writes to `info`.
    let status = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if status != 0 {
        ChildState::Gone
    } else if info.si_signo != 0 {
        ChildState::Exited
    } else {
        ChildState::Running
    }
}

fn signal_group(pid: u32, signal: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: signals the process group of a child this pane started and has not reaped;
        // the result is ignored because the group may already be gone.
        unsafe {
            libc::kill(-pid, signal);
        }
    }
}

/// Whether this is the process's main thread, which lives as long as the process.
fn on_main_thread() -> bool {
    // SAFETY: `gettid` and `getpid` have no preconditions.
    unsafe { libc::syscall(libc::SYS_gettid) == libc::c_long::from(libc::getpid()) }
}

/// Runs in the forked child, before `exec`: a session of its own with the terminal as its
/// controlling one, death with the launcher, and no descriptor of the launcher's except
/// `keep` (the run's public CA).
fn prepare_child(launcher: libc::pid_t, keep: Option<RawFd>) -> std::io::Result<()> {
    // SAFETY: only async-signal-safe calls and no allocation between `fork` and `exec`.
    unsafe {
        if libc::setsid() < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::getppid() != launcher {
            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
        }
        let cloexec = libc::c_long::from(libc::CLOSE_RANGE_CLOEXEC);
        let last = libc::c_long::from(u32::MAX);
        let low: libc::c_long = 3;
        let failed = match keep {
            Some(fd) => {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let (high, above) = (libc::c_long::from(fd) - 1, libc::c_long::from(fd) + 1);
                (high >= low && libc::syscall(libc::SYS_close_range, low, high, cloexec) != 0)
                    || libc::syscall(libc::SYS_close_range, above, last, cloexec) != 0
            }
            None => libc::syscall(libc::SYS_close_range, low, last, cloexec) != 0,
        };
        if failed {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// A read-only descriptor of the run's public CA at a number of at least 10, close-on-exec
/// here and made inheritable only in the child.
fn open_ca(ca_path: &Path) -> std::io::Result<OwnedFd> {
    let file = std::fs::File::open(ca_path)?;
    // SAFETY: `fcntl` with `F_DUPFD_CLOEXEC` only reads the descriptor of `file`, which is
    // open for the whole call.
    let raw = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a descriptor `fcntl` just made and nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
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
    keep: Option<RawFd>,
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
}

impl Pane {
    /// Start `rustain <args>` for the actor `home`, joined to the run, with its mirror at
    /// `socket`. Refuses unless it runs on the process's main thread.
    ///
    /// # Errors
    /// The terminal, the child or the mirror could not be made; nothing is left behind.
    pub fn spawn(home: &ActorHome, spec: &PaneSpec<'_>, socket: &Path) -> std::io::Result<Self> {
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
            .collect();
        launch(
            &Launch {
                name: &home.name,
                program: spec.binary,
                args,
                cwd: &home.workspace,
                env,
                keep: Some(ca.as_raw_fd()),
                size: spec.size,
                socket,
                mirror: MirrorConfig::default(),
            },
            false,
        )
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
    /// # Errors
    /// The terminal could not be written.
    pub fn send_input(&self, bytes: &[u8]) -> std::io::Result<()> {
        (&self.master).write_all(bytes)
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
    // SAFETY: the closure calls only `prepare_child`, which is async-signal-safe and
    // allocation-free; `keep` stays open until after the spawn.
    unsafe {
        command.pre_exec(move || prepare_child(launcher, keep));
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
    };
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
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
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
        if self.get(&home.name).is_some() {
            return Err(io_error("that actor already has a pane"));
        }
        let socket = mirror_socket(&self.run_dir, &home.name);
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
                keep: None,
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
                keep: None,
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
