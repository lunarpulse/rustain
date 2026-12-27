//! The scene catalog: embedded v1 scene files, whole-pack validation and
//! selection (ADR-26-7-01, "v1 scene contract").
//!
//! The pack is built from scene *files*. Nothing here names a scene: a runner or a
//! page renderer takes whatever [`Catalog`] validated, so adding
//! `assets/try-it/control-centre/scenes/NN-slug.json` (and its one line in
//! [`EMBEDDED_SCENES`]) is the whole extension.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::OnceLock;

use super::model::{SCENE_VERSION, Scene};
use super::strict;
use super::validate::{Issue, is_slug, validate_scene};

/// One scene file: its name inside `scenes/` and its text.
#[derive(Debug, Clone, Copy)]
pub struct SceneSource<'a> {
    pub file: &'a str,
    pub json: &'a str,
}

macro_rules! embedded_scene {
    ($file:literal) => {
        SceneSource {
            file: $file,
            json: include_str!(concat!(
                "../../../assets/try-it/control-centre/scenes/",
                $file
            )),
        }
    };
}

/// The approved scene files, embedded in the executable. A drift test fails when
/// this list and the `scenes/` folder disagree.
pub const EMBEDDED_SCENES: [SceneSource<'static>; 9] = [
    embedded_scene!("00-set-up.json"),
    embedded_scene!("01-pair.json"),
    embedded_scene!("02-ask.json"),
    embedded_scene!("03-reply-and-steer.json"),
    embedded_scene!("04-notice.json"),
    embedded_scene!("05-watch.json"),
    embedded_scene!("06-take-the-wheel.json"),
    embedded_scene!("07-stranger.json"),
    embedded_scene!("08-end-access.json"),
];

/// The published v1 machine-readable schema, beside the catalog.
pub const SCENE_SCHEMA_V1: &str =
    include_str!("../../../assets/try-it/control-centre/scene-v1.schema.json");

/// The documented `00-set-up` example, published with the schema.
pub const SCENE_EXAMPLE_V1: &str =
    include_str!("../../../assets/try-it/control-centre/scene-v1.example.json");

/// One reason a pack or a scene was rejected, with the file it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackIssue {
    pub file: String,
    pub at: String,
    pub message: String,
}

impl fmt::Display for PackIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.at.is_empty() {
            write!(f, "{}: {}", self.file, self.message)
        } else {
            write!(f, "{}: {}: {}", self.file, self.at, self.message)
        }
    }
}

/// The pack was rejected before anything could launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackError {
    pub issues: Vec<PackIssue>,
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid try-it scene pack:")?;
        for issue in &self.issues {
            write!(f, "\n  {issue}")?;
        }
        Ok(())
    }
}

impl std::error::Error for PackError {}

/// A scene number that is not in the pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("scene {0} is not in the pack")]
pub struct UnknownScene(pub u8);

/// Why a scene could not be planned or rendered from a [`ScenePack`].
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PackUseError {
    /// The pack did not validate, so nothing in it may be used.
    #[error("{0}")]
    Invalid(PackError),
    #[error(transparent)]
    Unknown(#[from] UnknownScene),
}

/// A set of scene files that is validated on first use and then reused.
///
/// A failed validation is never skipped, partly applied or replaced by unchecked
/// assets: every later use of the same pack reports the same [`PackError`] and
/// plans or renders nothing (ADR-26-7-01, Amendment 1). Compiling invalid assets
/// into the executable is possible; using them is not.
pub struct ScenePack {
    sources: &'static [SceneSource<'static>],
    checked: OnceLock<Result<Catalog, PackError>>,
}

