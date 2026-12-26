//! A daemon holds sockets and child pipes. A peer, a relay or a tool server that goes away
//! must not end it: a write to a closed one comes back as an error.

use std::time::Duration;

use crate::common::daemon_proc::{Env, Stub, spawn_daemon_ready};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_pipe_signal_does_not_end_the_daemon() {
    let stub = Stub::start().await;
    let env = Env::new(&stub);
    let mut daemon = spawn_daemon_ready(&env, "coding", Duration::from_secs(60)).await;
    let pid = i32::try_from(daemon.proc.id()).expect("pid");
    // SAFETY: signalling a process this test started has no memory effects.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGPIPE) }, 0);
    assert!(
        daemon
            .proc
            .wait_exit_opt(Duration::from_secs(2))
            .await
            .is_none(),
        "the daemon ended on SIGPIPE\n{}",
        daemon.proc.diagnostics()
    );
}
