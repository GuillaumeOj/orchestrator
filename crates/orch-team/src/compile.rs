//! A team node compiled into what the agent runtime needs (FR-308): the
//! role prompt with the team context and, for the lead, the protocol of
//! FR-401; the orchestrator tools the node may call; the Claude Code tools it
//! may not use. The runtime turns a [`NodeConfig`] into its own `Role`.

use governor::Tier;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::model::{ReviewMode, RoleDef, Team, TurnCeiling};
use crate::rules;

/// The orchestrator's own MCP server name (tools are `mcp__orch__<tool>`).
pub const ORCH_SERVER: &str = "orch";

/// Orchestrator MCP tools every team node has.
pub const COMMON_TOOLS: &[&str] = &[
    "commit",
    "send_message",
    "inbox",
    "list_tasks",
    "handoff",
    "request_review",
    "ask_user",
    "read_issue",
    "update_issue",
    "request_sandbox_access",
];
/// Lead only (FR-401: the protocol is enforced by tool availability).
pub const LEAD_TOOLS: &[&str] = &[
    "create_task",
    "update_task",
    "request_spec_approval",
    "merge",
    "rebase_base",
    "request_pr",
    "team_status",
    "nudge",
    "resume_agent",
    "decide_plan",
];
/// Specialists only.
pub const SPECIALIST_TOOLS: &[&str] =
    &["update_task", "report_done", "sync_integration", "submit_plan", "submit_review"];
/// The Overwatch (P4.4, api-contract §2.2): fixed in code, not on the canvas.
pub const OVERWATCH_TOOLS: &[&str] = &[
    "world",
    "inspect",
    "decide_permission",
    "answer_question",
    "annotate",
    "nudge",
    "resume_agent",
    "restart_fresh",
    "reprioritize",
    "propose_rule",
    "propose_brief",
    "post",
];
/// A solo session (P1).
pub const SOLO_TOOLS: &[&str] = &["commit", "request_pr", "read_issue", "update_issue", "request_sandbox_access"];
/// Every orchestrator tool, in the order orch-mcp lists them.
pub const ALL_TOOLS: &[&str] = &[
    "commit",
    "request_pr",
    "send_message",
    "inbox",
    "list_tasks",
    "handoff",
    "request_review",
    "ask_user",
    "read_issue",
    "update_issue",
    "request_sandbox_access",
    "create_task",
    "update_task",
    "request_spec_approval",
    "merge",
    "rebase_base",
    "report_done",
    "team_status",
    "nudge",
    "resume_agent",
    "decide_plan",
    "sync_integration",
    "submit_plan",
    "submit_review",
    "world",
    "inspect",
    "decide_permission",
    "answer_question",
    "annotate",
    "restart_fresh",
    "reprioritize",
    "propose_rule",
    "propose_brief",
    "post",
];

pub fn tools_for(is_lead: bool) -> Vec<String> {
    let extra = if is_lead { LEAD_TOOLS } else { SPECIALIST_TOOLS };
    COMMON_TOOLS.iter().chain(extra).map(|s| s.to_string()).collect()
}

/// The feature a team works on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureCtx {
    pub slug: String,
    pub title: String,
    /// Usually `main`.
    pub base: String,
    /// The feature's issues (canonical refs, in order).
    #[serde(default)]
    pub issues: Vec<String>,
    /// One PR per issue rather than one for the feature.
    #[serde(default)]
    pub per_issue: bool,
    /// Where its docs and designs are saved (empty: the legacy folders).
    #[serde(default)]
    pub docs: crate::DocsLocation,
    /// The integration branch when it is not `orch/<slug>/integration` (a
    /// PR's head branch).
    #[serde(default)]
    pub branch: Option<String>,
    /// The pull request the feature works on (allow-launch-team-on-update-pr §5.3.5).
    #[serde(default)]
    pub pr: Option<LinkedPr>,
}

/// Someone else's PR a feature is linked to: its integration branch is the head.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedPr {
    pub number: u64,
    pub url: String,
    pub head: String,
    pub base: String,
    #[serde(default)]
    pub author: Option<String>,
}

