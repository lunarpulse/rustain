// Pre-existing clippy suppressions — these predate Story 3-0.
// Sync with lib.rs — both files must carry identical suppressions.
#![allow(dead_code)] // TODO(epic-4): public API surface used by integration tests; audit per-module
#![allow(unused_imports)] // TODO(epic-4): re-exports consumed by integration tests; prune unused
#![allow(clippy::too_many_arguments)] // TODO(epic-4): large render fns — refactor into smaller units
#![allow(clippy::implicit_saturating_sub)] // TODO(epic-4): audit saturating_sub usage
#![allow(clippy::redundant_closure)] // TODO(epic-4): clean up trivial closures
#![allow(clippy::needless_return)] // TODO(epic-4): remove explicit returns
#![allow(clippy::derivable_impls)] // TODO(epic-4): derive Default where possible
#![allow(clippy::collapsible_if)] // TODO(epic-4): flatten nested ifs
#![allow(clippy::collapsible_else_if)] // TODO(epic-4): flatten nested else-ifs
#![allow(clippy::doc_lazy_continuation)] // TODO(epic-4): fix doc comment formatting
#![allow(clippy::wrong_self_convention)] // TODO(epic-4): audit is_*/has_* methods
#![allow(clippy::doc_overindented_list_items)] // AI-12.1: pure doc-list formatting, same class as doc_lazy_continuation
#![allow(clippy::field_reassign_with_default)] // AI-12.1: readable `let mut x = T::default(); x.f = …` in test setup
#![allow(clippy::large_enum_variant)] // AI-12.1: daemon protocol/handler enums — boxing changes wire/layout, deferred design call
#![allow(clippy::items_after_test_module)] // AI-12.1: harmless item ordering after `#[cfg(test)] mod tests`
#![allow(clippy::manual_async_fn)] // AI-12.1: explicit `impl Future` kept where lifetime/Send bounds are clearer
#![allow(clippy::let_and_return)] // AI-12.1: named-then-return kept for readability in a few sites
#![allow(clippy::let_unit_value)] // AI-12.1: `let _x = …;` binding unit results, intentional
#![allow(clippy::collapsible_match)] // AI-12.1: same family as collapsible_if/else_if (already allowed)
#![allow(clippy::empty_line_after_doc_comments)] // AI-12.1: doc formatting, same class as doc_lazy_continuation
#![allow(clippy::type_complexity)] // AI-12.1: complex callback/closure tuple types (cron scheduler) — same class as too_many_arguments

mod adapters;
mod domain;
mod infrastructure;

fn main() {
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    if adapters::workspace_worker::is_worker_invocation() {
        if adapters::workspace_worker::run_worker().is_err() {
            std::process::exit(1);
        }
        return;
    }
    // The trusted golden-test driver (Story 23.2a): the exact private argv shape, before the
    // async runtime exists. It is reachable only as an operator-registered hook command.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    if adapters::hooks::driver::is_driver_invocation() {
        std::process::exit(adapters::hooks::driver::run_driver());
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
    adapters::tls_provider::install_ring_crypto_provider();

    if let Err(e) = infrastructure::startup::run().await {
        // Subcommand errors already printed their own output; use their exit code.
        // Only print the error for non-subcommand failures to avoid duplicate output.
        if let Some(se) = e.downcast_ref::<infrastructure::startup::SubcommandExit>() {
            std::process::exit(se.0);
        }
        eprintln!("{e}");
        std::process::exit(1);
    }
}
