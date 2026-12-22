//! The scene page: what a person reads for one scene (journey companion,
//! "Playbook": what to type, what to expect, what it proves).
//!
//! A page is rendered from the validated scene file alone. It executes nothing, and
//! it carries no link, bearer value or decision: a scene file holds none, and the
//! renderer prints only the fields below.

use std::fmt::Write as _;

use super::catalog::{Catalog, UnknownScene};
use super::model::{Actor, ContentBlock, Operand, Scene, Turn};

impl Catalog {
    /// The page for scene `id`, with the scenes that run before it and its recorded model turns.
    ///
    /// # Errors
    /// The scene is not in the pack.
    pub fn render_page(&self, id: u8) -> Result<String, UnknownScene> {
        let closure = self.closure(id)?;
        let scene = self.get(id).ok_or(UnknownScene(id))?;
        let mut page = String::new();
        let _ = writeln!(page, "Scene {} · {}", scene.id, scene.scene);
        let before: Vec<String> = closure
            .iter()
            .filter(|n| **n != id)
            .filter_map(|n| self.get(*n))
            .map(|s| format!("{} {}", s.id, s.scene))
            .collect();
        if before.is_empty() {
            let _ = writeln!(
                page,
                "Runs first: nothing; this scene starts from a fresh run."
            );
        } else {
            let _ = writeln!(
                page,
                "Runs first, once each, in this order: scene {}.",
                before.join(", scene ")
            );
        }
        section(&mut page, "What to do", &scene.playbook.instruction);
        section(&mut page, "What you should see", &scene.playbook.expect);
        section(&mut page, "What it proves", &scene.playbook.proves);
        render_turns(&mut page, scene);
        Ok(page)
    }
}

fn section(page: &mut String, title: &str, text: &str) {
    let _ = write!(page, "\n{title}\n  {text}\n");
}

fn render_turns(page: &mut String, scene: &Scene) {
    let _ = writeln!(page, "\nRecorded model replies");
    let mut any = false;
    for (actor, persona) in scene.personas.present() {
        any = true;
        let _ = writeln!(page, "  {}", actor_name(actor));
        for (index, turn) in persona.turns.iter().enumerate() {
            render_turn(page, index + 1, turn);
        }
    }
    if !any {
        let _ = writeln!(page, "  None: this scene needs no model reply.");
    }
}

fn render_turn(page: &mut String, number: usize, turn: &Turn) {
    let trigger = match &turn.expect {
        Operand::Literal(text) => format!("\"{text}\""),
        Operand::Ref(operand) => format!("the value of fact `{}`", operand.reference),
    };
    let _ = writeln!(page, "    {number}. When the request has {trigger}:");
    for block in &turn.content {
        match block {
            ContentBlock::Text { text } => {
                for line in text.lines() {
                    let _ = writeln!(page, "         says: {line}");
                }
            }
            ContentBlock::ToolUse { name, input } => {
                let _ = writeln!(page, "         calls {name} {input}");
            }
        }
    }
}

const fn actor_name(actor: Actor) -> &'static str {
    match actor {
        Actor::Hq => "hq (control centre)",
        Actor::Srv => "srv (server)",
    }
}