/// The lead's "Pull requests" line for a feature on someone else's PR.
pub fn linked_prs_line(p: &LinkedPr) -> String {
    let by = p.author.as_deref().map(|a| format!(", opened by {a}")).unwrap_or_default();
    format!(
        "this feature works on PR #{n} ({url}: `{head}` → `{base}`{by}). The integration branch is `{head}`. Never \
         open a pull request: mcp__orch__request_pr pushes the team's commits to PR #{n}. The feature docs are in \
         the app folder, never on the branch. When you are told PR #{n}'s head moved, bring it in with \
         mcp__orch__rebase_base {{\"onto\": \"pr_head\"}} once no task is in progress.",
        n = p.number,
        url = p.url,
        head = p.head,
        base = p.base,
    )
}

/// The lead's "Pull requests" line (allow-multiple-prs spec §3.7), also the
/// text of the turn that tells it the user changed them.
pub fn prs_line(issues: &[String], per_issue: bool) -> String {
    if per_issue {
        format!(
            "One PR per issue: {}. Give every task its issue (create_task issue); tag your own commits (commit \
             issue); untagged work goes into every PR. Ask for each PR with request_pr {{issue}} when that issue is \
             done; the feature is done when every issue's PR is merged.",
            issues.join(", ")
        )
    } else if issues.is_empty() {
        "One PR for the feature.".into()
    } else {
        format!("One PR for the feature; it closes {}.", issues.join(", "))
    }
}

