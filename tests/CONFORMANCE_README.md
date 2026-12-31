# Conformance Test Discipline

This directory holds **conformance tests** — tests that enforce architectural invariants and per-port/per-service contracts that must hold regardless of which adapter or implementation is in use.

## Two Kinds of Conformance Tests

### 1. Architecture conformance (structural)

**File:** `tests/conformance.rs` (existing, stable).

Scans source files to enforce:
- Domain layer imports no I/O crates (`crossterm`, `ratatui`, `tokio`, `reqwest`, `arc_swap`).
- Hexagonal directory structure is present.
- No raw `env::var()` calls outside the approved utility.
- Authentication login/accounts planning returns data-only outcomes; each production
  command/action dispatch interprets its outcome and spawns the authentication
  workers, including independent validation children. The sealed tree-sitter
  boundary checks the live sources and runs the same checker against positive
  and adversarial controls (indirection, aliases, payloads, and discarded outcomes).
  Non-spawning workers return results through the existing event bus.

These tests run as part of `cargo test` and enforce the Dependency Rule (Clean Architecture) at CI time.

**File:** `tests/conformance_dependency_direction.rs` (the dependency guard).

Reads the Rust tokens of every file under `src/` (comments, strings and raw strings are not code) and enforces:
- `DOMAIN`: `src/domain/**` refers to nothing outside `domain`: not `adapters`, not `infrastructure`, and not an item at the crate root (`crate::Something`).
- `FILES`: `src/domain/**` production code does not read, write, create, look up or resolve files. It rejects a path or import that begins with `std::fs`, `tokio::fs` or `std::os::<platform>::fs`, anything from `tempfile` except the type `tempfile::TempDir`, and the calls `.exists()`, `.try_exists()`, `.is_file()`, `.is_dir()`, `.is_symlink()`, `.canonicalize()`, `.symlink_metadata()`, `.read_dir()` and `.read_link()` (also as `Path::exists(..)`). `.metadata()` is left out because skill catalogues have a method of that name. Code is test-only when its `cfg` cannot hold without `test`, decided as for the cyclic-group report below, so `#[cfg(any(test, feature = "test-instrumentation"))]` is production. The rule has no exceptions and a pinned total of 0, and `DOMAIN` is pinned at 0 too. An import whose leaf is `std`, `tokio`, `std::os` or `std::os::<platform>` itself, or a glob of one of them, counts too, because the guard does not resolve aliases of those parents (`use std as s;`, `use std::os::unix; unix::fs::..`); `std::os::fd` is allowed. Only naming the type `tempfile::TempDir` is exempt: a path that goes on after it (`TempDir::new()`) is not.
- `STARTUP`: only `src/main.rs` and `infrastructure/startup` refer to `infrastructure::startup`.
- `CLI`: only `adapters/cli/**`, `src/main.rs` and `infrastructure/startup` refer to `adapters::cli`.
- `CLI-TUI`: `adapters/cli/**` does not import `adapters::tui` (`use` leaves only: inline CLI-to-TUI paths are not covered yet and belong to `epic-engine-and-protocol-stand-alone`).

A reference is an import, a leaf of a grouped import, an inline path, a `super::`/`self::` path, a `$crate::` path, or a path inside a macro call, including through `use ... as alias` and glob imports. A `mod` declaration is not a reference. In `src/domain/**`, `include!`, `include_str!` and `include_bytes!` of a literal path that resolves to a file under `src/` outside `src/domain` is a `DOMAIN` reference; paths outside `src/` (fixtures, `ci.yml`) are allowed. A path through the crate's own name (`rustain::..`, `::rustain::..`) is a path into the crate; any other path with a leading `::` is external and never resolved through a local name. `extern crate self` is refused with a panic naming file and line: nothing in `src/` uses it. A `use` inside macro arguments that is not an import (no `;`, a call or a comma after the path) is scanned as ordinary tokens. Limits of the direction rules: the guard counts the import of an item, not each later use of the imported name, and it does not follow item re-exports. That is bounded, because a `pub use` of a forbidden item is itself an import and is counted, so nothing forbidden can be reached through a re-export once the exception list is empty. Code under `#[cfg(test)]`, behind a feature or behind `target_os` counts: the scan ignores attributes. Attributes matter only for the cyclic-group report: code is left out of it when its `cfg` cannot hold without `test` (`test`, `all(.., test, ..)`, `any(test, test)`); `any(test, feature = "x")` and `not(test)` are production. Files in `tests/` are outside the rules. The decision behind the rules is `_bmad-output/planning-artifacts/architecture/adr/ADR-C1-1-01-rustain-becomes-a-workspace-of-crates.md`. Names bound by `use` are kept per module, and a name holds every module it is bound to (two functions of one file may bind it differently, so the guard follows all of them). A name is looked up at every step of a path (`self::layers::cli::x`), through `use ... as`, glob imports and raw identifiers (`r#cli`). A reference counts once per rule if any candidate breaks it. A file compiled at two different module paths makes the guard panic naming both.

The violations that exist today are held in `tests/conformance_dependency_direction/exceptions.rs` as `(rule, file, target module, count)` with a pinned total per rule. `ACCEPTED` in the same file is a frozen copy of today's list: every entry of `EXCEPTIONS` must be in it with a count not above the frozen one, so a reference cannot be traded for another under the same rule while the pinned total holds. Never edit `ACCEPTED`; delete it once `EXCEPTIONS` is empty. The list can only shrink:
- A reference the list does not hold fails the guard and names the file, the line and the rule.
- An entry with no matching code, a count of 0, or a count above the real one fails and names the entry.
- An entry that is not in `ACCEPTED`, or whose count is above the frozen one, fails.
- A rule whose entries do not add up to its pinned total fails.

