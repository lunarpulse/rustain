//! File-mention and slash-command context resolution for a message submission, split out of
//! `event_loop.rs` to keep that file under its line budget.

use crate::adapters::command_registry::CommandRegistry;
use crate::domain::models::ImageAttachment;
use crate::domain::ports::SecurityPort;
use crate::domain::services::message_builder;

/// Resolve file mentions and build context prefix for a message submission.
/// Reads file contents in the adapter layer (no file I/O in domain).
/// Errors encountered during file context resolution, for FeedbackBlock display.
pub(super) struct FileContextError {
    #[allow(dead_code)]
    pub(super) path: String,
    pub(super) reason: String,
}

pub(super) fn resolve_file_context(
    mentions: &[crate::adapters::tui::state::ResolvedMention],
    workspace_path: &std::path::Path,
    security: &dyn SecurityPort,
) -> (
    Vec<message_builder::ResolvedFileContext>,
    Vec<ImageAttachment>,
    Vec<FileContextError>,
) {
    use crate::adapters::tui::image;
    use crate::domain::models::FileOperation;
    let mut resolved = Vec::new();
    let mut images = Vec::new();
    let mut errors = Vec::new();

    use crate::domain::models::FileContextProvenance;
    for mention in mentions {
        let full_path = workspace_path.join(&mention.path);

        // P3: Validate path is within workspace before reading
        let canonical = match full_path.canonicalize() {
            Ok(p) => p,
            Err(_) => {
                errors.push(FileContextError {
                    path: mention.path.clone(),
                    reason: format!("File not found: {}", mention.path),
                });
                continue;
            }
        };
        if let Err(e) = security.check_workspace_access_with_provenance(
            &canonical,
            FileOperation::Read,
            mention.source,
        ) {
            tracing::warn!("Security check failed for mention {}: {}", mention.path, e);
            errors.push(FileContextError {
                path: mention.path.clone(),
                reason: format!("Access denied: {}", mention.path),
            });
            continue;
        }

        // Check if file is an image by extension
        // Covers: FR112 (AC2, AC3)
        let is_image = canonical
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| image::is_image_extension(ext));

        if is_image {
            // P2: Check file size before reading to prevent OOM on large images
            const MAX_IMAGE_FILE_SIZE: u64 = 20 * 1024 * 1024; // 20MB
            match std::fs::metadata(&canonical) {
                Ok(meta) if meta.len() > MAX_IMAGE_FILE_SIZE => {
                    errors.push(FileContextError {
                        path: mention.path.clone(),
                        reason: format!(
                            "Image file too large ({:.1}MB). Maximum: 20MB",
                            meta.len() as f64 / (1024.0 * 1024.0)
                        ),
                    });
                    continue;
                }
                Err(_) => {
                    errors.push(FileContextError {
                        path: mention.path.clone(),
                        reason: format!("Could not read file: {}", mention.path),
                    });
                    continue;
                }
                _ => {} // Size OK, proceed
            }
            // Read as bytes, validate format, base64-encode
            match std::fs::read(&canonical) {
                Ok(bytes) => match image::detect_image_format(&bytes) {
                    Ok(media_type) => {
                        use base64::Engine;
                        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        images.push(ImageAttachment {
                            media_type: media_type.to_string(),
                            data,
                        });
                    }
                    Err(msg) => {
                        errors.push(FileContextError {
                            path: mention.path.clone(),
                            reason: msg,
                        });
                    }
                },
                Err(_) => {
                    errors.push(FileContextError {
                        path: mention.path.clone(),
                        reason: format!("Could not read file: {}", mention.path),
                    });
                }
            }
        } else {
            // Non-image files: read as text (existing behavior)
            match std::fs::read_to_string(&canonical) {
                Ok(content) => {
                    // P2: Limit to ~100KB per file — use floor_char_boundary to avoid UTF-8 panic
                    #[allow(clippy::incompatible_msrv)] // stable since 1.80, MSRV is 1.85
                    let truncated = if content.len() > 100_000 {
                        let boundary = content.floor_char_boundary(100_000);
                        content[..boundary].to_string()
                    } else {
                        content
                    };
                    resolved.push(message_builder::ResolvedFileContext {
                        path: mention.path.clone(),
                        content: truncated,
                        provenance: mention.source,
                    });
                }
                Err(_) => {
                    errors.push(FileContextError {
                        path: mention.path.clone(),
                        reason: format!("File not found: {}", mention.path),
                    });
                }
            }
        }
    }
    (resolved, images, errors)
}

/// Resolve a user-defined slash command's content.
pub(super) fn resolve_command_context(
    cmd_name: &str,
    command_args: Option<&str>,
    workspace: &std::path::Path,
    security: &dyn crate::domain::ports::SecurityPort,
    command_registry: &CommandRegistry,
) -> (
    Option<message_builder::ResolvedCommandContext>,
    Vec<crate::adapters::command_registry::FileRefError>,
) {
    use crate::adapters::command_registry;
    use crate::domain::services::command_interpolation;

    let cmd_def = match command_registry.find(cmd_name) {
        Some(d) => d,
        None => return (None, vec![]),
    };
    let content = match cmd_def.content.as_ref() {
        Some(c) => c,
        None => return (None, vec![]),
    };

    let args = command_args.unwrap_or("");
    let interpolated = command_interpolation::substitute_command_args(content, args);
    let (resolved_body, file_errors) =
        command_registry::resolve_file_refs(&interpolated, workspace, security);

    (
        Some(message_builder::ResolvedCommandContext {
            name: cmd_name.to_string(),
            content: resolved_body,
        }),
        file_errors,
    )
}
