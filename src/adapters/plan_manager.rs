use std::path::{Path, PathBuf};

use crate::domain::models::SessionMeta;

/// A plan file resolved by `PlanManager`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFile {
    pub slug: String,
    pub path: PathBuf,
}

/// Manages the plan-file lifecycle.
///
/// Slug generation is deterministic per session via `SessionMeta.plan_slug`.
/// Once a slug is assigned it survives across restarts, forks, and rewinds.
/// Tests can inject a custom slug function via `new_with_slug_fn` for
/// snapshot-stable paths.
///
/// The plan file path is the only write exception in Plan mode — the
/// PermissionChain (not the tool layer) grants this carve-out.
pub struct PlanManager {
    plans_dir: PathBuf,
    slug_fn: Box<dyn Fn() -> String + Send + Sync>,
}

impl PlanManager {
    /// Create a new `PlanManager` with the default petname-based slug generator.
    pub fn new(plans_dir: PathBuf) -> Self {
        Self {
            plans_dir,
            slug_fn: Box::new(|| petname::petname(2, "-").unwrap_or_else(|| "plan".to_string())),
        }
    }

    /// Create a new `PlanManager` with a custom slug generator (for tests).
    pub fn new_with_slug_fn(
        plans_dir: PathBuf,
        slug_fn: Box<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        Self { plans_dir, slug_fn }
    }

    /// Ensure the plans directory exists (idempotent).
    pub async fn ensure_dir(&self) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.plans_dir).await
    }

    /// Resolve or create the plan file for the given session.
    /// If `meta.plan_slug` is `None`, generates a new slug and stores it.
    pub fn plan_file_for(&self, meta: &mut SessionMeta) -> PlanFile {
        let slug = meta.plan_slug.clone().unwrap_or_else(|| {
            let s = (self.slug_fn)();
            meta.plan_slug = Some(s.clone());
            s
        });
        let path = self.plans_dir.join(format!("{slug}.md"));
        PlanFile { slug, path }
    }

    /// The plan an answered approval is about: the file its card showed, else (it showed
    /// none) the one the session names.
    pub fn answered_plan(&self, shown: PathBuf, meta: &mut SessionMeta) -> PathBuf {
        if shown.as_os_str().is_empty() {
            self.plan_file_for(meta).path
        } else {
            shown
        }
    }
}

/// The text of a plan file, for re-entry and approval: `None` when nothing exists at `path`,
/// and an empty string when something does but cannot be read as text.
pub async fn read_existing_plan(path: &Path) -> Option<String> {
    tokio::fs::metadata(path).await.ok()?;
    Some(tokio::fs::read_to_string(path).await.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_meta() -> SessionMeta {
        SessionMeta::new("Test".to_string())
    }

    #[test]
    fn slug_generated_once_per_session() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = PlanManager::new_with_slug_fn(
            tmp.path().to_path_buf(),
            Box::new(|| "test-slug-42".to_string()),
        );
        let mut meta = make_meta();
        let plan1 = manager.plan_file_for(&mut meta);
        assert_eq!(plan1.slug, "test-slug-42");
        assert_eq!(meta.plan_slug, Some("test-slug-42".to_string()));

        let plan2 = manager.plan_file_for(&mut meta);
        assert_eq!(plan2.slug, "test-slug-42");
        assert_eq!(plan2.path, plan1.path);
    }

    #[test]
    fn slug_determinism_under_seed() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = PlanManager::new_with_slug_fn(
            tmp.path().to_path_buf(),
            Box::new(|| "seeded-slug".to_string()),
        );
        let mut meta = make_meta();
        let plan = manager.plan_file_for(&mut meta);
        assert_eq!(plan.slug, "seeded-slug");
    }

    #[test]
    fn an_answer_is_about_the_plan_its_card_showed() {
        let manager = PlanManager::new("/plans".into());
        let mut meta = make_meta();
        meta.plan_slug = Some("own".to_string());
        assert_eq!(
            manager.answered_plan("/plans/shown.md".into(), &mut meta),
            PathBuf::from("/plans/shown.md")
        );
        assert_eq!(
            manager.answered_plan(PathBuf::new(), &mut meta),
            PathBuf::from("/plans/own.md")
        );
    }

    #[tokio::test]
    async fn ensure_dir_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = PlanManager::new(tmp.path().join("plans"));
        manager.ensure_dir().await.unwrap();
        assert!(manager.plans_dir.exists());
        manager.ensure_dir().await.unwrap();
        assert!(manager.plans_dir.exists());
    }
}
