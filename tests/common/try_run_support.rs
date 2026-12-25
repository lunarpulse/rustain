//! What the try-it pack's process tests share (`try_pack_run.rs`, `try_pack_route.rs`):
//! the client of the `try-run-harness` launcher, and reading `/proc`. Loaded once, from
//! `tests/p2p/main.rs`, with the same feature gate as the harness binary.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const RUSTAIN: &str = env!("CARGO_BIN_EXE_rustain");
pub const HARNESS: &str = env!("CARGO_BIN_EXE_try-run-harness");
/// Generous: the host is shared and loaded. Every wait ends sooner when its state is
/// observed.
pub const BOUND: Duration = Duration::from_secs(120);

// ─── the launcher, as a process ─────────────────────────────────────────────

pub struct ActorInfo {
    pub name: String,
    pub pid: u32,
    pub home: PathBuf,
    pub data: PathBuf,
    pub config: PathBuf,
    pub workspace: PathBuf,
}

impl ActorInfo {
    pub fn record(&self) -> PathBuf {
        self.workspace.join(".rustain").join("daemon.pid")
    }
}

pub struct Ready {
    pub run_dir: PathBuf,
    pub registrar: String,
    pub relay: String,
    pub actors: Vec<ActorInfo>,
}

impl Ready {
    pub fn pids(&self) -> Vec<u32> {
        self.actors.iter().map(|actor| actor.pid).collect()
    }
}

pub struct Launcher {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    pub transcript: Vec<String>,
    stderr: Option<JoinHandle<String>>,
}

impl Launcher {
    /// Start the harness with exactly the environment `env`.
    pub fn spawn_with(
        env: &[(String, String)],
        root: &Path,
        binary: &str,
        actors: &[&str],
        issuer: &str,
        ready_seconds: u64,
    ) -> Self {
        let mut child = Command::new(HARNESS)
            .env_clear()
            .envs(env.iter().map(|(name, value)| (name, value)))
            .arg(binary)
            .arg(root)
            .arg(ready_seconds.to_string())
            .arg(issuer)
            .args(actors)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the launcher starts");
        let stdin = child.stdin.take().expect("stdin");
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
            stdin,
            lines,
            transcript: Vec::new(),
            stderr: Some(stderr),
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The next line of the launcher's output that `wanted` accepts.
    pub fn until_where(&mut self, wanted: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + BOUND;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.transcript.push(line.clone());
                    if wanted(&line) {
                        return line;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    panic!("the awaited line did not come: {:?}", self.transcript)
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("the launcher ended: {:?}", self.transcript)
                }
            }
        }
    }

    /// The next line of the launcher's output that starts with `prefix`.
    pub fn until(&mut self, prefix: &str) -> String {
        self.until_where(|line| line.starts_with(prefix))
    }

    pub fn ready(&mut self) -> Ready {
        let run = self.until("RUN\t");
        let fields: Vec<&str> = run.split('\t').collect();
        let (run_dir, registrar, relay) = (
            PathBuf::from(fields[1]),
            fields[2].to_owned(),
            fields[3].to_owned(),
        );
        let mut actors = Vec::new();
        loop {
            // The relay's refusals are interleaved; they stay in the transcript.
            let line = self.until_where(|line| !line.starts_with("RELAY\t"));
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

    /// Send one command line (`CUT`, `RESTORE`).
    pub fn command(&mut self, verb: &str) {
        writeln!(self.stdin, "{verb}").expect("the launcher reads commands");
        self.stdin.flush().expect("flush");
    }

    /// Whether the relay's refusal sink has reported a line holding `needle`.
    pub fn refusal_naming(&mut self, needle: &str) -> bool {
        while let Ok(line) = self.lines.try_recv() {
            self.transcript.push(line);
        }
        self.transcript
            .iter()
            .any(|line| line.starts_with("RELAY\t") && line.contains(needle))
    }

    /// Like [`Self::refusal_naming`], for lines that came after the first `from` of the
    /// transcript.
    pub fn refusal_naming_after(&mut self, needle: &str, from: usize) -> bool {
        while let Ok(line) = self.lines.try_recv() {
            self.transcript.push(line);
        }
        self.transcript
            .iter()
            .skip(from)
            .any(|line| line.starts_with("RELAY\t") && line.contains(needle))
    }

    pub fn signal(&self, signal: libc::c_int) {
        let pid = libc::pid_t::try_from(self.pid()).expect("pid");
        // SAFETY: signalling the launcher this test started and still holds.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "kill");
    }

    pub fn wait(&mut self) -> ExitStatus {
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
    pub fn stderr(&mut self) -> String {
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

// ─── observing processes ────────────────────────────────────────────────────

pub fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
    })
}

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One internet socket of a process, as `/proc/net` reports it.
pub struct Inet {
    pub tcp: bool,
    pub established: bool,
    pub local_port: u16,
    pub remote_port: u16,
    pub local_loopback: bool,
    /// Loopback, or an unset peer address.
    pub remote_loopback: bool,
}

/// `/proc/net` prints addresses as little-endian hexadecimal words.
fn loopback(ip: &str, remote: bool) -> bool {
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

fn split_address(address: &str) -> (&str, u16) {
    let (ip, port) = address.split_once(':').unwrap_or((address, "0"));
    (ip, u16::from_str_radix(port, 16).unwrap_or(0))
}

/// The internet sockets a process holds, by the inode its descriptors name.
pub fn inet_sockets(pid: u32) -> Vec<Inet> {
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
                let ((local_ip, local_port), (remote_ip, remote_port)) =
                    (split_address(fields[1]), split_address(fields[2]));
                table.insert(
                    inode,
                    Inet {
                        tcp: name.starts_with("tcp"),
                        established: fields[3] == "01",
                        local_port,
                        remote_port,
                        local_loopback: loopback(local_ip, false),
                        remote_loopback: loopback(remote_ip, true),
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
        let inode = target
            .to_string_lossy()
            .strip_prefix("socket:[")
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inode| inode.parse::<u64>().ok());
        if let Some(socket) = inode.and_then(|inode| table.remove(&inode)) {
            held.push(socket);
        }
    }
    held
}
