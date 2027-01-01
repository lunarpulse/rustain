//! Story 26.7 slice 4d: the replay of the control-centre pack, end to end.
//!
//! A real launcher (`try-replay-harness`) plays the pack's scenes on two real rustains in
//! pseudo-terminals with the recorded model replies. This test is what a person is: it opens
//! the two windows the launcher waits for (a connection to each mirror socket, read-only by
//! construction) and reads what the launcher says. Nothing is injected anywhere.
//!
//! * `plain 1`: scenes 0 and 1 (the prerequisite once), both held, the run's directory gone.
//! * `cut`: the relay is cut after the pairing, one more ask is made, and for longer than a
//!   quiet connection lasts and after the restore nothing reaches srv's model; the next ask
//!   works with all three receipts, and the cut ask has none past its own `queued`.
//!
//! One host, one account: this is the replay's witness, never the two-host one.

#[cfg(all(
    target_os = "linux",
    feature = "relay-server",
    feature = "p2p",
    feature = "p2p-test-utils"
))]
mod replay {
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use rustain::adapters::try_pack::{
        Catalog, MirrorMessage, Selection, read_mirror_message, scripts_for_scenes,
    };

    /// The model turns the pack scripts for `scene` and its prerequisites: what each actor's
    /// listener must be asked for, once each, and no more.
    fn scripted(scene: u8) -> std::collections::BTreeMap<String, usize> {
        let catalog = Catalog::embedded().expect("the shipped pack validates");
        let plan = catalog.plan(Selection::Scene(scene)).expect("the scene");
        scripts_for_scenes(&plan)
            .into_iter()
            .map(|script| (script.actor, script.turns.len()))
            .collect()
    }

