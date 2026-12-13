use crate::domain::models::agent::AgentDef;
use crate::domain::models::plan::{PlanSubTask, PlanTask};
use crate::domain::models::{
    AgentLaunchSpec, DelegationRestrictions, ModelTier, ToolPolicy, TraceContext,
};
use crate::domain::services::plan_runtime::{format_sub_task_prompt, format_task_prompt};

pub struct LaunchSpecBuilder;

/// Story 23.6: resolves the model route of a fork/join spoke at launch, by the
/// same rules the `task` tool uses (explicit model > role mapping by definition
/// name > tier/default), against the operator's CURRENT trusted failover
/// snapshot. An empty `effective_model` on `spec` marks the spoke unpinned; on
/// return it is non-empty unless the model could not be determined (the caller
/// then refuses the launch). A pinned spoke keeps its model and only gains a
/// route when its exact (provider, model) pair has an authorized chain.
#[async_trait::async_trait]
pub trait SpokeRouter: Send + Sync {
    /// Resolve `spec`'s model and route in place. `Err` is a body-free refusal
    /// (for example a route whose provider entries changed after startup); the
    /// spoke is then not launched. `session_id` is the session owning the wave
    /// (empty when the wave has none).
    async fn route_spoke(&self, spec: &mut AgentLaunchSpec, session_id: &str)
    -> Result<(), String>;
}

impl LaunchSpecBuilder {
    /// Build a launch spec for a plan task delegated to `agent_def`.
    /// Default model fallback chain:
    ///   agent_def.model.clone()
    ///     .unwrap_or_else(|| default_model.to_string())
    ///
    /// `parent` is the restriction of the call that proposed the plan
    /// (Story 19.29 R11): the child is narrowed exactly like a `task` child.
    pub fn from_plan_task(
        task: &PlanTask,
        agent_def: &AgentDef,
        default_model: &str,
        parent_ctx_tokens: u32,
        parent_trace: Option<TraceContext>,
        parent: &DelegationRestrictions,
    ) -> AgentLaunchSpec {
        let prompt = format_task_prompt(task);
        let effective_model = agent_def
            .model
            .clone()
            .unwrap_or_else(|| default_model.to_string());
        child_spec(
            prompt,
            effective_model,
            ModelTier::CheapAgentic,
            agent_def,
            parent_ctx_tokens,
            parent_trace,
            parent,
        )
    }

    /// Story 10.7: build a launch spec for the `task` tool path.
    pub fn from_task_tool(
        prompt: &str,
        agent_def: &AgentDef,
        resolved_model: &str,
        tier: crate::domain::models::ModelTier,
        parent_ctx_tokens: u32,
        parent_trace: Option<TraceContext>,
        parent: &DelegationRestrictions,
    ) -> AgentLaunchSpec {
        let effective_model = agent_def
            .model
            .clone()
            .unwrap_or_else(|| resolved_model.to_string());
        child_spec(
            prompt.to_string(),
            effective_model,
            tier,
            agent_def,
            parent_ctx_tokens,
            parent_trace,
            parent,
        )
    }

    /// Story 10.6: build a launch spec for a sub-task delegated to `agent_def`.
    pub fn from_sub_task(
        parent_task: &PlanTask,
        sub_task: &PlanSubTask,
        agent_def: &AgentDef,
        default_model: &str,
        parent_ctx_tokens: u32,
        parent_trace: Option<TraceContext>,
        parent: &DelegationRestrictions,
    ) -> AgentLaunchSpec {
        let prompt = format_sub_task_prompt(parent_task, sub_task);
        let effective_model = agent_def
            .model
            .clone()
            .unwrap_or_else(|| default_model.to_string());
        child_spec(
            prompt,
            effective_model,
            ModelTier::CheapAgentic,
            agent_def,
            parent_ctx_tokens,
            parent_trace,
            parent,
        )
    }
}

