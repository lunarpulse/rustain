//! Story 26.7 slice 2: the try-it pack's owned run — a launcher, a closed relay and an
//! isolated rustain per named actor (`rustain::adapters::try_pack::OwnedRun`).
//!
//! The launcher is a real process: the `try-run-harness` `[[bin]]` hosts one `OwnedRun`,
//! and the actors' daemons are the real `rustain` binary joined to the run through the
//! 26.2 local-run flags. Nothing here waits for a fixed time: every wait is for an
//! observed state (a line, a file, a process gone) under a bound.
//!
//! In a build without Linux, the relay server and the peer transport the only thing to
//! prove is the refusal, and that it makes nothing. The harness binary also needs
//! `p2p-test-utils`, so the real-process tests are built only with it.

#[cfg(all(
    target_os = "linux",
    feature = "relay-server",
    feature = "p2p",
    feature = "p2p-test-utils"
))]
#[path = "common/data_root_parent.rs"]
mod data_root_parent;

#[cfg(all(
    target_os = "linux",
    feature = "relay-server",
    feature = "p2p",
    feature = "p2p-test-utils"
))]
mod owned_run {
    use std::collections::{BTreeMap, HashMap};
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use super::data_root_parent;

    const RUSTAIN: &str = env!("CARGO_BIN_EXE_rustain");
    const HARNESS: &str = env!("CARGO_BIN_EXE_try-run-harness");
    /// Generous: the host is shared and loaded. Every wait ends sooner when its state is
    /// observed.
    const BOUND: Duration = Duration::from_secs(120);

    /// Names, modes and contents of a directory tree.
    type Tree = BTreeMap<PathBuf, (u32, Option<Vec<u8>>)>;

    /// What the launcher's own environment holds that no actor may ever receive.
    const SECRETS: [(&str, &str); 8] = [
        ("ANTHROPIC_API_KEY", "sk-ant-PARENT-SECRET-1"),
        ("ANTHROPIC_AUTH_TOKEN", "PARENT-SECRET-bearer-2"),
        ("OPENAI_API_KEY", "sk-PARENT-SECRET-3"),
        ("OPENROUTER_API_KEY", "PARENT-SECRET-4"),
        ("HTTPS_PROXY", "http://PARENT-SECRET-proxy.invalid:3128"),
        ("HTTP_PROXY", "http://PARENT-SECRET-proxy.invalid:3128"),
        ("ALL_PROXY", "socks5://PARENT-SECRET-proxy.invalid:1080"),
        ("RUSTAIN_TEST_PARENT_SETTING", "PARENT-SECRET-setting"),
    ];

    // ─── the user's own state, as a sentinel ────────────────────────────────

    struct Fixture {
        /// The runtime directory the runs are made in.
        root: tempfile::TempDir,
        /// What the launcher's own `HOME`, data and config directory point at.
        parent: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::Builder::new()
                .prefix(".rtry")
                .tempdir_in(data_root_parent::data_root_parent())
                .expect("runtime root");
            let parent = tempfile::tempdir().expect("sentinel tree");
            for (dir, file) in [
                ("home", ".bashrc"),
                ("home/.config/rustain", "config.toml"),
                ("home/.local/share/rustain", "state"),
                ("data", "auth.json"),
                ("config", "config.toml"),
            ] {
                let dir = parent.path().join(dir);
                std::fs::create_dir_all(&dir).expect("sentinel dir");
                std::fs::write(dir.join(file), format!("sentinel {file}\n")).expect("sentinel");
            }
            Self { root, parent }
        }

        fn root(&self) -> &Path {
            self.root.path()
        }

