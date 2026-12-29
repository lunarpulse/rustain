# Security Notes for `rustain ask`

## User-provided file context trust boundary

Files attached via the CLI `--file` flag or piped on `stdin` are treated as
**user-provided** context (`FileContextProvenance::UserProvided`). They are read
using the OS filesystem permissions of the rustain process and injected into the
user message sent to the model.

Because the user explicitly named these paths, they intentionally bypass the
workspace-boundary check that gates model-suggested file paths (e.g. `Read`
tool arguments). The blocklist and path-traversal checks still apply.

This distinction is enforced in the `SecurityPort::check_workspace_access_with_provenance`
default and in `SecurityAdapter::validate_path`. Call sites that build
`ResolvedFileContext` from user input must tag the provenance as
`FileContextProvenance::UserProvided`; paths produced by model tool calls must
remain `FileContextProvenance::ModelSuggested` so the workspace boundary
continues to gate them.

## Standing permission grants

`[permissions] always_tools` / `always_servers` in the user `config.toml`, the `allow` rules of
`.rustain/permissions.toml` (terminal only), and an `a` on a permission card are the
operator's own answers. They answer the turns the operator started and nothing else. Cron and
channel turns, other parties' turns (peers, local sessions, rooms), turns holding text those
parties wrote, and (in the daemon) turns whose history holds a channel sender's text are
never answered by one; an `a` on such a card counts as allow-once. The daemon does not read
the workspace rules file, because a tool can write it. See
[daemon.md](daemon.md#standing-grants).