/// The tools offered by BOTH `a` and `b`: a named definition's denials and
/// allowances narrow whatever policy a spec already carries, never widen it.
pub fn narrow_tool_policy(a: &ToolPolicy, b: &ToolPolicy) -> ToolPolicy {
    use std::collections::BTreeSet;
    let apply = |set: &BTreeSet<String>, policy: &ToolPolicy| -> BTreeSet<String> {
        match policy {
            ToolPolicy::InheritFromParent => set.clone(),
            ToolPolicy::Allowlist { tools } => set.intersection(tools).cloned().collect(),
            ToolPolicy::Denylist { tools } => set.difference(tools).cloned().collect(),
            ToolPolicy::ResolvedAgainstParent { effective, .. } => {
                set.intersection(effective).cloned().collect()
            }
        }
    };
    match (a, b) {
        (ToolPolicy::InheritFromParent, other) | (other, ToolPolicy::InheritFromParent) => {
            other.clone()
        }
        (
            ToolPolicy::ResolvedAgainstParent {
                effective,
                parent,
                child,
            },
            ToolPolicy::ResolvedAgainstParent {
                effective: other_effective,
                parent: other_parent,
                child: other_child,
            },
        ) => ToolPolicy::ResolvedAgainstParent {
            effective: effective.intersection(other_effective).cloned().collect(),
            parent: parent.intersection(other_parent).cloned().collect(),
            child: Box::new(narrow_tool_policy(child, other_child)),
        },
        (
            ToolPolicy::ResolvedAgainstParent {
                effective,
                parent,
                child,
            },
            other,
        )
        | (
            other,
            ToolPolicy::ResolvedAgainstParent {
                effective,
                parent,
                child,
            },
        ) => ToolPolicy::ResolvedAgainstParent {
            effective: apply(effective, other),
            parent: parent.clone(),
            child: Box::new(narrow_tool_policy(child, other)),
        },
        (ToolPolicy::Allowlist { tools: x }, ToolPolicy::Allowlist { tools: y }) => {
            ToolPolicy::Allowlist {
                tools: x.intersection(y).cloned().collect(),
            }
        }
        (ToolPolicy::Denylist { tools: x }, ToolPolicy::Denylist { tools: y }) => {
            ToolPolicy::Denylist {
                tools: x.union(y).cloned().collect(),
            }
        }
        (ToolPolicy::Allowlist { tools: allowed }, ToolPolicy::Denylist { tools: denied })
        | (ToolPolicy::Denylist { tools: denied }, ToolPolicy::Allowlist { tools: allowed }) => {
            ToolPolicy::Allowlist {
                tools: allowed.difference(denied).cloned().collect(),
            }
        }
    }
}

