# Quality-check hooks (default off)

A hook is a fixed local quality check **you** register. Rustain runs it around a tool call
(`before_tool`, `after_tool`) or at the end of a turn (`on_stop`), and it can decide whether the turn counts as
complete. First use: a "the tests must pass" stop gate.

Nothing runs unless you register it. There is no bundled hook, no default, no discovery, and nothing a
workspace, a project layer, `RUSTAIN_CONFIG_DIR`, `--config-file`, an imported profile, an ACP client, the
model or a peer can add or change. A hook runs only for a **native `rustain ask`** turn today; the TUI, ACP
and the daemon never run one.

## Register a check

The one place that can register a hook is `hooks.toml` in the platform per-user rustain directory:

| Platform | Path |
|---|---|
| Linux | `$XDG_CONFIG_HOME/rustain/hooks.toml`, else `~/.config/rustain/hooks.toml` |

`RUSTAIN_CONFIG_DIR` does **not** move it. A missing file means "no hooks"; so does a host with no per-user
configuration location at all (nothing could have been registered; a warning is logged). A file that is present but cannot be
proved trustworthy is an error that stops `ask` before any provider request (never "no hooks", and no other
source is tried): unreadable, a symbolic link or a symbolic link in the path (even one that resolves),
a dangling link, not owned by you, writable by group or others (use mode `0600`), larger than 16 KiB, not
UTF-8, malformed, or in a directory chain another user could replace entries in.

```toml
[on_stop]                                    # also: [before_tool], [after_tool]; at most one check per phase
command = "/usr/local/bin/rustain"           # absolute path; no PATH search, no shell
args = ["__hook-driver", "price-jq", "/usr/bin/jq"]   # fixed, literal arguments; no interpolation
read_paths = ["/usr"]                        # read-only (and execute) grants: the loader and libraries
result_protocol = "driver-v1"                # optional, see "Which result counts"
```

Rules, all checked when the file is loaded and again immediately before each run:

- `command` and every `read_paths` entry must be absolute, owned by you or root, not writable by group or
  others, with every directory above them owned by you or root and not writable by others. They are
  validated as objects (device and inode); the executable's SHA-256 is pinned and re-verified before exec.
- None of them may be inside the workspace or overlap rustain's configuration (platform and effective
  directories, every loaded trusted file), data or credential locations. A read grant that covers your home
  directory is therefore refused.
- A script is accepted only with its interpreter covered by `read_paths` (otherwise: "unsupported executable
  form"); register the native interpreter (`/usr/bin/sh` with `args = ["-c", "..."]`) instead.
- Unknown keys (`env`, `cwd`, ...) are rejected: a check has a fixed environment (`PATH=/usr/bin:/bin`,
  `LC_ALL=C`, `TMPDIR=<workspace>`), the workspace as its working directory and a closed standard input.
  One invalid entry rejects the whole file.

## How a check is confined

The check and everything it starts run under the enforcing sandbox, or not at all:

- Landlock ABI 6 (Linux 6.12+): reads only the executable, `read_paths`, the workspace and a few device
  files; writes only inside the designated workspace; no TCP; signals and abstract sockets scoped to its own
  tree. A seccomp filter also closes every socket, SysV/POSIX IPC, `io_uring`, `ptrace`, namespace and
  metadata-changing call, and `setsid`/`setpgid`.
- The workspace is the object the session's sandbox holds (not a path looked up again); it becomes the working
  directory by descriptor.
- No inherited descriptors, no inherited environment, no credentials.
- If the sandbox is off (`[sandbox] adapter = "noop"`), unavailable, below ABI 6, or the workspace overlaps
  rustain's configuration or credential locations, the check is **refused and not run**; `ask` reports why and
  exits non-zero. There is no fallback to an unconfined run.
- The check is the leader of its own process group. Whatever happens (exit, timeout, interrupt, dropped turn),
  the whole group is killed, the leader reaped and the output drained before the result is reported; interrupting
  `ask` waits for this before it exits. Time limit: the earlier of 30 seconds and the turn's `--max-duration`.

## Which result counts

| Registration | Result |
|---|---|
| plain command | exit `0` = passed; any other exit = *unclassified failure* (never repaired); a signal or time-out = failure |
| `result_protocol = "driver-v1"` | the trusted driver writes exactly one byte, `P` (exit 0) or `F` (exit 1), on a private pipe: pass or *failed assertion*. Anything else is a failure, never a pass |

`driver-v1` is available only for this rustain executable running the reviewed `price-jq` invocation above. It
is not a switch for an arbitrary interpreter, wrapper or project script.

For `ask`, a check that does not pass means the turn is **not** reported as completed: `ask` prints
`The end-of-turn check did not pass (<reason>)` and exits non-zero. (Repair of a failed assertion:
see "Stop gate and one repair".)

## Worked example: the price transform

1. Install the driver: copy rustain to a private location you own, for example
   `install -m 0700 "$(command -v rustain)" /usr/local/bin/rustain` (as root, or into a `0700` directory of
   yours). A build output directory is group-writable and is rightly refused.
2. Project layout: a `price.jq` in the workspace root (the transform under test), e.g. `.price * .qty`.
3. Register (mode `0600`) the `on_stop` entry shown above in `~/.config/rustain/hooks.toml`. The runtime
   closure here is `/usr` (loader and libraries of `rustain` and `jq`); add `/lib` or `/lib64` if your system
   keeps them outside `/usr`.
4. Run `rustain ask "..."` in the project. The driver runs the trusted `jq` over the fixed input
   `{"price":3,"qty":2}` and compares the one number it prints with `6` *in its own code*. A working
   transform ends the turn normally. Change it to `.price + .qty` (result `5`) and the check fails its
   assertion. A `price.jq` that does not compile, prints anything but one number, or floods output is an
   infrastructure failure, not a failed test.

Missing requirements give an actionable refusal; no compiler, package registry or network is needed at
hook time. This setup is an example, not an executable allowlist.