impl ScenePack {
    #[must_use]
    pub const fn new(sources: &'static [SceneSource<'static>]) -> Self {
        Self {
            sources,
            checked: OnceLock::new(),
        }
    }

    /// The validated catalog.
    ///
    /// # Errors
    /// The pack did not validate.
    pub fn catalog(&self) -> Result<&Catalog, &PackError> {
        self.checked
            .get_or_init(|| Catalog::from_sources(self.sources))
            .as_ref()
    }

    /// The scenes a replay runs for `selection`; see [`Catalog::plan`].
    ///
    /// # Errors
    /// The pack is invalid, or the selected scene is not in it.
    pub fn plan(&self, selection: Selection) -> Result<Vec<&Scene>, PackUseError> {
        let catalog = self
            .catalog()
            .map_err(|error| PackUseError::Invalid(error.clone()))?;
        Ok(catalog.plan(selection)?)
    }

    /// The page for scene `id`; see [`Catalog::render_page`].
    ///
    /// # Errors
    /// The pack is invalid, or the scene is not in it.
    pub fn render_page(&self, id: u8) -> Result<String, PackUseError> {
        let catalog = self
            .catalog()
            .map_err(|error| PackUseError::Invalid(error.clone()))?;
        Ok(catalog.render_page(id)?)
    }
}

static EMBEDDED_PACK: ScenePack = ScenePack::new(&EMBEDDED_SCENES);

/// A validated pack: scenes unique by number and slug, every prerequisite present and earlier.
/// There is no other way to hold a `Catalog` than to pass [`Catalog::from_sources`].
#[derive(Debug, Clone, PartialEq)]
pub struct Catalog {
    scenes: BTreeMap<u8, Scene>,
}

/// What a replay should run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// The whole journey, in numeric order.
    Journey,
    /// One scene on a fresh run: its transitive prerequisites once, then it.
    Scene(u8),
}

impl Catalog {
    /// The catalog embedded in this executable, validated on first use (see [`ScenePack`]).
    ///
    /// # Errors
    /// A shipped scene file that does not validate; the mandatory `try_pack_scenes::`
    /// gate tests keep that from happening.
    pub fn embedded() -> Result<&'static Self, &'static PackError> {
        EMBEDDED_PACK.catalog()
    }

