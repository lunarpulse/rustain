# Language-server diagnostics (`lsp-diagnostics`, off by default)

After the agent changes a workspace file, the `Diagnostics` tool asks **your** language server what it
reports for exactly that revision. It is a build-time opt-in (`--features lsp-diagnostics`), Linux only,
outside the shipped set, and only offered by the foreground TUI when you have registered a server (ACP and
the daemon never offer it).

## Register a server

Only this per-user file can name a program — never a workspace file, never the model:

`~/.config/rustain/lsp-servers.toml` (or `$RUSTAIN_CONFIG_DIR/lsp-servers.toml`)

```toml
[[server]]
language_id = "rust"
extensions  = ["rs"]
command     = "/home/me/.cargo/bin/rust-analyzer"   # absolute path; no PATH search
args        = []                                    # fixed arguments (no secrets: they are on the command line)
read_paths  = ["/usr", "/etc/ld.so.cache"]          # everything else the server may read
initialization = "rust-project"                     # rust-analyzer only: see below
sysroot     = "/home/me/.rustup/toolchains/stable-x86_64-unknown-linux-gnu"   # a directory; read-only grant
```

### rust-analyzer needs `initialization = "rust-project"`

Asked about a document that belongs to no loaded project, rust-analyzer answers "no diagnostics" for
anything, even a syntax error — a false clean. With `initialization = "rust-project"` (a fixed, typed
setup, never free-form JSON from the registry; Rust file types only) the client instead:

- writes the document into the server's private directory (owner-only, removed afterwards) and links it
  as the root module of one crate (edition 2021, `sysroot` from the registration, build scripts, proc
  macros and check-on-save off);
- requires the server to prove it loaded the project (`experimental/serverStatus` with
  `quiescent: true` and `health: "ok"`) *before* it opens the document or asks for diagnostics. If that
  proof does not arrive in time the call fails with "could not establish that the language server loaded
  the project"; it is never reported as clean.

The private directory is created under `XDG_RUNTIME_DIR`, else under `lsp-runtime` in the application data
directory; only as a last resort the temp directory is used, and the sandbox refuses that grant when tool
commands can write it (the host then reports confinement unavailable). A server registered without `initialization` is asked the bare protocol
question and its empty answer is trusted only as far as that server's pull diagnostics can be.

There is no `env` key: the server starts with an empty environment, so no credential can be forwarded.
The file and each program or read path must be owned by you (or root), not group- or world-writable, with
every directory above it owned by you or root and not writable by others (a root-owned sticky directory
such as `/tmp` counts), and outside the workspace, the data and configuration directories and every path
the tools can write or the session's `deny_read` names. The objects are validated through descriptors and
the sandbox grants exactly those objects (device and inode). A collision (same language or extension
twice) rejects the whole file. Nothing is discovered, installed or
run through a shell; an unregistered file type is "unavailable".

## What a call does

1. Takes one `file_path`. Any other parameter is refused.
2. Requires a finalized, definite change of that file by this agent in this conversation, and the file's
   current bytes to match that change. Otherwise: one error, no server started, nothing sent.
3. Starts the registered server once, confined: only stdin and stdout are inherited, read-only access to
   the executable and `read_paths`, an empty private working directory; no writes or metadata changes, no
   sockets, `socketpair`, System V/POSIX IPC, `io_uring` or `ptrace`, no new session or process group, and
   signals confined to its own tree. This needs Landlock ABI 6 and a seccomp filter (x86_64/aarch64); a host
   that cannot prove it runs nothing.
4. Sends `initialize` (no root), `didOpen` with that one document, and a `textDocument/diagnostic`
   request; only the reply to that request counts. The server must advertise pull diagnostics: a server
   that cannot give a completed answer is reported as unsupported, never as clean.
5. One 10-second deadline covers everything, with no retry. At most 100 diagnostics and 16 KiB of text are
   returned; the omission is stated. Errors, timeouts and crashes are errors, never an empty result.
6. Re-checks the file's bytes, proof and file-object identity before returning; a change during the check
   discards the result with a message saying the server had already been sent the earlier version.
7. The result is structured, not a relay: `source` and `code` are shown only when they are short identifiers
   (`[A-Za-z0-9_.-]`, at most 32 characters); a message is capped at 1000 characters and replaced by a
   generic label when it matches a credential pattern, a URL with credentials, a `password=`/`token:`
   assignment or a random-looking literal; the path shown is the workspace-relative one.

## Evidence and CI

The native confinement tests need a Linux kernel with Landlock ABI 6 (Linux 6.12 or newer). No CI runner
used by this repository provides one, so on hosted runners those tests skip loudly; the evidence comes from a
developer host or a designated lane. That lane is an owner decision and is not assumed here.

The tool keeps the `Elevated` approval posture of any process-launching tool.