/// The one place a child's spec is assembled: its own tool policy resolved
/// against the parent agent's declared items, and the parent's skill
/// restriction carried as a second, inherited axis (never merged into the
/// agent policy).
fn child_spec(
    prompt: String,
    effective_model: String,
    tier: ModelTier,
    agent_def: &AgentDef,
    parent_ctx_tokens: u32,
    parent_trace: Option<TraceContext>,
    parent: &DelegationRestrictions,
) -> AgentLaunchSpec {
    let child_policy = agent_def.tool_policy();
    let tools_allow = match parent.agent.as_ref() {
        Some(parent_agent) => {
            let effective = child_policy.resolve(&parent_agent.declared_items);
            ToolPolicy::ResolvedAgainstParent {
                effective,
                parent: parent_agent.declared_items.clone(),
                child: Box::new(child_policy),
            }
        }
        None => child_policy,
    };
    AgentLaunchSpec {
        prompt,
        effective_model,
        tier,
        tools_allow,
        parent_ctx_tokens,
        sandbox_override: None,
        parent_trace,
        isolated: agent_def.isolated,
        delegation: crate::domain::models::launch_spec::DelegationProfile::Child,
        inherited_skill_restriction: parent
            .skill
            .clone()
            .map(crate::domain::models::SkillToolRestriction::into_inherited),
        model_route: None,
        agent_definition: None,
        // Plan and sub-task delegation has no trusted parent request to cap an agent file's
        // effort against, so it asks for none (the provider default); only the `task` tool,
        // which carries the parent turn's request, resolves a definition's `effort`.
        effort: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    fn make_agent(
        name: &str,
        model: Option<&str>,
        allowed: Option<Vec<&str>>,
        excluded: Option<Vec<&str>>,
    ) -> AgentDef {
        AgentDef {
            name: name.to_string(),
            description: "test".to_string(),
            file: PathBuf::new(),
            allowed_tools: allowed.map(|v| v.iter().map(|s| s.to_string()).collect()),
            exclude_tools: excluded.map(|v| v.iter().map(|s| s.to_string()).collect()),
            model: model.map(|s| s.to_string()),
            isolated: false,
            effort: None,
        }
    }

    fn make_task(title: &str, description: &str) -> PlanTask {
        PlanTask {
            number: 1,
            title: title.to_string(),
            description: description.to_string(),
            depends_on: vec![],
            status: crate::domain::models::PlanTaskStatus::Pending,
            started_at_ms: None,
            completed_at_ms: None,
            result: None,
            error: None,
            waiting_on: vec![],
            delegated_to: None,
            sub_tasks: vec![],
        }
    }

    /// Story 22.5: with no trusted parent request, a definition's effort is never honoured.
    #[test]
    fn story22_5_plan_delegation_ignores_a_definitions_effort() {
        let mut agent = make_agent("test", None, None, None);
        agent.effort = Some(crate::domain::models::reasoning::Reasoning::Effort(
            crate::domain::models::reasoning::Effort::Max,
        ));
        let spec = LaunchSpecBuilder::from_plan_task(
            &make_task("t", ""),
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        assert_eq!(spec.effort, None);
    }

    #[test]
    fn uses_agent_model_when_present() {
        let agent = make_agent("test", Some("claude-3-opus"), None, None);
        let task = make_task("Do thing", "Do the thing");
        let spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        assert_eq!(spec.effective_model, "claude-3-opus");
    }

    #[test]
    fn falls_back_to_default_model() {
        let agent = make_agent("test", None, None, None);
        let task = make_task("Do thing", "");
        let spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        assert_eq!(spec.effective_model, "gpt-4");
    }

    #[test]
    fn allowed_tools_becomes_allowlist() {
        let agent = make_agent("test", None, Some(vec!["bash", "read"]), None);
        let task = make_task("Do thing", "");
        let spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        match spec.tools_allow {
            ToolPolicy::Allowlist { tools } => {
                let set: HashSet<_> = tools.iter().cloned().collect();
                assert!(set.contains("bash"));
                assert!(set.contains("read"));
            }
            _ => panic!("expected Allowlist"),
        }
    }

    #[test]
    fn excluded_tools_becomes_denylist() {
        let agent = make_agent("test", None, None, Some(vec!["read"]));
        let task = make_task("Do thing", "");
        let spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        match spec.tools_allow {
            ToolPolicy::Denylist { tools } => {
                assert!(tools.contains("read"));
            }
            _ => panic!("expected Denylist"),
        }
    }

    #[test]
    fn none_tools_becomes_inherit() {
        let agent = make_agent("test", None, None, None);
        let task = make_task("Do thing", "");
        let spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        assert_eq!(spec.tools_allow, ToolPolicy::InheritFromParent);
    }

    #[test]
    fn prompt_contains_task_title() {
        let agent = make_agent("test", None, None, None);
        let task = make_task("Run tests", "Run all unit tests");
        let spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        assert!(spec.prompt.contains("Run tests"));
    }

    // Story 14.5 (option-A trigger): an agent definition with `isolated: true`
    // threads through to the launch spec — the R1 production trigger for
    // scratch-dir isolation (set `isolated: true` in an agent file's frontmatter).
    #[test]
    fn isolated_agent_def_propagates_to_launch_spec() {
        let mut agent = make_agent("iso-coder", None, None, None);
        agent.isolated = true;
        let task = make_task("Edit files", "make a change");
        let spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &agent,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        assert!(
            spec.isolated,
            "an agent def with isolated:true must produce an isolated launch spec"
        );
        // Negative control: a default agent def (isolated:false) stays non-isolated.
        let plain = make_agent("plain-coder", None, None, None);
        let plain_spec = LaunchSpecBuilder::from_plan_task(
            &task,
            &plain,
            "gpt-4",
            0,
            None,
            &DelegationRestrictions::default(),
        );
        assert!(
            !plain_spec.isolated,
            "a default agent def must produce a non-isolated launch spec"
        );
    }
}

#[cfg(test)]
mod narrow_tests {
    use super::*;
    use std::collections::BTreeSet;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_definitions_denial_narrows_an_inheriting_or_allowing_spec() {
        let deny_bash = ToolPolicy::Denylist {
            tools: set(&["Bash"]),
        };
        assert_eq!(
            narrow_tool_policy(&ToolPolicy::InheritFromParent, &deny_bash),
            deny_bash
        );
        let allow = ToolPolicy::Allowlist {
            tools: set(&["Bash", "Read"]),
        };
        assert_eq!(
            narrow_tool_policy(&allow, &deny_bash),
            ToolPolicy::Allowlist {
                tools: set(&["Read"])
            }
        );
        let other_deny = ToolPolicy::Denylist {
            tools: set(&["Write"]),
        };
        assert_eq!(
            narrow_tool_policy(&other_deny, &deny_bash),
            ToolPolicy::Denylist {
                tools: set(&["Bash", "Write"])
            }
        );
        let resolved = ToolPolicy::ResolvedAgainstParent {
            effective: set(&["Bash", "Read"]),
            parent: set(&["Bash", "Read"]),
            child: Box::new(ToolPolicy::InheritFromParent),
        };
        match narrow_tool_policy(&resolved, &deny_bash) {
            ToolPolicy::ResolvedAgainstParent { effective, .. } => {
                assert_eq!(effective, set(&["Read"]));
            }
            other => panic!("a resolved policy stays resolved: {other:?}"),
        }
    }
}
