# Releasing Rustain

This document describes the release process for `rustain`, including the frozen artifact contract, signing infrastructure, key management, and both automated (CI) and manual release procedures.

## Frozen Artifact Contract (Co-Owned with 13-3a)

Every release publishes the following assets, with names and formats that are **FROZEN** — Story 13-3a's `verify_release` computes them byte-for-byte:

- **Binary asset**: `rustain-{version}-{target-triple}[.exe]`  
  Example: `rustain-0.6.0-x86_64-unknown-linux-gnu`
- **Manifest**: `SHA256SUMS` — one line per asset in GNU coreutils format:  
  `<sha256-hex>  <asset-filename>`
- **Signature**: `SHA256SUMS.minisig` — detached minisign signature of the manifest (prehashed `ED` algorithm)
- **Installer** (releases after 0.4.1): `install.sh`, a copy of `dist/install.sh` listed in `SHA256SUMS`; by default it installs the release named by its `DEFAULT_VERSION=` line, which must equal the tag

The manifest is signed, not each binary individually. One signed manifest binds every asset's hash.

## Platform Support Matrix (NFR33)

| Tier | Platform | Target Triple | Status |
|------|----------|---------------|--------|
| P0 (required) | Linux x86_64 | `x86_64-unknown-linux-gnu` | Required — release fails if this target fails |
| P1 (best-effort) | macOS aarch64 | `aarch64-apple-darwin` | Allowed to fail without blocking release |
| P1 (best-effort) | macOS x86_64 | `x86_64-apple-darwin` | Allowed to fail without blocking release |
| P2 (future) | Windows x86_64 | `x86_64-pc-windows-msvc` | Future support — currently excluded from the release matrix and published assets |

P1/P2 targets may be added incrementally, but the frozen target-triple artifact-naming convention accommodates current targets and future assets, including Windows, without a contract change to 13-3a's target-triple selection.

**Note on Windows (P2):** The rustain codebase currently uses Unix-specific APIs (`tokio::signal::unix`, `std::os::unix::fs`, `tokio::net::UnixListener`/`UnixStream`, `libc` for PID files and daemon lifecycle) without `#[cfg(unix)]` gates in all paths. Windows builds will fail at compile time. Windows is future support and is currently excluded from both the release matrix and published assets. Full Windows support requires a dedicated Epic (not currently scheduled).

## macOS Distribution Status

