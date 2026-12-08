//! Story 23.11 (`mcp-oauth`, ADR-23-11-01, D-77): the host half of loopback-only
//! MCP OAuth — the protected store location, the child-exclusion proof derived
//! from the same sandbox resolver the sessions use, the explicit foreground
//! `rustain mcp-oauth` actions, and nothing else. Without the feature none of
//! this exists.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;

use crate::adapters::cli::commands::McpOauthAction;
use crate::adapters::mcp::oauth::{ExclusionProof, OauthHost, OauthStatus, Refusal};
use crate::domain::models::sandbox::SandboxStatus;
use crate::domain::models::{AppConfig, McpServerSpec, McpTransport, PermissionMode};
use crate::infrastructure::sandbox::{SandboxProbe, resolve_sandbox};

const LOGIN_DEADLINE: Duration = Duration::from_secs(180);

/// The private subtree: `<data dir>/mcp-oauth`. Never created by this call.
pub fn oauth_root() -> Result<PathBuf> {
    Ok(crate::infrastructure::paths::data_dir_path()?.join("mcp-oauth"))
}

/// The nearest-existing-ancestor canonical spelling of `path`.
fn canonical_prefix(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut ancestor = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(ancestor) {
            return missing.iter().rev().fold(real, |acc, name| acc.join(name));
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                ancestor = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// The child-exclusion proof: the sandbox the sessions use is enforced, the
/// subtree is in its deny set (it is listed with the credential files), no part
/// of it is readable through a writable root, and no writable root overlaps or
/// aliases it.
pub fn exclusion_for(
    app_config: &AppConfig,
    workspace: &Path,
    probe: &SandboxProbe,
    root: &Path,
) -> std::result::Result<ExclusionProof, Refusal> {
    let resolved = resolve_sandbox(app_config, workspace, PermissionMode::Normal, probe)
        .map_err(|_| Refusal::Exclusion)?;
    let root = canonical_prefix(root);
    let (enforced, denied) = match &resolved.session.status {
        SandboxStatus::Enforced {
            unprotected,
            credentials_unprotected,
            ..
        } => (
            true,
            !credentials_unprotected
                && !unprotected
                    .iter()
                    .any(|path| path.starts_with(&root) || root.starts_with(path)),
        ),
        _ => (false, false),
    };
    ExclusionProof::establish(
        &root,
        &resolved.session.scope.writable_roots,
        enforced,
        denied,
    )
}

/// Build and install the process-wide OAuth host for the active profile.
pub fn install(app_config: &AppConfig, profile_name: &str, workspace: &Path) {
    let Ok(root) = oauth_root() else {
        return;
    };
    let exclusion = exclusion_for(app_config, workspace, &SandboxProbe::detect(), &root);
    let config_object = crate::infrastructure::paths::config_dir()
        .ok()
        .map(|dir| dir.join("profiles").join(format!("{profile_name}.toml")))
        .filter(|path| path.is_absolute());
    let platform_env = [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "HOME",
    ]
    .iter()
    .filter_map(|name| {
        crate::infrastructure::utils::env_var_trimmed(name).map(|value| ((*name).to_owned(), value))
    })
    .chain(std::iter::once((
        "PATH".to_owned(),
        "/usr/bin:/bin".to_owned(),
    )))
    .collect();
    let host = OauthHost::new(
        root,
        config_object.map(|path| (profile_name.to_owned(), path)),
        exclusion,
        platform_env,
    );
    crate::adapters::mcp::oauth::install_host(host);
}

/// The parsed HTTP endpoint, in its canonical spelling (an approved destination
/// is canonical by construction, so this is the literal the approval names).
fn http_url(spec: &McpServerSpec) -> Option<String> {
    if spec.transport != McpTransport::Http {
        return None;
    }
    spec.url
        .as_ref()?
        .parse_url()
        .ok()
        .map(|url| url.as_str().to_owned())
}

fn find<'a>(servers: &'a [McpServerSpec], id: &str) -> Result<(&'a McpServerSpec, String)> {
    let spec = servers
        .iter()
        .find(|spec| spec.id == id)
        .with_context(|| format!("no MCP server named '{id}' in the active profile"))?;
    let url = http_url(spec).context("only Streamable HTTP servers can be authorized")?;
    Ok((spec, url))
}

fn status_word(status: OauthStatus) -> String {
    match status {
        OauthStatus::Authorized => "authorized".into(),
        OauthStatus::Stale => "authorized (access token stale; refreshed on use)".into(),
        OauthStatus::SignInRequired => "not authorized: run `rustain mcp-oauth login`".into(),
        OauthStatus::ReauthorizationRequired => {
            "authorization expired or refused: run `rustain mcp-oauth login` again".into()
        }
        OauthStatus::Unproved(refusal) => format!("unavailable: {refusal}"),
    }
}

/// Run one `rustain mcp-oauth` action. Every output line is a fixed local
/// status: no URL, challenge, body, state, code, verifier or token.
pub async fn run(
    action: &McpOauthAction,
    servers: &[McpServerSpec],
    profile_name: &str,
) -> Result<()> {
    let host: Arc<OauthHost> =
        crate::adapters::mcp::oauth::installed_host().context("MCP OAuth host is not installed")?;
    match action {
        McpOauthAction::Login { server } => {
            // Only an explicit interactive foreground action starts sign-in.
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                bail!("sign-in needs an interactive terminal; it never starts headless");
            }
            let (spec, url) = find(servers, server)?;
            let cancel = CancellationToken::new();
            let interrupt = cancel.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    interrupt.cancel();
                }
            });
            println!("Waiting for authorization in your browser (Ctrl-C cancels)...");
            host.login(spec, &url, cancel, LOGIN_DEADLINE)
                .await
                .map_err(|refusal| anyhow::anyhow!("{refusal}"))?;
            println!("Authorized '{server}'. Run `rustain mcp-oauth probe {server}` to verify.");
            Ok(())
        }
        McpOauthAction::Digest { server } => {
            find(servers, server)?;
            let path = crate::infrastructure::paths::config_dir()?
                .join("profiles")
                .join(format!("{profile_name}.toml"));
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            let digest = crate::adapters::mcp::oauth::entry_digest(&text, server)
                .map_err(|refusal| anyhow::anyhow!("{refusal}"))?;
            println!("{digest}");
            Ok(())
        }
        McpOauthAction::Status { server } => {
            let mut any = false;
            for spec in servers {
                if server.as_deref().is_some_and(|wanted| wanted != spec.id) {
                    continue;
                }
                let Some(url) = http_url(spec) else { continue };
                any = true;
                match host.status(spec, &url) {
                    Some(status) => println!("{}: {}", spec.id, status_word(status)),
                    None => println!("{}: not managed by OAuth", spec.id),
                }
            }
            if !any {
                bail!("no matching Streamable HTTP server in the active profile");
            }
            Ok(())
        }
        McpOauthAction::Probe {
            server,
            call,
            arguments,
        } => {
            let (spec, _) = find(servers, server)?;
            let adapter = crate::adapters::mcp::client::McpClientAdapter::new(spec.clone(), None);
            adapter
                .connect()
                .await
                .map_err(|error| anyhow::anyhow!("not connected: {error}"))?;
            println!("connected: {} tool(s) listed", adapter.tool_count());
            if let Some(tool) = call {
                let arguments: serde_json::Value =
                    serde_json::from_str(arguments.as_deref().unwrap_or("{}"))
                        .context("--arguments must be a JSON object")?;
                let result = adapter
                    .call_tool(tool, arguments, CancellationToken::new())
                    .await
                    .map_err(|error| anyhow::anyhow!("protected operation failed: {error}"))?;
                if result.is_error {
                    bail!("protected operation reported an error");
                }
                println!(
                    "protected operation completed: {} byte(s) returned",
                    result.content.len()
                );
            }
            let _ = adapter.disconnect().await;
            Ok(())
        }
    }
}