        /// The environment of the launcher: the user's, with every kind of thing an
        /// actor must not see.
        fn launcher_env(&self) -> Vec<(String, String)> {
            let p = self.parent.path();
            let path = |sub: &str| p.join(sub).display().to_string();
            let mut env = vec![
                ("PATH".to_owned(), std::env::var("PATH").unwrap_or_default()),
                ("TERM".to_owned(), "xterm-256color".to_owned()),
                ("LANG".to_owned(), "C.UTF-8".to_owned()),
                ("HOME".to_owned(), path("home")),
                ("XDG_DATA_HOME".to_owned(), path("home/.local/share")),
                ("XDG_CONFIG_HOME".to_owned(), path("home/.config")),
                ("XDG_RUNTIME_DIR".to_owned(), path("run")),
                ("RUSTAIN_DATA_DIR".to_owned(), path("data")),
                ("RUSTAIN_CONFIG_DIR".to_owned(), path("config")),
            ];
            env.extend(
                SECRETS
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
            );
            env
        }

        /// Everything under the sentinel tree: names, kinds, modes and contents.
        fn snapshot(&self) -> Tree {
            fn walk(dir: &Path, into: &mut Tree) {
                for entry in std::fs::read_dir(dir).expect("list") {
                    let entry = entry.expect("entry");
                    let meta = std::fs::symlink_metadata(entry.path()).expect("meta");
                    let mode = meta.permissions().mode();
                    if meta.is_dir() {
                        into.insert(entry.path(), (mode, None));
                        walk(&entry.path(), into);
                    } else {
                        let body = std::fs::read(entry.path()).expect("read");
                        into.insert(entry.path(), (mode, Some(body)));
                    }
                }
            }
            let mut found = BTreeMap::new();
            walk(self.parent.path(), &mut found);
            found
        }

