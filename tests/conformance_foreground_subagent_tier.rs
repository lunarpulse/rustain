use std::fs;
use std::path::Path;

fn walk_rs_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                walk_rs_files(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
}

/// AC-10-2-8: Background subprocess tier tokens must NOT appear in foreground
/// subagent modules. This grep ratchets against Story 10.9 code leaking into
/// the in-process tier.
#[test]
fn test_no_background_tier_tokens_in_foreground_subagent_modules() {
    let dirs = ["src/adapters/subagent", "src/infrastructure/subagent"];
    let forbidden = [
        "UnixListener",
        "UnixStream",
        "sun_path",
        "jsonrpc",
        ".sock",
        "pid_file",
        "sysv_signal",
        "named_pipe",
    ];

    for dir in &dirs {
        if !Path::new(dir).exists() {
            continue;
        }
        let mut files = Vec::new();
        walk_rs_files(Path::new(dir), &mut files);
        for path in files {
            let content = fs::read_to_string(&path).unwrap();
            for (line_no, line) in content.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("// ")
                    || trimmed.starts_with("///")
                    || trimmed.starts_with("//!")
                {
                    continue;
                }
                for token in &forbidden {
                    if trimmed.contains(token) {
                        panic!(
                            "Forbidden background-tier token '{}' found at {}:{}\n  {}. \
                             Unix socket / JSON-RPC / PID file code belongs in Story 10.9, not the foreground tier.",
                            token,
                            path.display(),
                            line_no + 1,
                            line
                        );
                    }
                }
            }
        }
    }
}
