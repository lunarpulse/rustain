# Language-server diagnostics (`lsp-diagnostics`, off by default)

After the agent changes a workspace file, the `Diagnostics` tool asks **your** language server what it
reports for exactly that revision. It is a build-time opt-in (`--features lsp-diagnostics`), Linux only,
outside the shipped set, and only offered when you have registered a server.

## Register a server

Only this per-user file can name a program — never a workspace file, never the model:

`~/.config/rustain/lsp-servers.toml` (or `$RUSTAIN_CONFIG_DIR/lsp-servers.toml`)

```toml
[[server]]
language_id = "rust"
extensions  = ["rs"]
command     = "/home/me/.cargo/bin/rust-analyzer"   # absolute path; no PATH search
args        = []                                    # fixed arguments
env         = { RA_LOG = "error" }                  # the only environment the server gets
read_paths  = ["/usr", "/etc/ld.so.cache"]          # everything else the server may read
```

The file and each program must be owned by you (or root, for programs), not group- or world-writable, and
outside the workspace, the data and configuration directories and every path the tools can write. A
collision (same language or extension twice) rejects the whole file. Nothing is discovered, installed or
run through a shell; an unregistered file type is "unavailable".

## What a call does

1. Takes one `file_path`. Any other parameter is refused.
2. Requires a finalized, definite change of that file by this agent in this conversation, and the file's
   current bytes to match that change. Otherwise: one error, no server started, nothing sent.
3. Starts the registered server once, confined: read-only access to the executable, `read_paths` and an
   empty private working directory; no writes, no network or sockets, signals confined to its own tree.
   A host that cannot prove this (no Landlock ABI 3+, no seccomp filter for the architecture) runs nothing.
4. Sends `initialize` (no root), `didOpen` with that one document, and a `textDocument/diagnostic`
   request; only the reply to that request counts. The server must advertise pull diagnostics: a server
   that cannot give a completed answer is reported as unsupported, never as clean.
5. One 10-second deadline covers everything, with no retry. At most 100 diagnostics and 16 KiB of text are
   returned; the omission is stated. Errors, timeouts and crashes are errors, never an empty result.
6. Re-checks the file's bytes and proof before returning; a change during the check yields a refusal.

The tool keeps the `Elevated` approval posture of any process-launching tool.