To remove a violation, fix the reference, delete or lower its entry, and lower the pinned total by the same amount (leave `ACCEPTED` alone). Never add an entry or raise a pin to make the guard pass.

The same scan prints one line on stderr (visible without `--nocapture`): the number of files scanned and the size of the largest group of production files that depend on each other in a cycle. No limit is enforced on that size. Test files and `#[cfg(test)]` items are left out of it, and an edge goes to the file of the deepest module the path names; re-exports are not followed. A module's references to its own descendants do not count, because a module and its descendants always move to a crate together.

### 2. Behavioral / per-service conformance (runtime)

**Files:** `tests/conformance_<subject>.rs` (one per domain service or port trait).

Each file holds the minimum set of behavioral assertions that every implementation of a given service / port must pass. A file for a **pending** story MAY start as a `#[ignore = "pending story X-Y"]` skeleton with empty bodies (see the convention below) — but that shape is only legitimate while the story is open. **Once the implementing story is `done`, the file must carry real assertions or stop existing.** An empty `#[ignore]` skeleton for a closed story is a false-green: `cargo test -- --include-ignored` reports it as a pass while it asserts nothing. Story 19.4 deleted one such file on that rule (its story had been `done` for four months and the skeleton was never filled), recording the ADR-06-01 coverage gaps it left behind in the deleting commit message.

## Current Inventory

| File | Subject | Source of truth | Status |
|---|---|---|---|
| `conformance.rs` | Clean Architecture invariants | Hexagonal Dependency Rule | ✅ active |
| `conformance_dependency_direction.rs` | Layer, startup and CLI dependency direction (token scan, exception list that only shrinks) | ADR-C1-1-01 | ✅ active |
| `conformance_cancellation.rs` | CancellationToken tree + subprocess `kill_on_drop` | ADR-06-03 · Story 6-0a AC2, AC7 | ✅ active (8 tests, 0 ignored) |
| `conformance_toolcall_fsm.rs` | `ToolCall` 7-state FSM legal transitions | ADR-06-02 · Story 6-0b AC3 | ✅ active (16 tests, 0 ignored) |
| `conformance_plan_mode.rs` | Plan-mode workflow (slug determinism, gate, handoff) | ADR-06-10 · Story 6-0d AC1–AC9 | ✅ active (25 tests, 0 ignored) |

## Adding a New Conformance Test File

Convention:

```rust
//! Conformance tests for <subject>.
//!
//! Source of truth: <story or ADR>
//! Rationale: <why these invariants matter>
//!
//! Each test below corresponds to a story AC. Tests start `#[ignore]` with an
//! **empty body** until the implementing story is ready — so both
//! `cargo test` (skips them) and `cargo test -- --include-ignored` (runs them
//! as no-op passes) succeed on CI. When the story lands, the developer
//! removes `#[ignore]` and fills the body with real assertions.

/// Story X-Y AC1: <short rationale>.
/// When implemented: <what the test will assert>.
#[test]
#[ignore = "pending story X-Y AC1: <short description>"]
fn ac1_<short_name>() {}
```

Guidelines:

- **One test per AC** when the AC is scoped narrowly; combine closely-related ACs sparingly.
- Keep skeletons **body-empty** (not `todo!()`, not `unimplemented!()`) so that `cargo test -- --include-ignored` reports a no-op pass rather than a panic. The doc comment above the test documents the intended assertion.
- Keep skeletons **import-free of types that don't exist yet** — no imports of `rustain::domain::services::approval_runtime` etc. until the story starts.
- Use `#[ignore = "..."]` with a **reason string** that includes the story ID + AC number + short description. This string shows in CI output as the pointer to the implementing work.
- When a story lands and the test is implemented, **remove `#[ignore]` and add real assertions**. Remove or rewrite the "When implemented:" doc comment.
- ⛔ **Never leave an empty skeleton behind a `done` story.** The skeleton convention buys a named placeholder while a story is *open*; the moment that story flips to `done`, the file either carries real assertions or is deleted with its coverage gaps recorded in the deleting commit. A `conformance_*` file that asserts nothing gets counted as coverage by anyone grepping `tests/` — and `--include-ignored` reports it green. Precedent: Story 19.4 (19 empty `#[ignore]` bodies naming a story that had been `done` for four months).

## Running Conformance Tests

```bash
# Architecture conformance (tests/conformance.rs is a module of the `core` area binary):
PATH=/tmp/rustain-metrics-venv/bin:$PATH cargo test --test core conformance::

# A specific behavioral file, including any skeletons it still carries
# (roots are modules of their area binary — see TESTING.md "Integration-test layout"):
cargo test --test a2a conformance_subject:: -- --include-ignored   # runs ignored ones too
cargo test --test a2a conformance_subject::                        # skips ignored (CI-safe)

# Every conformance test in every area binary:
cargo test --tests conformance
```

## Relationship to Story ACs

Every AC that requires a runtime behavioral check should map to a conformance test. When authoring a new story:

1. List the ACs.
2. For each AC requiring behavioral verification, add a skeleton test to the relevant `conformance_*.rs` file (or create a new file).
3. Mark `#[ignore = "pending story X-Y ACN"]`.
4. During implementation, flip `#[ignore]` off as each AC lands.
5. All non-ignored conformance tests must pass before the story moves to `review`.

## Source of Truth

- ADRs: `_bmad-output/planning-artifacts/architecture/adr/`
- Research: `_bmad-output/planning-artifacts/research/technical-plan-mode-task-orchestration-research-2026-04-24.md`
- Sprint change proposal: `_bmad-output/planning-artifacts/sprint-change-proposal-2026-04-24.md`
- Story files: `_bmad-output/implementation-artifacts/`