    /// What the launcher reported for `actor`: `(turns asked for, turns that matched)`.
    fn reported(out: &str, actor: &str) -> (usize, usize) {
        let line = out
            .lines()
            .find(|line| line.starts_with(&format!("{actor}: ")))
            .unwrap_or_else(|| panic!("no request counts for {actor}: {out}"));
        let numbers: Vec<usize> = line
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|part| part.parse().ok())
            .collect();
        (numbers[0], numbers[1])
    }

    /// The scene lines that held, in the order they ran.
    fn held_scenes(out: &str) -> Vec<&str> {
        out.lines()
            .filter(|line| line.starts_with("scene ") && line.contains(": held"))
            .map(|line| line.split(':').next().unwrap_or_default())
            .collect()
    }

    /// Every scripted turn of the selected scene and its prerequisites was asked for once and
    /// matched, per actor: a prerequisite played twice, or a turn skipped or repeated, shows
    /// as a different count.
    fn assert_each_turn_once(out: &str, scene: u8) {
        for (actor, turns) in scripted(scene) {
            assert_eq!(
                reported(out, &actor),
                (turns, turns),
                "{actor}'s scripted turns, each asked for and matched once: {out}"
            );
        }
    }

    /// A window a person looks at: a thread keeps its last screen, so a failure can say
    /// what each window showed.
    struct Window {
        name: &'static str,
        screen: Arc<Mutex<String>>,
    }

    /// The run refuses a runtime root whose ancestors carry an ACL or are writable by
    /// others, and one inside a temporary directory. A hosted runner's `$HOME` can be the
    /// first, so the parent is chosen by the helper the owned-run tests use, not assumed.
    fn root() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("r267-")
            .tempdir_in(crate::data_root_parent::data_root_parent())
            .expect("a runtime root outside the temporary directories")
    }

    fn launcher(root: &Path, mode: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_try-replay-harness"))
            .arg(env!("CARGO_BIN_EXE_rustain"))
            .arg(root)
            .args(mode)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the launcher starts")
    }

    /// Wait for the window sockets and open them, as `rustain try --hq` and `--srv` do.
    fn windows(root: &Path, child: &mut Child) -> Vec<Window> {
        // The launcher starts two real rustains and a relay before either window exists, and
        // the bound of the run itself (`finish`) is minutes: this wait is as long as the
        // slowest start the host can show, and ends at once if the launcher is gone.
        let deadline = Instant::now() + Duration::from_secs(600);
        let found = |name: &str| -> Option<PathBuf> {
            std::fs::read_dir(root)
                .ok()?
                .flatten()
                .map(|run| run.path().join("m").join(format!("{name}.sock")))
                .find(|socket| socket.exists())
        };
        let mut open = Vec::new();
        for name in ["hq", "srv"] {
            let mut stream = loop {
                if let Some(socket) = found(name) {
                    if let Ok(stream) = UnixStream::connect(&socket) {
                        break stream;
                    }
                }
                if let Ok(Some(status)) = child.try_wait() {
                    panic!("the launcher ended ({status}) before the {name} window appeared");
                }
                assert!(
                    Instant::now() < deadline,
                    "the {name} window never appeared"
                );
                std::thread::sleep(Duration::from_millis(100));
            };
            let screen = Arc::new(Mutex::new(String::new()));
            let keep = Arc::clone(&screen);
            std::thread::spawn(move || {
                while let Ok(MirrorMessage::Frame(frame)) = read_mirror_message(&mut stream) {
                    let text: Vec<String> = frame
                        .lines
                        .iter()
                        .map(|line| line.iter().map(|run| run.text.as_str()).collect())
                        .collect();
                    *keep.lock().expect("screen") = text.join("\n");
                }
            });
            open.push(Window { name, screen });
        }
        open
    }

    fn finish(mut child: Child, open: &[Window], bound: Duration) -> (i32, String) {
        let deadline = Instant::now() + bound;
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("the replay did not end in time\n{}", shown(open));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut out = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = stdout.read_to_string(&mut out);
        }
        let mut err = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut err);
        }
        let code = status.code().unwrap_or(-1);
        if code != 0 {
            out.push_str(&format!("\n--- stderr ---\n{err}\n{}", shown(open)));
        }
        (code, out)
    }

    /// What each window last showed.
    fn shown(open: &[Window]) -> String {
        open.iter()
            .map(|window| {
                format!(
                    "--- {} ---\n{}",
                    window.name,
                    window.screen.lock().expect("screen")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn scene_one_replays_after_scene_zero_once_and_the_run_leaves_nothing() {
        let root = root();
        let mut child = launcher(root.path(), &["plain", "1"]);
        let open = windows(root.path(), &mut child);
        let (code, out) = finish(child, &open, Duration::from_secs(480));
        assert_eq!(code, 0, "{out}");
        let held: Vec<&str> = out
            .lines()
            .filter(|line| line.starts_with("scene ") && line.contains(": held"))
            .map(|line| line.split(':').next().unwrap_or_default())
            .collect();
        assert_eq!(held, ["scene 0 set-up", "scene 1 pair"], "{out}");
        assert_eq!(held_scenes(&out), held, "{out}");
        assert!(!out.contains("DID NOT HOLD"), "{out}");
        assert!(out.lines().any(|line| line == "HELD"), "{out}");
        assert_eq!(
            std::fs::read_dir(root.path()).expect("root").count(),
            0,
            "the run's directory was removed"
        );
    }

    #[test]
    fn the_ask_crosses_the_relay_and_the_answer_and_the_steer_come_back() {
        let root = root();
        let mut child = launcher(root.path(), &["plain", "3"]);
        let open = windows(root.path(), &mut child);
        let (code, out) = finish(child, &open, Duration::from_secs(600));
        assert_eq!(code, 0, "{out}");
        let held: Vec<&str> = out
            .lines()
            .filter(|line| line.starts_with("scene ") && line.contains(": held"))
            .map(|line| line.split(':').next().unwrap_or_default())
            .collect();
        assert_eq!(
            held,
            [
                "scene 0 set-up",
                "scene 1 pair",
                "scene 2 ask",
                "scene 3 reply-and-steer"
            ],
            "{out}"
        );
        assert!(
            out.lines()
                .any(|line| line.ends_with("queued yes, admitted yes, answered yes")),
            "the ask has all three receipts: {out}"
        );
        assert_each_turn_once(&out, 3);
    }

    /// Scene 4 with `plain 4`, optionally with one decision answered `deny` (a negative
    /// control). The launcher's output and each window's last screen.
    fn notice(deny: Option<&str>) -> (i32, String) {
        let root = root();
        let mut mode = vec!["plain", "4"];
        if let Some(binding) = deny {
            mode.extend(["deny", binding]);
        }
        let mut child = launcher(root.path(), &mode);
        let open = windows(root.path(), &mut child);
        let (code, mut out) = finish(child, &open, Duration::from_secs(900));
        out.push_str(&format!("\n{}", shown(&open)));
        assert_eq!(
            std::fs::read_dir(root.path()).expect("root").count(),
            0,
            "the run's directory was removed\n{out}"
        );
        (code, out)
    }

    #[test]
    fn the_notice_arrives_while_a_real_local_worker_is_still_working_on_hq() {
        let (code, out) = notice(None);
        assert_eq!(code, 0, "{out}");
        assert!(
            out.lines()
                .any(|line| line.contains("scene 4 notice: held")),
            "{out}"
        );
        assert!(!out.contains("DID NOT HOLD"), "{out}");
        // The overlap is a fact of the product's own screen, read in one snapshot while the
        // worker's model request was still outstanding.
        assert!(
            out.lines()
                .any(|line| line.starts_with("overlap: one screen showed")
                    && line.contains("Needs you (1)")),
            "{out}"
        );
        // Every model request of hq's own listener matched the script, the worker's included.
        let counts: Vec<usize> = out
            .lines()
            .find(|line| line.starts_with("hq:"))
            .expect("hq's request counts")
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|part| part.parse().ok())
            .collect();
        assert!(
            counts.len() >= 2 && counts[0] == counts[1],
            "hq's turns asked for and matched differ: {out}"
        );
        // Scene 4 is a file added after the runner was written: its own turns and those of
        // scenes 0 to 3 it requires each ran once, nothing else.
        assert_eq!(
            held_scenes(&out),
            [
                "scene 0 set-up",
                "scene 1 pair",
                "scene 2 ask",
                "scene 3 reply-and-steer",
                "scene 4 notice"
            ],
            "{out}"
        );
        assert_each_turn_once(&out, 4);
    }

    /// The ids of `pid` and everything below it, and of every process whose environment names
    /// `root` (the run's own directories). The sandbox's file helper, which an agent's file
    /// tool may start inside a daemon, is below the launcher and so is in the set.
    fn run_processes(pid: u32, root: &Path) -> std::collections::BTreeSet<u32> {
        let mut parents = Vec::new();
        let mut marked = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir("/proc").expect("proc").flatten() {
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) {
                let after = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
                let mut fields = after.split_whitespace();
                let _state = fields.next();
                if let Some(ppid) = fields.next().and_then(|p| p.parse::<u32>().ok()) {
                    parents.push((id, ppid));
                }
            }
            if let Ok(environ) = std::fs::read(entry.path().join("environ")) {
                let needle = root.to_string_lossy();
                if environ
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
                {
                    marked.insert(id);
                }
            }
        }
        let mut found = std::collections::BTreeSet::from([pid]);
        loop {
            let before = found.len();
            for (id, ppid) in &parents {
                if found.contains(ppid) {
                    found.insert(*id);
                }
            }
            if found.len() == before {
                break;
            }
        }
        found.extend(marked);
        found
    }

    /// The pid of `side`'s daemon among `ids` (its home is `.../a/<side>/h`) and every process
    /// whose parent it is.
    fn daemon_children(ids: &std::collections::BTreeSet<u32>, side: &str) -> (u32, Vec<u32>) {
        let home = format!("/a/{side}/h");
        let field =
            |id: u32, file: &str| std::fs::read(format!("/proc/{id}/{file}")).unwrap_or_default();
        let daemon = ids
            .iter()
            .copied()
            .find(|id| {
                let cmdline = String::from_utf8_lossy(&field(*id, "cmdline")).replace('\0', " ");
                let environ = field(*id, "environ");
                cmdline.contains("daemon start --foreground")
                    && environ
                        .split(|byte| *byte == 0)
                        .any(|var| var.starts_with(b"HOME=") && var.ends_with(home.as_bytes()))
            })
            .unwrap_or_else(|| panic!("no {side} daemon among the run's processes: {ids:?}"));
        let below = ids
            .iter()
            .copied()
            .filter(|id| {
                String::from_utf8_lossy(&field(*id, "stat"))
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                    .and_then(|ppid| ppid.parse::<u32>().ok())
                    == Some(daemon)
            })
            .collect();
        (daemon, below)
    }

    fn alive(id: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{id}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                != Some("Z")
        })
    }

    #[test]
    fn a_run_interrupted_while_the_worker_request_is_held_leaves_no_process_and_no_directory() {
        let root = root();
        // The overlap is reached and never released: the run sits at the outstanding worker
        // request until it is signalled from outside.
        let mut child = launcher(root.path(), &["plain", "4", "stall", "worker_hold"]);
        let open = windows(root.path(), &mut child);
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let hq = open[0].screen.lock().expect("screen").clone();
            if hq.contains("Needs you (1)") && hq.contains("Agents 1/1") {
                break;
            }
            assert!(Instant::now() < deadline, "never held\n{}", shown(&open));
            assert!(
                child.try_wait().expect("wait").is_none(),
                "the launcher ended before the hold\n{}",
                shown(&open)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let before = run_processes(child.id(), root.path());
        // The worker is running (its request is the one held) and hq's daemon has no process
        // below it: the only process a worker's file tool starts is the sandbox's file helper,
        // which lives as long as its daemon, so a look now would see it. The worker holds no
        // tool. (The daemon test `a_worker_with_no_tools_is_offered_none_and_starts_no_process`
        // polls the daemon's children over the worker's whole interval, with a control; neither
        // is a trace of births.)
        // srv is not asked: its own agent's file use may start the sandbox's file helper.
        let (hq_daemon, below_hq) = daemon_children(&before, "hq");
        assert!(
            below_hq.is_empty(),
            "hq's daemon {hq_daemon} has processes below it while its worker runs: {below_hq:?}"
        );
        assert!(before.len() > 3, "the run's processes: {before:?}");
        Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("kill");
        let (code, out) = finish(child, &open, Duration::from_secs(120));
        assert_ne!(code, 0, "{out}");
        assert!(
            out.contains("interrupted") || out.contains("DID NOT HOLD"),
            "{out}"
        );
        let end = Instant::now() + Duration::from_secs(30);
        while before.iter().any(|id| alive(*id)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        let left: Vec<u32> = before.iter().copied().filter(|id| alive(*id)).collect();
        assert!(left.is_empty(), "processes of the run survived: {left:?}");
        let naming: Vec<u32> = run_processes(u32::MAX, root.path())
            .into_iter()
            .filter(|id| *id != u32::MAX && alive(*id))
            .collect();
        assert!(
            naming.is_empty(),
            "a process still names the run's directory: {naming:?}"
        );
        assert_eq!(std::fs::read_dir(root.path()).expect("root").count(), 0);
    }

    #[test]
    fn refusing_the_worker_launch_fails_the_wait_for_the_worker_and_nothing_else() {
        let (code, out) = notice(Some("worker_launch"));
        assert_eq!(code, 1, "{out}");
        assert!(
            out.lines()
                .any(|line| line.contains("scene 4 notice: DID NOT HOLD")
                    && line.contains("Step 8 of")),
            "step 8 is the wait for the worker's request: {out}"
        );
        // The cause is that no worker request was made: the parent's next request carried the
        // refusal where the script expected the worker's prompt, and nothing else was asked.
        assert!(
            out.contains(
                "does not contain \"Check whether the weekly digest figures look consistent\""
            ),
            "{out}"
        );
        assert!(!out.contains("overlap: one screen showed"), "{out}");
    }

    #[test]
    fn withholding_the_server_ask_fails_the_wait_for_the_ask_and_not_the_launch() {
        let (code, out) = notice(Some("srv_send"));
        assert_eq!(code, 1, "{out}");
        assert!(
            out.lines()
                .any(|line| line.contains("scene 4 notice: DID NOT HOLD")
                    && line.contains("Step 14 of")),
            "step 14 is the wait for srv's ask, after the worker was held: {out}"
        );
        // srv never handed an ask over: its next request carried the refusal where the script
        // expected `Handed over`.
        assert!(
            out.contains("srv turn") && out.contains("does not contain \"Handed over\""),
            "{out}"
        );
        assert!(!out.contains("overlap: one screen showed"), "{out}");
    }

    #[test]
    fn an_ask_made_while_the_relay_is_cut_never_reaches_srv_and_the_next_one_does() {
        let root = root();
        let mut child = launcher(root.path(), &["cut"]);
        let open = windows(root.path(), &mut child);
        let (code, out) = finish(child, &open, Duration::from_secs(900));
        assert_eq!(code, 0, "{out}");
        assert!(
            out.lines()
                .any(|line| line.contains("scene 90 cut-ask: held")),
            "{out}"
        );
        assert!(
            out.lines().any(|line| line.contains("scene 2 ask: held")),
            "{out}"
        );
        let asks: Vec<&str> = out
            .lines()
            .filter(|line| line.starts_with("ask "))
            .collect();
        assert!(
            asks.iter()
                .any(|line| line.ends_with("queued yes, admitted yes, answered yes")),
            "the ask after the restore has all three receipts: {out}"
        );
        for line in &asks {
            if !line.ends_with("answered yes") {
                assert!(
                    line.contains("admitted no"),
                    "the cut ask reached srv: {line}"
                );
            }
        }
    }
}
