// The library is the only home of the module tree: declaring it here as well compiled the
// whole crate a second time for every build, test and lint.
use rustain::infrastructure::startup;

fn main() {
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    if rustain::adapters::workspace_worker::is_worker_invocation() {
        if rustain::adapters::workspace_worker::run_worker().is_err() {
            std::process::exit(1);
        }
        return;
    }
    // The trusted golden-test driver (Story 23.2a): the exact private argv shape, before the
    // async runtime exists. It is reachable only as an operator-registered hook command.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    if rustain::adapters::hooks::driver::is_driver_invocation() {
        std::process::exit(rustain::adapters::hooks::driver::run_driver());
    }
    run_main();
}

#[tokio::main]
async fn run_main() {
    // Story 13.3b Task 7 — reset SIGPIPE to default Unix behavior.
    // Rust sets SIGPIPE to SIG_IGN, which causes every stdout write to a closed
    // pipe to return BrokenPipe instead of killing the process. This is the right
    // behavior for libraries but wrong for CLI tools: `rustain ask ... | head`
    // and `rustain completions bash | head` should exit silently, not error.
    // Resetting here fixes the class for all subcommands, not just completions. Commands that
    // serve or stay connected set it aside again (`startup::run`).
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    #[cfg(any(feature = "mcp", feature = "a2a", feature = "relay-server"))]
    rustain::adapters::tls_provider::install_ring_crypto_provider();

    if let Err(e) = startup::run().await {
        // Subcommand errors already printed their own output; use their exit code.
        // Only print the error for non-subcommand failures to avoid duplicate output.
        if let Some(se) = e.downcast_ref::<startup::SubcommandExit>() {
            std::process::exit(se.0);
        }
        eprintln!("{e}");
        std::process::exit(1);
    }
}