The macOS assets (P1 above) are bare Mach-O executables. The project has no Apple Developer account and `release.yml` has no Developer ID signing or notarization step, so the macOS assets are neither Developer ID signed nor notarized; Apple's notary service requires a Developer ID signature ([Notarizing macOS software before distribution](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution), read 2026-11-14). Gatekeeper's default policy expects software from outside the App Store to be Developer ID signed and notarized ([Safely open apps on your Mac](https://support.apple.com/102445), read 2026-11-14), so a browser download is quarantined and can be refused at first launch, and on managed Macs MDM, EDR or binary-authorization policy can block or remove it. Measured on 2026-11-14 on the published v0.4.0 assets (load commands read with a stdlib parser): the `aarch64-apple-darwin` asset carries one CodeDirectory with flags `adhoc,linker-signed` (`0x20002`), no Team ID and no CMS signature, i.e. only the linker's ad-hoc signature; the `x86_64-apple-darwin` asset has no `LC_CODE_SIGNATURE` load command, i.e. no code signature at all. Other releases were not inspected. User steps and diagnostics: [Installing rustain on macOS](docs/install-macos.md).

Developer ID signing and notarization are a deferred decision: the owner deferred Apple Developer Program enrollment on 2026-11-14. The signing work is the future row `rel-3-macos-signing`; the `curl`-based installer is `install.sh` (README [Installing a release](README.md#installing-a-release)). Until then no document describes a macOS asset as Developer ID signed or notarized. Asset names, `SHA256SUMS` and the minisign signature cover the macOS assets exactly as they cover every other asset.

## Federation Features in Published Assets

A2A and P2P are off by default for `cargo install`. **Published release assets up to and including `v0.1.3` do not contain them; `v0.2.0` and later do** (Story 19.5). Telegram and cron are included in release assets from `v0.5.0`, Slack from `v0.6.0`; source builds require their features. Slack is never in Cargo `default`. The shipped release set is `self-update,relay-server,a2a,p2p,telegram,cron,slack`.

⛔ **After cutting a tag:** name the actual version at the four federation-feature doc sites — this file, `README.md`, `docs/a2a.md`, `docs/p2p.md`. They state the boundary they can prove (`v0.1.3` and earlier do not carry the features) because the next tag is not derivable from the tree; the tagger is the first person who knows it.

The release pipeline measures each published binary and reports it against the **40 MiB (41,943,040 bytes)** reference (NFR9, amended by the C-2b measurement). Since the owner decision of 2026-12-13 the 40 MiB figure is a target reported per release, no longer a gate: exceeding it prints a `::warning::` annotation and the build continues. The size report lives in CI, not runtime. The release profile uses LTO, stripping, one codegen unit and abort-on-panic to minimize size.

The published x86_64 Linux GNU binary packs relative ELF relocations (`DT_RELR`) to keep the binary small (NFR9 reference). This needs glibc 2.36 or later, below the published Linux artifact's existing glibc 2.39 requirement. The release and nightly shipped-build jobs opt in; macOS, musl and ordinary source builds keep their existing linker settings.

At base `1943331f`, locked Linux release measurements were: four features 38,012,720 B; adding Telegram 39,234,072 B (+1,221,352); adding cron 38,165,896 B (+153,176); both 39,386,672 B (+1,373,952). The six-feature size exceeded the 38 MiB fit threshold of 39,321,600 B, triggering the 40 MiB ceiling. The Linux size guard keeps a 1,966,080 B reserve below the ceiling, a 39,976,960 B warning limit 590,288 B above that measurement. A binary over the warning limit, or over the 40 MiB reference itself, passes with a `::warning::` annotation (owner decision 2026-12-13: size is reported, not gated). The report measures the landed build; macOS reports only the 40 MiB reference.

The workspace crate stays at `opt-level = 3`; cold dependencies use `z`. The reviewed hot list in `Cargo.toml` keeps level 3 for non-generic work per rendered frame, streamed chunk, TLS record/bulk byte, regex/glob match or signed message. Startup, CLI/config, connection setup and QUIC control are cold; generic monomorphizations in rustain keep its level.

Default and shipped-release-set builds use one TLS stack, **rustls + ring**, with no `libssl`/`libcrypto` runtime dependency. Unanchored reqwest 0.12 clients, including Telegram, use native OS roots; MCP retains its platform verifier. The Slack adapter's WebSocket rides the same rustls + ring stack with native OS roots. Anchored A2A remains operator-anchor-only. The single-stack check runs on both trees.

## Signing Scheme: minisign

We use [minisign](https://jedisct1.github.io/minisign/) (Ed25519, prehashed `ED` algorithm) for release signing. The runtime verification in 13-3a uses `minisign-verify` (pure-Rust, zero-dependencies, no network at verify time).

**Why minisign over cosign/Sigstore/GPG:**
- Pure-Rust verify-only client (`minisign-verify`) — tiny, no network at verify time
- Ed25519, trivial in GitHub Actions
- Keeps signing overhead small. The shipped release is reported against NFR9's 40 MiB reference (not a gate); NFR53's < 5 MB per-feature aspiration is currently exceeded by `p2p` and remains owned by `DF-18-7-COMPOSABILITY-REMAINDER`.
- Trade-off accepted: long-lived secret key managed via protected-environment custody + rotation ladder, rather than PKI complexity

### Trust Model

The **public key is pinned in the binary** at `self_update/trust.rs` (13-3a `TRUSTED_KEYS`). The runtime trusts only the embedded `const` — a fetched key is theater. Publishing the public key as a release asset for human convenience is fine, but the runtime does not use it.

### Key Inventory

| Role | Public key (base64) | Secret custody | In CI signing step? |
|------|---------------------|----------------|---------------------|
| `PROD_KEY_1` (active signer) | `RWSUI8k3UrzEelNHSLUobmr5IbvKMx73rDg7gWVBy8vhID/OGxpiJKYF` | GitHub secret `MINISIGN_SECRET_KEY` (protected `release` env) | **Yes** — signs every release |
| `PROD_KEY_BACKUP` (cold recovery, minted 2026-06-15) | `RWSZ9j4/sNRoSbgHcslCc6c4kv3n/ILVmb4WdfrWMfWFCqdW3X2IP2na` | Cold/offline storage **and** GitHub secret `MINISIGN_SECRET_KEY_BACKUP` (protected `release` env) | **No (deliberate)** — wired into `release.yml` only during an actual rotation/dual-sign window |

Both keys are passwordless C-minisign (0.12) keypairs (prehashed `ED`). Both are embedded in `TRUSTED_KEYS`, so field binaries trust **either** signer; the active signer is `PROD_KEY_1` until a rotation. Keeping `PROD_KEY_BACKUP` out of the workflow until needed means a leaked CI token alone cannot mint a binary signed by the recovery key. Pubkeys verified to parse via `PublicKey::from_base64`; the trust set is asserted ≥2 members by `trust.rs::tests::all_trusted_keys_parse_and_backup_present`.

## Key Generation (Human-Gated — Do This Once)

**Generate the keypair offline on a trusted machine using C minisign (NOT rsign2).** CI uses C minisign 0.12 (`apt-get install minisign`); rsign2-generated passwordless keys are read-incompatible with C minisign's passwordless marker and trigger `Password: get_password()` failures in CI.

```bash
# Install C minisign (Arch/Manjaro: pacman -S minisign; Debian/Ubuntu: apt install minisign; macOS: brew install minisign)
minisign -G -W -p ~/.minisign/minisign.pub -s ~/.minisign/minisign.key
```

`-W` = passwordless (see rationale below). This produces:
- `~/.minisign/minisign.key` — **SECRET KEY** (never commit, never echo)
- `~/.minisign/minisign.pub` — **PUBLIC KEY** (embed in 13-3a `trust.rs`)

**Verify the key is CI-compatible before storing it as a secret:**
```bash
echo test > /tmp/t.txt
minisign -S -H -W -m /tmp/t.txt -s ~/.minisign/minisign.key -x /tmp/t.sig -t test
minisign -V -m /tmp/t.txt -x /tmp/t.sig -p ~/.minisign/minisign.pub
# Both commands must succeed with NO password prompt
```

### Why passwordless (`-W`)?

Both minisign (C) and rsign2 read the key password from `/dev/tty` via `getpass()`. There is **no env var, no stdin pipe** that works in GitHub Actions — the TTY is absent. A password on the key would block CI signing. The key's protection instead comes from:

1. GitHub encrypted secret (encrypted at rest)
2. Protected `release` environment with required reviewers (human gate on every use)
3. Branch protection on `main` (no unauthorized workflow changes)

This is defense-in-depth equivalent to a password on a key that lives on a single-purpose CI runner.

## Secret Key Custody (Human-Gated — Do This Once)

Store the secret key as a GitHub Actions encrypted secret in a **protected `release` environment with required reviewers**:

1. Go to Settings → Environments → New environment → Name: `release`
2. Enable **Required reviewers** — add at least one maintainer
3. Add secrets:
   - `MINISIGN_SECRET_KEY` — the full content of the secret key file (both lines: comment + base64 key)
   - `MINISIGN_PUBLIC_KEY` — the full content of the public key file (used for fail-closed in-workflow verification with `-P`)
4. The release workflow (`release.yml`) runs only from this protected environment — a single leaked token cannot mint a release

> **Note:** The runner needs `minisign` installed. The workflow includes an `Install minisign` step (`apt-get install -y minisign`) since it is not pre-installed on `ubuntu-latest`.

## Key Rotation Ladder

When rotating the signing key:

1. **Generate new keypair** (offline, trusted machine)
2. **Add new pubkey to 13-3a's `TRUSTED_KEYS`** — ship a release with the updated binary
3. **Dual-sign during overlap window** — sign `SHA256SUMS` with BOTH old and new keys (two `.minisig` files, or concatenate signatures in one file per minisign multi-sig convention). In-field binaries with the old key still trust the release; binaries with the new key also trust it.
4. **Drop old key after deprecation window** — remove from `TRUSTED_KEYS`, stop signing with old key
5. **Update every doc that quotes the active key** — the Key Inventory, the Per-Release Checklist and the `minisign` command in `docs/install-macos.md` and `PROD_KEY_1=` in `dist/install.sh`

## No-Revocation Limitation

**minisign has NO online revocation mechanism.** If the secret key leaks:

- Already-installed binaries trust an attacker-signed payload until reinstalled out-of-band
- The mitigation is **prevention**, not revocation: protected environment + required reviewers means a leaked key alone cannot publish a release
- Incident response: rotate the CI secret, audit Actions release runs, publish a security advisory, burn the key forward via rotation ladder

## Automated Release Procedure (CI)

1. Ensure all changes are on `main`, tests pass and CI is green on the commit to be tagged
2. Update the `Cargo.toml` version (always required), regenerate `Cargo.lock` (`cargo update -w`; CI builds with `--locked`), update the README status line and roadmap, the `VERSION=` line in `docs/install-macos.md` and the `DEFAULT_VERSION=` line in `dist/install.sh`, land it on `main`, and run `scripts/release-check.sh` on the landed commit (Per-Release Checklist)
3. Push an annotated tag: `git tag -a v0.6.0 -m "rustain v0.6.0" && git push origin v0.6.0`
4. The `release.yml` workflow triggers automatically (tags matching `v*`):
   - Builds per-platform binaries (matrix: Linux P0 and macOS P1; Windows P2 is currently excluded); each leg runs `rustup target add` so the target exists for the toolchain pinned in `rust-toolchain.toml`
   - Smokes all seven required release features on the Linux binary (`.github/scripts/release-smoke.sh`), then checks the served AgentCard
   - Size report compares the binary with the 40 MiB / 41,943,040-byte reference and warns (without failing) when it is exceeded; on Linux, `.github/scripts/release-size-guard.sh` also warns when the binary enters the reserved headroom
   - Computes the asset-coverage disclosure (expected targets minus present) for the release body
   - Fails the release if the P0 Linux artifact is missing
   - Stages `dist/install.sh` as `install.sh`, failing if its `DEFAULT_VERSION=` is not the tag's version
   - Generates `SHA256SUMS` (binaries and `install.sh`)
   - Signs manifest in the protected `release` environment
   - Verifies signature fail-closed before publishing
   - Creates GitHub release with all assets, the coverage body and auto-generated notes

## Manual Release Procedure (CI-Down Fallback)

If CI is unavailable, a maintainer can cut a release by hand:

```bash
# 1. Ensure clean tree on main
git status

# 2. Set version
VERSION="0.6.0"
TARGET="x86_64-unknown-linux-gnu"

# 3. Build release binary
RUSTAIN_PACK_RELATIVE_RELOCS=1 \
cargo build --release --target "$TARGET" --features self-update,relay-server,a2a,p2p,telegram,cron,slack

# 4. Stage asset
ASSET="rustain-${VERSION}-${TARGET}"
cp "target/${TARGET}/release/rustain" "$ASSET"

# 5. Size report (Linux: reference plus reserve warnings; macOS: reference only; never fails)
if [ "$TARGET" = "x86_64-unknown-linux-gnu" ]; then
    .github/scripts/release-size-guard.sh "$ASSET"
else
    SIZE=$(stat -f%z "$ASSET")
    if [ "$SIZE" -gt "41943040" ]; then
        echo "::warning title=NFR9 size reference::${TARGET} binary exceeds the 40 MiB reference (${SIZE} > 41943040 bytes)"
    fi
fi

# 6. Generate manifest (dist/install.sh must say DEFAULT_VERSION=$VERSION)
cp dist/install.sh install.sh
sha256sum "$ASSET" install.sh > SHA256SUMS

# 7. Sign manifest (prehashed ED, passwordless)
minisign -S -H -W -m SHA256SUMS -s /path/to/minisign.key -x SHA256SUMS.minisig -t "rustain v${VERSION}"

# 8. Verify signature fail-closed (-P pubkey as pinned base64 string)
PUBKEY=$(grep -v '^untrusted' /path/to/minisign.pub)
minisign -V -m SHA256SUMS -x SHA256SUMS.minisig -P "$PUBKEY"

# 9. Create GitHub release and upload: rustain-*, install.sh, SHA256SUMS, SHA256SUMS.minisig
#    (Use GitHub web UI or gh CLI: gh release create "v${VERSION}" ...)
```

For macOS targets, repeat steps 3-8 on the appropriate host or cross-compile; step 5 reports only the 40 MiB NFR9 reference, not the Linux reserved-headroom ratchet. Minimal/no-default builds, relay-role measurements and the NFR53 amendment remain in `DF-18-7-COMPOSABILITY-REMAINDER`.

## One-Time Setup (done for v0.1.0)

- [x] Generate minisign keypair offline (trusted machine)
- [x] Store secret key in GitHub `release` environment (protected + required reviewers)
- [x] Add `MINISIGN_PUBLIC_KEY` secret to `release` environment
- [x] Hand the public key to 13-3a for embedding in `trust.rs`
- [ ] Verify branch protection on `main` (no force-push, required status checks)

## Per-Release Checklist

Run `scripts/release-check.sh vX.Y.Z` from a clean checkout of the release commit. It prints one PASS, FAIL or UNKNOWN line per check: the commit is `origin/main` HEAD; `Cargo.toml` and the `DEFAULT_VERSION=` line in `dist/install.sh` carry the tag's version; the tag is not on `origin` yet; at most five quarantined tests and none past its date; a hosted `CI` push run for that commit succeeded (its `gate/**` branch; a push to `main` starts no run); a `Nightly proofs` run for that commit (any trigger: a dispatch or an `rc/**` branch pushed at it; there is no daily schedule) succeeded, including its "Shipped release set" job, which holds the NFR9 ceiling, size reserve, TLS-stack and smoke checks. It exits 0 when every check passes, 1 on any FAIL and 2 when nothing failed but a run is still in progress or the anonymous GitHub API refused the request. `--sha SHA` checks another commit without the clean-tree check (a dry run). It reads no secret and changes nothing.

It then prints the owner-only steps below, which it cannot check:

- [ ] Confirm the `release` environment, its required reviewers and both secrets still exist, and `main` branch protection is unchanged
- [ ] Before tagging, run the plain native TUI pre-release smoke for the exact release-candidate source revision: `native_nightly and not a2a_binary and not p2p_binary` on its default-feature debug executable. Record the source SHA, executable SHA-256, selected test IDs and result; every selected case must run and pass. This is separate from the feature/federation scheduled workflow and from release-binary journey proofs.
- [ ] Push the annotated tag for the new version to trigger `release.yml`, then approve the `release` deployment
- [ ] After publication, verify the assets (binary per target, `install.sh`, `SHA256SUMS`, `SHA256SUMS.minisig`) and the signature against the pinned key from the Key Inventory (`PROD_KEY_1`): `minisign -V -m SHA256SUMS -x SHA256SUMS.minisig -P RWSUI8k3UrzEelNHSLUobmr5IbvKMx73rDg7gWVBy8vhID/OGxpiJKYF`
- [ ] Verify 13-3a can update from this release (end-to-end test)
