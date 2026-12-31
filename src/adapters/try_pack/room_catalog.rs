//! The room pack: version 2 scene files, embedded, validated as one pack, and
//! planned (ADR-26-7-01, Amendment 2).
//!
//! A second catalog beside the version 1 one, with the same loader rules and the
//! same first-use validation. A pack holds one version: a version 1 file in this pack
//! is refused, and a version 2 file does not enter the control-centre pack. Nothing
//! here names a scene; adding `assets/try-it/room/scenes/NN-slug.json` and its one
//! line in [`EMBEDDED_ROOM_SCENES`] is the whole extension.
//!
//! Nothing here starts a process, binds a socket or reads a workspace file.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use super::catalog::{
    Header, PackError, PackIssue, PackUseError, SceneSource, UnknownScene, check_file_name,
    check_pack, pack_issue, parse_as,
};
use super::model::{ROOM_SCENE_VERSION, RoomScene};
use super::strict;
use super::validate::validate_room_scene;

macro_rules! embedded_room_scene {
    ($file:literal) => {
        SceneSource {
            file: $file,
            json: include_str!(concat!("../../../assets/try-it/room/scenes/", $file)),
        }
    };
}

/// The approved room scene files, embedded in the executable. A drift test fails when
/// this list and the `scenes/` folder disagree.
pub const EMBEDDED_ROOM_SCENES: [SceneSource<'static>; 2] = [
    embedded_room_scene!("09-create-room.json"),
    embedded_room_scene!("15-late-join.json"),
];

/// The published v2 machine-readable schema, beside the catalog.
pub const ROOM_SCENE_SCHEMA_V2: &str =
    include_str!("../../../assets/try-it/room/scene-v2.schema.json");

/// The documented example, published with the schema.
pub const ROOM_SCENE_EXAMPLE_V2: &str =
    include_str!("../../../assets/try-it/room/scene-v2.example.json");

/// What `rustain try --room --playbook` could not do.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RoomTryError {
    /// `try` without `--room`: the room pack is the only pack this build has.
    #[error(
        "rustain try needs --room. The room pack is the only pack in this build; read its \
         playbook with: rustain try --room --playbook"
    )]
    NeedsRoom,
    /// The embedded pack did not validate, or the scene is not in it.
    #[error(transparent)]
    Pack(#[from] PackUseError),
}

/// What `rustain try --room --playbook` prints: the playbook page of the room pack.
///
/// The page is rendered from the validated embedded scenes alone. It runs nothing and
/// needs no provider key, network or terminal multiplexer; it is what to do by hand, with
/// your own provider, on three machines, and it is the page the replay (`rustain try
/// --room`) plays.
///
/// # Errors
/// `--room` is missing, the pack is invalid, or the scene is not in it.
pub fn try_room(room: bool, scene: Option<u8>) -> Result<String, RoomTryError> {
    if !room {
        return Err(RoomTryError::NeedsRoom);
    }
    let catalog = RoomCatalog::embedded().map_err(|error| PackUseError::Invalid(error.clone()))?;
    Ok(catalog
        .render_playbook(scene)
        .map_err(PackUseError::Unknown)?)
}

/// A validated room pack: scenes unique by number and slug, every prerequisite present and
/// earlier. There is no other way to hold a `RoomCatalog` than to pass
/// [`RoomCatalog::from_sources`].
#[derive(Debug, Clone, PartialEq)]
pub struct RoomCatalog {
    scenes: BTreeMap<u8, RoomScene>,
}

/// The scenes one run covers, each once, in the order they run.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomPlan<'a> {
    selected: Option<u8>,
    scenes: Vec<&'a RoomScene>,
}

impl<'a> RoomPlan<'a> {
    /// A plan of exactly these scenes, in this order: what a test of the player runs on.
    #[cfg(test)]
    pub(super) fn of(scenes: Vec<&'a RoomScene>) -> Self {
        Self {
            selected: None,
            scenes,
        }
    }

    /// The scene the operator asked for; `None` for the whole pack.
    #[must_use]
    pub const fn selected(&self) -> Option<u8> {
        self.selected
    }

    /// The scenes in run order: prerequisites first, ascending.
    #[must_use]
    pub fn scenes(&self) -> &[&'a RoomScene] {
        &self.scenes
    }
}

impl RoomCatalog {
    /// The catalog embedded in this executable, validated on first use. A failed
    /// validation is never skipped or partly served: every later use reports the same
    /// [`PackError`] (ADR-26-7-01, Amendment 1).
    ///
    /// # Errors
    /// A shipped room scene file that does not validate; the mandatory `try_pack_scenes::`
    /// gate tests keep that from happening.
    pub fn embedded() -> Result<&'static Self, &'static PackError> {
        static CHECKED: LazyLock<Result<RoomCatalog, PackError>> =
            LazyLock::new(|| RoomCatalog::from_sources(&EMBEDDED_ROOM_SCENES));
        CHECKED.as_ref()
    }

    /// Validate a whole room pack: each file against the closed version 2 schema and the
    /// semantic rules, then the pack as a whole. Every problem found is reported.
    ///
    /// # Errors
    /// Any invalid file or pack-level violation: a file of another version, a duplicate
    /// number or slug, a file name that disagrees with the scene, a prerequisite that is
    /// missing or not earlier (which also rules out a cycle).
    pub fn from_sources(sources: &[SceneSource<'_>]) -> Result<Self, PackError> {
        let mut issues = Vec::new();
        let mut parsed: Vec<(&str, RoomScene)> = Vec::new();
        for source in sources {
            match parse_as::<RoomScene>(
                source.json,
                ROOM_SCENE_VERSION,
                "the room pack",
                strict::check_room_shapes,
            ) {
                Ok(scene) => {
                    issues.extend(
                        validate_room_scene(&scene)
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
    pub fn scenes(&self) -> impl Iterator<Item = &RoomScene> {
        self.scenes.values()
    }

    /// The scene with this number.
    #[must_use]
    pub fn get(&self, id: u8) -> Option<&RoomScene> {
        self.scenes.get(&id)
    }

    /// The scenes one run covers. `Some(id)` is that scene with every scene it needs,
    /// transitively, each once and ascending (scene 15 plans 9 first); `None` is the whole
    /// pack in numeric order.
    ///
    /// # Errors
    /// The selected scene is not in the pack.
    pub fn plan(&self, selection: Option<u8>) -> Result<RoomPlan<'_>, UnknownScene> {
        let scenes = match selection {
            None => self.scenes.values().collect(),
            Some(id) => self.closure(id)?.into_values().collect(),
        };
        Ok(RoomPlan {
            selected: selection,
            scenes,
        })
    }

    /// `id` and every scene it needs, ascending. Validation made every requirement present
    /// and lower, so the walk terminates and finds each once.
    fn closure(&self, id: u8) -> Result<BTreeMap<u8, &RoomScene>, UnknownScene> {
        let mut needed = BTreeMap::new();
        let mut pending = vec![id];
        while let Some(next) = pending.pop() {
            let scene = self.scenes.get(&next).ok_or(UnknownScene(next))?;
            if needed.insert(next, scene).is_none() {
                pending.extend(scene.requires.iter().copied());
            }
        }
        Ok(needed)
    }
}