        /// A script that stands in for the executable of a run: it records the process
        /// id it will keep (a script that ends in `exec` keeps it), then does `body`.
        fn wrapper(&self, name: &str, body: &str) -> (PathBuf, PathBuf) {
            let markers = self.parent.path().join(format!("{name}-markers"));
            std::fs::create_dir_all(&markers).expect("markers");
            let script = format!(
                "#!/bin/sh\nn=${{RUSTAIN_DATA_DIR%/d}}\nn=${{n##*/}}\necho $$ > \"{markers}/$n\"\n\
                 {body}\nexec \"{real}\" \"$@\"\n",
                markers = markers.display(),
                real = RUSTAIN,
            );
            let path = self.parent.path().join(name);
            std::fs::write(&path, script).expect("wrapper");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
            (path, markers)
        }
    }

    // ─── the launcher, as a process ─────────────────────────────────────────

    struct ActorInfo {
        name: String,
        pid: u32,
        home: PathBuf,
        data: PathBuf,
        config: PathBuf,
        workspace: PathBuf,
    }

    impl ActorInfo {
        fn record(&self) -> PathBuf {
            self.workspace.join(".rustain").join("daemon.pid")
        }
    }

    struct Ready {
        run_dir: PathBuf,
        registrar: String,
        relay: String,
        actors: Vec<ActorInfo>,
    }

    impl Ready {
        fn pids(&self) -> Vec<u32> {
            self.actors.iter().map(|actor| actor.pid).collect()
        }
    }

    struct Launcher {
        child: Child,
        lines: Receiver<String>,
        transcript: Vec<String>,
        stderr: Option<JoinHandle<String>>,
    }

    impl Launcher {
        fn spawn(
            fixture: &Fixture,
            root: &Path,
            binary: &str,
            actors: &[&str],
            issuer: &str,
            ready_seconds: u64,
            extra_env: &[(&str, &str)],
        ) -> Self {
            let mut child = Command::new(HARNESS)
                .env_clear()
                .envs(fixture.launcher_env())
                .envs(extra_env.iter().copied())
                .arg(binary)
                .arg(root)
                .arg(ready_seconds.to_string())
                .arg(issuer)
                .args(actors)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("the launcher starts");
            let stdout = child.stdout.take().expect("stdout");
            let mut stderr = child.stderr.take().expect("stderr");
            let (sender, lines) = channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if sender.send(line).is_err() {
                        return;
                    }
                }
            });
            let stderr = std::thread::spawn(move || {
                let mut text = String::new();
                let _ = stderr.read_to_string(&mut text);
                text
            });
            Self {
                child,
                lines,
                transcript: Vec::new(),
                stderr: Some(stderr),
            }
        }

        fn start(fixture: &Fixture, actors: &[&str], issuer: &str) -> Self {
            Self::spawn(fixture, fixture.root(), RUSTAIN, actors, issuer, 120, &[])
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }

        /// The next line of the launcher's output that starts with `prefix`.
        fn until(&mut self, prefix: &str) -> String {
            let deadline = Instant::now() + BOUND;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.lines.recv_timeout(left) {
                    Ok(line) => {
                        self.transcript.push(line.clone());
                        if line.starts_with(prefix) {
                            return line;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        panic!("no `{prefix}` line in time: {:?}", self.transcript)
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        panic!(
                            "the launcher ended before `{prefix}`: {:?}",
                            self.transcript
                        )
                    }
                }
            }
        }

        fn ready(&mut self) -> Ready {
            let run = self.until("RUN");
            let fields: Vec<&str> = run.split('\t').collect();
            let (run_dir, registrar, relay) = (
                PathBuf::from(fields[1]),
                fields[2].to_owned(),
                fields[3].to_owned(),
            );
            let mut actors = Vec::new();
            loop {
                let line = self.until("");
                if line == "READY" {
                    break;
                }
                let fields: Vec<&str> = line.split('\t').collect();
                assert_eq!(fields[0], "ACTOR", "{line}");
                actors.push(ActorInfo {
                    name: fields[1].to_owned(),
                    pid: fields[2].parse().expect("pid"),
                    home: PathBuf::from(fields[3]),
                    data: PathBuf::from(fields[4]),
                    config: PathBuf::from(fields[5]),
                    workspace: PathBuf::from(fields[6]),
                });
            }
            Ready {
                run_dir,
                registrar,
                relay,
                actors,
            }
        }

        fn signal(&self, signal: libc::c_int) {
            let pid = libc::pid_t::try_from(self.pid()).expect("pid");
            // SAFETY: signalling the launcher this test started and still holds.
            assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "kill");
        }

        fn wait(&mut self) -> ExitStatus {
            let deadline = Instant::now() + BOUND;
            loop {
                if let Some(status) = self.child.try_wait().expect("wait") {
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "the launcher did not end: {:?}",
                    self.transcript
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Everything the launcher said on stderr; only after it ended.
        fn stderr(&mut self) -> String {
            self.stderr
                .take()
                .expect("stderr is read once")
                .join()
                .expect("stderr reader")
        }
    }

    impl Drop for Launcher {
        fn drop(&mut self) {
            // A launcher killed with SIGKILL takes its children with it.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    // ─── observing processes ────────────────────────────────────────────────

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit(')')
                .next()
                .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
        })
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + BOUND;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_gone(pids: &[u32]) {
        wait_until("the processes of the run to be gone", || {
            pids.iter().all(|pid| !alive(*pid))
        });
    }

    fn process_group(pid: u32) -> u32 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("stat");
        let rest = stat.rsplit(')').next().expect("stat shape");
        rest.split_whitespace()
            .nth(2)
            .expect("group field")
            .parse()
            .expect("group")
    }

    fn environ(pid: u32) -> (String, BTreeMap<String, String>) {
        let raw = std::fs::read(format!("/proc/{pid}/environ")).expect("environ");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let pairs = raw
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| {
                let entry = String::from_utf8_lossy(entry).into_owned();
                entry
                    .split_once('=')
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
            })
            .collect();
        (text, pairs)
    }

    struct Inet {
        local: String,
        remote: String,
        udp: bool,
    }

    impl Inet {
        /// The local port, from `/proc/net`'s `ADDRESS:PORT` with a hexadecimal port.
        fn local_port(&self) -> u16 {
            self.local
                .rsplit(':')
                .next()
                .and_then(|port| u16::from_str_radix(port, 16).ok())
                .expect("a local port")
        }
    }

    /// The internet sockets a process holds, by the inode its descriptors name.
    fn inet_sockets(pid: u32) -> Vec<Inet> {
        let mut table: HashMap<u64, Inet> = HashMap::new();
        for name in ["tcp", "tcp6", "udp", "udp6"] {
            let Ok(text) = std::fs::read_to_string(format!("/proc/net/{name}")) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() > 9
                    && let Ok(inode) = fields[9].parse::<u64>()
                {
                    table.insert(
                        inode,
                        Inet {
                            local: fields[1].to_owned(),
                            remote: fields[2].to_owned(),
                            udp: name.starts_with("udp"),
                        },
                    );
                }
            }
        }
        let mut held = Vec::new();
        for entry in std::fs::read_dir(format!("/proc/{pid}/fd")).expect("fds") {
            let Ok(target) = std::fs::read_link(entry.expect("fd").path()) else {
                continue;
            };
            let target = target.to_string_lossy().into_owned();
            let inode = target
                .strip_prefix("socket:[")
                .and_then(|rest| rest.strip_suffix(']'))
                .and_then(|inode| inode.parse::<u64>().ok());
            if let Some(socket) = inode.and_then(|inode| table.remove(&inode)) {
                held.push(socket);
            }
        }
        held
    }

    /// `/proc/net` prints addresses as little-endian hexadecimal words.
    fn loopback(address: &str, remote: bool) -> bool {
        let ip = address.split(':').next().unwrap_or_default();
        match ip.len() {
            8 => ip.ends_with("7F") || (remote && ip == "00000000"),
            32 => {
                ip == "00000000000000000000000001000000"
                    || (ip.starts_with("0000000000000000FFFF0000") && ip.ends_with("7F"))
                    || (remote && ip.bytes().all(|byte| byte == b'0'))
            }
            _ => false,
        }
    }

    fn entries(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .expect("list")
            .map(|entry| entry.expect("entry").path())
            .collect()
    }

    fn assert_no_secret(text: &str) {
        assert!(
            !text.contains("PARENT-SECRET"),
            "a value of the launcher's environment reached an output: {text}"
        );
    }

    // ─── the witnesses ──────────────────────────────────────────────────────

    #[test]
    fn two_actors_start_ready_isolated_on_loopback_only_and_stop_on_sigint() {
        let fixture = Fixture::new();
        // The launcher holds a descriptor it was started with (as `rustain try 5<file`
        // would): no actor may inherit it.
        let leaked = fixture.parent.path().join("leaked-descriptor");
        std::fs::write(&leaked, "not for the actors\n").expect("leaked file");
        let before = fixture.snapshot();
        let mut launcher = Launcher::spawn(
            &fixture,
            fixture.root(),
            RUSTAIN,
            &["hq", "srv"],
            "srv",
            120,
            &[("TRY_HARNESS_LEAK_FILE", leaked.to_str().expect("utf-8"))],
        );
        let ready = launcher.ready();
        let holds = |pid: u32| {
            std::fs::read_dir(format!("/proc/{pid}/fd"))
                .expect("fds")
                .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
                .any(|target| target == leaked)
        };
        assert!(
            holds(launcher.pid()),
            "the instrument: the launcher holds it"
        );
        for actor in &ready.actors {
            assert!(!holds(actor.pid), "{} inherited a descriptor", actor.name);
        }

        // One directory object, 0700, inside the runtime directory and nowhere else.
        assert_eq!(
            entries(fixture.root()),
            std::slice::from_ref(&ready.run_dir)
        );
        assert!(
            ready
                .run_dir
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("rustain-try-"))
        );
        assert_eq!(
            std::fs::metadata(&ready.run_dir)
                .expect("run dir")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read_to_string(ready.run_dir.join("relay/workspace/.rustain/p2p.json"))
                .expect("roster"),
            "{\"agents\":{}}\n",
            "the run starts with an empty roster"
        );

        // Two actors, each ready by its own record and socket, each inside its own home.
        let names: Vec<&str> = ready.actors.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["hq", "srv"]);
        for actor in &ready.actors {
            assert!(alive(actor.pid), "{}", actor.name);
            let record = std::fs::read_to_string(actor.record()).expect("the daemon's record");
            assert!(record.contains(&format!("pid = {}", actor.pid)), "{record}");
            for path in [&actor.home, &actor.data, &actor.config, &actor.workspace] {
                assert!(path.starts_with(ready.run_dir.join("a").join(&actor.name)));
                assert_eq!(
                    std::fs::metadata(path).expect("dir").permissions().mode() & 0o777,
                    0o700,
                    "{path:?}"
                );
            }
            assert!(
                std::fs::read_dir(actor.data.join("daemons"))
                    .expect("socket directory")
                    .any(|entry| entry
                        .is_ok_and(|entry| entry.path().extension().is_some_and(|e| e == "sock"))),
                "the daemon bound its socket in its own data directory"
            );
            let cmdline = std::fs::read(format!("/proc/{}/cmdline", actor.pid)).expect("cmdline");
            let cmdline = String::from_utf8_lossy(&cmdline).into_owned();
            assert!(cmdline.contains("--pair-local-run"), "{cmdline:?}");
            assert!(cmdline.contains("--pair-local-ca-fd"), "{cmdline:?}");
            assert_eq!(process_group(actor.pid), actor.pid, "its own process group");
        }
        assert_ne!(ready.actors[0].data, ready.actors[1].data);

        // No vendor key, proxy or setting of the launcher, and nothing outside the home.
        let allowed = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
            "TMPDIR",
            "RUSTAIN_DATA_DIR",
            "RUSTAIN_CONFIG_DIR",
            "PATH",
            "TERM",
            "LANG",
        ];
        for actor in &ready.actors {
            let (raw, vars) = environ(actor.pid);
            assert_no_secret(&raw);
            for name in vars.keys() {
                assert!(allowed.contains(&name.as_str()), "{name} was inherited");
            }
            for (name, _) in SECRETS {
                assert!(!vars.contains_key(name), "{name}");
            }
            assert_eq!(vars["HOME"], actor.home.display().to_string());
            assert_eq!(vars["RUSTAIN_DATA_DIR"], actor.data.display().to_string());
            assert_eq!(
                vars["RUSTAIN_CONFIG_DIR"],
                actor.config.display().to_string()
            );
            assert_eq!(vars["TERM"], "xterm-256color");
            assert_eq!(vars["LANG"], "C.UTF-8");
            let parent = fixture.parent.path().display().to_string();
            assert!(
                vars.values().all(|value| !value.contains(&parent)),
                "an actor's environment names the launcher's own state"
            );
        }

        // Every socket the run's processes hold is on loopback. The launcher hosts the
        // registrar and the relay, so it holding some is the instrument's positive control.
        let host = inet_sockets(launcher.pid());
        assert!(host.len() >= 3, "the relay and the registrar hold sockets");
        let mut held = host;
        for actor in &ready.actors {
            held.extend(inet_sockets(actor.pid));
        }
        for socket in &held {
            assert!(loopback(&socket.local, false), "{}", socket.local);
            assert!(loopback(&socket.remote, true), "{}", socket.remote);
        }
        for origin in [&ready.registrar, &ready.relay] {
            assert!(origin.starts_with("https://127.0.0.1:"), "{origin}");
        }

        // SIGINT ends the run: children, then the directory.
        launcher.signal(libc::SIGINT);
        assert!(launcher.until("STOPPING").contains("Interrupt"));
        launcher.until("DONE");
        assert!(launcher.wait().success());
        assert_gone(&ready.pids());
        assert!(!ready.run_dir.exists(), "the run's directory is removed");
        assert!(entries(fixture.root()).is_empty());
        assert_eq!(
            fixture.snapshot(),
            before,
            "the user's home, data and config directory are untouched"
        );
        assert_no_secret(&launcher.stderr());
    }

    #[test]
    fn a_second_run_at_the_same_time_is_independent_and_stopping_one_leaves_the_other() {
        let fixture = Fixture::new();
        let mut first = Launcher::start(&fixture, &["hq"], "hq");
        let mut second = Launcher::start(&fixture, &["hq"], "hq");
        let (one, two) = (first.ready(), second.ready());
        assert_ne!(one.run_dir, two.run_dir);
        assert_ne!(one.registrar, two.registrar);
        assert_ne!(one.relay, two.relay);
        assert_ne!(one.actors[0].data, two.actors[0].data);
        assert_eq!(entries(fixture.root()).len(), 2);

        first.signal(libc::SIGTERM);
        assert!(first.until("STOPPING").contains("Terminate"));
        first.until("DONE");
        assert!(first.wait().success());
        assert_gone(&one.pids());
        assert!(!one.run_dir.exists());

        // The other run was not contacted, stopped or touched.
        assert!(alive(two.actors[0].pid));
        assert!(two.actors[0].record().exists());
        assert!(two.run_dir.is_dir());
        assert_eq!(entries(fixture.root()), std::slice::from_ref(&two.run_dir));

        second.signal(libc::SIGINT);
        second.until("DONE");
        assert!(second.wait().success());
        assert_gone(&two.pids());
        assert!(entries(fixture.root()).is_empty());
    }

    #[test]
    fn an_occupied_port_is_neither_used_nor_contacted() {
        // The ports a relay or a registrar would use by default. A holder that cannot
        // bind them is already occupied by someone else, which is the same condition.
        let tcp: Vec<std::net::TcpListener> = [8480_u16, 7842, 3478, 443]
            .into_iter()
            .filter_map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok())
            .inspect(|socket| socket.set_nonblocking(true).expect("nonblocking"))
            .collect();
        let udp: Vec<std::net::UdpSocket> = [7842_u16, 3478]
            .into_iter()
            .filter_map(|port| std::net::UdpSocket::bind(("127.0.0.1", port)).ok())
            .inspect(|socket| socket.set_nonblocking(true).expect("nonblocking"))
            .collect();

        let fixture = Fixture::new();
        let mut launcher = Launcher::start(&fixture, &["hq"], "hq");
        let ready = launcher.ready();
        for origin in [&ready.registrar, &ready.relay] {
            let port: u16 = origin
                .trim_end_matches('/')
                .rsplit(':')
                .next()
                .and_then(|port| port.parse().ok())
                .expect("a port");
            assert!(![8480, 7842, 3478, 443].contains(&port), "{origin}");
        }
        // The UDP ports of every process of this run, read while it is up. A datagram on
        // an occupied port only counts against the run when one of these sent it: the
        // test binary runs other tests (real relays and endpoints) beside this one, and
        // an endpoint of theirs probing 127.0.0.1:7842 is not this run's doing.
        let mut run_ports: Vec<u16> = Vec::new();
        for pid in std::iter::once(launcher.pid()).chain(ready.pids()) {
            run_ports.extend(
                inet_sockets(pid)
                    .iter()
                    .filter(|socket| socket.udp)
                    .map(Inet::local_port),
            );
        }
        assert!(!run_ports.is_empty(), "the relay holds a UDP socket");
        launcher.signal(libc::SIGINT);
        launcher.until("DONE");
        assert!(launcher.wait().success());

        for listener in &tcp {
            let outcome = listener.accept();
            assert!(
                matches!(&outcome, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "a connection reached an occupied port: {outcome:?}"
            );
        }
        for socket in &udp {
            let mut buffer = [0_u8; 64];
            loop {
                match socket.recv_from(&mut buffer) {
                    Ok((_, from)) => assert!(
                        !run_ports.contains(&from.port()),
                        "this run sent a datagram to an occupied port: {from}"
                    ),
                    Err(error) => {
                        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn an_unusable_runtime_directory_is_refused_before_anything_is_made() {
        let fixture = Fixture::new();
        let base = fixture.root();
        let sealed = base.join("sealed");
        let shared = base.join("shared");
        let missing = base.join("missing");
        for (dir, mode) in [(&sealed, 0o000), (&shared, 0o770)] {
            std::fs::create_dir(dir).expect("dir");
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).expect("mode");
        }
        for dir in [&sealed, &shared, &missing] {
            let mut launcher =
                Launcher::spawn(&fixture, dir, RUSTAIN, &["hq", "srv"], "srv", 60, &[]);
            assert_eq!(launcher.until("REFUSED"), "REFUSED");
            assert_eq!(launcher.wait().code(), Some(2), "{dir:?}");
            let statement = launcher.stderr();
            assert!(
                statement.contains("no usable runtime directory")
                    && statement.contains("Nothing was started"),
                "{statement}"
            );
            assert_no_secret(&statement);
        }
        for dir in [&sealed, &shared] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).expect("mode");
            assert!(entries(dir).is_empty(), "{dir:?} was written to");
        }
        assert!(!missing.exists(), "a missing runtime directory is not made");
    }

    #[test]
    fn a_daemon_that_dies_during_start_leaves_no_process_and_no_directory() {
        let fixture = Fixture::new();
        // The second actor's daemon dies once the first is up, so there is a running
        // child to clean up.
        let (script, markers) = fixture.wrapper(
            "die-after-hq",
            "if [ \"$n\" = srv ]; then\n\
             hq=\"${RUSTAIN_DATA_DIR%/srv/d}/hq/w/.rustain/daemon.pid\"\n\
             while [ ! -e \"$hq\" ]; do sleep 0.05; done\n\
             exit 7\nfi",
        );
        let mut launcher = Launcher::spawn(
            &fixture,
            fixture.root(),
            script.to_str().expect("utf-8"),
            &["hq", "srv"],
            "srv",
            120,
            &[],
        );
        assert_eq!(launcher.until("REFUSED"), "REFUSED");
        assert_eq!(launcher.wait().code(), Some(2));
        let statement = launcher.stderr();
        assert!(
            statement.contains("waiting for the daemon of srv")
                && statement.contains("exit status: 7")
                && statement.contains("stopped and removed"),
            "{statement}"
        );
        assert_no_secret(&statement);
        let hq: u32 = std::fs::read_to_string(markers.join("hq"))
            .expect("the first daemon ran")
            .trim()
            .parse()
            .expect("pid");
        assert_gone(&[hq]);
        assert!(
            entries(fixture.root()).is_empty(),
            "no directory of the run"
        );
    }

    #[test]
    fn a_daemon_that_is_never_ready_is_stopped_at_the_bound_and_leaves_nothing() {
        let fixture = Fixture::new();
        let (script, markers) = fixture.wrapper(
            "never-ready",
            "if [ \"$n\" = srv ]; then exec sleep 600; fi",
        );
        let mut launcher = Launcher::spawn(
            &fixture,
            fixture.root(),
            script.to_str().expect("utf-8"),
            &["hq", "srv"],
            "srv",
            4,
            &[],
        );
        assert_eq!(launcher.until("REFUSED"), "REFUSED");
        assert_eq!(launcher.wait().code(), Some(2));
        let statement = launcher.stderr();
        assert!(
            statement.contains("waiting for the daemon of")
                && statement.contains("not ready within 4 seconds"),
            "{statement}"
        );
        for actor in ["hq", "srv"] {
            let pid: u32 = std::fs::read_to_string(markers.join(actor))
                .expect("marker")
                .trim()
                .parse()
                .expect("pid");
            assert_gone(&[pid]);
        }
        assert!(entries(fixture.root()).is_empty());
    }

    #[test]
    fn sigint_and_sigterm_during_start_leave_no_process_and_no_directory() {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            let fixture = Fixture::new();
            // The second actor's daemon never comes up, so the start is still waiting.
            let (script, markers) =
                fixture.wrapper("held-start", "if [ \"$n\" = srv ]; then exec sleep 600; fi");
            let mut launcher = Launcher::spawn(
                &fixture,
                fixture.root(),
                script.to_str().expect("utf-8"),
                &["hq", "srv"],
                "srv",
                120,
                &[],
            );
            // Observed state: the first daemon is ready and the second is the held one.
            wait_until("the start to be held on the second daemon", || {
                markers.join("srv").exists()
                    && entries(fixture.root())
                        .first()
                        .is_some_and(|run| run.join("a/hq/w/.rustain/daemon.pid").exists())
            });
            let read = |actor: &str| -> u32 {
                std::fs::read_to_string(markers.join(actor))
                    .expect("marker")
                    .trim()
                    .parse()
                    .expect("pid")
            };
            let pids = [read("hq"), read("srv")];
            assert!(pids.iter().all(|pid| alive(*pid)));

            launcher.signal(signal);
            assert_eq!(launcher.until("REFUSED"), "REFUSED");
            assert_eq!(launcher.wait().code(), Some(130));
            let statement = launcher.stderr();
            assert!(
                statement.contains("interrupted while waiting for the daemons"),
                "{statement}"
            );
            assert_gone(&pids);
            assert!(entries(fixture.root()).is_empty());
        }
    }

    #[test]
    fn hangup_and_quit_end_a_running_run_like_an_interrupt() {
        for (signal, name) in [(libc::SIGHUP, "Hangup"), (libc::SIGQUIT, "Quit")] {
            let fixture = Fixture::new();
            let mut launcher = Launcher::start(&fixture, &["hq"], "hq");
            let ready = launcher.ready();
            launcher.signal(signal);
            assert!(launcher.until("STOPPING").contains(name));
            launcher.until("DONE");
            assert!(launcher.wait().success());
            assert_gone(&ready.pids());
            assert!(!ready.run_dir.exists());
            assert!(entries(fixture.root()).is_empty());
        }
    }

    #[test]
    fn a_daemon_reaped_behind_the_runs_back_is_reported_gone_and_never_signalled() {
        let fixture = Fixture::new();
        let mut launcher = Launcher::spawn(
            &fixture,
            fixture.root(),
            RUSTAIN,
            &["hq"],
            "hq",
            120,
            &[("TRY_HARNESS_IGNORE_SIGCHLD", "1")],
        );
        let ready = launcher.ready();
        let pid = libc::pid_t::try_from(ready.actors[0].pid).expect("pid");
        // SAFETY: signalling the daemon of the run this test started.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        // With SIGCHLD ignored the kernel reaps it at once, so the launcher can only
        // find it gone: it says so, and ends the rest of the run cleanly.
        let stopping = launcher.until("STOPPING");
        assert!(
            stopping.contains("ActorExited") && stopping.contains("gone before this run read"),
            "{stopping}"
        );
        launcher.until("DONE");
        assert!(launcher.wait().success());
        assert_gone(&ready.pids());
        assert!(!ready.run_dir.exists());
    }

    #[test]
    fn a_killed_launcher_leaves_no_running_child() {
        let fixture = Fixture::new();
        let mut launcher = Launcher::start(&fixture, &["hq", "srv"], "srv");
        let ready = launcher.ready();
        assert!(ready.pids().iter().all(|pid| alive(*pid)));

        launcher.signal(libc::SIGKILL);
        assert!(!launcher.wait().success());
        assert_gone(&ready.pids());
        // Nothing cleans a dead run's directory on its own: it could belong to another
        // run. The fixture's runtime directory removes it here.
        assert!(ready.run_dir.is_dir());
    }

    #[test]
    fn a_panic_unwinds_into_the_same_teardown() {
        let fixture = Fixture::new();
        let mut launcher = Launcher::spawn(
            &fixture,
            fixture.root(),
            RUSTAIN,
            &["hq"],
            "hq",
            120,
            &[("TRY_HARNESS_PANIC", "1")],
        );
        let ready = launcher.ready();
        assert_eq!(launcher.wait().code(), Some(101), "the harness panicked");
        assert_gone(&ready.pids());
        assert!(!ready.run_dir.exists());
        assert!(entries(fixture.root()).is_empty());
    }
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
mod unsupported_build {
    use rustain::adapters::try_pack::{OwnedRun, RunRefusal, RunSpec};

    #[tokio::test]
    async fn this_build_refuses_before_making_anything() {
        let root = tempfile::tempdir().expect("runtime root");
        let mut spec = RunSpec::new(std::env::current_exe().expect("exe"), &["hq", "srv"], "srv");
        spec.runtime_root = Some(root.path().to_path_buf());
        let refusal = OwnedRun::start(spec).await.err().expect("refused");
        assert_eq!(refusal, RunRefusal::Unsupported);
        let statement = refusal.statement();
        assert!(statement.contains("Linux") && statement.contains("relay-server"));
        assert!(statement.contains("Nothing was started"));
        assert!(root.path().read_dir().expect("list").next().is_none());
    }
}
