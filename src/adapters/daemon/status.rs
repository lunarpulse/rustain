//! `daemon status` snapshot + RSS measurement (Story 12.1a Task 8, AC-12-1a-2/4).
//!
//! "Active conversations: 0" is the honest 12.1a state — there is no message
//! source until Story 12.2 (attach) / 12.3 (telegram) / 12.4 (cron). `status`
//! reports it truthfully rather than faking activity.

use super::pidfile::DaemonPidFile;
use crate::domain::models::{AppConfig, ChannelKind, DaemonCrashRecord};

/// A structured daemon status snapshot. Rendered either as a human block or as
/// JSON (`--json`, mirrors `profile list --json` for scriptability).
#[derive(Debug, serde::Serialize)]
pub struct StatusSnapshot {
    pub running: bool,
    pub pid: u32,
    pub uptime_secs: u64,
    pub profile: String,
    /// Connected channels. Empty in 12.1a (only `terminal` → `NoOpChannel`).
    pub channels: Vec<String>,
    /// Persisted conversation count, or `None` if the store cannot be inspected.
    pub active_conversations: Option<u64>,
    /// Present when the persisted conversation count cannot be determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_store_error: Option<String>,
    /// Resident set size in KiB, or `None` where the platform can't report it.
    pub rss_kb: Option<u64>,
    /// Last-activity Unix seconds. In 12.1a (no messages) this equals start time.
    pub last_activity_unix: u64,
    pub socket_path: String,
    pub workspace: String,
    /// Last recorded unclean exit for this workspace's daemon (Story 12.1b
    /// AC-12-1b-6), or `None`/`null` when there is no crash record. Read from
    /// `paths::daemon_crash_path`.
    pub last_crash: Option<DaemonCrashRecord>,
    /// Configured cron jobs and their next local run time.
    pub cron_jobs: Vec<(String, String)>,
}

impl StatusSnapshot {
    /// Gather a snapshot for a confirmed-running daemon.
    pub fn gather(pf: &DaemonPidFile, config: &AppConfig) -> Self {
        let now = now_unix();
        let uptime_secs = now.saturating_sub(pf.started_at_unix);
        let (active_conversations, session_store_error) =
            match count_persisted_conversations(&pf.workspace) {
                Ok(count) => (Some(count), None),
                Err(error) => (None, Some(format!("{error:#}"))),
            };
        StatusSnapshot {
            running: true,
            pid: pf.pid,
            uptime_secs,
            profile: pf.profile.clone(),
            // Story 12.2b — the daemon now serves the interactive terminal/attach
            // channel (Telegram/cron join in 12.3/12.4). Conversation count is read
            // honestly from the session store (the per-process conversation persists
            // after each turn). `status` runs out-of-process, so this reflects the
            // on-disk session count rather than a live socket query.
            channels: vec![ChannelKind::Terminal.as_prefix().to_string()],
            active_conversations,
            session_store_error,
            rss_kb: read_rss_kb(pf.pid),
            last_activity_unix: pf.started_at_unix,
            socket_path: pf.socket_path.display().to_string(),
            workspace: pf.workspace.display().to_string(),
            last_crash: super::crash::read_record(&pf.workspace),
            cron_jobs: gather_cron_jobs(config),
        }
    }

