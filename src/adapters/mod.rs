pub mod a2a;
pub mod acp;
#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub mod acp_client;
pub mod agent_activation;
pub mod agent_registry;
pub mod apply_patch;
pub mod approval_persistence_toml;
pub mod artifact;
pub mod auth;
pub mod auth_store;
pub mod authority;
pub mod budget;
pub mod builtin;
pub mod builtin_commands;
#[cfg(feature = "telegram")]
pub mod channel;
pub mod child_env;
pub mod cli;
pub mod clipboard_adapter;
pub mod command_registry;
pub mod conversation;
pub mod conversation_attempt_store;
pub mod daemon;
pub mod daily_log_memory;
#[cfg(feature = "openai")]
pub mod effort_store;
pub mod file_scanner;
pub mod filesystem;
#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub mod hooks;
pub mod importers;
pub mod install_id;
#[cfg(feature = "p2p")]
pub mod iroh;
pub mod isolation;
pub mod ledger;
pub mod local_sessions;
pub mod long_term_memory;
#[cfg(all(target_os = "linux", feature = "lsp-diagnostics"))]
pub mod lsp_diagnostics;
pub mod memory_context;
pub mod merge_back;
pub mod model_catalog_cache;
pub mod model_filter;
#[cfg(feature = "models-dev")]
pub mod models_dev;
pub mod noop;
pub mod peer_authority;
// Story 26.2 — the pairing rendezvous: wire types, TLS scopes, the registrar and
// publisher services, the endpoint client. Linux-only (peer credentials, the
// suspend-inclusive clock) and only in a build that can both serve a relay and
// speak the peer transport, so default, relay-only and p2p-only builds contain no
// registrar.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub mod pair_client;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub mod pair_rendezvous;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub mod pair_session;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub mod pair_tls;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub mod pair_wire;
pub mod palette_registry;
pub mod path_confinement;
pub mod pem_tls;
pub mod persona_adapter;
pub mod persona_file;
pub mod plan_manager;
pub mod policy;
pub mod profile_resolver;
pub mod project_context_loader;
pub mod project_scoped_memory;
pub mod provider;
pub mod rap;
pub mod reasoning_catalog;
pub mod relay_config;
#[cfg(any(test, feature = "test-instrumentation"))]
pub mod tool_trace;
#[cfg(target_os = "linux")]
pub(crate) mod trusted_fs;
// Story 26.1 — who `relay serve --admission-workspace` carries. Same gate as
// `relay_server`: it names `iroh_relay::server` types.
#[cfg(feature = "relay-server")]
pub mod relay_admission;
// Story 18.4c-b — the embedded `iroh-relay` server behind `rustain relay serve`
// (FR159). Feature-gated: the server tree is ~15 crates and stays out of a
// default build. The CLI surface and the unit renderer are NOT gated (they must
// be able to say why a build cannot serve), only this composition is.
#[cfg(feature = "relay-server")]
pub mod relay_server;
// Story 26.7 — the decision port of a try-it run: reachable only from the launcher that
// started the process.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub mod run_port;
pub mod sandbox;
#[cfg(feature = "cron")]
pub mod scheduler;
pub mod security_adapter;
#[cfg(feature = "self-update")]
pub mod self_update;
#[cfg(unix)]
pub mod share;
#[cfg(unix)]
pub mod shared_room;
pub mod skill_activation;
pub mod skill_exposure;
pub mod skill_provider;
pub mod skill_registry;
pub mod stop_signal;
pub mod subagent;
pub mod template;
pub mod tls_provider;
pub mod tool_exposure;
pub mod toolset_adapter;
pub mod try_pack;
pub mod tui;
#[cfg(feature = "web-fetch")]
mod web_fetch;
pub mod workspace_registry;
#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub mod workspace_worker;

// Story 11.3a — local semantic-search memory adapter. Feature-gated so the
// default build pulls neither fastembed/ort nor bincode (NFR9 preserved).
#[cfg(feature = "vector-search")]
pub mod vector_search;

// Story 17.3a — WASM execution-sandbox backend (WasmIsolationBackend over the
// wasmtime component model). Feature-gated: the default build pulls no wasmtime
// runtime (NFR9). The `ExecutionSandbox` port + domain value types compile
// unconditionally; only this adapter needs the feature.
#[cfg(feature = "wasm-sandbox")]
pub mod wasm;

#[cfg(feature = "mcp")]
pub mod mcp;

#[cfg(feature = "mcp")]
pub mod composite_toolset_adapter;

pub mod composite_context_adapter;
pub mod peer_context;

#[cfg(feature = "anthropic")]
pub mod anthropic;

#[cfg(feature = "openai")]
pub mod openai;

#[cfg(feature = "openai")]
pub mod openai_codex;

#[cfg(feature = "openai")]
pub mod openrouter;

#[cfg(feature = "openai")]
pub mod responses;

#[cfg(feature = "openai")]
pub mod xai;

#[cfg(feature = "openai")]
pub mod gemini_cli;

#[cfg(feature = "openai")]
pub mod github_copilot;

#[cfg(feature = "ollama")]
pub mod ollama;