    /// Validate a whole pack: each file against the closed schema and the semantic
    /// rules, then the pack as a whole. Every problem found is reported.
    ///
    /// # Errors
    /// Any invalid file or pack-level violation: duplicate number or slug, file name that
    /// disagrees with the scene, a prerequisite that is missing or not earlier.
    pub fn from_sources(sources: &[SceneSource<'_>]) -> Result<Self, PackError> {
        let mut issues = Vec::new();
        let mut parsed: Vec<(&str, Scene)> = Vec::new();
        for source in sources {
            match parse_scene(source.json) {
                Ok(scene) => {
                    issues.extend(
                        validate_scene(&scene)
                            .into_iter()
                            .map(|i| pack_issue(source.file, i)),
                    );
                    check_file_name(&mut issues, source.file, scene.id, &scene.scene);
                    parsed.push((source.file, scene));
                }
                Err(message) => issues.push(PackIssue {
                    file: source.file.to_owned(),
                    at: String::new(),
                    message,
                }),
            }
        }
        let headers: Vec<Header<'_>> = parsed
            .iter()
            .map(|(file, scene)| Header {
                file,
                id: scene.id,
                slug: &scene.scene,
                requires: &scene.requires,
            })
            .collect();
        check_pack(&mut issues, &headers);
        if !issues.is_empty() {
            return Err(PackError { issues });
        }
        Ok(Self {
            scenes: parsed
                .into_iter()
                .map(|(_, scene)| (scene.id, scene))
                .collect(),
        })
    }

    /// Scenes in numeric order.
    pub fn scenes(&self) -> impl Iterator<Item = &Scene> {
        self.scenes.values()
    }

    /// The scene with this number.
    #[must_use]
    pub fn get(&self, id: u8) -> Option<&Scene> {
        self.scenes.get(&id)
    }

    /// The scenes a replay runs, each exactly once, in numeric order. For
    /// [`Selection::Scene`] that is the transitive prerequisites and then the scene itself.
    ///
    /// # Errors
    /// The selected scene is not in the pack.
    pub fn plan(&self, selection: Selection) -> Result<Vec<&Scene>, UnknownScene> {
        match selection {
            Selection::Journey => Ok(self.scenes.values().collect()),
            Selection::Scene(id) => {
                let closure = self.closure(id)?;
                Ok(closure.into_iter().map(|id| &self.scenes[&id]).collect())
            }
        }
    }

    /// `id` and every scene it needs, transitively, ascending. Validation made every
    /// requirement present and lower, so the walk terminates and finds each once.
    pub(super) fn closure(&self, id: u8) -> Result<BTreeSet<u8>, UnknownScene> {
        let mut needed = BTreeSet::new();
        let mut pending = vec![id];
        while let Some(next) = pending.pop() {
            let scene = self.scenes.get(&next).ok_or(UnknownScene(next))?;
            if needed.insert(next) {
                pending.extend(scene.requires.iter().copied());
            }
        }
        Ok(needed)
    }
}

pub(super) fn pack_issue(file: &str, issue: Issue) -> PackIssue {
    PackIssue {
        file: file.to_owned(),
        at: issue.at,
        message: issue.message,
    }
}

fn parse_scene(json: &str) -> Result<Scene, String> {
    parse_as(json, SCENE_VERSION, "this binary", strict::check_shapes)
}

/// Closed structural parse: one JSON object, the one `version` this pack reads, the
/// `shapes` of its schema, then the typed model `T`. `reader` names who reads that
/// version, for the refusal of any other.
pub(super) fn parse_as<T: serde::de::DeserializeOwned>(
    json: &str,
    reads: u32,
    reader: &str,
    shapes: fn(&serde_json::Value) -> Result<(), String>,
) -> Result<T, String> {
    let value = strict::parse(json).map_err(|e| format!("not valid JSON: {e}"))?;
    let Some(object) = value.as_object() else {
        return Err("a scene file is exactly one JSON object".to_owned());
    };
    match object.get("version").and_then(serde_json::Value::as_u64) {
        Some(version) if version == u64::from(reads) => {}
        Some(version) => {
            return Err(format!(
                "unsupported scene version {version}; {reader} reads version {reads}"
            ));
        }
        None => return Err(format!("`version` must be the number {reads}")),
    }
    shapes(&value)?;
    serde_json::from_value(value).map_err(|e| e.to_string())
}

/// `NN-slug.json`, with `NN` the scene's number and `slug` its `scene`.
pub(super) fn check_file_name(issues: &mut Vec<PackIssue>, file: &str, id: u8, slug: &str) {
    let expected = format!("{id:02}-{slug}.json");
    let well_formed = file
        .strip_suffix(".json")
        .and_then(|stem| stem.split_once('-'))
        .is_some_and(|(number, slug)| {
            number.len() == 2 && number.bytes().all(|b| b.is_ascii_digit()) && is_slug(slug)
        });
    if !well_formed || file != expected {
        issues.push(PackIssue {
            file: file.to_owned(),
            at: String::new(),
            message: format!("file name must be `{expected}` to match its `id` and `scene`"),
        });
    }
}

/// What the pack-level checks read of a scene, whichever version it is.
pub(super) struct Header<'a> {
    pub file: &'a str,
    pub id: u8,
    pub slug: &'a str,
    pub requires: &'a [u8],
}

pub(super) fn check_pack(issues: &mut Vec<PackIssue>, headers: &[Header<'_>]) {
    let mut by_id: BTreeMap<u8, &str> = BTreeMap::new();
    let mut by_slug: BTreeMap<&str, &str> = BTreeMap::new();
    for Header { file, id, slug, .. } in headers {
        if let Some(first) = by_id.insert(*id, file) {
            issues.push(PackIssue {
                file: (*file).to_owned(),
                at: "id".to_owned(),
                message: format!("scene number {id} is also used by {first}"),
            });
        }
        if let Some(first) = by_slug.insert(slug, file) {
            issues.push(PackIssue {
                file: (*file).to_owned(),
                at: "scene".to_owned(),
                message: format!("slug `{slug}` is also used by {first}"),
            });
        }
    }
    for Header {
        file, id, requires, ..
    } in headers
    {
        for (index, required) in requires.iter().enumerate() {
            // A requirement that is not lower is already reported by the scene check.
            if required < id && !by_id.contains_key(required) {
                issues.push(PackIssue {
                    file: (*file).to_owned(),
                    at: format!("requires[{index}]"),
                    message: format!("scene {required} is required but not in the pack"),
                });
            }
        }
    }
}
