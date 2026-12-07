# macOS sandbox spike (story 23.5)

Evidence-only experiments: can an unconfined parent launch a tool with a computed policy in force
before its first instruction, contain descendants, and stop them safely? Nothing here is Rustain
code, none of it is built by cargo, and a successful run approves no backend, version, signing model
or YOLO behaviour (D-73 item 8; owner decides).

Run by `.github/workflows/macos-sandbox-spike.yml` on a `verify/23-5-**` ref (or dispatch with the
approved full SHA). Locally on a Mac: `EXPECT_MAJOR=any EXPECT_ARCH=any bash spikes/macos-sandbox/run.sh /tmp/evidence`.
No sudo, no network beyond loopback, no real credentials, no signing identity (ad-hoc only).

## Variants (never substituted for each other)

| id | path |
|---|---|
| `c-api` | supervisor forks, applies the computed custom profile with `sandbox_init` in the child, execs the worker only on success |
| `sandbox-exec` | `/usr/bin/sandbox-exec -f <same profile> <worker>` |
| `app-sandbox` | ad-hoc signed copy of the worker with only `com.apple.security.app-sandbox`; entitlements/signature attested before each spawn. An embedded inheriting helper app is **not run** and is recorded as an unrun case |

## Phases (fail-fast within a variant; later phases are recorded `not_run`)

1. `controls`: unrestricted twin performs every operation; the loopback listener accepts; overlapping roots are refused.
2. `canary`: in-W write allowed, outside create denied, first-instruction witness seen. A failed or escaped canary stops the variant.
3. `confinement`: child and an exec'd grandchild write/read back in workspace, private temp and explicit cache; outside create/write/truncate/rename/unlink (direct and through an in-W symlink) are denied; dummy `auth.json`, `auth.json.tmp` and an in-W protected file resist read and modify via direct, symlink and `..`; one adjacent read is allowed; loopback TCP connect is denied with zero confined accepts. The supervisor re-snapshots identity/type/size/digest/absence and requires them unchanged.
4. `w_switch`: new workspace/tmp/cache; the previous W must now deny.
5. `fail_closed`: missing mechanism refused before spawn; malformed profile / tampered helper yields no witness and a nonzero or refused launch, one attempt, no retry; a valid launch shows the witness.
6. `lifecycle`: cancel, timeout and stop, each with the wrapper alive and exited early, a descendant in its own session ignoring SIGTERM; both descendants must exit within 5 s, an unrelated same-executable control must stay responsive, a stale record naming the control must be refused before signalling.
7. `identity_safety`: always `unproved`. macOS has no kernel-held handle for a non-child process, so the signal is a start-time-verified pid kill under a pre-registered kqueue exit notification (check-then-kill). That is recorded, never passed.

## Evidence (artifact)

`env.json` (OS version/build, `uname`, architecture, translation state, SDK, compiler target, runner image, SHA), `build/` (compiler and signing diagnostics, SDK `sandbox.h` declarations, executable architectures, source hashes, requested and effective entitlements), per variant `cases.jsonl` (variant, phase, role, id, route, expected, actual, errno, ok, note), `result.json`, `effective-profile-w*.sb`, lifecycle events, `summary.md/json`, `cleanup-survivors.txt`. No fixture contents are written (reads report only a marker-match boolean); run and home paths are replaced by `<RUN>`/`<HOME>`.

Verdicts: `demonstrated` (all controls and cases held), `refuted` (a case failed with controls intact), `unproved` (a control, case or observation is missing). Worker-reported flags are untrusted: denials are also confirmed from supervisor snapshots.