impl FeatureCtx {
    pub fn integration_branch(&self) -> String {
        self.branch.clone().unwrap_or_else(|| format!("orch/{}/integration", self.slug))
    }
    /// The resolved folders (the legacy ones when none was given).
    pub fn location(&self) -> crate::DocsLocation {
        self.docs.or_legacy(&self.slug)
    }
    /// The docs folder as agents are told it, with a trailing `/` (a repo
    /// path relative to the worktree, or an absolute app folder).
    pub fn docs_dir(&self) -> String {
        self.location().docs.display()
    }
    /// The folder design exports go to, with a trailing `/`.
    pub fn designs_dir(&self) -> String {
        self.location().designs.display()
    }
    /// The docs are kept in the app's data, never committed.
    pub fn docs_in_app(&self) -> bool {
        self.location().docs.is_app()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeConfig {
    pub node: String,
    pub role_id: String,
    pub role_name: String,
    pub is_lead: bool,
    pub color: Option<u8>,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// `--permission-mode`.
    pub permission_mode: String,
    pub strict_mcp: bool,
    pub mcp_servers: Map<String, Value>,
    /// Registry ids, resolved by the runtime (it has the registry).
    #[serde(default)]
    pub mcp_refs: Vec<String>,
    pub network_allow: Vec<String>,
    /// Claude Code tools denied in the generated settings (`permissions.deny`).
    pub deny_tools: Vec<String>,
    /// Orchestrator MCP tools this node may call.
    pub orch_tools: Vec<String>,
    pub tier: Tier,
    pub max_concurrency: u32,
    pub turn_ceiling: TurnCeiling,
    /// FR-819 (the role's; applied by the runtime at task boundaries).
    #[serde(default)]
    pub downgrade: Option<governor::Downgrade>,
}

pub fn compile_node(team: &Team, node_id: &str, roles: &[RoleDef], f: &FeatureCtx) -> Result<NodeConfig, String> {
    let node = team.node(node_id).ok_or_else(|| format!("no node {node_id} in team {}", team.id))?;
    let role = roles
        .iter()
        .find(|r| r.id == node.role_id)
        .ok_or_else(|| format!("node {node_id} uses the unknown role {}", node.role_id))?;
    let o = &node.overrides;
    let mut deny = Vec::new();
    if !role.tools.edit {
        deny.extend(["Edit", "Write", "NotebookEdit"].map(String::from));
    }
    if !role.tools.bash {
        deny.push("Bash".into());
    }
    if !role.tools.web {
        deny.extend(["WebFetch", "WebSearch"].map(String::from));
    }
    // `/code-review` runs its reviewers as subagents: the owner's self-review
    // and the reviewer node's review alike.
    if !role.subagents_allowed && team.review == ReviewMode::None {
        deny.push("Agent".into());
    }
    let mut prompt = role.prompt.trim().to_string();
    if let Some(extra) = o.prompt_extra.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(extra);
    }
    prompt.push_str("\n\n");
    prompt.push_str(&team_context(team, node_id, roles, f));
    prompt.push_str("\n\n");
    prompt.push_str(&if node.is_lead { lead_protocol(team, f) } else { specialist_protocol(team, node_id, f) });
    Ok(NodeConfig {
        node: node.id.clone(),
        role_id: role.id.clone(),
        role_name: role.name.clone(),
        is_lead: node.is_lead,
        color: role.color,
        prompt,
        model: o.model.clone().or_else(|| role.model.clone()),
        effort: o.effort.clone().or_else(|| role.effort.clone()),
        permission_mode: o.permission_profile.unwrap_or(role.permission_profile).permission_mode().into(),
        strict_mcp: role.strict_mcp,
        mcp_servers: role.mcp_servers.clone(),
        mcp_refs: role.mcp_refs.clone(),
        network_allow: role.network_allow.clone(),
        deny_tools: deny,
        orch_tools: tools_for(node.is_lead),
        // The lead keeps the team moving: its turns are short (review, merge,
        // answer) and must never wait behind the specialists it unblocks.
        tier: if node.is_lead { Tier::Critical } else { o.budget_priority.unwrap_or(role.budget_priority) },
        max_concurrency: node.max_concurrency.max(1),
        turn_ceiling: role.turn_ceiling,
        downgrade: role.downgrade.clone(),
    })
}

fn role_name<'a>(roles: &'a [RoleDef], id: &'a str) -> &'a str {
    roles.iter().find(|r| r.id == id).map(|r| r.name.as_str()).unwrap_or(id)
}

fn team_context(team: &Team, me: &str, roles: &[RoleDef], f: &FeatureCtx) -> String {
    let loc = f.location();
    let docs = if loc.docs.is_app() {
        format!("{} (not saved in the repository: never commit it)", f.docs_dir())
    } else {
        format!("{} on that branch", f.docs_dir())
    };
    // Overrides the starters' "`design/` in the docs folder" (their prompts stay as stored).
    let designs = match (&loc.designs, loc.designs_with_docs()) {
        (d, _) if d.is_app() => format!(
            "\nDesigns folder: {} (not saved in the repository): design exports go there (it replaces the starters' `design/` \
             in your worktree); never commit them, hand off their absolute path, and read them there (no sync needed).",
            f.designs_dir()
        ),
        (_, true) => String::new(),
        _ => format!(
            "\nDesigns folder: {} on that branch: design exports go there instead of `design/` in the docs folder.",
            f.designs_dir()
        ),
    };
    let mut s = format!(
        "## Team\nFeature: {} ({}). Integration branch: {}. Feature docs: {docs}.{designs}\nYou are node `{me}`. \
         Nodes:",
        f.title,
        f.slug,
        f.integration_branch(),
    );
    for n in &team.nodes {
        let lead = if n.is_lead { ", lead" } else { "" };
        let you = if n.id == me { ", you" } else { "" };
        s.push_str(&format!("\n- `{}` ({}{lead}{you})", n.id, role_name(roles, &n.role_id)));
    }
    s.push_str("\nRules:");
    for (n, line) in rules::rules_text(team) {
        s.push_str(&format!("\n- `{n}`: {line}"));
    }
    s
}

fn lead_protocol(team: &Team, f: &FeatureCtx) -> String {
    let specialists: Vec<&str> = team.nodes.iter().filter(|n| !n.is_lead).map(|n| n.id.as_str()).collect();
    format!(
        "## Protocol (follow it in order)\n\
         1. Understand the brief you are given and the code.\n\
         2. {}\n\
         3. Call mcp__orch__request_spec_approval with a short summary, then end your turn. The orchestrator tells \
         you when the user approves, or what to change. You cannot create tasks before the approval.\n\
         4. Decompose the work into tasks with mcp__orch__create_task, each assigned to one node ({}) with its \
         dependencies (`depends_on`). Split by module ownership so branches don't conflict. Tasks start from an \
         up-to-date integration branch: when the approval says the base could not be brought in, call \
         mcp__orch__rebase_base before creating them.\n\
         5. Track: every report, message and user answer wakes you as a new turn (`ORCH:` notes). Never poll and \
         never wait inside a turn: when nothing is left to do now, end your turn. Answer with \
         mcp__orch__send_message. When you are told a member is stuck, unblock it: mcp__orch__team_status shows \
         everyone, mcp__orch__nudge tells a member what to do, mcp__orch__resume_agent restarts a suspended one.\n\
         6. {} Then merge it into {} with mcp__orch__merge. On a conflict the owner is told to sync and fix; merge \
         again when it reports. A task created with `plan_first` starts with a plan: approve it or send it back \
         with mcp__orch__decide_plan.\n\
         7. When every task is done and the integration branch passes its tests, call mcp__orch__request_pr. The \
         user approves {}. Once the PR is open the feature is \
         not done: you are told when CI fails or the PR falls behind or conflicts with its base. Fix it: tasks as \
         usual for CI; mcp__orch__rebase_base (from the spec step on, once every task is merged or not started) when it is behind or conflicts. Then \
         mcp__orch__request_pr again to push. The feature is done when the PR is merged.\n\
         Pull requests: {}\n\
         Most specialists run a lighter model than you: give a hard task, or one that failed a review round, \
         `model: \"opus\"` in mcp__orch__create_task (or mcp__orch__update_task before it is sent back), and a \
         mechanical task on an Opus node (re-exporting UI frames, say) `model: \"sonnet\"`.\n\
         You keep the team moving so the user only talks to you: settle what you can yourself, and send the user \
         only real decisions (product, scope, security, money) with mcp__orch__ask_user. Never ask the user a \
         question in plain text at the end of a turn: nobody reads it there. You never push and never merge with \
         git yourself.",
        write_docs_step(f),
        if specialists.is_empty() { "yourself".to_string() } else { specialists.join(", ") },
        review_step(team.review),
        f.integration_branch(),
        match &f.pr {
            Some(p) => format!("the push; the orchestrator pushes to PR #{}", p.number),
            None => "the pull request; the orchestrator pushes and opens it".into(),
        },
        match &f.pr {
            Some(p) => linked_prs_line(p),
            None => prs_line(&f.issues, f.per_issue),
        }
    )
}

/// Protocol step 2: where the lead writes the docs, and whether it commits them.
fn write_docs_step(f: &FeatureCtx) -> String {
    let docs = f.docs_dir();
    let which = "(and `ux-brief.md`, `api-contract.md` when the team has design or both backend and frontend work)";
    if f.docs_in_app() {
        format!(
            "Write `{docs}spec.md` {which} in that folder (outside your worktree, not saved in the repository). Do not \
             commit them: the orchestrator reads them there."
        )
    } else {
        format!("Write `{docs}spec.md` {which} in your worktree, and commit them with mcp__orch__commit.")
    }
}

fn review_step(mode: ReviewMode) -> &'static str {
    match mode {
        ReviewMode::SelfReview => {
            "A task reported done has been reviewed by its owner (`/code-review` with fixes, then `/simplify`); the \
             report lists what was fixed and what was left. Decide each finding left: accept it (say why), send it \
             back with mcp__orch__nudge, or, only for a product, scope or security call, ask the user (one \
             mcp__orch__ask_user per task)."
        }
        ReviewMode::Node => {
            "A task reported done is reviewed by the team's reviewer; its findings come with the report. Decide each \
             open finding: accept it (say why), send it back with mcp__orch__nudge, or, only for a product, scope or \
             security call, ask the user (one mcp__orch__ask_user per task)."
        }
        ReviewMode::None => "When a node reports a task done, review its branch.",
    }
}