    /// Render as a human-readable block (AC-12-1a-2 required fields).
    pub fn to_human(&self) -> String {
        let rss = match self.rss_kb {
            Some(kb) => format!("{:.1} MB", kb as f64 / 1024.0),
            None => "n/a".to_string(),
        };
        let channels = if self.channels.is_empty() {
            "none".to_string()
        } else {
            self.channels.join(", ")
        };
        let last_crash = match &self.last_crash {
            Some(c) => format!(
                "{} (prev PID {}, after {}, restart #{})",
                c.reason,
                c.pid,
                fmt_uptime(c.uptime_secs),
                c.restart_count
            ),
            None => "none".to_string(),
        };
        let cron_jobs = if self.cron_jobs.is_empty() {
            String::new()
        } else {
            format!(
                "\nScheduled cron jobs:  {}",
                self.cron_jobs
                    .iter()
                    .map(|(name, next)| format!("{name} -> {next}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let conversations = match self.active_conversations {
            Some(count) => count.to_string(),
            None => format!(
                "unavailable ({})",
                self.session_store_error
                    .as_deref()
                    .unwrap_or("session store error")
            ),
        };
        format!(
            "Daemon running\n\
             PID:                  {}\n\
             Uptime:               {}\n\
             Active profile:       {}\n\
             Connected channels:   {}\n\
             Active conversations: {}\n\
             Resident memory:      {}\n\
             Last activity:        {} ago\n\
             Last crash:           {}\n\
             Socket:               {}{}",
            self.pid,
            fmt_uptime(self.uptime_secs),
            self.profile,
            channels,
            conversations,
            rss,
            // 12.1a: no message source, so last activity == start → "uptime" ago.
            fmt_uptime(self.uptime_secs),
            last_crash,
            self.socket_path,
            cron_jobs,
        )
    }

    /// Render as pretty JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

fn gather_cron_jobs(_config: &AppConfig) -> Vec<(String, String)> {
    #[cfg(feature = "cron")]
    {
        use croner::Cron;
        use std::str::FromStr;

        let path = match crate::infrastructure::paths::config_dir() {
            Ok(dir) => dir.join("cron.toml"),
            Err(_) => return Vec::new(),
        };
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let Ok(config) = toml::from_str::<crate::domain::models::CronConfig>(&content) else {
            return Vec::new();
        };
        let now = chrono::Local::now();
        config
            .jobs
            .into_iter()
            .filter_map(|job| {
                let cron = Cron::from_str(&job.schedule).ok()?;
                let next = cron.find_next_occurrence(&now, false).ok()?;
                Some((job.name, next.format("%Y-%m-%d %H:%M:%S %Z").to_string()))
            })
            .collect()
    }
    #[cfg(not(feature = "cron"))]
    {
        Vec::new()
    }
}

fn fmt_uptime(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Count persisted conversations without creating or modifying the store.
fn count_persisted_conversations(workspace: &std::path::Path) -> anyhow::Result<u64> {
    use crate::infrastructure::session_store::{SessionStoreAddress, SessionStoreStatus};

    let address = SessionStoreAddress::resolve(workspace)?;
    match address.lookup()? {
        SessionStoreStatus::Absent => Ok(0),
        SessionStoreStatus::LegacyOnly => anyhow::bail!(
            "legacy session storage requires an explicit upgrade; run `rustain doctor`"
        ),
        SessionStoreStatus::Active => Ok(inspect_sessions(address.sessions(), false)?.0 as u64),
    }
}

/// Count main conversation files once per ID, preferring directory layout.
/// Sidecars, attachment-only directories and the authority directory are not sessions.
pub(crate) fn inspect_sessions(
    dir: &std::path::Path,
    check_contents: bool,
) -> anyhow::Result<(usize, u64, usize)> {
    use anyhow::Context;
    use std::collections::BTreeMap;

    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let kind = entry.file_type()?;
        if kind.is_file() {
            if let Some(id) = name.strip_suffix(".meta.json").filter(|id| !id.is_empty()) {
                files.entry(id.to_owned()).or_insert_with(|| entry.path());
            }
        } else if kind.is_dir() && !name.starts_with('.') {
            let conversation = entry.path().join("conversation.json");
            match std::fs::metadata(&conversation) {
                Ok(metadata) if metadata.is_file() => {
                    files.insert(name.to_owned(), conversation);
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    let mut size = 0;
    let mut corrupted = 0;
    if check_contents {
        for path in files.values() {
            let content =
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            size += content.len() as u64;
            if serde_json::from_slice::<serde_json::Value>(&content).is_err() {
                corrupted += 1;
            }
        }
    }
    Ok((files.len(), size, corrupted))
}

/// Read resident set size in KiB for `pid` (AC-12-1a-4 / NFR46). Linux reads
/// `/proc/<pid>/status` `VmRSS`; other platforms return `None` (status shows
/// "n/a", and the NFR46 measurement gate self-skips — see the integration test).
#[cfg(target_os = "linux")]
pub fn read_rss_kb(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            // e.g. "VmRSS:    12345 kB"
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
pub fn read_rss_kb(_pid: u32) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_sessions_counts_both_layouts_once_and_ignores_attachments() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("flat.meta.json"), "{}").unwrap();
        std::fs::write(tmp.path().join("both.meta.json"), "{}").unwrap();
        std::fs::create_dir(tmp.path().join("both")).unwrap();
        std::fs::write(tmp.path().join("both/conversation.json"), "broken").unwrap();
        std::fs::create_dir(tmp.path().join("attachments")).unwrap();
        std::fs::create_dir(tmp.path().join(".rustain-authority")).unwrap();
        assert_eq!(inspect_sessions(tmp.path(), true).unwrap(), (2, 8, 1));
        assert_eq!(inspect_sessions(tmp.path(), false).unwrap().0, 2);
    }

    #[test]
    fn fmt_uptime_buckets() {
        assert_eq!(fmt_uptime(5), "5s");
        assert_eq!(fmt_uptime(65), "1m 5s");
        assert_eq!(fmt_uptime(3661), "1h 1m 1s");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_rss_for_self_is_some_and_nonzero() {
        let rss = read_rss_kb(std::process::id());
        assert!(
            rss.is_some(),
            "VmRSS for the test process should be readable"
        );
        assert!(rss.unwrap() > 0);
    }

    #[test]
    fn snapshot_json_includes_required_fields() {
        // Non-existent workspace → no crash record → last_crash null (AC-12-1b-6).
        let pf = DaemonPidFile {
            pid: 7,
            socket_path: "/tmp/x.sock".into(),
            workspace: "/nonexistent-ws-12-1b".into(),
            started_at_unix: now_unix().saturating_sub(10),
            profile: "coding".into(),
            nonce: String::new(),
            boot_id: None,
        };
        let snap = StatusSnapshot::gather(&pf, &AppConfig::default());
        let json = snap.to_json();
        for field in [
            "\"running\"",
            "\"pid\"",
            "\"uptime_secs\"",
            "\"profile\"",
            "\"active_conversations\"",
            "\"last_crash\"",
        ] {
            assert!(json.contains(field), "json missing {field}: {json}");
        }
        assert_eq!(snap.active_conversations, None);
        assert!(snap.session_store_error.is_some());
        assert!(snap.uptime_secs >= 10);
        assert!(snap.last_crash.is_none());
        assert!(json.contains("\"last_crash\": null"));
        assert!(snap.to_human().contains("Last crash:           none"));
    }
    // ── Story 12.4: cron_jobs rendering in status output ──

    #[test]
    fn snapshot_human_omits_cron_line_when_empty() {
        let snap = StatusSnapshot {
            running: true,
            pid: 42,
            uptime_secs: 100,
            profile: "default".into(),
            channels: vec!["terminal".into()],
            active_conversations: Some(0),
            session_store_error: None,
            rss_kb: Some(50_000),
            last_activity_unix: 100,
            socket_path: "/tmp/s.sock".into(),
            workspace: "/ws".into(),
            last_crash: None,
            cron_jobs: vec![],
        };
        let human = snap.to_human();
        assert!(
            !human.contains("Scheduled cron jobs"),
            "no cron line when cron_jobs is empty: {human}"
        );
    }

    #[test]
    fn snapshot_human_renders_cron_jobs_line() {
        let snap = StatusSnapshot {
            running: true,
            pid: 42,
            uptime_secs: 100,
            profile: "default".into(),
            channels: vec!["terminal".into()],
            active_conversations: Some(0),
            session_store_error: None,
            rss_kb: Some(50_000),
            last_activity_unix: 100,
            socket_path: "/tmp/s.sock".into(),
            workspace: "/ws".into(),
            last_crash: None,
            cron_jobs: vec![
                ("morning".into(), "2026-06-11 09:00:00 UTC".into()),
                ("evening".into(), "2026-06-11 17:00:00 UTC".into()),
            ],
        };
        let human = snap.to_human();
        assert!(
            human.contains("Scheduled cron jobs:"),
            "must include cron header line: {human}"
        );
        assert!(
            human.contains("morning -> 2026-06-11 09:00:00 UTC"),
            "must include first job: {human}"
        );
        assert!(
            human.contains("evening -> 2026-06-11 17:00:00 UTC"),
            "must include second job: {human}"
        );
    }

    #[test]
    fn snapshot_json_includes_cron_jobs() {
        let snap = StatusSnapshot {
            running: true,
            pid: 1,
            uptime_secs: 0,
            profile: "test".into(),
            channels: vec![],
            active_conversations: Some(0),
            session_store_error: None,
            rss_kb: None,
            last_activity_unix: 0,
            socket_path: "/s".into(),
            workspace: "/w".into(),
            last_crash: None,
            cron_jobs: vec![("daily".into(), "2026-06-11 09:00:00 UTC".into())],
        };
        let json = snap.to_json();
        assert!(
            json.contains("\"cron_jobs\""),
            "json must include cron_jobs field: {json}"
        );
        assert!(
            json.contains("\"daily\""),
            "json must include job name: {json}"
        );
    }
}