fn specialist_protocol(team: &Team, me: &str, f: &FeatureCtx) -> String {
    let up = rules::reports_to(team, me).unwrap_or_else(|| "the lead".into());
    format!(
        "## How you work\n\
         - Tasks arrive as turns from the orchestrator (`ORCH: task #…`). Work only on that task, in your own \
         worktree; your branch is based on {}.\n\
         - Commit with mcp__orch__commit (not git commit). To bring in the latest integration branch, call \
         mcp__orch__sync_integration; on a conflict, fix the files and commit.\n\
         - Talk to the team with mcp__orch__send_message, hand artifacts with mcp__orch__handoff, ask reviews with \
         mcp__orch__request_review (allowed recipients are in the rules above). Ask the user with \
         mcp__orch__ask_user only when `{up}` can't answer, never in plain text at the end of a turn.\n\
         - When the task is done (tests pass, everything committed), call mcp__orch__report_done with a short \
         summary for `{up}`, then end your turn.{}\n\
         - A task that says \"plan first\": read what you need, then call mcp__orch__submit_plan and end your turn. \
         Edits are refused until `{up}` approves the plan.\n\
         - Asked to review a branch: read it (`git diff`), run `/code-review high --max-findings all` on it, then \
         call mcp__orch__submit_review with what you found. You don't change another node's branch.",
        f.integration_branch(),
        match team.review {
            ReviewMode::SelfReview => {
                " The orchestrator then has you review your own branch (`/code-review`, then `/simplify`): when it \
                 asks, commit the fixes and call mcp__orch__report_done again with what you fixed and what you left."
            }
            ReviewMode::Node => " Your branch is then reviewed by the team's reviewer; you get its findings.",
            ReviewMode::None => "",
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets;

    fn ctx() -> FeatureCtx {
        FeatureCtx {
            slug: "checkout-v2".into(),
            title: "Checkout v2".into(),
            base: "main".into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_lead_is_told_how_many_prs() {
        let (roles, t) = presets::full_stack();
        let lead = |f: FeatureCtx| compile_node(&t, "lead", &roles, &f).unwrap().prompt;
        assert!(lead(ctx()).contains("Pull requests: One PR for the feature.\n"));
        let issues = vec!["#12".to_string(), "#15".to_string()];
        let single = lead(FeatureCtx { issues: issues.clone(), ..ctx() });
        assert!(single.contains("Pull requests: One PR for the feature; it closes #12, #15."), "{single}");
        let per = lead(FeatureCtx { issues, per_issue: true, ..ctx() });
        assert!(
            per.contains("Pull requests: One PR per issue: #12, #15. Give every task its issue (create_task issue)"),
            "{per}"
        );
        assert!(per.contains("the feature is done when every issue's PR is merged."));
        assert!(!compile_node(&t, "back", &roles, &ctx()).unwrap().prompt.contains("Pull requests:"));
    }

    #[test]
    fn a_lead_on_a_linked_pr_pushes_to_it() {
        let (roles, t) = presets::full_stack();
        let pr = LinkedPr {
            number: 42,
            url: "https://github.com/o/r/pull/42".into(),
            head: "renovate/foo".into(),
            base: "main".into(),
            author: Some("renovate[bot]".into()),
        };
        let f = FeatureCtx { branch: Some("renovate/foo".into()), pr: Some(pr), ..ctx() };
        let p = compile_node(&t, "lead", &roles, &f).unwrap().prompt;
        assert!(
            p.contains(
                "Pull requests: this feature works on PR #42 (https://github.com/o/r/pull/42: `renovate/foo` → \
                 `main`, opened by renovate[bot]). The integration branch is `renovate/foo`. Never open a pull request"
            ),
            "{p}"
        );
        assert!(p.contains("The user approves the push; the orchestrator pushes to PR #42."), "{p}");
        assert!(!p.contains("pushes and opens it"));
        assert!(p.contains("{\"onto\": \"pr_head\"}"));
    }

    #[test]
    fn lead_and_specialist_configs() {
        let (roles, t) = presets::full_stack();
        let lead = compile_node(&t, "lead", &roles, &ctx()).unwrap();
        assert!(lead.is_lead);
        assert_eq!(lead.model.as_deref(), Some("opus"));
        assert_eq!(lead.tier, Tier::Critical, "the lead is never queued behind its team");
        assert!(lead.orch_tools.contains(&"merge".to_string()));
        assert!(lead.orch_tools.contains(&"request_spec_approval".to_string()));
        assert!(!lead.orch_tools.contains(&"report_done".to_string()));
        assert!(lead.prompt.contains("mcp__orch__request_spec_approval"));
        assert!(lead.prompt.contains("orch/checkout-v2/integration"));
        assert!(lead.prompt.contains("back, front, ui, ux"));
        assert!(lead.prompt.contains("`model: \"opus\"`") && lead.prompt.contains("`model: \"sonnet\"`"));

        let back = compile_node(&t, "back", &roles, &ctx()).unwrap();
        assert!(!back.is_lead);
        assert_eq!(back.permission_mode, "auto");
        assert!(back.orch_tools.contains(&"report_done".to_string()));
        assert!(!back.deny_tools.contains(&"Agent".to_string()), "/code-review runs subagents");
        let mut no_review = t.clone();
        no_review.review = crate::model::ReviewMode::None;
        assert!(compile_node(&no_review, "back", &roles, &ctx()).unwrap().deny_tools.contains(&"Agent".to_string()));
        assert!(!back.orch_tools.contains(&"merge".to_string()));
        assert!(back.deny_tools.contains(&"WebFetch".to_string()));
        assert!(back.prompt.contains("You are node `back`"));
        assert!(back.prompt.contains("summary for `lead`"));
        assert_eq!(back.model.as_deref(), Some("sonnet"), "coding agents default to Sonnet");
        assert_eq!(compile_node(&t, "ux", &roles, &ctx()).unwrap().model.as_deref(), Some("sonnet"));
        assert_eq!(compile_node(&t, "ui", &roles, &ctx()).unwrap().model.as_deref(), Some("opus"));
    }

    #[test]
    fn overrides_win() {
        let (roles, mut t) = presets::full_stack();
        let n = t.nodes.iter_mut().find(|n| n.id == "back").unwrap();
        n.overrides.model = Some("haiku".into());
        n.overrides.budget_priority = Some(Tier::Low);
        n.overrides.permission_profile = Some(crate::model::PermissionProfile::Strict);
        n.overrides.prompt_extra = Some("Prefer SQL migrations.".into());
        let c = compile_node(&t, "back", &roles, &ctx()).unwrap();
        assert_eq!(c.model.as_deref(), Some("haiku"));
        assert_eq!(c.tier, Tier::Low);
        assert_eq!(c.permission_mode, "manual");
        assert!(c.prompt.contains("Prefer SQL migrations."));
    }

    #[test]
    fn errors() {
        let (roles, t) = presets::full_stack();
        assert!(compile_node(&t, "ghost", &roles, &ctx()).is_err());
        assert!(compile_node(&t, "back", &[], &ctx()).is_err());
    }

    #[test]
    fn orch_mcp_serves_exactly_these_tools() {
        let served: Vec<String> =
            orch_mcp::tools().as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(served, ALL_TOOLS);
        assert_eq!(orch_mcp::SOLO_TOOLS, SOLO_TOOLS);
    }

    #[test]
    fn tool_sets_are_known() {
        for t in COMMON_TOOLS.iter().chain(LEAD_TOOLS).chain(SPECIALIST_TOOLS).chain(SOLO_TOOLS).chain(OVERWATCH_TOOLS)
        {
            assert!(ALL_TOOLS.contains(t), "{t}");
        }
    }
}
