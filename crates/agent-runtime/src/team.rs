//! Team runs (SPEC §4.4, J3, ADR-003/004): launching a team on a feature,
//! dispatching tasks to nodes, routing messages, the run's state machine,
//! team controls and the team tools of the orchestrator MCP server.
//!
//! - **Launch**: the team is snapshotted (`team_versions`, FR-308), a Feature
//!   and a TeamRun are stored, the integration worktree is created and the
//!   lead is created on it with the brief as its first turn. Like every
//!   autonomous turn it waits for the Governor; the lead's process starts
//!   when it is admitted ("Not started yet" until then).
//! - **Dispatch** (FR-404): a Ready task whose dependencies are done goes to a
//!   free agent of its node, or to a new one (`orch/<feature>/<node>-<n>`,
//!   branched from the integration branch, up to the node's concurrency).
//! - **Messages** (FR-403): a busy agent gets them at its next tool call
//!   (PostToolUse `additionalContext`); an idle or suspended one as a turn
//!   through the Governor.
//! - **Merges** run in the core (like commits): sandboxed git can't write the
//!   repository's git dir from a linked worktree (FR-702 known gap).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use governor::{AgentId, TurnKind};
use orch_git::commit::MergeOutcome;
use orch_protocol::{WorktreeKindSpec, now_ms};
use orch_store::{Artifact, Feature, Message, PrLink, Project, Task, TeamRun};
use orch_tasks::TaskService;
use orch_team::{FeatureCtx, RoleDef, RunState, TaskStatus, Team, rules};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rebase::BaseSync;
use crate::role::Role;
use crate::runtime::Runtime;
use crate::state::AgentState;
use crate::store::{Admission, AgentRecord, TeamSeat, TurnRow, TurnStatus};

/// Opening a Board syncs its project only if the last sync is older than this.
pub const OPEN_SYNC_AFTER_MS: u64 = 60_000;
/// The sync of one project in flight, and how its last one ended.
#[derive(Default)]
pub struct SyncGate {
    finished: std::sync::atomic::AtomicU64,
    last: std::sync::Mutex<Option<std::result::Result<orch_tasks::SyncReport, String>>>,
}

/// Settings key prefix of each project's last task sync (`tasks.last_sync.<project>`).
pub const LAST_SYNC_KEY: &str = "tasks.last_sync.";

/// What to launch (J3 step 2).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub project_id: String,
    pub team_id: String,
    /// Feature slug: new, or an existing feature of the project.
    pub slug: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub brief: String,
    /// Base of the integration branch (default: the project's base branch).
    #[serde(default)]
    pub base: Option<String>,
    /// FR-816: the run's tasks wait for off-hours ("Run off-hours" at launch).
    #[serde(default)]
    pub off_hours: bool,
    /// P4.5: started from an intake item or a planned brief.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intake: Option<crate::intake::IntakeLink>,
    /// The feature's issues as typed (`#12`, `ENG-7`, an issue URL…).
    #[serde(default)]
    pub issues: Vec<String>,
    /// One PR for the feature (default) or one per issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_mode: Option<orch_store::PrMode>,
    /// allow-launch-team-on-update-pr §5.3: work on this PR's head branch and
    /// push to it (a new feature; `base` is ignored, the PR's base is used).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<orch_store::PrLink>,
}

/// Everything about a run, loaded together.
#[derive(Clone, Debug)]
pub struct RunCtx {
    pub run: TeamRun,
    pub feature: Feature,
    pub team: Team,
    pub roles: Vec<RoleDef>,
    pub project: Project,
}

impl RunCtx {
    fn fctx(&self) -> FeatureCtx {
        FeatureCtx {
            slug: self.feature.slug.clone(),
            title: self.feature.title.clone(),
            base: self.feature.base.clone(),
            issues: self.feature.issue_refs(),
            per_issue: self.feature.pr_mode == orch_store::PrMode::PerIssue,
            docs: crate::feature_docs::FeatureDocs::of(&self.feature),
            branch: self.feature.branch.clone(),
            pr: self.feature.pr_link.as_ref().map(|l| orch_team::LinkedPr {
                number: l.number,
                url: l.url.clone(),
                head: l.head_ref.clone(),
                base: l.base_ref.clone(),
                author: l.author.clone(),
            }),
        }
    }
}

/// Builds the `gh` the GitHub task backend uses (tests pass a fake).
#[derive(Clone)]
pub struct GhFactory(pub std::sync::Arc<dyn Fn() -> Box<dyn orch_tasks::github::Gh> + Send + Sync>);

impl std::fmt::Debug for GhFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GhFactory")
    }
}

/// Who sends a message: a node (or [`rules::USER`]) and, for an agent, its id.
#[derive(Clone, Copy, Debug)]
pub struct Sender<'a>(pub &'a str, pub Option<&'a str>);

/// FR-407: a working agent silent this long gets an Inbox alert.
pub const NO_PROGRESS_MS: u64 = 15 * 60 * 1000;

/// What the watchdog found about one agent's running turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Watch {
    /// Past its role's ceiling (minutes).
    Ceiling(u32),
    /// No hook for [`NO_PROGRESS_MS`].
    Stalled,
}

/// FR-407 for one agent at `now`: what is wrong with its running turn, with
/// the turn's start (the key that makes each alert once per turn).
pub fn watchdog_check(a: &AgentRecord, now: u64) -> Option<(Watch, u64)> {
    let start = a.tracker.turn_started_ms?;
    if a.tracker.state != AgentState::Working {
        return None;
    }
    if let Some(m) = a.role.turn_ceiling_minutes
        && now.saturating_sub(start) > u64::from(m) * 60_000
    {
        return Some((Watch::Ceiling(m), start));
    }
    let last = a.last_event_at_ms.unwrap_or(start).max(start);
    // A Stop with background tasks leaves the agent idle (§3.2): a working
    // agent is in a turn of its own, whatever count its last Stop left.
    (now.saturating_sub(last) > NO_PROGRESS_MS).then_some((Watch::Stalled, start))
}

/// Longest text of the messages in one turn (the rest waits for the next one).
pub(crate) const MAX_BODY: usize = 8_000;
/// Longest message body stored: a longer one is refused, never cut.
pub(crate) const MAX_STORED: usize = 64_000;

/// F7: a text the team stores whole (a message, a plan, a task body) is
/// refused above [`MAX_STORED`], never cut; `what` names it and `way_out`
/// says where the details go instead.
pub(crate) fn check_stored(what: &str, text: &str, way_out: &str) -> Result<()> {
    let n = text.chars().count();
    if n > MAX_STORED {
        bail!("{what} too long ({n} chars, max {MAX_STORED}): {way_out}");
    }
    Ok(())
}
/// Longest text injected at a tool call.
const MAX_INJECT: usize = 3_000;
/// A message longer than this (in a turn, at a tool call, in `inbox`) is
/// shown as its first [`PREVIEW`] chars and the path of its full text.
pub(crate) const INLINE_TURN: usize = 3_000;
pub(crate) const INLINE_INJECT: usize = 1_200;
const INLINE_INBOX: usize = 6_000;
pub(crate) const PREVIEW: usize = 600;

/// The inline limit of a message handed `via` (`turn` or `inject`).
pub(crate) fn inline_cap(via: Option<&str>) -> usize {
    if via == Some("inject") { INLINE_INJECT } else { INLINE_TURN }
}

/// Where a long message's full text is written for its agent.
pub(crate) fn message_file_name(id: u64) -> String {
    format!("msg-{id}.md")
}

/// Messages rendered for one hand-over: only `included` ones are in `text`
/// (the others wait); `files` are the messages too long to show in full.
#[derive(Debug, Default)]
pub(crate) struct Rendered {
    pub text: String,
    pub included: Vec<u64>,
    pub files: Vec<(u64, std::path::PathBuf)>,
}

pub(crate) fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

pub(crate) fn str_arg<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// The `model` argument of `create_task` / `update_task`: `None` when absent,
/// `Some(None)` when empty (no task model), else the trimmed model.
fn model_arg(args: &Value) -> Result<Option<Option<String>>> {
    let Some(m) = args.get("model").and_then(Value::as_str).map(str::trim) else { return Ok(None) };
    if m.chars().any(char::is_whitespace) || m.chars().count() > 64 || m.starts_with('-') {
        bail!(
            "`model` is an alias (opus, sonnet, haiku, fable) or a model id: no spaces, no leading dash, 64 characters at most"
        );
    }
    Ok(Some(Some(m.to_string()).filter(|m| !m.is_empty())))
}

/// A panic's message (a `&str` or `String` payload), else "panic".
pub(crate) fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

pub fn agent_id_for(slug: &str, node: &str, n: u32) -> String {
    format!("{slug}-{node}-{n}")
}

/// The start point of a new integration branch (spec §3.1, `run.launched`).
struct LaunchStart {
    /// `origin/<base>` or the local `<base>`.
    point: String,
    sha: String,
    fetch_error: Option<String>,
}

/// The state a run is in or, paused or deferred, the one it resumes into.
pub fn effective(run: &TeamRun) -> RunState {
    if run.status.held() { run.resume_status.unwrap_or(run.status) } else { run.status }
}

impl Runtime {
    // ------------------------------------------------------------ loading

    pub fn run_ctx(&self, run_id: &str) -> Result<RunCtx> {
        let run = self.db.run(run_id)?.ok_or_else(|| anyhow!("no team run {run_id}"))?;
        let feature = self.db.feature(&run.feature_id)?.ok_or_else(|| anyhow!("no feature {}", run.feature_id))?;
        let (team, roles) = self
            .db
            .team_version(&run.team_scope, &run.team_id, run.team_version)?
            .ok_or_else(|| anyhow!("team {} v{} is gone", run.team_id, run.team_version))?;
        let project =
            self.db.project(&feature.project_id)?.ok_or_else(|| anyhow!("no project {}", feature.project_id))?;
        Ok(RunCtx { run, feature, team, roles, project })
    }

    /// The agents of a run (archived and killed ones left out), by id.
    pub fn run_agents(&self, run_id: &str) -> Vec<AgentRecord> {
        self.store.read(|s| {
            s.agents
                .values()
                .filter(|a| a.team.as_ref().is_some_and(|t| t.run_id == run_id))
                .filter(|a| !matches!(a.tracker.state, AgentState::Archived | AgentState::Killed))
                .cloned()
                .collect()
        })
    }

    pub(crate) fn lead_of(&self, cx: &RunCtx) -> Option<AgentRecord> {
        let lead = cx.team.lead()?.id.clone();
        self.run_agents(&cx.run.id).into_iter().find(|a| a.team.as_ref().is_some_and(|t| t.node == lead))
    }

    pub(crate) fn run_event(&self, run_id: &str, agent: Option<&str>, kind: &str, detail: Value) {
        // The tracker item the run came from has this in its history (Work, "In Orchestrator").
        if matches!(kind, "run.state" | "run.pr_opened") {
            self.work_on_run_event(run_id, kind, &detail);
        }
        self.db.add_run_event(now_ms(), run_id, agent, kind, detail);
    }

    fn tasks_of(&self, cx: &RunCtx) -> TaskService<'_> {
        self.tasks_for(&cx.project)
    }

    /// The tasks of `project` over its backend, kept across calls.
    pub fn tasks_for(&self, project: &orch_store::Project) -> TaskService<'_> {
        self.task_backends.service(&self.db, project, || self.gh_override(), || self.linear_transport())
    }

    /// Tests replace `gh` (orch-tasks' `Gh`); `None` = the real one.
    pub(crate) fn gh_override(&self) -> Option<Box<dyn orch_tasks::github::Gh>> {
        self.cfg.gh.as_ref().map(|f| (f.0)())
    }

    // ------------------------------------------------------------ run state

    /// Moves a run to `to` (checked against §6.2) and logs it on its timeline.
    pub fn set_run_state(&self, run_id: &str, to: RunState, why: &str) -> Result<TeamRun> {
        self.move_run(run_id, to, why, true)
    }

    /// A `per_issue` run's state is derived from its PRs (§3.5), not
    /// stepped through §6.2's flow: any move between its PR states, or to
    /// done, is allowed (a pause still holds, except for done).
    pub(crate) fn derive_run_state(&self, run_id: &str, to: RunState, why: &str) -> Result<TeamRun> {
        let run = self.db.run(run_id)?.ok_or_else(|| anyhow!("no team run {run_id}"))?;
        let pr_state = |s: RunState| matches!(s, RunState::Integrating | RunState::PrGate | RunState::PrOpen);
        if !pr_state(effective(&run)) || !(pr_state(to) || to == RunState::Done) {
            bail!("a {} run can't go to {to}", effective(&run));
        }
        // A merge is not held back by a pause: done at once.
        if to == RunState::Done {
            return self.move_run(run_id, to, why, false);
        }
        self.advance_inner(run_id, to, why, false)
    }

    pub(crate) fn move_run(&self, run_id: &str, to: RunState, why: &str, checked: bool) -> Result<TeamRun> {
        let mut run = self.db.run(run_id)?.ok_or_else(|| anyhow!("no team run {run_id}"))?;
        if run.status == to {
            return Ok(run);
        }
        if checked && !run.status.can_go(to) {
            bail!("a {} run can't go to {}", run.status, to);
        }
        let from = run.status;
        if to.held() && !from.held() {
            run.resume_status = Some(from);
        }
        if from.held() && !to.held() {
            run.resume_status = None;
        }
        run.status = to;
        if to.finished() {
            run.ended_at_ms = Some(now_ms());
        }
        self.db.upsert_run(&run)?;
        self.run_event(run_id, None, "run.state", json!({"from": from, "to": to, "why": why}));
        Ok(run)
    }

    /// A move the run makes by itself (a gate decided, a PR asked or
    /// opened). On a paused or deferred run it becomes the state the run
    /// resumes into, so the pause holds (its agents stay paused).
    pub(crate) fn advance_run(&self, run_id: &str, to: RunState, why: &str) -> Result<TeamRun> {
        self.advance_inner(run_id, to, why, true)
    }

    pub(crate) fn advance_inner(&self, run_id: &str, to: RunState, why: &str, checked: bool) -> Result<TeamRun> {
        let mut run = self.db.run(run_id)?.ok_or_else(|| anyhow!("no team run {run_id}"))?;
        if !run.status.held() || to.held() || to == RunState::Failed {
            return self.move_run(run_id, to, why, checked);
        }
        let from = effective(&run);
        if from == to {
            return Ok(run);
        }
        if checked && !from.can_go(to) {
            bail!("a {from} run can't go to {to}");
        }
        run.resume_status = Some(to);
        self.db.upsert_run(&run)?;
        self.run_event(run_id, None, "run.state", json!({"from": from, "to": to, "why": why, "while": run.status}));
        Ok(run)
    }

    // ------------------------------------------------------------ launch

    /// J3 steps 2–3. Returns the run; the lead waits for the Governor.
    /// Launches a run on the user's command (J3; P4.5: from an intake item
    /// or a brief, checked first and recorded after).
    pub fn launch(&self, spec: &LaunchSpec) -> Result<TeamRun> {
        let claim = self.intake_claim(&spec.project_id, spec.intake.as_ref())?;
        let run = self.launch_run(spec)?;
        // The run exists now: a failed read must not hide it (the item would stay ready).
        let slug =
            self.db.feature(&run.feature_id).ok().flatten().map_or_else(|| spec.slug.trim().to_string(), |f| f.slug);
        self.intake_started(claim, &spec.project_id, "run", &run.id, &slug);
        Ok(run)
    }

    fn launch_run(&self, spec: &LaunchSpec) -> Result<TeamRun> {
        let spec = &LaunchSpec {
            slug: spec.slug.trim().to_string(),
            base: spec.base.clone().filter(|b| !b.trim().is_empty()),
            ..spec.clone()
        };
        let project = self.db.project(&spec.project_id)?.ok_or_else(|| anyhow!("no project {}", spec.project_id))?;
        let team =
            self.db.team_in(Some(&project.id), &spec.team_id)?.ok_or_else(|| anyhow!("no team {}", spec.team_id))?;
        let roles = self.db.roles(Some(&project.id))?;
        let issues = orch_team::validate(&team, Some(&roles));
        if !issues.is_empty() {
            bail!("the team is not valid: {}", issues.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("; "));
        }
        if !orch_team::valid_slug(&spec.slug) || spec.slug == "solo" {
            bail!("invalid feature slug {:?} (a-z, 0-9, - and _)", spec.slug);
        }
        let lead = team.lead().ok_or_else(|| anyhow!("no lead"))?.clone();
        if !orch_git::valid_id(&agent_id_for(&spec.slug, &lead.id, 1))
            || team.nodes.iter().any(|n| !orch_git::valid_id(&agent_id_for(&spec.slug, &n.id, 99)))
        {
            bail!("feature slug {:?} is too long", spec.slug);
        }
        // The issues and mode, checked before anything is created.
        let repo = crate::github_issue::known_repo(&project);
        let issues = crate::issues::normalize(&spec.issues, repo.as_deref())?;
        let set_prs = !issues.is_empty() || spec.pr_mode.is_some();
        let rows = if issues.is_empty() {
            vec![]
        } else {
            crate::issues::issue_rows(self.db.work_nodes(Some(&project.id)).unwrap_or_default())
        };
        let links = crate::issues::links(&issues, &rows, repo.as_deref());
        let existing = self.db.feature_by_slug(&project.id, &spec.slug)?;
        // §5.3 step 1: a launch on a PR, checked (and the PR re-read) first.
        // F1: it always makes a new feature (a deleted one too: its old
        // worktree and docs are not the PR's).
        let mut relaunch_tip = None;
        let on_pr = match (&spec.pr, &existing) {
            (Some(_), Some(f)) => {
                let m = if f.archived {
                    format!("feature {} existed (deleted): pick another slug", spec.slug)
                } else {
                    format!("feature {} exists: pick another slug", spec.slug)
                };
                return Err(crate::pr_link::refused("slug_taken", m, json!({})));
            }
            (Some(l), None) => {
                Some((self.check_pr_launch(&project, l, spec.pr_mode == Some(orch_store::PrMode::PerIssue))?, l))
            }
            // A linked feature launched again keeps its link: its PR is re-read.
            (None, Some(f)) if f.pr_link.is_some() && self.db.runs(Some(&f.id), true)?.is_empty() => {
                if spec.pr_mode == Some(orch_store::PrMode::PerIssue) {
                    return Err(crate::pr_link::per_issue_refused(f.pr_link.as_ref().map_or(0, |l| l.number)));
                }
                self.check_pr_relaunch(&project, f)?;
                relaunch_tip = Some(self.prepare_pr_relaunch(&project, f, f.pr_link.as_ref().unwrap())?);
                None
            }
            (None, _) => None,
        };
        let now = now_ms();
        let feature = match existing {
            Some(f) => {
                if !self.db.runs(Some(&f.id), true)?.is_empty() {
                    bail!("feature {} already has a running team", f.slug);
                }
                // A deleted feature launched again comes back.
                Feature { archived: false, ..f }
            }
            None => {
                let base = spec
                    .base
                    .clone()
                    .or_else(|| project.typed_settings().base_branch)
                    .unwrap_or_else(|| project.default_branch.clone());
                Feature {
                    id: format!("{}-{}", project.id, spec.slug),
                    project_id: project.id.clone(),
                    slug: spec.slug.clone(),
                    title: if spec.title.trim().is_empty() { spec.slug.clone() } else { spec.title.trim().to_string() },
                    brief: spec.brief.trim().to_string(),
                    base,
                    integration_worktree: None,
                    allocation: None,
                    created_at_ms: now,
                    archived: false,
                    issues: vec![],
                    pr_mode: Default::default(),
                    // §3.2: the setting as it is now; later changes don't move it.
                    docs_location: Some(project.typed_settings().feature_docs.resolve(
                        &spec.slug,
                        &crate::feature_docs::app_base(&self.cfg.paths.root, &project.id, &spec.slug).to_string_lossy(),
                    )),
                    branch: None,
                    pr_link: None,
                }
            }
        };
        // A feature launched again keeps its issues unless the launch names
        // them, and its mode unless the launch gives one.
        let feature = if set_prs {
            let issues = if issues.is_empty() { feature.issues.clone() } else { links };
            Feature { issues, pr_mode: spec.pr_mode.unwrap_or(feature.pr_mode), ..feature }
        } else {
            feature
        };
        crate::issues::check_mode(feature.pr_mode, feature.issues.len())?;
        // §5.3 steps 2 and 4: the head fetched and the local branch lined up,
        // still before anything is stored; then the link, branch and base.
        let feature = match on_pr {
            // A deleted per-issue feature coming back keeps its mode.
            Some((_, l)) if feature.pr_mode == orch_store::PrMode::PerIssue => {
                return Err(crate::pr_link::per_issue_refused(l.number));
            }
            Some((mut head, sent)) => {
                self.prepare_pr_branch(&project.path, &mut head)?;
                let app = crate::feature_docs::app_base(&self.cfg.paths.root, &project.id, &feature.slug);
                crate::pr_link::linked_feature(feature, &head, sent, &app.to_string_lossy())
            }
            // The kept link follows the head fetched now (the lease fallback).
            None => match (relaunch_tip, feature.pr_link.clone()) {
                (Some(tip), Some(l)) => Feature { pr_link: Some(PrLink { head_sha_at_link: tip, ..l }), ..feature },
                _ => feature,
            },
        };
        // §3.4: the app folders exist before any agent is told about them, and
        // before anything is stored or created, so a failure leaves nothing behind.
        let loc = crate::feature_docs::FeatureDocs::of(&feature);
        loc.check_resolved().map_err(|m| anyhow!(m))?;
        crate::feature_docs::create_app_dirs(&loc)?;
        // The snapshot this run uses (FR-308). A snapshot of this version
        // taken earlier with other roles (a role edited since, or created
        // after a draft was saved) gets a new version instead of being kept.
        let mut team = team;
        let used = team.used_roles(&roles);
        while let Some((t, r)) = self.db.team_version(&team.scope, &team.id, team.version)? {
            if t == team && r == used {
                break;
            }
            team.version += 1;
        }
        self.db.save_team(&team, &roles, now)?;
        // §3.1: a new integration branch starts from a fresh `origin/<base>`
        // (a linked feature's is the PR head; an existing one is kept).
        let start = (feature.pr_link.is_none()
            && !orch_git::worktree::branch_exists(&project.path, &feature.integration_branch()))
        .then(|| self.launch_start(&project.path, &feature.base));
        // Cut first (`--no-track`), then used as it is: a crash before the
        // worktree exists leaves the branch where it should start.
        if let Some(s) = &start {
            orch_git::worktree::create_branch(&project.path, &feature.integration_branch(), &s.point)?;
        }
        let row = self.create_worktree(
            &project.path,
            &WorktreeKindSpec::Integration { feature: feature.slug.clone(), branch: feature.branch.clone() },
            Some(&feature.base),
        )?;
        let mut feature = feature;
        feature.integration_worktree = Some(row.path.clone());
        if !spec.brief.trim().is_empty() {
            feature.brief = spec.brief.trim().to_string();
        }
        self.db.upsert_feature(&feature)?;
        let run = TeamRun {
            id: format!("run-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
            team_id: team.id.clone(),
            team_scope: team.scope.clone(),
            team_version: team.version,
            feature_id: feature.id.clone(),
            status: RunState::Draft,
            resume_status: None,
            // A linked run is on its PR from the start (its state stays `spec`, D5).
            pr_url: feature.pr_link.as_ref().map(|l| l.url.clone()),
            started_at_ms: now,
            ended_at_ms: None,
            pr_number: feature.pr_link.as_ref().map(|l| l.number),
            pr: None,
            prs: vec![],
        };
        self.db.upsert_run(&run)?;
        if spec.off_hours {
            self.mark_off_hours(None, Some(&run.id), true)?;
        }
        let mut launched = json!({"team": team.id, "version": team.version, "feature": feature.slug});
        if let Some(s) = &start {
            launched["start_point"] = json!(s.point);
            launched["start_sha"] = json!(s.sha);
            if let Some(e) = &s.fetch_error {
                launched["fetch_error"] = json!(e);
            }
        }
        self.run_event(&run.id, None, "run.launched", launched);
        // §3.1.5: the lead brings the base in itself once the network is back.
        let note = start.as_ref().and_then(|s| {
            s.fetch_error.as_ref().map(|e| {
                format!(
                    "The core could not fetch origin/{} ({e}): the integration branch starts from {} as last \
                     fetched; call mcp__orch__rebase_base before creating tasks once the network is back.",
                    feature.base, s.point
                )
            })
        });
        let cx = RunCtx { run: run.clone(), feature: feature.clone(), team, roles, project };
        // A launch that fails from here ends its run: a draft left behind
        // would count as the feature's running team forever.
        match self.start_lead(&cx, &lead.id, &row, note.as_deref()) {
            Ok(()) => self.set_run_state(&run.id, RunState::Spec, "launched"),
            Err(e) => {
                let _ = self.set_run_state(&run.id, RunState::Failed, &format!("launch failed: {e:#}"));
                Err(e)
            }
        }
    }

    /// The lead of a new run, on the integration worktree, with the brief as
    /// its first turn. A feature launched again keeps its earlier agents: the
    /// new lead takes the next free number.
    /// `note`: one more line after the brief.
    fn start_lead(&self, cx: &RunCtx, lead: &str, row: &orch_store::WorktreeRow, note: Option<&str>) -> Result<()> {
        let feature = &cx.feature;
        let rec = self.add_team_agent(cx, lead, self.free_agent_number(&feature.slug, lead)?, row)?;
        let brief = match note {
            Some(n) => format!("{}\n\n{n}", self.lead_brief(cx)),
            None => self.lead_brief(cx),
        };
        self.deliver_kind(&rec.id, &brief, TurnKind::Task)?;
        Ok(())
    }

    /// Where a new integration branch starts (spec §3.1): `origin/<base>`,
    /// fetched now (under the PR watcher's guard), or as last fetched when
    /// the fetch failed; the local `<base>` when there is no such ref. No
    /// `origin` remote: no fetch.
    fn launch_start(&self, repo: &std::path::Path, base: &str) -> LaunchStart {
        let fetch_error = if orch_git::worktree::has_origin(repo) {
            self.fetch_origin(repo, base).err().map(|e| format!("{e:#}"))
        } else {
            None
        };
        let remote = format!("origin/{base}");
        let (point, sha) = match orch_git::gh::rev_sha(repo, &remote) {
            Some(sha) => (remote, sha),
            None => (base.to_string(), orch_git::gh::rev_sha(repo, base).unwrap_or_default()),
        };
        LaunchStart { point, sha, fetch_error }
    }

    /// A lead's first turn: the user's brief and what to do with it.
    fn lead_brief(&self, cx: &RunCtx) -> String {
        let feature = &cx.feature;
        let hint = crate::github_issue::brief_hint(&feature.brief, &cx.project)
            .map(|h| format!("{h}\n\n"))
            .unwrap_or_default();
        // The tracker item the run came from, and its open children (B5).
        let hint =
            format!("{}{hint}", self.source_item_hint(&cx.run.id).map(|h| format!("{h}\n\n")).unwrap_or_default());
        // §5.3.5: the PR the team works on, and that it is never replaced.
        let hint = match &feature.pr_link {
            Some(l) => format!(
                "{hint}This feature works on PR #{n} ({}): its branch {} is your integration branch. Never open a \
                 pull request; mcp__orch__request_pr pushes to PR #{n}.\n\n",
                l.url,
                l.head_ref,
                n = l.number
            ),
            None => hint,
        };
        format!(
            "ORCH: you lead the team on feature {} ({}). Brief from the user:\n\n{}\n\n{hint}Follow your protocol: write the docs in {}, {}, then call mcp__orch__request_spec_approval.",
            feature.title,
            feature.slug,
            if feature.brief.is_empty() {
                "(no brief: read the code and ask the user with mcp__orch__ask_user)"
            } else {
                &feature.brief
            },
            cx.fctx().docs_dir(),
            if cx.fctx().docs_in_app() { "do not commit them (not saved in the repository)" } else { "commit them" }
        )
    }

    /// The turn that briefs a team agent again after a fresh restart (FR-415):
    /// its seat's task, or the feature brief for a lead. `None` for a solo agent.
    pub(crate) fn brief_turn(&self, rec: &AgentRecord) -> Option<String> {
        let seat = rec.team.as_ref()?;
        let cx = self.run_ctx(&seat.run_id).ok()?;
        match seat.task.and_then(|t| self.db.task(t).ok().flatten()) {
            Some(task) => Some(self.task_turn(&cx, &task, rec, &self.branch_of(rec))),
            None if crate::runtime::is_lead(rec) => Some(self.lead_brief(&cx)),
            None => None,
        }
    }

    /// The first `n` with no agent `<slug>-<node>-<n>` yet (archived ones
    /// keep their number).
    fn free_agent_number(&self, slug: &str, node: &str) -> Result<u32> {
        (1..=99)
            .find(|k| !self.store.read(|s| s.agents.contains_key(&agent_id_for(slug, node, *k))))
            .ok_or_else(|| anyhow!("no free agent number for {node}"))
    }

    /// The branch an agent works on, as its worktree row records it.
    pub(crate) fn branch_of(&self, rec: &AgentRecord) -> String {
        self.store.read(|s| s.worktrees.get(&rec.worktree).map(|w| w.branch.clone())).unwrap_or_default()
    }

    /// The agent's own git identity file, when it has one.
    pub(crate) fn agent_gitconfig(&self, id: &str) -> Option<std::path::PathBuf> {
        Some(self.cfg.paths.agent_dir(id).join("gitconfig")).filter(|p| p.is_file())
    }

    /// Sets a task's status and what follows for its agent: back in the
    /// queue (Ready, Backlog) it loses its agent, whose seat is freed; in
    /// review or done the agent stays on record and its seat is freed.
    pub(crate) fn apply_status(&self, t: &mut Task, s: TaskStatus) {
        t.status = s;
        match s {
            TaskStatus::Ready | TaskStatus::Backlog => {
                if let Some(a) = t.agent_id.take() {
                    self.free_seat(&a, t.id);
                }
            }
            TaskStatus::Review | TaskStatus::Done => {
                if let Some(a) = &t.agent_id {
                    self.free_seat(a, t.id);
                }
            }
            TaskStatus::InProgress => {}
        }
    }

    /// Creates an agent for `node` in `worktree` (not started: its first
    /// turn starts it once the Governor admits it).
    fn add_team_agent(&self, cx: &RunCtx, node: &str, n: u32, row: &orch_store::WorktreeRow) -> Result<AgentRecord> {
        let id = agent_id_for(&cx.feature.slug, node, n);
        crate::overwatch::refuse_reserved(&id)?;
        let cfg = orch_team::compile_node(&cx.team, node, &cx.roles, &cx.fctx()).map_err(|e| anyhow!(e))?;
        let role = Role::from_node(&cfg).map_err(|e| anyhow!(e))?;
        // Refs that can't work refuse the launch now, not at the first spawn.
        self.resolve_mcp(&role, Some(&cx.project.id), false).map_err(|e| anyhow!("node {node}: {e:#}"))?;
        if self.store.read(|s| s.agents.get(&id).is_some_and(|a| a.tracker.state != AgentState::Archived)) {
            bail!("agent {id} exists");
        }
        let rec = AgentRecord {
            id: id.clone(),
            repo: row.repo.clone(),
            worktree: row.path.clone(),
            role,
            session_id: uuid::Uuid::new_v4().to_string(),
            tracker: Default::default(),
            pid: None,
            pgid: None,
            // Charged to the feature's allocation, else the project's (its id, like solo sessions).
            allocation: cx.feature.allocation.clone().unwrap_or_else(|| cx.project.id.clone()),
            tier: cfg.tier,
            created_at_ms: now_ms(),
            last_event: None,
            last_event_at_ms: None,
            spawns: 0,
            flag: None,
            trust_dialog: false,
            team: Some(TeamSeat {
                run_id: cx.run.id.clone(),
                node: node.into(),
                feature_id: cx.feature.id.clone(),
                project_id: cx.project.id.clone(),
                task: None,
            }),
            resume_failed: false,
            start_fresh: false,
            spawned_at_ms: None,
            crash_restarts: vec![],
            overwatch: false,
        };
        self.store.write(|s| s.agents.insert(id.clone(), rec.clone()))?;
        // Bind the worktree row to its agent.
        self.store.write(|s| {
            if let Some(w) = s.worktrees.get_mut(&row.path) {
                w.agent_id = Some(id.clone());
            }
        })?;
        if cx.run.status.held() {
            self.governor_act(|g, now| (g.pause_agent(&AgentId(id.clone()), now), Vec::new()));
        }
        self.run_event(&cx.run.id, Some(&id), "agent.added", json!({"node": node, "branch": row.branch}));
        Ok(rec)
    }

    /// Queues a turn carrying team messages: they are read when it ends.
    pub(crate) fn deliver_messages_turn(&self, id: &str, text: &str, messages: Vec<u64>) -> Result<String> {
        let mut turn = TurnRow::queued(id, text, TurnKind::Message, Admission::Pending);
        turn.messages = messages;
        self.deliver_row(turn)
    }

    /// Queues a turn of `kind` (delivered when the Governor admits it).
    pub(crate) fn deliver_kind(&self, id: &str, text: &str, kind: TurnKind) -> Result<String> {
        self.deliver_row(TurnRow::queued(id, text, kind, Admission::Pending))
    }

    /// Queues `turn` as it is: the delivery loop never sees it half made.
    pub(crate) fn deliver_row(&self, turn: TurnRow) -> Result<String> {
        let id = turn.agent_id.as_str();
        match self.store.read(|s| s.agents.get(id).map(|a| a.tracker.state)) {
            None => bail!("no agent {id}"),
            Some(AgentState::Archived) => bail!("agent {id} is deleted"),
            Some(_) => {}
        }
        let tid = turn.id.clone();
        self.store.write(|s| s.turns.push(turn))?;
        Ok(tid)
    }

    // ------------------------------------------------------------ the periodic pass

    /// Dispatch, message delivery and run progression for every active run
    /// (call every few seconds, off the delivery loop: a GitHub backend makes
    /// network calls).
    ///
    /// §3.6 (F9): each run's steps run apart: a panic in one is a
    /// `tick_panic {run, step, message}` event, and the other steps and runs
    /// carry on. Task-backend sync runs on its own thread (housekeeping).
    pub fn team_tick(&self) {
        self.tick_step("-", "close_delivered", || self.close_delivered());
        let runs = self.db.runs(None, true).unwrap_or_default();
        for run in runs {
            let id = run.id.as_str();
            let cx = match self.tick_step(id, "context", || self.run_ctx(id)) {
                Some(Ok(cx)) => cx,
                Some(Err(e)) => {
                    self.event("-", "team_error", json!({"run": id, "error": e.to_string()}));
                    continue;
                }
                None => continue,
            };
            // A deleted feature has no running team: a run left active under
            // it (a relaunch that didn't un-archive) would spawn seats nobody
            // sees and block every new launch on the slug.
            if cx.feature.archived {
                self.tick_step(id, "end_run", || {
                    if let Err(e) = self.end_run(id, "feature deleted") {
                        self.run_event(id, None, "team_error", json!(format!("{e:#}")));
                    }
                });
                continue;
            }
            self.tick_step(id, "dispatch", || {
                if let Err(e) = self.dispatch(&cx) {
                    self.run_event(id, None, "dispatch_error", json!(format!("{e:#}")));
                }
            });
            self.tick_step(id, "supervise", || self.supervise(&cx, now_ms()));
            self.tick_step(id, "invariant", || self.delivery_invariant(&cx, now_ms()));
            self.tick_step(id, "deliver_messages", || self.deliver_messages(&cx));
            self.tick_step(id, "progress", || {
                if let Err(e) = self.progress(&cx) {
                    self.run_event(id, None, "team_error", json!(format!("{e:#}")));
                }
            });
        }
    }

    /// Chaos suite (§3.8): makes the team-tick step `step` panic on every
    /// run until cleared with `None`.
    pub fn inject_tick_fault(&self, step: Option<&str>) {
        if let Ok(mut t) = self.tick_fault.lock() {
            *t = step.map(str::to_string);
        }
    }

    /// One step of the periodic pass under `catch_unwind` (§3.6): a panic is
    /// a `tick_panic` event (on the run's timeline, `run` "-" for none) and
    /// `None`.
    pub(crate) fn tick_step<R>(&self, run: &str, step: &str, f: impl FnOnce() -> R) -> Option<R> {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if self.tick_fault.lock().is_ok_and(|t| t.as_deref() == Some(step)) {
                panic!("injected panic in {step}");
            }
            f()
        }));
        match r {
            Ok(v) => Some(v),
            Err(p) => {
                let message = panic_message(p.as_ref());
                let detail = json!({"run": run, "step": step, "message": message});
                if run == "-" {
                    self.event("-", "tick_panic", detail);
                } else {
                    self.run_event(run, None, "tick_panic", detail);
                }
                None
            }
        }
    }

    /// A team agent's role is compiled again from its node at each start,
    /// so role edits and what the team compiles in later (tools, tier, the
    /// permission mode) reach agents created before them. On any error the
    /// role it has is kept.
    pub(crate) fn refresh_team_role(&self, id: &str) {
        let Some(seat) = self.store.read(|s| s.agents.get(id).and_then(|a| a.team.clone())) else { return };
        let Ok(cx) = self.run_ctx(&seat.run_id) else { return };
        let Ok(cfg) = orch_team::compile_node(&cx.team, &seat.node, &cx.roles, &cx.fctx()) else { return };
        let Ok(role) = Role::from_node(&cfg) else { return };
        let _ = self.store.write(|s| {
            if let Some(a) = s.agents.get_mut(id) {
                a.role = role;
                a.tier = cfg.tier;
            }
        });
    }

    /// A free agent that has run may start a task in a fresh session only
    /// when quiet. Live: idle, nothing in the background (a dev server would
    /// die with it), its pane closed, no stop under way, and no turn of its
    /// own queued, being pasted or running (a nudge, the end of its
    /// `report_done` turn). Stopped: suspended or in error with nothing
    /// queued; a turn left `Delivered` by a process that died mid-turn never ends.
    fn quiet_for_task(&self, rec: &AgentRecord) -> bool {
        let Some(l) = self.live(&rec.id) else {
            return matches!(rec.tracker.state, AgentState::Suspended | AgentState::Error)
                && !self.has_queued_turn(&rec.id);
        };
        rec.tracker.state == AgentState::Idle
            && rec.tracker.background_tasks == 0
            && rec.tracker.stop_intent == crate::state::StopIntent::None
            && !l.pty.output.is_attached()
            && !self.store.read(|s| {
                s.turns.iter().any(|t| {
                    matches!(t.status, TurnStatus::Queued | TurnStatus::Delivering | TurnStatus::Delivered)
                        && t.agent_id == rec.id
                })
            })
    }

    /// The turn that starts `t`. An agent that worked on earlier tasks of
    /// this run starts it in a fresh session: the turn lists them.
    fn task_turn(&self, cx: &RunCtx, t: &Task, rec: &AgentRecord, branch: &str) -> String {
        let up = rules::reports_to(&cx.team, &rec.team.as_ref().map(|s| s.node.clone()).unwrap_or_default())
            .unwrap_or_else(|| "the lead".into());
        let deps = if t.depends_on.is_empty() {
            String::new()
        } else {
            format!("\nIt builds on: {}.", t.depends_on.iter().map(|d| format!("T-{d}")).collect::<Vec<_>>().join(", "))
        };
        let next = if t.flow.plan_first && !t.flow.plan_approved {
            format!(
                "Plan first: read what you need, then send your plan with mcp__orch__submit_plan and end your turn. Edits are refused until `{up}` approves it."
            )
        } else {
            format!("When it is done, tested and committed, call mcp__orch__report_done for `{up}`.")
        };
        // By their `agent_id`, which Review and Done keep (`apply_status`
        // clears it only for Ready and Backlog); `tasks` is ordered by id.
        let earlier: Vec<String> = self
            .db
            .tasks(None, None, Some(&cx.run.id))
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.id != t.id && e.agent_id.as_deref() == Some(rec.id.as_str()))
            .map(|e| format!("{} ({})", e.handle(), e.status.label().to_lowercase()))
            .collect();
        let earlier = if earlier.is_empty() {
            String::new()
        } else {
            format!(
                "\nEarlier on this branch: {}. Their work is in git log; follow-ups on them may still reach you.",
                earlier.join(", ")
            )
        };
        format!(
            "ORCH: task {} (id {}): {}\n\n{}{deps}{earlier}\n\nWork in your worktree on {}. {next}",
            t.handle(),
            t.id,
            t.title,
            if t.body.trim().is_empty() {
                "(no details: ask the lead with mcp__orch__send_message if unclear)"
            } else {
                t.body.trim()
            },
            branch
        )
    }

    fn dispatch(&self, cx: &RunCtx) -> Result<()> {
        // Every state the lead may create tasks in (a PR's fixes too).
        if !cx.run.status.tasks_allowed() {
            return Ok(());
        }
        let tasks = self.db.tasks(None, None, Some(&cx.run.id))?;
        let done = |id: u64| tasks.iter().any(|t| t.id == id && t.status == TaskStatus::Done);
        let mut started = 0;
        for t in tasks.iter().filter(|t| t.status == TaskStatus::Ready && t.agent_id.is_none()) {
            let Some(node) = t.node.as_deref() else { continue };
            let Some(n) = cx.team.node(node) else { continue };
            if n.is_lead || !t.depends_on.iter().all(|d| done(*d)) {
                continue;
            }
            // A task started while the lead's rebase is stopped on a conflict
            // would sync the old history: none starts until it is done or aborted.
            if cx.feature.integration_worktree.as_deref().is_some_and(orch_git::commit::rebase_in_progress) {
                break;
            }
            let agents: Vec<AgentRecord> = self
                .run_agents(&cx.run.id)
                .into_iter()
                .filter(|a| a.team.as_ref().is_some_and(|s| s.node == node))
                .collect();
            let free: Vec<&AgentRecord> = agents
                .iter()
                .filter(|a| a.team.as_ref().is_some_and(|s| s.task.is_none()) && a.flag.is_none())
                .collect();
            // A free agent that has run starts the task in a fresh session,
            // once it is quiet (rotated below). One still busy (right after
            // `report_done` it is still in that turn) holds the task until a
            // later tick rather than opening a new seat: the seat is reused.
            let pick = free.iter().find(|a| a.never_started()).or_else(|| free.iter().find(|a| self.quiet_for_task(a)));
            let rec = match pick {
                Some(a) => (*a).clone(),
                None if !free.is_empty() => continue,
                None if (agents.len() as u32) < n.max_concurrency.max(1) => {
                    let k = self.free_agent_number(&cx.feature.slug, node)?;
                    let row = self.create_worktree(
                        &cx.project.path,
                        &WorktreeKindSpec::Team { feature: cx.feature.slug.clone(), role: node.into(), n: k },
                        Some(&cx.feature.integration_branch()),
                    )?;
                    self.add_team_agent(cx, node, k, &row)?
                }
                None => continue,
            };
            // A live idle agent is asked to suspend (§3.6: not waited for):
            // its task turn goes to the new session's process.
            if !rec.never_started()
                && let Err(e) = self.rotate_for_task(&rec.id, t)
            {
                self.event(&rec.id, "fresh_session_failed", json!({"task": t.id, "error": format!("{e:#}")}));
                continue;
            }
            self.store.write(|s| {
                if let Some(a) = s.agents.get_mut(&rec.id)
                    && let Some(seat) = a.team.as_mut()
                {
                    seat.task = Some(t.id);
                }
            })?;
            let mut task = t.clone();
            task.agent_id = Some(rec.id.clone());
            task.status = TaskStatus::InProgress;
            let branch = self.branch_of(&rec);
            task.branch = Some(branch.clone()).filter(|b| !b.is_empty());
            let out = self.tasks_of(cx).update(task.clone(), now_ms())?;
            if let Some(e) = out.remote_error {
                self.run_event(&cx.run.id, None, "task.remote_error", json!({"task": t.id, "error": e}));
            }
            self.deliver_kind(&rec.id, &self.task_turn(cx, &task, &rec, &branch), TurnKind::Task)?;
            self.run_event(
                &cx.run.id,
                Some(&rec.id),
                "task.assigned",
                json!({"task": t.id, "title": t.title, "node": node}),
            );
            started += 1;
        }
        if started > 0 && cx.run.status == RunState::Planning {
            self.set_run_state(&cx.run.id, RunState::Executing, "first task started")?;
        }
        Ok(())
    }

    /// Executing → Integrating once every task is done; the lead is told.
    fn progress(&self, cx: &RunCtx) -> Result<()> {
        if cx.run.status != RunState::Executing {
            return Ok(());
        }
        let tasks = self.db.tasks(None, None, Some(&cx.run.id))?;
        if tasks.is_empty() || tasks.iter().any(|t| t.status != TaskStatus::Done) {
            return Ok(());
        }
        self.set_run_state(&cx.run.id, RunState::Integrating, "every task is done")?;
        if let Some(lead) = self.lead_of(cx) {
            self.deliver_kind(
                &lead.id,
                &format!(
                    "ORCH: every task of {} is done and merged. Check {} (tests pass), then call mcp__orch__request_pr.",
                    cx.feature.slug,
                    cx.feature.integration_branch()
                ),
                TurnKind::Continue,
            )?;
        }
        Ok(())
    }

    /// FR-407 watchdog, for every live agent: a turn past its role's ceiling
    /// is interrupted (Esc) and the user told; a working agent with no hook
    /// for `NO_PROGRESS` gets an Inbox alert. Once per turn each.
    pub fn watchdog(&self, now: u64) {
        // Only the hits leave the store lock: (agent, run, what, turn start).
        let hits: Vec<(String, Option<String>, Watch, u64)> = self.store.read(|s| {
            s.agents
                .values()
                .filter_map(|a| {
                    let (what, start) = watchdog_check(a, now)?;
                    Some((a.id.clone(), a.team.as_ref().map(|t| t.run_id.clone()), what, start))
                })
                .collect()
        });
        let keys: std::collections::BTreeSet<String> =
            hits.iter().map(|(id, _, what, start)| format!("{id}:{start}:{what:?}")).collect();
        for (id, run, what, start) in hits {
            if self.live(&id).is_none() {
                continue;
            }
            // A retried silence is judged again only after another window.
            let retried = self.house().retried_keys.get(&format!("{id}:working_silent:{start}")).copied();
            if retried.is_some_and(|t| now.saturating_sub(t) <= NO_PROGRESS_MS)
                || !self.watchdog_once(format!("{id}:{start}:{what:?}"))
            {
                continue;
            }
            // The Overwatch: interrupted at its ceiling, no card (its turn
            // end counts the long turn, P4.4).
            if self.is_overwatch(&id) {
                if matches!(what, Watch::Ceiling(_)) {
                    let _ = self.interrupt(&id);
                }
                continue;
            }
            let (text, detail) = match what {
                Watch::Ceiling(m) => {
                    let _ = self.interrupt(&id);
                    (
                        format!("{id}: the turn ran past its {m} min ceiling and was interrupted (FR-407)"),
                        json!({"kind": "ceiling", "minutes": m}),
                    )
                }
                Watch::Stalled if self.working_silent(&id, start) => continue,
                Watch::Stalled => (
                    format!("{id}: no progress for {} min (no tool call or answer)", NO_PROGRESS_MS / 60_000),
                    json!({"kind": "stalled"}),
                ),
            };
            let mut payload = detail.clone();
            payload["action"] = json!("watchdog");
            let _ = self.add_item(Some(&id), "alert", text, payload, crate::inbox::PRIORITY_ALERT);
            if let Some(run) = run {
                self.run_event(&run, Some(&id), "watchdog", detail);
            }
        }
        // A turn that ended (or moved on) needs no key any more.
        self.watchdog_keep(&keys);
    }

    /// FR-503: syncs the remote task backend of every project with an active
    /// run or whose Board was opened in this process. A conflict keeps the
    /// remote's version and tells the user.
    pub fn sync_task_backends(&self) {
        let mut ids = std::collections::BTreeSet::new();
        for run in self.db.runs(None, true).unwrap_or_default() {
            if let Ok(Some(feature)) = self.db.feature(&run.feature_id) {
                ids.insert(feature.project_id);
            }
        }
        ids.extend(self.watched_projects.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned());
        for id in ids {
            let Ok(Some(project)) = self.db.project(&id) else { continue };
            if project.backend().kind() != "local" {
                let _ = self.sync_tasks(&project);
            }
        }
    }

    /// The Board of `project` opened: it is watched from now on (background
    /// sync), and its remote backend is synced unless it was synced less
    /// than [`OPEN_SYNC_AFTER_MS`] ago. `None` = nothing to do (local
    /// backend, or synced recently).
    pub fn open_sync(&self, project: &orch_store::Project) -> Option<Result<orch_tasks::SyncReport>> {
        if project.backend().kind() == "local" {
            return None;
        }
        self.watched_projects.lock().unwrap_or_else(|e| e.into_inner()).insert(project.id.clone());
        let at = self.last_sync(&project.id)["at_ms"].as_u64().unwrap_or(0);
        if now_ms().saturating_sub(at) < OPEN_SYNC_AFTER_MS {
            return None;
        }
        Some(self.sync_tasks(project))
    }

    /// Syncs one project's remote backend now (FR-503): conflicts (the
    /// remote won) become Inbox info items, and the outcome is kept for the
    /// Board (`last_sync`).
    ///
    /// One sync at a time per project: a call that finds one running waits
    /// for it and returns its outcome instead of starting a second pass (two
    /// passes would each create the issue of a never-pushed task).
    pub fn sync_tasks(&self, project: &orch_store::Project) -> Result<orch_tasks::SyncReport> {
        let gate =
            self.sync_gates.lock().unwrap_or_else(|e| e.into_inner()).entry(project.id.clone()).or_default().clone();
        let arrived = gate.finished.load(std::sync::atomic::Ordering::SeqCst);
        let mut last = gate.last.lock().unwrap_or_else(|e| e.into_inner());
        if gate.finished.load(std::sync::atomic::Ordering::SeqCst) != arrived
            && let Some(done) = last.clone()
        {
            return done.map_err(|e| anyhow!(e));
        }
        let r = self.sync_tasks_now(project);
        *last = Some(r.as_ref().map(Clone::clone).map_err(|e| format!("{e:#}")));
        gate.finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        r
    }

    fn sync_tasks_now(&self, project: &orch_store::Project) -> Result<orch_tasks::SyncReport> {
        let remote = match project.backend().kind() {
            "linear" => "Linear",
            _ => "GitHub",
        };
        let r = self.tasks_for(project).sync(now_ms());
        let last = match &r {
            Ok(rep) => {
                // An outcome of the digest (D12), not an Inbox item.
                for id in &rep.conflicts {
                    let task = self.db.task(*id).ok().flatten();
                    let handle = task.as_ref().map(|t| t.handle()).unwrap_or_default();
                    self.event(
                        "-",
                        "task.sync_conflict",
                        json!({"task": id, "handle": handle, "remote": remote, "project": project.id,
                               "run": task.and_then(|t| t.team_run_id), "tracker": project.backend().kind()}),
                    );
                }
                // Something moved (the unmapped states are a standing note, not a change).
                let moved = orch_tasks::SyncReport { unmapped_states: vec![], ..rep.clone() };
                if moved != orch_tasks::SyncReport::default() {
                    let mut detail = rep.summary();
                    detail["project"] = json!(project.id);
                    self.event("-", "tasks_synced", detail);
                }
                json!({"at_ms": now_ms(), "report": rep.summary(), "conflicts": rep.conflicts, "error": null})
            }
            Err(e) => {
                self.event("-", "tasks_sync_error", json!({"project": project.id, "error": format!("{e:#}")}));
                let mut prev = self.last_sync(&project.id);
                prev["error"] = json!(format!("{e:#}"));
                prev
            }
        };
        let _ = self.db.set_setting(&format!("{LAST_SYNC_KEY}{}", project.id), &last);
        r
    }

    /// The last sync of a project's remote backend: `{at_ms, report,
    /// conflicts, error}` (`null` before the first).
    pub fn last_sync(&self, project_id: &str) -> Value {
        self.db.setting(&format!("{LAST_SYNC_KEY}{project_id}")).ok().flatten().unwrap_or(json!({}))
    }

    // ------------------------------------------------------------ messages

    /// Stores a message from `from` (a node, or [`rules::USER`]) to a node
    /// or one agent, after checking the team rules. A message to a node with
    /// several agents is copied to each.
    pub fn post_message(
        &self,
        cx: &RunCtx,
        Sender(from_node, from_agent): Sender,
        to: &str,
        kind: &str,
        body: &str,
        r#ref: Value,
    ) -> Result<Vec<u64>> {
        let agents = self.run_agents(&cx.run.id);
        // `to` is a node id or an agent id of this run.
        let (to_node, to_agent) = match cx.team.node(to) {
            Some(n) => (n.id.clone(), None),
            None => {
                let a = agents.iter().find(|a| a.id == to).ok_or_else(|| {
                    anyhow!(
                        "no node or agent {to:?} in this team (nodes: {})",
                        cx.team.nodes.iter().map(|n| n.id.clone()).collect::<Vec<_>>().join(", ")
                    )
                })?;
                (a.team.as_ref().map(|s| s.node.clone()).unwrap_or_default(), Some(a.id.clone()))
            }
        };
        if !rules::can_message(&cx.team, from_node, &to_node) {
            bail!("the team rules don't let {from_node} message {to_node}");
        }
        let body = body.trim();
        if body.is_empty() {
            bail!("empty message");
        }
        // Never cut silently (F7): the sender keeps the long part in a file.
        check_stored("message", body, "put the details in a file and send its path")?;
        let recipients: Vec<Option<String>> = match to_agent {
            Some(a) => vec![Some(a)],
            None => {
                let of_node: Vec<Option<String>> = agents
                    .iter()
                    .filter(|a| a.team.as_ref().is_some_and(|s| s.node == to_node))
                    .filter(|a| Some(a.id.as_str()) != from_agent)
                    .map(|a| Some(a.id.clone()))
                    .collect();
                if of_node.is_empty() { vec![None] } else { of_node }
            }
        };
        let mut ids = vec![];
        for r in recipients {
            ids.push(self.add_run_message(cx, from_node, from_agent, &to_node, r, kind, body, r#ref.clone())?);
        }
        self.run_event(
            &cx.run.id,
            from_agent,
            "message",
            json!({"from": from_node, "to": to, "kind": kind, "body": cut(body, 300), "ids": ids}),
        );
        Ok(ids)
    }

    /// Stores one message of the run (no rules checked: callers do, or it is
    /// the orchestrator's own).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_run_message(
        &self,
        cx: &RunCtx,
        from_node: &str,
        from_agent: Option<&str>,
        to_node: &str,
        to_agent: Option<String>,
        kind: &str,
        body: &str,
        r#ref: Value,
    ) -> Result<u64> {
        self.db.add_message(&Message {
            id: 0,
            team_run_id: cx.run.id.clone(),
            from_node: from_node.into(),
            from_agent: from_agent.map(str::to_string),
            to_node: to_node.into(),
            to_agent,
            kind: kind.into(),
            body: body.into(),
            r#ref,
            created_at_ms: now_ms(),
            ..Default::default()
        })
    }

    /// Renders messages for `agent` within `budget` chars: a message over
    /// `cap` is written in full to `<agent dir>/messages/msg-<id>.md` and
    /// shown as its first [`PREVIEW`] chars and that path. Messages past the
    /// budget are left out (never "(more…)"): they wait for the next hand-over.
    pub(crate) fn render_for(&self, agent: &str, msgs: &[Message], budget: usize, cap: usize) -> Rendered {
        let dir = self.cfg.paths.agent_dir(agent).join("messages");
        let mut r = Rendered::default();
        let mut len = 0;
        for m in msgs {
            let who = m.from_agent.clone().unwrap_or_else(|| m.from_node.clone());
            let head = match m.kind.as_str() {
                "message" => format!("from {who}"),
                k => format!("{} from {who}", k.replace('_', " ")),
            };
            let long = (m.body.chars().count() > cap).then(|| dir.join(message_file_name(m.id)));
            let line = match &long {
                None => format!("\n- {head}: {}", m.body),
                Some(path) => {
                    format!("\n- {head}: {}\n  full text: {}", cut(&m.body, PREVIEW), path.display())
                }
            };
            let n = line.chars().count();
            if !r.included.is_empty() && len + n > budget {
                break;
            }
            // Written only once it is handed: a message past the budget waits.
            if let Some(path) = long {
                let full = format!("# {head} (message {})\n\n{}\n", m.id, m.body);
                if std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, full)).is_err() {
                    continue; // not handed: tried again with the next hand-over
                }
                r.files.push((m.id, path));
            }
            len += n;
            r.text.push_str(&line);
            r.included.push(m.id);
        }
        r
    }

    /// §3.5 (F6), housekeeping, the live agents filling the cap: a member
    /// with unread messages held [`crate::resources::SLOT_WAIT_MS`] for a
    /// process slot gets one: the least recently active live idle member of
    /// its run with no unread messages is suspended ([`crate::resources::slot_victim`]).
    pub(crate) fn free_slot_for_messages(&self, live: &[crate::resources::LiveAgent], cap: u32, now: u64) {
        use crate::resources::{Member, SLOT_WAIT_MS, SlotWaiter, at_cap};
        // The wait is a setting (`delivery.slot_wait_secs`), longer or shorter.
        let wait = self.secs_setting(crate::handover::SLOT_WAIT_KEY, SLOT_WAIT_MS);
        if !at_cap(live, cap) {
            return;
        }
        // Held for a process slot (a spawn held at the cap, `hold_spawn`).
        // `LiveCap` counts running turns: suspending an idle process frees none.
        let held: std::collections::BTreeSet<String> = self.with_governor(|g| {
            g.queue()
                .iter()
                .filter(|e| matches!(e.reason, governor::QueueReason::MemoryPressure { .. }))
                .map(|e| e.agent.0.clone())
                .collect()
        });
        if held.is_empty() {
            return;
        }
        let agents: Vec<AgentRecord> = self.store.read(|s| {
            s.agents.values().filter(|a| a.team.is_some() && a.tracker.state != AgentState::Archived).cloned().collect()
        });
        let run_of = |a: &AgentRecord| a.team.as_ref().map(|t| t.run_id.clone()).unwrap_or_default();
        // The waiters first: nothing more is read unless one waited long enough.
        let waiters: Vec<SlotWaiter> = agents
            .iter()
            .filter(|a| held.contains(&a.id) && self.has_queued_turn(&a.id))
            .filter_map(|a| {
                let since_ms = self.unread(a).iter().map(|m| m.created_at_ms).min()?;
                Some(SlotWaiter { id: a.id.clone(), run: run_of(a), since_ms })
            })
            .collect();
        if !waiters.iter().any(|w| now.saturating_sub(w.since_ms) >= wait) {
            return;
        }
        // Then the live members of the waiters' runs.
        let members: BTreeMap<String, Member> = agents
            .iter()
            .filter(|a| live.iter().any(|l| l.id == a.id) && waiters.iter().any(|w| w.run == run_of(a)))
            .map(|a| (a.id.clone(), Member { run: run_of(a), unread: !self.unread(a).is_empty() }))
            .collect();
        let Some((waiter, victim)) = crate::resources::slot_victim(&waiters, live, &members, cap, now, wait) else {
            return;
        };
        if self.suspend_in_background(&victim, "slot") {
            let detail = json!({"for": waiter, "suspended": victim});
            // The agent's event only: not on the run timeline (plumbing).
            self.event(&victim, "slot_freed", detail);
        }
    }

    pub(crate) fn unread(&self, rec: &AgentRecord) -> Vec<Message> {
        let Some(seat) = &rec.team else { return vec![] };
        self.db.messages(&seat.run_id, Some((&seat.node, Some(&rec.id))), true).unwrap_or_default()
    }

    /// Unread messages not handed over yet: queued (not pasted or given as
    /// context, not failed), and, `with_queued` false, not carried by a turn
    /// already queued for them. A turn being pasted always holds its own
    /// (§3.2: only while it is `Delivering`), this agent's or another's of
    /// the node (a message to the node binds to an agent only at the paste).
    fn undelivered(&self, rec: &AgentRecord, with_queued: bool) -> Vec<Message> {
        let mut msgs: Vec<Message> =
            self.unread(rec).into_iter().filter(|m| m.delivery_state() == orch_store::DeliveryState::Queued).collect();
        if msgs.is_empty() {
            return msgs;
        }
        let carried: std::collections::HashSet<u64> = self.store.read(|s| {
            s.turns
                .iter()
                .filter(|t| {
                    !t.messages.is_empty()
                        && (t.status == TurnStatus::Delivering || !with_queued && t.status == TurnStatus::Queued)
                })
                .flat_map(|t| t.messages.iter().copied())
                .collect()
        });
        msgs.retain(|m| !carried.contains(&m.id));
        msgs
    }

    /// A task of this run, by id.
    pub(crate) fn run_task(&self, cx: &RunCtx, id: u64) -> Result<Task> {
        let t = self.db.task(id)?.ok_or_else(|| anyhow!("no task {id}"))?;
        if t.team_run_id.as_deref() != Some(&cx.run.id) {
            bail!("task {id} is not part of this feature");
        }
        Ok(t)
    }

    /// FR-403 for a busy agent: its new messages as PostToolUse context,
    /// handed during the running turn `prompt_id`. They are seen once the
    /// reply is confirmed (the returned ids, [`Runtime::on_hook_ack`]).
    pub(crate) fn inject_messages(&self, rec: &AgentRecord, prompt_id: Option<&str>) -> Option<(String, Vec<u64>)> {
        // §3.2: a message turn that can't be pasted (the agent is busy, or
        // held) doesn't hold its messages back from the running turn.
        let msgs = self.undelivered(rec, true);
        if msgs.is_empty() {
            return None;
        }
        let r = self.render_for(&rec.id, &msgs, MAX_INJECT, INLINE_INJECT);
        if r.included.is_empty() {
            return None;
        }
        self.drop_carrying_turns(&r.included);
        let _ = self.db.hand_messages(&r.included, &rec.id, "inject", prompt_id, now_ms());
        self.delivery_event(&rec.id, "handed", json!({"messages": r.included, "via": "inject", "turn": prompt_id}));
        Some((format!("ORCH: {} new message(s):{}", r.included.len(), r.text), r.included))
    }

    /// Queued message turns that carry any of `ids` (injected instead) are
    /// dropped: their other messages are still queued, and the next pass
    /// builds a turn for them. A turn is never pasted with a message twice.
    /// A Governor entry the dropped turn waited on goes too when nothing
    /// else of its agent is queued (its release would run a Continue).
    fn drop_carrying_turns(&self, ids: &[u64]) {
        let held = self.store.write(|s| {
            let mut held = vec![];
            s.turns.retain(|t| {
                let drop = t.status == TurnStatus::Queued
                    && t.kind == TurnKind::Message
                    && t.messages.iter().any(|m| ids.contains(m));
                if let (true, Admission::Waiting(e)) = (drop, t.admission) {
                    held.push((t.agent_id.clone(), e));
                }
                !drop
            });
            held.retain(|(a, _)| !s.turns.iter().any(|t| &t.agent_id == a && t.status == TurnStatus::Queued));
            held
        });
        for (_, e) in held.unwrap_or_default() {
            self.governor_act(|g, now| (g.cancel(governor::EntryId(e), now), Vec::new()));
        }
    }

    /// FR-403 for idle and suspended agents: their new messages as one turn
    /// (the Governor admits it; a suspended agent is resumed for it).
    fn deliver_messages(&self, cx: &RunCtx) {
        for rec in self.run_agents(&cx.run.id) {
            let busy = matches!(
                rec.tracker.state,
                AgentState::Working | AgentState::WaitingForYou | AgentState::Queued | AgentState::Starting
            );
            // Busy: at its next tool call. Not started yet: with its first turn.
            if busy || rec.never_started() && self.has_queued_turn(&rec.id) {
                continue;
            }
            let msgs = self.undelivered(&rec, false);
            if msgs.is_empty() {
                continue;
            }
            let r = self.render_for(&rec.id, &msgs, MAX_BODY, INLINE_TURN);
            if r.included.is_empty() {
                continue;
            }
            let text = format!(
                "ORCH: {} new message(s) for you:{}\n\nAnswer with mcp__orch__send_message when needed.",
                r.included.len(),
                r.text
            );
            // Handed when this turn is pasted, seen when its prompt starts (FR-206).
            let _ = self.deliver_messages_turn(&rec.id, &text, r.included);
        }
    }

    fn has_queued_turn(&self, id: &str) -> bool {
        self.store.read(|s| s.turns.iter().any(|t| t.agent_id == id && t.status == TurnStatus::Queued))
    }

    // ------------------------------------------------------------ controls (FR-406)

    pub fn run_pause(&self, run_id: &str) -> Result<TeamRun> {
        let run = self.set_run_state(run_id, RunState::Paused, "paused by the user")?;
        for a in self.run_agents(run_id) {
            self.governor_act(|g, now| (g.pause_agent(&AgentId(a.id.clone()), now), Vec::new()));
        }
        Ok(run)
    }

    pub fn run_resume(&self, run_id: &str) -> Result<TeamRun> {
        let cur = self.db.run(run_id)?.ok_or_else(|| anyhow!("no team run {run_id}"))?;
        let to = cur.resume_status.unwrap_or(RunState::Executing);
        let run = self.set_run_state(run_id, to, "resumed by the user")?;
        for a in self.run_agents(run_id) {
            self.resume_agent(&a.id);
        }
        Ok(run)
    }

    /// Stops the team: every agent is suspended (sessions kept) and the run
    /// ends as failed ("stopped by the user"). Worktrees stay.
    pub fn run_stop(&self, run_id: &str) -> Result<TeamRun> {
        self.end_run(run_id, "stopped by the user")
    }

    /// Ends a run as failed for `why`: its agents' queued turns are dropped
    /// and the live ones suspended (sessions and worktrees kept), so nothing
    /// keeps working for a run nobody drives.
    fn end_run(&self, run_id: &str, why: &str) -> Result<TeamRun> {
        let run = self.set_run_state(run_id, RunState::Failed, why)?;
        for a in self.run_agents(run_id) {
            self.drop_queued_turns(&a.id);
            if self.live(&a.id).is_some() {
                let _ = self.suspend(&a.id);
            }
        }
        Ok(run)
    }

    /// F7: what deleting the feature does to its integration branch: the
    /// real branch, whether it is a PR's, and its commits `origin/<head>`
    /// lacks (kept on delete, D2; 0 for an unlinked feature or a merged PR).
    pub fn feature_delete_plan(&self, feature_id: &str) -> Result<Value> {
        let f = self.feature_by_id_or_slug(feature_id)?;
        let branch = f.integration_branch();
        let pr = orch_git::project::pr_branches(&self.db, &f.project_id).into_iter().find(|p| p.branch == branch);
        // `null` when the count failed: cleanup keeps the branch then, so no promise.
        let unpushed = match (self.db.project(&f.project_id)?, pr) {
            (Some(p), Some(pr)) if f.is_linked() && !pr.merged => {
                orch_git::cleanup::try_unpushed(&p.path, &branch, &f.base).map_or(Value::Null, |n| json!(n))
            }
            _ => json!(0),
        };
        Ok(json!({"branch": branch, "linked": f.is_linked(), "unpushed": unpushed}))
    }

    /// Deletes a feature: its runs end as failed ("deleted by the user"), every
    /// agent of the feature is deleted (killed, checked, archived), then the
    /// feature is archived. With `remove_worktrees`, the agents' worktrees and
    /// the integration worktree go too (unmerged work needs `discard`). Stops
    /// at the first agent whose kill can't be verified: the feature stays. A PR
    /// branch with commits its PR lacks is kept (D2, `kept`).
    pub fn delete_feature(&self, feature_id: &str, remove_worktrees: bool, discard: bool) -> Result<Value> {
        let mut f = self.db.feature(feature_id)?.ok_or_else(|| anyhow!("no feature {feature_id}"))?;
        // First the runs, so the team tick starts no new seat meanwhile.
        for run in self.db.runs(Some(feature_id), true)? {
            self.set_run_state(&run.id, RunState::Failed, "deleted by the user")?;
        }
        // Every run of the feature, ended ones too (a run that failed
        // before any outcome still holds its intake item).
        for run in self.db.runs(Some(feature_id), false)? {
            self.intake_on_run_deleted(&run.id);
        }
        let recs: Vec<(String, std::path::PathBuf)> = self.store.read(|s| {
            s.agents
                .values()
                .filter(|a| a.team.as_ref().is_some_and(|t| t.feature_id == feature_id))
                .filter(|a| a.tracker.state != AgentState::Archived)
                .map(|a| (a.id.clone(), crate::paths::real(&a.worktree)))
                .collect()
        });
        let mut agents = vec![];
        for (id, _) in &recs {
            agents.push(self.delete_agent(id, false, false)?);
        }
        // Then each worktree once, now that none of the feature's agents
        // holds it (the lead shares the integration worktree).
        let mut worktrees = vec![];
        if remove_worktrees {
            let mut paths: Vec<std::path::PathBuf> = recs.into_iter().map(|(_, wt)| wt).collect();
            paths.extend(f.integration_worktree.as_deref().map(crate::paths::real));
            paths.sort();
            paths.dedup();
            for wt in paths {
                let mut r = self.remove_worktree_report(&f.project_id, &wt, discard);
                r["path"] = json!(wt);
                worktrees.push(r);
            }
        }
        f.archived = true;
        self.db.upsert_feature(&f)?;
        // §3.4: its docs and designs kept in the app's data go with it
        // (archiving a run keeps them). A failure is reported, not fatal.
        let app_folder = match crate::feature_docs::remove_app_base(&self.cfg.paths.root, &f.project_id, &f.slug) {
            Ok(removed) => json!({"removed": removed}),
            Err(e) => json!({"error": format!("{e:#}")}),
        };
        // D2 (F7): the PR branches kept for their unpushed commits (`null`: git could not count them).
        // Only the linked feature's own integration branch: other kept branches (unmerged work) are not a PR's.
        let own = f.is_linked().then(|| f.integration_branch());
        let kept: Vec<Value> = worktrees
            .iter()
            .filter_map(|r| {
                let b = r["kept_branch"].as_str().filter(|b| own.as_deref() == Some(*b))?;
                Some(json!({"branch": b, "commits": r["kept_unpushed"]}))
            })
            .collect();
        let out = json!({"deleted": f.slug, "agents": agents, "worktrees": worktrees, "app_folder": app_folder, "kept": kept});
        self.db.audit("user", None, "feature_deleted", Some(&f.slug), "ok", out.clone())?;
        Ok(out)
    }

    /// Gives a task to another node (FR-406). Its current agent is freed.
    pub fn reassign_task(&self, task_id: u64, node: &str) -> Result<Task> {
        let mut t = self.db.task(task_id)?.ok_or_else(|| anyhow!("no task {task_id}"))?;
        let run_id = t.team_run_id.clone().ok_or_else(|| anyhow!("task {task_id} is not part of a team run"))?;
        let cx = self.run_ctx(&run_id)?;
        if cx.team.node(node).is_none() {
            bail!("no node {node} in the team");
        }
        if let Some(a) = t.agent_id.take() {
            self.free_seat(&a, task_id);
        }
        t.node = Some(node.into());
        if t.status == TaskStatus::InProgress {
            t.status = TaskStatus::Ready;
        }
        let out = self.tasks_of(&cx).update(t, now_ms())?;
        self.run_event(&run_id, None, "task.reassigned", json!({"task": task_id, "node": node}));
        Ok(out.value)
    }

    pub(crate) fn free_seat(&self, agent: &str, task: u64) {
        let _ = self.store.write(|s| {
            if let Some(a) = s.agents.get_mut(agent)
                && let Some(seat) = a.team.as_mut()
                && seat.task == Some(task)
            {
                seat.task = None;
            }
        });
        // The next task, even this one sent back, is a model boundary again.
        // (Only if the process still runs for this task: the seat may already be on the next one.)
        if let Some(l) = self.live(agent) {
            let _ = l.task.compare_exchange(
                task,
                0,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    /// Adds a node to a running team (FR-406): the team gets a new version,
    /// which the run then uses.
    pub fn add_node(&self, run_id: &str, team: &Team) -> Result<TeamRun> {
        let mut run = self.db.run(run_id)?.ok_or_else(|| anyhow!("no team run {run_id}"))?;
        if team.id != run.team_id || team.scope != run.team_scope {
            bail!("run {run_id} uses team {}", run.team_id);
        }
        let old = self.run_ctx(run_id)?;
        for n in &old.team.nodes {
            let Some(m) = team.node(&n.id) else { bail!("node {} can't be removed from a running team", n.id) };
            if m.is_lead != n.is_lead {
                bail!("the lead can't change in a running team");
            }
        }
        let roles = self.db.roles(Some(&old.project.id))?;
        let issues = orch_team::validate(team, Some(&roles));
        if !issues.is_empty() {
            bail!("the team is not valid: {}", issues.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("; "));
        }
        let mut team = team.clone();
        // Past every version snapshotted so far: an existing one is kept as
        // it was, so reusing its number would drop the new node.
        let latest = self.db.team(&team.scope, &team.id)?.map_or(0, |t| t.version);
        team.version = team.version.max(old.team.version).max(latest) + 1;
        while self.db.team_version(&team.scope, &team.id, team.version)?.is_some() {
            team.version += 1;
        }
        self.db.save_team(&team, &roles, now_ms())?;
        run.team_version = team.version;
        self.db.upsert_run(&run)?;
        self.run_event(run_id, None, "run.team_changed", json!({"version": team.version}));
        Ok(run)
    }

    // ------------------------------------------------------------ team tools

    /// The P2 tools of the orchestrator MCP server. Returns the model's text
    /// and structured data.
    pub(crate) fn team_tool(&self, rec: &AgentRecord, tool: &str, args: &Value) -> Result<(String, Value)> {
        let seat = rec.team.clone().ok_or_else(|| anyhow!("{tool} is for team agents; this is a solo session"))?;
        let cx = self.run_ctx(&seat.run_id)?;
        if cx.run.status.finished() {
            bail!("the team run is {}: nothing more to do", cx.run.status.label());
        }
        let is_lead = cx.team.is_lead(&seat.node);
        let me = seat.node.as_str();
        match tool {
            "submit_plan" | "decide_plan" | "submit_review" => self.flow_tool(&cx, rec, me, is_lead, tool, args),
            "team_status" | "nudge" | "resume_agent" => {
                if !is_lead {
                    bail!("only the lead manages the team");
                }
                self.lead_tool(&cx, tool, args)
            }
            "send_message" => {
                let to = str_arg(args, "to").ok_or_else(|| anyhow!("`to` is required"))?;
                let body = str_arg(args, "body").ok_or_else(|| anyhow!("`body` is required"))?;
                let ids = self.post_message(&cx, Sender(me, Some(&rec.id)), to, "message", body, Value::Null)?;
                Ok((format!("Sent to {to}."), json!({"ids": ids})))
            }
            "inbox" => {
                let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
                let msgs = self.db.messages(&cx.run.id, Some((me, Some(&rec.id))), !all)?;
                self.note_inbox_called(&rec.id);
                if msgs.is_empty() {
                    return Ok(("No new messages.".into(), json!([])));
                }
                // Every message in full, or its first part and its file: never "(more…)".
                let r = self.render_for(&rec.id, &msgs, usize::MAX, INLINE_INBOX);
                let unread: Vec<u64> = msgs
                    .iter()
                    .filter(|m| m.read_at_ms.is_none() && r.included.contains(&m.id))
                    .map(|m| m.id)
                    .collect();
                self.db.mark_messages(&unread, Some(&rec.id), now_ms())?;
                Ok((format!("{} message(s):{}", r.included.len(), r.text), json!(msgs)))
            }
            "list_tasks" => {
                let mine = args.get("mine").and_then(Value::as_bool).unwrap_or(false);
                let status =
                    str_arg(args, "status").map(|s| s.parse::<TaskStatus>().map_err(|e| anyhow!(e))).transpose()?;
                let tasks: Vec<Task> = self
                    .db
                    .tasks(None, None, Some(&cx.run.id))?
                    .into_iter()
                    .filter(|t| !mine || t.node.as_deref() == Some(me))
                    .filter(|t| status.is_none_or(|s| t.status == s))
                    .collect();
                if tasks.is_empty() {
                    return Ok(("No tasks.".into(), json!([])));
                }
                let lines: Vec<String> = tasks
                    .iter()
                    .map(|t| {
                        format!(
                            "- id {} {} [{}] {} → {}{}{}",
                            t.id,
                            t.handle(),
                            t.status.label(),
                            t.title,
                            t.node.as_deref().unwrap_or("unassigned"),
                            if t.depends_on.is_empty() {
                                String::new()
                            } else {
                                format!(" (after {:?})", t.depends_on)
                            },
                            t.branch.as_deref().map(|b| format!(" · {b}")).unwrap_or_default()
                        )
                    })
                    .collect();
                Ok((lines.join("\n"), json!(tasks)))
            }
            "handoff" => {
                let artifact = str_arg(args, "artifact").ok_or_else(|| anyhow!("`artifact` is required"))?;
                let to = str_arg(args, "to").ok_or_else(|| anyhow!("`to` is required"))?;
                if !rules::can_handoff(&cx.team, me, to) {
                    bail!("the team rules don't let {me} hand off to {to}");
                }
                let kind = str_arg(args, "kind").unwrap_or("doc");
                if !matches!(kind, "doc" | "design" | "build") {
                    bail!("kind is doc, design or build");
                }
                let note = str_arg(args, "note").unwrap_or("");
                // §3.4: an absolute path only inside the run's feature folders
                // kept in the app's data (canonical, so no `..` or link out).
                let loc = crate::feature_docs::FeatureDocs::of(&cx.feature);
                let abs = Some(artifact.trim()).filter(|a| a.starts_with('/'));
                // A FigCraft file may carry a `#node=` fragment, which is not part of the path.
                let app_file = abs.is_some_and(|a| {
                    crate::feature_docs::is_app_file(&loc, Path::new(orch_team::artifact::split_figcraft_node(a).0))
                });
                if kind == "design" && abs.is_some() && !app_file {
                    let dirs = loc.app_dirs();
                    if dirs.is_empty() {
                        bail!("hand off a repo path (relative to your worktree), not an absolute path");
                    }
                    bail!("an absolute path must be an existing file in {}", dirs.join(" or "));
                }
                let meta = if let Some(a) = abs.filter(|_| app_file) {
                    Some(orch_team::artifact::app_file(a))
                } else {
                    orch_team::artifact::parse(artifact)
                };
                let id = self.db.add_artifact(&Artifact {
                    id: 0,
                    feature_id: cx.feature.id.clone(),
                    team_run_id: Some(cx.run.id.clone()),
                    kind: kind.into(),
                    uri: cut(artifact, 2_000),
                    from_node: me.into(),
                    to_node: Some(to.into()),
                    note: cut(note, 2_000),
                    created_at_ms: now_ms(),
                    meta,
                })?;
                let body = if kind == "design" {
                    // Spec §3.2: the recipient gets the repo paths of every image exported so far.
                    let mut exported: Vec<String> = self
                        .db
                        .artifacts(&cx.feature.id)?
                        .iter()
                        .filter(|a| {
                            a.kind == "design"
                                && a.from_node == me
                                && a.team_run_id.as_deref() == Some(cx.run.id.as_str())
                        })
                        .filter_map(|a| crate::artifacts::meta_of(a).filter(|m| m.tool == "file").and_then(|m| m.path))
                        .collect();
                    exported.dedup();
                    let lead = cx.team.lead().map(|n| n.id.as_str()).unwrap_or("the lead");
                    crate::artifacts::design_handoff_body(artifact, note, me, lead, &exported, app_file)
                } else {
                    format!("{kind} {artifact}{}", if note.is_empty() { String::new() } else { format!(": {note}") })
                };
                self.post_message(&cx, Sender(me, Some(&rec.id)), to, "handoff", &body, json!({"artifact": id}))?;
                Ok((format!("Handed {artifact} to {to}."), json!({"artifact": id})))
            }
            "request_review" => {
                let to = str_arg(args, "to").ok_or_else(|| anyhow!("`to` is required"))?;
                if !rules::can_request_review(&cx.team, me, to) {
                    bail!("the team rules don't let {me} ask {to} for a review");
                }
                let branch = match str_arg(args, "branch") {
                    Some(b) => b.to_string(),
                    None => self.branch_of(rec),
                };
                let note = str_arg(args, "note").unwrap_or("");
                let body = format!(
                    "please review {branch}{}. Read it with `git log`/`git diff {}..{branch}` in your worktree, then reply with mcp__orch__send_message.",
                    if note.is_empty() { String::new() } else { format!(" ({note})") },
                    cx.feature.integration_branch()
                );
                self.post_message(
                    &cx,
                    Sender(me, Some(&rec.id)),
                    to,
                    "review_request",
                    &body,
                    json!({"branch": branch}),
                )?;
                Ok((format!("Review of {branch} asked from {to}."), Value::Null))
            }
            "ask_user" => {
                let q = str_arg(args, "question").ok_or_else(|| anyhow!("`question` is required"))?;
                let options: Vec<String> = args
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|s| cut(s, 200))
                    .take(8)
                    .collect();
                let id = self.question_item(rec, q, options, "ask_user", str_arg(args, "kind") != Some("fyi"), None)?;
                Ok((
                    "Asked the user; the answer comes as a new turn. Continue with other work or end your turn.".into(),
                    json!({"item": id}),
                ))
            }
            "create_task" => {
                if !is_lead {
                    bail!("only the lead creates tasks");
                }
                if !effective(&cx.run).tasks_allowed() {
                    bail!(
                        "tasks can be created once the user approves the spec (call mcp__orch__request_spec_approval first)"
                    );
                }
                let title = str_arg(args, "title").ok_or_else(|| anyhow!("`title` is required"))?;
                let node = str_arg(args, "node").ok_or_else(|| anyhow!("`node` is required"))?;
                let n = cx.team.node(node).ok_or_else(|| anyhow!("no node {node} in the team"))?;
                if n.is_lead {
                    bail!("assign tasks to the specialists; the lead's own work needs no task");
                }
                let deps: Vec<u64> = args
                    .get("depends_on")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_u64)
                    .collect();
                let run_tasks = self.db.tasks(None, None, Some(&cx.run.id))?;
                for d in &deps {
                    if !run_tasks.iter().any(|t| t.id == *d) {
                        bail!("depends_on: no task {d} in this feature");
                    }
                }
                let status = match str_arg(args, "status") {
                    None => TaskStatus::Ready,
                    Some(s) => match s.parse::<TaskStatus>().map_err(|e| anyhow!(e))? {
                        s @ (TaskStatus::Ready | TaskStatus::Backlog) => s,
                        _ => bail!("a new task is ready or backlog"),
                    },
                };
                let model = model_arg(args)?.flatten();
                let issue = str_arg(args, "issue").map(|i| self.feature_issue(&cx, i)).transpose()?;
                let mut t = Task::new(&cx.project.id, "", title, now_ms());
                t.title = cut(title, 200);
                // Stored whole (F7): a body too long to keep is refused, never cut.
                let body = str_arg(args, "body").unwrap_or("");
                check_stored("task body", body, "put the details in a feature doc and name it in the body")?;
                t.body = body.to_string();
                t.node = Some(node.into());
                t.depends_on = deps;
                t.status = status;
                t.feature_id = Some(cx.feature.id.clone());
                t.team_run_id = Some(cx.run.id.clone());
                t.flow.plan_first = args.get("plan_first").and_then(Value::as_bool).unwrap_or(false);
                t.flow.model = model;
                t.issue = issue;
                let out = self.tasks_of(&cx).create(t)?;
                let t = out.value;
                // Written back as a sub-issue of the item the run came from (contract §5).
                if t.external_id.is_some()
                    && let Ok(Some(src)) = self.db.work_node_of_run(&cx.run.id)
                {
                    self.wb_spawn(&cx.project.id, &src.node_id, crate::writeback::WbOp::TeamTask { task: t.id });
                }
                self.run_event(
                    &cx.run.id,
                    Some(&rec.id),
                    "task.created",
                    json!({"task": t.id, "title": t.title, "node": node}),
                );
                let warn = out
                    .remote_error
                    .map(|e| format!(" (the task backend failed: {e}; it retries)"))
                    .unwrap_or_default();
                Ok((format!("Created task id {} ({}) for {node}{warn}.", t.id, t.handle()), json!(t)))
            }
            "update_task" => {
                let id = args.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("`id` is required"))?;
                let mut t = self.run_task(&cx, id)?;
                if !is_lead && t.node.as_deref() != Some(me) {
                    bail!("you can only update your own tasks");
                }
                // Validated before any change (a reassignment below is written at once).
                let model = model_arg(args)?;
                let issue = match args.get("issue").and_then(Value::as_str) {
                    None => None,
                    Some(_) if !is_lead => bail!("only the lead sets a task's issue"),
                    Some(i) if i.trim().is_empty() => Some(None),
                    Some(i) => Some(Some(self.feature_issue(&cx, i)?)),
                };
                if let Some(node) = str_arg(args, "node") {
                    if !is_lead {
                        bail!("only the lead reassigns tasks");
                    }
                    t = self.reassign_task(id, node)?;
                }
                if let Some(p) = args.get("plan_first").and_then(Value::as_bool) {
                    if !is_lead {
                        bail!("only the lead asks for a plan first");
                    }
                    t.flow.plan_first = p;
                }
                if let Some(m) = model {
                    if !is_lead {
                        bail!("only the lead sets a task's model");
                    }
                    t.flow.model = m;
                }
                if let Some(i) = issue {
                    t.issue = i;
                }
                if let Some(s) = str_arg(args, "status") {
                    let s: TaskStatus = s.parse().map_err(|e: String| anyhow!(e))?;
                    if s == TaskStatus::Done && !is_lead {
                        bail!("the lead marks tasks done when it merges them: call mcp__orch__report_done");
                    }
                    self.apply_status(&mut t, s);
                }
                let svc = self.tasks_of(&cx);
                let mut t = svc.update(t, now_ms())?.value;
                if let Some(n) = str_arg(args, "notes") {
                    t = svc.note(id, me, &cut(n, 4_000), now_ms())?.value;
                }
                self.run_event(&cx.run.id, Some(&rec.id), "task.updated", json!({"task": id, "status": t.status}));
                Ok((format!("Task {} is {}.", t.handle(), t.status.label()), json!(t)))
            }
            "report_done" => {
                if is_lead {
                    bail!("the lead finishes with mcp__orch__request_pr");
                }
                let summary = str_arg(args, "summary").ok_or_else(|| anyhow!("`summary` is required"))?;
                let id = args
                    .get("task")
                    .and_then(Value::as_u64)
                    .or(seat.task)
                    .ok_or_else(|| anyhow!("you have no current task"))?;
                let mut t = self.db.task(id)?.ok_or_else(|| anyhow!("no task {id}"))?;
                if t.node.as_deref() != Some(me) || t.team_run_id.as_deref() != Some(&cx.run.id) {
                    bail!("task {id} is not yours");
                }
                let st = orch_git::git(&rec.worktree, &["status", "--porcelain"])?;
                if !st.trim().is_empty() {
                    bail!("you have uncommitted changes: commit them with mcp__orch__commit first");
                }
                // The head the lead merges in per_issue mode: the branch may
                // move on with the owner's next task before the merge.
                t.reported_sha = orch_git::gh::rev_sha(&rec.worktree, "HEAD");
                if let Some(text) = self.review_first(&cx, rec, me, &mut t, args)? {
                    return Ok((text, Value::Null));
                }
                self.apply_status(&mut t, TaskStatus::Review);
                let svc = self.tasks_of(&cx);
                svc.update(t.clone(), now_ms())?;
                svc.note(id, me, &cut(summary, 4_000), now_ms())?;
                let up = rules::reports_to(&cx.team, me).unwrap_or_else(|| "lead".into());
                let branch = t.branch.clone().unwrap_or_default();
                self.post_message(
                    &cx,
                    Sender(me, Some(&rec.id)),
                    &up,
                    "report",
                    &format!(
                        "task id {id} ({}) is done on {branch}: {}{}",
                        t.title,
                        cut(summary, 2_000),
                        t.flow.review.as_ref().map(crate::flow::render_review).unwrap_or_default()
                    ),
                    json!({"task": id, "branch": branch}),
                )?;
                self.run_event(&cx.run.id, Some(&rec.id), "task.reported", json!({"task": id}));
                Ok((format!("Reported task {id} to {up}. End your turn; the next task comes by itself."), Value::Null))
            }
            "sync_integration" => {
                if is_lead {
                    bail!("you are on the integration branch");
                }
                let integ = cx.feature.integration_branch();
                let r = orch_git::commit::merge_into_worktree(
                    &rec.worktree,
                    &integ,
                    None,
                    &format!("Merge {integ} into {}", rec.id),
                    self.agent_gitconfig(&rec.id).as_deref(),
                    false,
                )?;
                self.touch_worktree(&rec.worktree);
                self.run_event(&cx.run.id, Some(&rec.id), "git.sync", json!(r));
                let _ =
                    self.db.audit(&format!("agent:{}", rec.id), Some(&rec.id), "merge", Some(&integ), "ok", json!(r));
                Ok((
                    match &r {
                        MergeOutcome::Merged { sha } => format!("Merged {integ} ({}).", &sha[..sha.len().min(12)]),
                        MergeOutcome::UpToDate => "Already up to date.".into(),
                        MergeOutcome::Conflict { files, .. } => format!(
                            "Conflicts in {}. Fix them (remove the markers), then call mcp__orch__commit to conclude the merge.",
                            files.join(", ")
                        ),
                    },
                    json!(r),
                ))
            }
            "rebase_base" => {
                if !is_lead {
                    bail!("only the lead rebases the integration branch");
                }
                self.rebase_base(&cx, rec, args)
            }
            "merge" => {
                if !is_lead {
                    bail!("only the lead merges into the integration branch");
                }
                let branch = str_arg(args, "branch").ok_or_else(|| anyhow!("`branch` is required"))?;
                let prefix = format!("orch/{}/", cx.feature.slug);
                if !branch.starts_with(&prefix)
                    || branch == cx.feature.integration_branch()
                    || branch.starts_with(&format!("{prefix}issue/"))
                {
                    bail!("only branches of this feature ({prefix}<node>-<n>) can be merged here");
                }
                let per_issue = cx.feature.pr_mode == orch_store::PrMode::PerIssue;
                let task_id = args.get("task").and_then(Value::as_u64);
                if per_issue && task_id.is_none() {
                    bail!(
                        "`task` is required: with one PR per issue, each merge belongs to the PR of its task's issue"
                    );
                }
                // The review gate holds without `task` too: a branch whose task
                // is under review is not merged.
                let gated: Vec<Task> = match args.get("task").and_then(Value::as_u64) {
                    Some(id) => self.db.task(id)?.into_iter().collect(),
                    None => self
                        .db
                        .tasks(None, None, Some(&cx.run.id))?
                        .into_iter()
                        .filter(|t| t.branch.as_deref() == Some(branch) && t.flow.reviewing)
                        .collect(),
                };
                if let Some(why) = gated.iter().find_map(|t| self.review_missing(&cx, t)) {
                    bail!("{why}");
                }
                // A task of another run is refused before anything is merged:
                // its id would go into the merge commit's `Orch-Task` trailer.
                let task_row = task_id.map(|id| self.run_task(&cx, id)).transpose()?;
                // per_issue: one merge = one task, its reported head (spec §3.2).
                let at = match task_row.filter(|_| per_issue) {
                    None => None,
                    Some(t) => {
                        if t.branch.as_deref().is_some_and(|b| b != branch) {
                            bail!("task {} is on {}, not {branch}", t.handle(), t.branch.unwrap_or_default());
                        }
                        let handle = t.handle();
                        let sha = t.reported_sha.clone().ok_or_else(|| {
                            anyhow!(
                                "task {handle} has not been reported yet: merge it once its owner calls report_done"
                            )
                        })?;
                        // An earlier task of the branch, not merged yet, would come in
                        // with this one: its work would be attributed to this task.
                        let earlier = self.db.tasks(None, None, Some(&cx.run.id))?.into_iter().find(|o| {
                            o.id != t.id
                                && o.branch.as_deref() == Some(branch)
                                && o.reported_sha.as_deref().is_some_and(|s| {
                                    s != sha
                                        && orch_git::cleanup::is_merged(&rec.worktree, s, &sha)
                                        && !orch_git::cleanup::is_merged(&rec.worktree, s, "HEAD")
                                })
                        });
                        if let Some(o) = earlier {
                            bail!(
                                "merge {} first: its reported work is under {handle}'s and is not merged yet",
                                o.handle()
                            );
                        }
                        Some(sha)
                    }
                };
                let message = match task_id {
                    Some(id) => crate::issues::with_trailer(&format!("Merge {branch}"), "Orch-Task", &id.to_string()),
                    None => format!("Merge {branch}"),
                };
                let r = orch_git::commit::merge_into_worktree(
                    &rec.worktree,
                    branch,
                    at.as_deref(),
                    &message,
                    self.agent_gitconfig(&rec.id).as_deref(),
                    true,
                );
                let (decision, detail) = match &r {
                    Ok(o) => ("ok", json!(o)),
                    Err(e) => ("failed", json!({"error": format!("{e:#}")})),
                };
                let _ = self.db.audit(
                    &format!("agent:{}", rec.id),
                    Some(&rec.id),
                    "merge",
                    Some(branch),
                    decision,
                    detail.clone(),
                );
                self.run_event(
                    &cx.run.id,
                    Some(&rec.id),
                    "git.merge",
                    json!({"branch": branch, "into": cx.feature.integration_branch(), "result": detail}),
                );
                self.touch_worktree(&rec.worktree);
                let r = r?;
                let task = args.get("task").and_then(Value::as_u64).map(|id| self.db.task(id)).transpose()?.flatten();
                if let Some(t) = &task
                    && t.team_run_id.as_deref() != Some(&cx.run.id)
                {
                    bail!("task {} is not part of this feature", t.id);
                }
                match (&r, task) {
                    (MergeOutcome::Conflict { files, .. }, task) => {
                        // Back to the owner (FR-405).
                        let owner = self.run_agents(&cx.run.id).into_iter().find(|a| self.branch_of(a) == branch);
                        if let Some(o) = &owner {
                            self.post_message(
                                &cx,
                                Sender(me, Some(&rec.id)),
                                &o.id,
                                "message",
                                &format!(
                                    "merging {branch} into {} conflicts in {}. Call mcp__orch__sync_integration, fix the conflicts, commit, then report again.",
                                    cx.feature.integration_branch(),
                                    files.join(", ")
                                ),
                                json!({"branch": branch, "files": files}),
                            )?;
                        }
                        if let Some(mut t) = task {
                            t.status = TaskStatus::InProgress;
                            // The owner works on it again: no new task meanwhile.
                            if let (Some(o), Some(a)) = (&owner, &t.agent_id)
                                && o.id == *a
                            {
                                let tid = t.id;
                                self.store.write(|s| {
                                    if let Some(seat) = s.agents.get_mut(a).and_then(|x| x.team.as_mut())
                                        && seat.task.is_none()
                                    {
                                        seat.task = Some(tid);
                                    }
                                })?;
                            }
                            self.tasks_of(&cx).update(t, now_ms())?;
                        }
                        Ok((
                            format!(
                                "Conflicts in {}: nothing was merged. {} was told to sync and fix.",
                                files.join(", "),
                                owner.map(|o| o.id).unwrap_or_else(|| "The owner (not found)".into())
                            ),
                            json!(r),
                        ))
                    }
                    (MergeOutcome::Merged { .. } | MergeOutcome::UpToDate, Some(mut t)) => {
                        self.apply_status(&mut t, TaskStatus::Done);
                        self.tasks_of(&cx).update(t.clone(), now_ms())?;
                        self.run_event(&cx.run.id, Some(&rec.id), "task.done", json!({"task": t.id}));
                        Ok((format!("Merged {branch}; task {} is done.", t.handle()), json!(r)))
                    }
                    (MergeOutcome::Merged { .. }, None) => Ok((format!("Merged {branch}."), json!(r))),
                    (MergeOutcome::UpToDate, None) => Ok((format!("{branch} is already merged."), json!(r))),
                }
            }
            "request_spec_approval" => {
                if !is_lead {
                    bail!("only the lead asks for the spec gate");
                }
                if !matches!(effective(&cx.run), RunState::Spec | RunState::Draft) {
                    bail!("the spec gate is for a run in spec (this one is {})", effective(&cx.run).label());
                }
                let summary = str_arg(args, "summary").ok_or_else(|| anyhow!("`summary` is required"))?;
                let loc = crate::feature_docs::FeatureDocs::of(&cx.feature);
                // Docs kept in the app's data are never committed; the worktree
                // (code) must still be clean.
                let st = orch_git::git(&rec.worktree, &["status", "--porcelain"])?;
                if !st.trim().is_empty() {
                    bail!(
                        "{}",
                        if loc.docs.is_app() {
                            "commit your changes with mcp__orch__commit first (the docs stay uncommitted)"
                        } else {
                            "commit the docs with mcp__orch__commit first"
                        }
                    );
                }
                let docs = crate::feature_docs::feature_docs(&loc, &rec.worktree);
                if docs.is_empty() {
                    bail!("no docs in {}: write spec.md first", FeatureCtx::docs_dir(&cx.fctx()));
                }
                let id = self.add_item(
                    Some(&rec.id),
                    "gate",
                    format!("Spec gate · {}: {}", cx.feature.slug, cut(summary, 200)),
                    json!({"action": "spec_approval", "run": cx.run.id, "feature": cx.feature.slug, "feature_id": cx.feature.id,
                           "summary": cut(summary, 4_000), "docs": docs, "worktree": rec.worktree,
                           "branch": cx.feature.integration_branch(),
                           "doc_lines": crate::feature_docs::doc_lines(&loc, &rec.worktree, &docs)}),
                    crate::inbox::PRIORITY_GATE,
                )?;
                self.advance_run(&cx.run.id, RunState::SpecGate, "spec gate asked")?;
                let _ = self.db.audit(
                    &format!("agent:{}", rec.id),
                    Some(&rec.id),
                    "spec_gate",
                    Some(&cx.feature.slug),
                    "pending",
                    json!({"item": id}),
                );
                Ok((
                    "The spec gate is waiting for the user. End your turn now; you will be told the decision.".into(),
                    json!({"item": id}),
                ))
            }
            other => Err(anyhow!("unknown tool {other:?}")),
        }
    }

    // ------------------------------------------------------------ gate follow-ups

    /// The user decided the spec gate (FR-704).
    pub(crate) fn spec_decided(&self, payload: &Value, agent: Option<&str>, approved: bool, message: Option<&str>) {
        let Some(run_id) = payload.get("run").and_then(Value::as_str) else { return };
        if approved {
            // §3.2: the base sync needs the network: the decision returns at
            // once, the run stays `spec_gate` until the sync is done. A linked
            // feature (its branch is the PR head) or a repository with no
            // `origin` has nothing to bring in.
            let cx = match self.run_ctx(run_id) {
                Ok(cx) => cx,
                Err(e) => return self.event("-", "team_error", json!({"run": run_id, "error": e.to_string()})),
            };
            let me = self.me.upgrade();
            if let Some(me) =
                me.filter(|_| cx.feature.pr_link.is_none() && orch_git::worktree::has_origin(&cx.project.path))
            {
                // Marked before the thread: the startup reconcile leaves it to the thread.
                self.base_syncing.lock().unwrap_or_else(|e| e.into_inner()).insert(run_id.to_string());
                let agent = agent.map(str::to_string);
                std::thread::spawn(move || {
                    let sync = me.base_sync(&cx);
                    me.base_syncing.lock().unwrap_or_else(|e| e.into_inner()).remove(&cx.run.id);
                    me.spec_approved(&cx, agent.as_deref(), sync);
                });
            } else {
                self.spec_approved(&cx, agent, BaseSync::UpToDate);
            }
            return;
        }
        let r = {
            let in_app = self.run_ctx(run_id).is_ok_and(|cx| cx.fctx().docs_in_app());
            self.advance_run(run_id, RunState::Spec, "spec sent back").map(|_| {
                format!(
                    "ORCH: the user did not approve the spec.{} Revise the docs, {}and call mcp__orch__request_spec_approval again.",
                    message.map(|m| format!(" They said: {m}")).unwrap_or_default(),
                    if in_app { "" } else { "commit, " }
                )
            })
        };
        match (r, agent) {
            (Ok(text), Some(a)) => {
                let _ = self.deliver_user(a, &text);
            }
            (Err(e), _) => self.event("-", "team_error", json!({"run": run_id, "error": e.to_string()})),
            _ => {}
        }
    }

    /// A team agent's `request_pr` is refused before the run can reach its PR
    /// gate (a PR opened from the spec step would leave the run behind).
    pub(crate) fn pr_allowed(&self, rec: &AgentRecord) -> Result<()> {
        let Some(seat) = &rec.team else { return Ok(()) };
        let run = self.db.run(&seat.run_id)?.ok_or_else(|| anyhow!("no team run {}", seat.run_id))?;
        let eff = effective(&run);
        if !matches!(eff, RunState::PrGate | RunState::PrOpen) && !eff.can_go(RunState::PrGate) {
            bail!("the pull request comes once the tasks are merged (this run is {})", eff.label());
        }
        Ok(())
    }

    /// A team lead asked for the PR: the run is at its PR gate (an update
    /// of an open PR leaves the run `pr_open`).
    pub(crate) fn pr_requested(&self, agent: &str) {
        if let Some(seat) = self.store.read(|s| s.agents.get(agent).and_then(|a| a.team.clone()))
            && self.db.run(&seat.run_id).ok().flatten().is_some_and(|r| effective(&r) != RunState::PrOpen)
        {
            let _ = self.advance_run(&seat.run_id, RunState::PrGate, "pull request asked");
        }
    }

    /// A team lead's PR gate was declined.
    /// In `per_issue` mode the run follows its other PRs and gates.
    pub(crate) fn pr_declined(&self, agent: &str, gate: u64) {
        let Some(seat) = self.store.read(|s| s.agents.get(agent).and_then(|a| a.team.clone())) else { return };
        let per_issue = self.run_ctx(&seat.run_id).is_ok_and(|cx| cx.feature.pr_mode == orch_store::PrMode::PerIssue);
        if per_issue {
            let _ = self.reevaluate_run_prs(&seat.run_id, Some(gate));
        } else {
            let _ = self.advance_run(&seat.run_id, RunState::Integrating, "pull request declined");
        }
    }

    /// Run summaries for the UI and orchd.
    pub fn runs_json(&self) -> Value {
        let runs = self.db.runs(None, false).unwrap_or_default();
        // One read for the features of every run (their `prs_view`).
        let features: BTreeMap<String, Feature> =
            self.db.features(None).unwrap_or_default().into_iter().map(|f| (f.id.clone(), f)).collect();
        let gates = self.pr_gates(true);
        let mut by_feature: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for r in runs.iter().take(50) {
            let agents: Vec<Value> = self
                .run_agents(&r.id)
                .into_iter()
                .map(|a| json!({"id": a.id, "node": a.team.as_ref().map(|s| s.node.clone()), "state": a.tracker.state, "task": a.team.as_ref().and_then(|s| s.task)}))
                .collect();
            by_feature.entry(r.feature_id.clone()).or_default().push(json!({"run": match features.get(&r.feature_id) {
                    Some(f) => Self::run_value(r, f, gates.get(&r.id).map_or(&[], Vec::as_slice)),
                    None => self.run_value_of(r),
                }, "agents": agents}));
        }
        json!(by_feature)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::runtime::tests::test_runtime;
    use orch_git::fixtures::scratch_repo;
    use orch_protocol::{InboxDecision, McpMsg};
    use std::sync::Arc;

    /// Waits (at most 20 s) for `run` to leave `spec_gate` after an approval:
    /// with an `origin`, the base sync runs on a thread first (spec §3.2.8).
    pub(crate) fn wait_planned(rt: &Runtime, run: &str) {
        wait("the approval to move the run on", || {
            rt.db.run(run).unwrap().map(|r| effective(&r)) != Some(RunState::SpecGate)
        });
    }

    /// Polls `f` every 20 ms, failing after 20 s.
    pub(crate) fn wait(what: &str, f: impl Fn() -> bool) {
        let t = std::time::Instant::now();
        while !f() {
            assert!(t.elapsed() < std::time::Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The first pending gate.
    pub(crate) fn pending_gate(rt: &Runtime) -> Option<orch_store::InboxItem> {
        rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned())
    }

    /// §3.6 (F9): a panic in one step of a run is a `tick_panic` event, and
    /// the run's other steps carry on (here: delivery), so do later ticks.
    #[test]
    fn a_panic_in_one_step_never_stops_delivery() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let run = approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        rt.store
            .write(|s| {
                for t in s.turns.iter_mut().filter(|t| t.agent_id == lead) {
                    t.status = TurnStatus::Done;
                }
                let a = s.agents.get_mut(lead).unwrap();
                a.spawns = 1;
                a.tracker.state = AgentState::Idle;
            })
            .unwrap();
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "a question"}));
        rt.inject_tick_fault(Some("dispatch"));
        rt.team_tick();
        rt.inject_tick_fault(None);
        let ev = rt.db.last_run_event(&run.id, "tick_panic").unwrap().expect("tick_panic");
        assert_eq!((ev.detail["run"].as_str(), ev.detail["step"].as_str()), (Some(run.id.as_str()), Some("dispatch")));
        assert!(ev.detail["message"].as_str().unwrap().contains("injected panic"));
        assert!(
            rt.store.read(|s| s.turns.iter().any(|t| t.agent_id == lead && !t.messages.is_empty())),
            "delivery ran after the panic"
        );
        rt.team_tick();
        let panics = rt.db.run_events(&run.id, 500).unwrap().into_iter().filter(|e| e.kind == "tick_panic").count();
        assert_eq!(panics, 1, "the next tick runs every step");
        // A panic outside a run.
        assert_eq!(rt.tick_step("-", "watchdog", || -> u8 { panic!("boom") }), None);
        assert_eq!(rt.tick_step("-", "watchdog", || 7), Some(7));
    }

    /// §3.2: a message carried by a turn that can't be pasted yet is injected
    /// at the agent's next tool call (and that turn dropped, never pasted
    /// with it again); a turn being pasted keeps its messages.
    #[test]
    fn a_message_in_a_queued_turn_is_injected_but_not_one_being_pasted() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        rt.store
            .write(|s| {
                for t in s.turns.iter_mut().filter(|t| t.agent_id == lead) {
                    t.status = TurnStatus::Done;
                }
                let a = s.agents.get_mut(lead).unwrap();
                a.spawns = 1;
                a.tracker.state = AgentState::Idle;
            })
            .unwrap();
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "first"}));
        rt.team_tick();
        let carrying = |rt: &Runtime| -> Vec<TurnRow> {
            rt.store
                .read(|s| s.turns.iter().filter(|t| t.agent_id == lead && !t.messages.is_empty()).cloned().collect())
        };
        assert_eq!(carrying(&rt).len(), 1);
        let lrec = rt.store.read(|s| s.agents[lead].clone());
        let (text, ids) = rt.inject_messages(&lrec, Some("p1")).expect("injected past its queued turn");
        assert!(text.contains("first"));
        assert!(carrying(&rt).is_empty(), "its turn is dropped: never pasted twice");
        assert_eq!(ids.len(), 1);
        // A turn being pasted holds its messages.
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "second"}));
        rt.team_tick();
        rt.store
            .write(|s| {
                let t = s.turns.iter_mut().find(|t| t.agent_id == lead && !t.messages.is_empty()).unwrap();
                t.status = TurnStatus::Delivering;
            })
            .unwrap();
        assert!(rt.inject_messages(&lrec, Some("p1")).is_none());
    }

    /// F7: a task body is stored whole; one too long to keep is refused.
    #[test]
    fn a_task_body_is_stored_whole_or_refused() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let lead = "fx-lead-1";
        let body = format!("{}THE END", "x".repeat(9_000));
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back", "body": body}));
        let t = rt.db.tasks(None, None, None).unwrap().into_iter().find(|t| t.title == "API").unwrap();
        assert_eq!(t.body, body);
        let huge = "x".repeat(MAX_STORED + 1);
        let (err, msg) = call(&rt, lead, "create_task", json!({"title": "Big", "node": "back", "body": huge}));
        assert!(err && msg.contains("too long"), "{msg}");
    }

    fn old_messages(rt: &Runtime) {
        rt.db.write(|tx| Ok(tx.execute("UPDATE messages SET created_at_ms = 1", [])?)).unwrap();
    }

    fn delivery_items(rt: &Runtime) -> Vec<orch_store::InboxItem> {
        rt.store.read(|s| s.inbox.iter().filter(|i| i.kind == "delivery").cloned().collect())
    }

    fn open_delivery_items(rt: &Runtime) -> Vec<orch_store::InboxItem> {
        delivery_items(rt).into_iter().filter(|i| i.open()).collect()
    }

    fn idle(rt: &Runtime, id: &str) {
        rt.store
            .write(|s| {
                for t in s.turns.iter_mut().filter(|t| t.agent_id == id) {
                    t.status = TurnStatus::Done;
                }
                let a = s.agents.get_mut(id).unwrap();
                a.spawns = 1;
                a.tracker.state = AgentState::Idle;
            })
            .unwrap();
    }

    /// §3.7: an unread message over 10 min with its target not working is a
    /// `delivery` decision naming the cause, once per episode; the Lead's
    /// own is `stuck_lead` (user only), a member's also tells the Lead; a
    /// working target is left alone; it closes by itself once seen.
    #[test]
    fn the_invariant_raises_one_decision_per_episode_and_closes_when_seen() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        idle(&rt, lead);
        idle(&rt, back);
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "report"}));
        ok(&rt, lead, "send_message", json!({"to": "back", "body": "go"}));
        let cx = rt.run_ctx(&rt.db.runs(None, true).unwrap()[0].id).unwrap();
        // Young messages are no breach.
        rt.delivery_invariant(&cx, now_ms());
        assert!(delivery_items(&rt).is_empty());
        old_messages(&rt);
        // A working target is not a breach either.
        rt.store.write(|s| s.agents.get_mut(back).unwrap().tracker.state = AgentState::Working).unwrap();
        rt.delivery_invariant(&cx, now_ms());
        assert_eq!(delivery_items(&rt).len(), 1, "only the lead's");
        rt.store.write(|s| s.agents.get_mut(back).unwrap().tracker.state = AgentState::Idle).unwrap();
        rt.delivery_invariant(&cx, now_ms());
        rt.delivery_invariant(&cx, now_ms());
        let items = delivery_items(&rt);
        assert_eq!(items.len(), 2, "one per episode, not per tick");
        let of = |a: &str| items.iter().find(|i| i.agent_id.as_deref() == Some(a)).unwrap();
        assert_eq!(of(lead).payload["episode"], "stuck_lead");
        assert_eq!(of(back).payload["episode"], "delivery");
        assert_eq!(of(back).payload["blocker"], "unknown");
        assert_eq!(of(back).payload["messages"][0]["preview"], "go");
        assert_eq!(of(back).body, "fx-back-1 did not receive 1 message(s)");
        // The Lead heard about the member, not about itself.
        let notes: Vec<_> =
            rt.db.messages(&cx.run.id, None, false).unwrap().into_iter().filter(|m| m.kind == "status").collect();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].body.contains("fx-back-1") && notes[0].to_agent.as_deref() == Some(lead));
        // The decision is on the agent's record.
        // Dismissed: the same episode is not raised again.
        let id = of(back).id;
        rt.decide(id, orch_protocol::InboxDecision::Dismiss, None, None).unwrap();
        rt.delivery_invariant(&cx, now_ms());
        assert_eq!(delivery_items(&rt).len(), 2);
        // Seen: the open decision closes by itself.
        let lid = of(lead).id;
        let ids: Vec<u64> =
            of(lead).payload["messages"].as_array().unwrap().iter().map(|m| m["id"].as_u64().unwrap()).collect();
        rt.db.hand_messages(&ids, lead, "turn", None, now_ms()).unwrap();
        rt.db.see_messages(&ids, now_ms()).unwrap();
        rt.close_delivered();
        let closed = rt.store.read(|s| s.inbox.iter().find(|i| i.id == lid).cloned()).unwrap();
        assert!(!closed.open() && closed.decided_by.as_deref() == Some("core"), "{closed:?}");
    }

    /// An open decision already names the cause: no second one.
    #[test]
    fn a_stuck_agent_with_an_open_decision_gets_no_second_one() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        idle(&rt, lead);
        idle(&rt, back);
        ok(&rt, lead, "send_message", json!({"to": "back", "body": "go"}));
        old_messages(&rt);
        rt.add_item(Some(back), "startup", "x".into(), json!({}), 1).unwrap();
        let cx = rt.run_ctx(&rt.db.runs(None, true).unwrap()[0].id).unwrap();
        rt.delivery_invariant(&cx, now_ms());
        assert!(delivery_items(&rt).is_empty());
    }

    /// `retry`: failed messages and turns go back with their attempts reset.
    #[test]
    fn retry_puts_failed_messages_and_turns_back() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        idle(&rt, back);
        ok(&rt, lead, "send_message", json!({"to": "back", "body": "go"}));
        let run = rt.db.runs(None, true).unwrap()[0].id.clone();
        let m = rt.db.messages(&run, Some(("back", Some(back))), true).unwrap();
        let ids: Vec<u64> = m.iter().map(|m| m.id).collect();
        rt.db.fail_messages(&ids, "no_ack", 5).unwrap();
        let turn = rt.deliver_messages_turn(back, "ORCH: x", ids.clone()).unwrap();
        rt.store
            .write(|s| {
                let t = s.turns.iter_mut().find(|t| t.id == turn).unwrap();
                t.status = TurnStatus::Failed;
                t.attempts = 3;
            })
            .unwrap();
        rt.on_delivery_failed(&crate::handover::DeliveryFailure {
            agent: back.into(),
            turns: vec![turn.clone()],
            messages: ids.clone(),
            attempts: 3,
            blocker: "no_ack",
            since_ms: 1,
            tail: "tail".into(),
        });
        let items = delivery_items(&rt);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].payload["blocker"], "no_ack");
        assert_eq!(items[0].payload["messages"][0]["id"], ids[0]);
        // Events are written off the caller's thread.
        let ev = (0..100)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                rt.db.last_run_event(&run, "delivery_failed").unwrap()
            })
            .expect("delivery_failed event");
        assert!(ev.detail["decision"].is_string());
        rt.retry_delivery(items[0].id).unwrap();
        let t = rt.store.read(|s| s.turns.iter().find(|t| t.id == turn).cloned()).unwrap();
        assert_eq!((t.status, t.attempts), (TurnStatus::Queued, 0));
        let m = &rt.db.messages_by_id(&ids).unwrap()[0];
        assert_eq!((m.failed_at_ms, m.attempts), (None, 0));
        assert!(!rt.store.read(|s| s.inbox.iter().find(|i| i.id == items[0].id).unwrap().open()));
    }

    /// The `Working` watchdog on a silent team agent: a decision (and a note
    /// for the Lead), once per turn.
    #[test]
    fn a_silent_working_team_agent_raises_a_decision_and_tells_the_lead() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let back = "fx-back-1";
        ok(&rt, "fx-lead-1", "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        assert!(rt.working_silent(back, 77));
        assert!(rt.working_silent(back, 77));
        let items = delivery_items(&rt);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].payload["episode"], "working_silent");
        let run = rt.db.runs(None, true).unwrap()[0].id.clone();
        assert!(rt.db.messages(&run, None, false).unwrap().iter().any(|m| m.kind == "status"));
        // A solo agent has no decision: the caller raises its alert.
    }

    /// §3.7: a member waiting 15 min on an idle Lead is reported to the
    /// Lead; 10 min later, to the user as a decision.
    #[test]
    fn a_member_waiting_on_an_idle_lead_is_told_then_escalated() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        idle(&rt, lead);
        idle(&rt, back);
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "which way?"}));
        let run = rt.db.runs(None, true).unwrap()[0].id.clone();
        let cx = rt.run_ctx(&run).unwrap();
        let status = |rt: &Runtime| {
            rt.db.messages(&run, None, false).unwrap().into_iter().filter(|m| m.kind == "status").count()
        };
        let later = |min: u64| now_ms() + min * 60_000;
        rt.supervise(&cx, later(5));
        assert_eq!(status(&rt), 0, "not yet");
        rt.supervise(&cx, later(16));
        assert_eq!(status(&rt), 1);
        assert!(
            rt.db
                .messages(&run, None, false)
                .unwrap()
                .iter()
                .any(|m| m.body.contains("has waited") && m.body.contains("for you"))
        );
        assert!(delivery_items(&rt).is_empty());
        rt.supervise(&cx, later(17));
        assert_eq!(status(&rt), 1, "told once");
        rt.supervise(&cx, later(27));
        let items = delivery_items(&rt);
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].payload["episode"].as_str(), items[0].agent_id.as_deref()),
            (Some("stuck_wait"), Some(back))
        );
        // A busy lead is not idle: nothing is raised for it.
    }

    /// H: after Retry, the same stuck_wait episode raises a new decision once
    /// another window has passed (not at once), and again after that.
    #[test]
    fn retry_of_a_stuck_wait_decision_raises_again_after_a_window() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        idle(&rt, lead);
        idle(&rt, back);
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "which way?"}));
        let run = rt.db.runs(None, true).unwrap()[0].id.clone();
        let cx = rt.run_ctx(&run).unwrap();
        let later = |min: u64| now_ms() + min * 60_000;
        rt.supervise(&cx, later(27));
        let first = open_delivery_items(&rt).remove(0);
        rt.retry_delivery(first.id).unwrap();
        assert!(open_delivery_items(&rt).is_empty(), "closed by the retry");
        // The test's clock runs ahead: the retry happened at minute 27.
        let key = format!("{back}:stuck_wait:{}", first.payload["since_ms"]);
        assert!(rt.house().retried_keys.contains_key(&key), "{key}");
        rt.house().retried_keys.insert(key, later(27));
        rt.supervise(&cx, later(28));
        assert!(open_delivery_items(&rt).is_empty(), "not at once: the wait counts from the retry");
        rt.supervise(&cx, later(60));
        let again = open_delivery_items(&rt);
        assert_eq!(again.len(), 1, "a second failure of the episode is raised again");
        assert_ne!(again[0].id, first.id);
        assert_eq!(again[0].payload["episode"], "stuck_wait");
    }

    /// H: the same for a silent Working turn.
    #[test]
    fn retry_of_a_working_silent_decision_raises_again_after_a_window() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let back = "fx-back-1";
        ok(&rt, "fx-lead-1", "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        assert!(rt.working_silent(back, 77));
        let first = open_delivery_items(&rt).remove(0);
        rt.retry_delivery(first.id).unwrap();
        assert!(open_delivery_items(&rt).is_empty());
        // The key is free again; the clock of the episode starts at the retry.
        assert!(rt.working_silent(back, 77));
        let again = open_delivery_items(&rt);
        assert_eq!(again.len(), 1, "raised again for the same turn");
        assert_ne!(again[0].id, first.id);
    }

    pub(crate) fn call(rt: &Runtime, agent: &str, tool: &str, args: Value) -> (bool, String) {
        let (err, text, _) = rt
            .on_mcp(&McpMsg { agent_id: agent.into(), tool: tool.into(), arguments: args, deadline_ms: 10_000 }, None);
        (err, text)
    }

    pub(crate) fn ok(rt: &Runtime, agent: &str, tool: &str, args: Value) -> String {
        let (err, text) = call(rt, agent, tool, args);
        assert!(!err, "{agent} {tool}: {text}");
        text
    }

    pub(crate) fn queued(rt: &Runtime, agent: &str) -> Vec<String> {
        rt.store.read(|s| {
            s.turns
                .iter()
                .filter(|t| t.agent_id == agent && t.status == TurnStatus::Queued)
                .map(|t| t.body.clone())
                .collect()
        })
    }

    fn state(rt: &Runtime, run: &str) -> RunState {
        rt.db.run(run).unwrap().unwrap().status
    }

    pub(crate) fn setup() -> (tempfile::TempDir, Arc<Runtime>, tempfile::TempDir, std::path::PathBuf, String) {
        let (d, rt) = test_runtime(false);
        let (rd, repo) = scratch_repo();
        let p = orch_git::project::register(&rt.db, &repo).unwrap();
        let (roles, team) = orch_team::presets::bugfix_squad();
        for r in &roles {
            rt.db.upsert_role(r, 1).unwrap();
        }
        rt.db.save_team(&team, &roles, 1).unwrap();
        (d, rt, rd, repo, p.id)
    }

    pub(crate) fn write_commit(rt: &Runtime, agent: &str, file: &str, body: &str) {
        let wt = rt.store.read(|s| s.agents[agent].worktree.clone());
        let p = wt.join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        ok(rt, agent, "commit", json!({"message": format!("add {file}")}));
    }

    #[test]
    fn a_design_handoff_lists_the_exported_images() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let run = rt
            .launch(&LaunchSpec {
                project_id: pid,
                team_id: "bugfix-squad".into(),
                slug: "fx".into(),
                title: "Fix X".into(),
                ..Default::default()
            })
            .unwrap();
        let lead = "fx-lead-1";
        let png = ".orchestrator/features/fx/design/a.png";
        write_commit(&rt, lead, png, "PNG");
        ok(&rt, lead, "handoff", json!({"artifact": png, "to": "back", "kind": "design", "note": "checkout"}));
        ok(
            &rt,
            lead,
            "handoff",
            json!({"artifact": "https://design.penpot.app/#/workspace?file-id=f", "to": "back", "kind": "design"}),
        );
        let msgs = rt.db.messages(&run.id, Some(("back", None)), false).unwrap();
        let bodies: Vec<&str> = msgs.iter().filter(|m| m.kind == "handoff").map(|m| m.body.as_str()).collect();
        assert!(bodies[0].starts_with(&format!("design {png}: checkout")), "{}", bodies[0]);
        assert!(bodies[0].contains(&format!("\n- {png}")) && bodies[0].contains("mcp__orch__sync_integration"));
        assert!(bodies[1].contains("link only") && bodies[1].contains(&format!("- {png}")), "{}", bodies[1]);
        let arts = rt.db.artifacts(&run.feature_id).unwrap();
        assert_eq!(arts[0].meta.as_ref().unwrap().path.as_deref(), Some(png));
        assert_eq!(arts[1].meta.as_ref().unwrap().tool, "penpot");
        let fv = rt.run_json(&run.id).unwrap();
        assert_eq!(fv["artifacts"][0]["meta"]["on_integration"], true, "the lead's branch is the integration branch");
    }

    #[test]
    fn a_reviewer_node_reviews_before_the_lead_merges() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let (roles, team) = orch_team::presets::full_stack_reviewed();
        for r in &roles {
            rt.db.upsert_role(r, 1).unwrap();
        }
        rt.db.save_team(&team, &roles, 1).unwrap();
        approved_with(&rt, &pid, "full-stack-reviewed");
        let (lead, back, rev) = ("fx-lead-1", "fx-back-1", "fx-review-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        write_commit(&rt, back, "api.rs", "fn api() {}");
        let t = rt.store.read(|s| s.agents[back].team.as_ref().unwrap().task.unwrap());
        assert!(ok(&rt, back, "report_done", json!({"summary": "api added"})).contains("review reviews"));
        assert!(call(&rt, lead, "merge", json!({"branch": "orch/fx/back-1", "task": t})).1.contains("being reviewed"));
        rt.team_tick();
        assert!(queued(&rt, rev)[0].contains("submit_review"), "the reviewer starts with its review task");
        ok(&rt, rev, "submit_review", json!({"task": t, "findings": ["api.rs:1 no test"], "summary": "one gap"}));
        assert_eq!(rt.db.task(t).unwrap().unwrap().status, TaskStatus::Review);
        let lrec = rt.store.read(|s| s.agents[lead].clone());
        let report = rt.inject_messages(&lrec, None).unwrap().0;
        assert!(report.contains("Reviewed by review: one gap") && report.contains("api.rs:1 no test"), "{report}");
        assert!(queued(&rt, back).iter().any(|b| b.contains("api.rs:1 no test")), "the owner sees the findings");
        assert!(ok(&rt, lead, "merge", json!({"branch": "orch/fx/back-1", "task": t})).contains("is done"));
    }

    /// A launched feature past its spec gate.
    pub(crate) fn approved(rt: &Runtime, pid: &str) -> TeamRun {
        approved_with(rt, pid, "bugfix-squad")
    }

    fn approved_with(rt: &Runtime, pid: &str, team: &str) -> TeamRun {
        approved_spec(
            rt,
            &LaunchSpec {
                project_id: pid.into(),
                team_id: team.into(),
                slug: "fx".into(),
                title: "Fix X".into(),
                brief: "Fix the X bug.".into(),
                ..Default::default()
            },
        )
    }

    /// `spec` launched (feature `fx`), its spec committed and approved.
    pub(crate) fn approved_spec(rt: &Runtime, spec: &LaunchSpec) -> TeamRun {
        let run = rt.launch(spec).unwrap();
        write_commit(rt, "fx-lead-1", ".orchestrator/features/fx/spec.md", "# Fix X\n");
        ok(rt, "fx-lead-1", "request_spec_approval", json!({"summary": "s"}));
        let gate = rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
        rt.decide(gate.id, InboxDecision::Approve, None, None).unwrap();
        run
    }

    /// FR-206: a message waiting in a queued turn is not delivered yet, and
    /// not queued a second time.
    #[test]
    fn a_queued_message_has_no_delivered_at_and_is_queued_once() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let run = approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        // The lead ran and is idle with nothing queued.
        rt.store
            .write(|s| {
                for t in s.turns.iter_mut().filter(|t| t.agent_id == lead) {
                    t.status = TurnStatus::Done;
                }
                let a = s.agents.get_mut(lead).unwrap();
                a.spawns = 1;
                a.tracker.state = AgentState::Idle;
            })
            .unwrap();
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "a question"}));
        rt.team_tick();
        rt.team_tick();
        let carrying: Vec<TurnRow> = rt
            .store
            .read(|s| s.turns.iter().filter(|t| t.agent_id == lead && !t.messages.is_empty()).cloned().collect());
        assert_eq!(carrying.len(), 1, "queued once");
        let msgs = rt.db.messages(&run.id, Some(("lead", Some(lead))), true).unwrap();
        let m = msgs.iter().find(|m| carrying[0].messages.contains(&m.id)).unwrap();
        assert_eq!(m.delivered_at_ms, None, "delivered only when its turn is pasted");
    }

    #[test]
    fn a_plan_first_task_is_planned_then_approved_before_any_edit() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back", "plan_first": true}));
        rt.team_tick();
        assert!(queued(&rt, back)[0].contains("mcp__orch__submit_plan"));
        let rec = || rt.store.read(|s| s.agents[back].clone());
        let edit = |rt: &Runtime| rt.plan_lock(&rec(), "Edit");
        assert!(edit(&rt).is_some(), "no edit before a plan");
        assert!(call(&rt, back, "commit", json!({"message": "x"})).1.contains("plan-first"));
        assert!(rt.plan_lock(&rec(), "Read").is_none());
        ok(&rt, back, "submit_plan", json!({"plan": "add api.rs; test it"}));
        let lrec = rt.store.read(|s| s.agents[lead].clone());
        assert!(rt.inject_messages(&lrec, None).unwrap().0.contains("add api.rs; test it"));
        let task = rec().team.unwrap().task.unwrap();
        ok(&rt, lead, "decide_plan", json!({"task": task, "approve": false, "note": "also docs"}));
        assert!(queued(&rt, back).iter().any(|b| b.contains("needs changes: also docs")));
        assert!(edit(&rt).is_some());
        ok(&rt, back, "submit_plan", json!({"plan": "api.rs, docs, tests"}));
        ok(&rt, lead, "decide_plan", json!({"task": task, "approve": true}));
        assert!(queued(&rt, back).iter().any(|b| b.contains("is approved")));
        assert!(edit(&rt).is_none(), "edits allowed once approved");
    }

    /// F7: a long plan reached the lead cut mid-sentence (6,000 chars in the
    /// message, 8,000 kept), with no file and no marker. It now arrives whole,
    /// as its first part and the path of its full text.
    #[test]
    fn a_long_plan_reaches_the_lead_whole_never_cut() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back", "plan_first": true}));
        rt.team_tick();
        let plan = format!("{} THE END OF THE PLAN", "step; ".repeat(1_600));
        assert!(plan.chars().count() > 9_000);
        ok(&rt, back, "submit_plan", json!({"plan": plan}));
        let task = rt.store.read(|s| s.agents[back].team.as_ref().unwrap().task.unwrap());
        assert_eq!(rt.db.task(task).unwrap().unwrap().flow.plan.as_deref(), Some(plan.as_str()), "kept whole");
        let run = rt.store.read(|s| s.agents[lead].team.as_ref().unwrap().run_id.clone());
        let m = rt
            .db
            .messages(&run, Some(("lead", Some(lead))), true)
            .unwrap()
            .into_iter()
            .find(|m| m.kind == "plan")
            .unwrap();
        assert!(m.body.contains("THE END OF THE PLAN"), "the message is whole");
        // Rendered for the lead: its first part and its file, which holds all of it.
        let lrec = rt.store.read(|s| s.agents[lead].clone());
        let text = rt.inject_messages(&lrec, None).unwrap().0;
        let file = rt.cfg.paths.agent_dir(lead).join("messages").join(message_file_name(m.id));
        assert!(text.contains(&format!("full text: {}", file.display())), "{text}");
        assert!(std::fs::read_to_string(&file).unwrap().contains("THE END OF THE PLAN"));
        // `inbox` shows the path too, never "(more…)".
        let out = ok(&rt, lead, "inbox", json!({}));
        assert!(out.contains(&file.display().to_string()) && !out.contains("(more"), "{out}");
        // Too long to keep: refused with a way out, not cut.
        let huge = "x".repeat(MAX_STORED + 1);
        assert!(call(&rt, back, "submit_plan", json!({"plan": huge})).1.contains("put the details in a file"));
        assert!(
            call(&rt, back, "send_message", json!({"to": "lead", "body": huge}))
                .1
                .contains("put the details in a file")
        );
    }

    #[test]
    fn a_task_model_is_stored_changed_cleared_and_validated() {
        let (_d, rt, _rd, _repo, pid) = setup();
        approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        let model = |id: u64| rt.db.task(id).unwrap().unwrap().flow.model;
        let create = |args: Value| call(&rt, lead, "create_task", args);
        let t = |m: &str| json!({"title": "API", "node": "back", "model": m});
        let (err, text) = create(t("  opus "));
        assert!(!err, "{text}");
        let made = rt.db.tasks(None, None, None).unwrap();
        let a = made.iter().find(|t| t.flow.model.is_some()).expect("stored, trimmed").id;
        assert_eq!(model(a).as_deref(), Some("opus"));
        let (err, text) = create(t("claude opus"));
        assert!(err && text.contains("no spaces"), "{text}");
        let (err, _) = create(t(&"x".repeat(65)));
        assert!(err, "too long");
        // Empty at creation means none.
        let (err, text) = create(t(""));
        assert!(!err, "{text}");
        let none = rt.db.tasks(None, None, None).unwrap().iter().map(|t| t.id).max().unwrap();
        assert_eq!(model(none), None);

        ok(&rt, lead, "update_task", json!({"id": a, "model": "sonnet"}));
        assert_eq!(model(a).as_deref(), Some("sonnet"));
        let (err, text) = call(&rt, lead, "update_task", json!({"id": a, "model": "a b"}));
        assert!(err && text.contains("no spaces"), "{text}");
        assert_eq!(model(a).as_deref(), Some("sonnet"), "a refused update changes nothing");
        rt.team_tick();
        let (err, text) = call(&rt, back, "update_task", json!({"id": a, "model": "opus"}));
        assert!(err && text.contains("only the lead"), "{text}");
        ok(&rt, lead, "update_task", json!({"id": a, "model": ""}));
        assert_eq!(model(a), None, "cleared");
    }

    #[test]
    fn a_feature_goes_from_launch_through_both_gates() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let run = rt
            .launch(&LaunchSpec {
                project_id: pid.clone(),
                team_id: "bugfix-squad".into(),
                slug: "fx".into(),
                title: "Fix X".into(),
                brief: "Fix the X bug.".into(),
                base: None,
                off_hours: false,
                intake: None,
                issues: vec![],
                pr_mode: Default::default(),
                pr: None,
            })
            .unwrap();
        assert_eq!(run.status, RunState::Spec);
        let lead = "fx-lead-1";
        let rec = rt.store.read(|s| s.agents[lead].clone());
        assert_eq!(rec.tracker.state, AgentState::Created, "not started until the Governor admits it");
        assert_eq!(
            orch_git::git(&rec.worktree, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(),
            "orch/fx/integration"
        );
        assert!(queued(&rt, lead)[0].contains("Fix the X bug."));
        assert!(
            rt.launch(&LaunchSpec {
                project_id: pid.clone(),
                team_id: "bugfix-squad".into(),
                slug: "fx".into(),
                ..Default::default()
            })
            .is_err(),
            "one running team per feature"
        );

        // FR-401: no tasks before the spec gate; no gate without docs.
        assert!(call(&rt, lead, "create_task", json!({"title": "t", "node": "back"})).1.contains("approves the spec"));
        assert!(call(&rt, lead, "request_spec_approval", json!({"summary": "s"})).1.contains("no docs"));
        write_commit(&rt, lead, ".orchestrator/features/fx/spec.md", "# Fix X\n");
        ok(&rt, lead, "request_spec_approval", json!({"summary": "two tasks"}));
        assert_eq!(state(&rt, &run.id), RunState::SpecGate);
        let gate = rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
        assert_eq!(gate.payload["action"], "spec_approval");
        assert_eq!(gate.payload["docs"], json!(["spec.md"]));
        assert_eq!(gate.payload["feature_id"], json!(run.feature_id), "for the docs' images");
        assert_eq!(gate.payload["doc_lines"], json!([{"path": ".orchestrator/features/fx/spec.md", "lines": 1}]));
        assert_eq!((gate.subject["feature"].as_str(), gate.thread.as_deref()), (Some("fx"), Some(run.id.as_str())));
        // Sent back once, then approved.
        rt.decide(gate.id, InboxDecision::Reply, None, Some("name the files")).unwrap();
        assert_eq!(state(&rt, &run.id), RunState::Spec);
        assert!(queued(&rt, lead).iter().any(|b| b.contains("name the files")));
        ok(&rt, lead, "request_spec_approval", json!({"summary": "two tasks, files named"}));
        let gate = rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
        rt.decide(gate.id, InboxDecision::Approve, None, None).unwrap();
        assert_eq!(state(&rt, &run.id), RunState::Planning);
        assert!(queued(&rt, lead).iter().any(|b| b.contains("approved: proceed")));
        // P4.1 lifecycle: decided → sent (the lead is told) → resumed at its turn.
        let lc = |id| rt.lifecycle(id);
        assert_eq!((lc(gate.id)["state"].as_str(), lc(gate.id)["decided_by"].as_str()), (Some("sent"), Some("user")));
        rt.answers_resumed(lead);
        assert_eq!((lc(gate.id)["state"].as_str(), lc(gate.id)["effect"].as_str()), (Some("effect"), Some("resumed")));

        // Tasks with a dependency (FR-404).
        let t1: Task = serde_json::from_value(
            rt.on_mcp(
                &McpMsg {
                    agent_id: lead.into(),
                    tool: "create_task".into(),
                    arguments: json!({"title": "API", "node": "back", "body": "add api.rs"}),
                    deadline_ms: 1,
                },
                None,
            )
            .2,
        )
        .unwrap();
        let (err, _) = call(&rt, lead, "create_task", json!({"title": "UI", "node": "front", "depends_on": [t1.id]}));
        assert!(!err);
        assert!(call(&rt, lead, "create_task", json!({"title": "x", "node": "ghost"})).1.contains("no node"));
        rt.team_tick();
        assert_eq!(state(&rt, &run.id), RunState::Executing);
        let back = "fx-back-1";
        let brec = rt.store.read(|s| s.agents[back].clone());
        assert_eq!(
            orch_git::git(&brec.worktree, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(),
            "orch/fx/back-1"
        );
        assert!(brec.worktree.join(".orchestrator/features/fx/spec.md").is_file(), "branched from integration");
        assert_eq!(brec.team.as_ref().unwrap().task, Some(t1.id));
        assert!(queued(&rt, back)[0].contains("task T-"));
        assert!(rt.store.read(|s| !s.agents.contains_key("fx-front-1")), "front waits for its dependency");
        assert_eq!(rt.db.task(t1.id).unwrap().unwrap().status, TaskStatus::InProgress);

        // Tools by role, recipients by the rules.
        assert!(call(&rt, back, "merge", json!({"branch": "orch/fx/back-1"})).1.contains("not one of your tools"));
        assert!(call(&rt, back, "send_message", json!({"to": "nobody", "body": "hi"})).1.contains("no node or agent"));
        // Messages: a busy agent gets them at its next tool call.
        ok(&rt, back, "send_message", json!({"to": "lead", "body": "where is the config?"}));
        let lrec = rt.store.read(|s| s.agents[lead].clone());
        let injected = rt.inject_messages(&lrec, None).unwrap().0;
        assert!(injected.starts_with("ORCH: 1 new message") && injected.contains("where is the config?"));
        assert!(rt.inject_messages(&lrec, None).is_none(), "delivered once");
        ok(&rt, lead, "send_message", json!({"to": "back", "body": "in config/"}));
        assert!(ok(&rt, back, "inbox", json!({})).contains("in config/"));

        // Report, merge, next task.
        std::fs::write(brec.worktree.join("api.rs"), "fn api() {}").unwrap();
        assert!(call(&rt, back, "report_done", json!({"summary": "s"})).1.contains("uncommitted"));
        ok(&rt, back, "commit", json!({"message": "add api.rs"}));
        // Self-review first (the team's default): the commands, then the report.
        assert!(
            ok(&rt, back, "report_done", json!({"summary": "api.rs added, tested"})).contains("review your branch")
        );
        assert_eq!(rt.db.task(t1.id).unwrap().unwrap().status, TaskStatus::InProgress);
        let q = queued(&rt, back);
        assert_eq!(q[q.len() - 3..][..2], *crate::flow::SELF_REVIEW);
        assert!(
            call(&rt, lead, "merge", json!({"branch": "orch/fx/back-1", "task": t1.id})).1.contains("being reviewed")
        );
        assert!(call(&rt, back, "report_done", json!({"summary": "again"})).1.contains("pass `review`"));
        let review = json!({"fixed": ["a typo"], "unfixed": [{"finding": "no index on x", "reason": "out of scope"}]});
        ok(&rt, back, "report_done", json!({"summary": "api.rs added, tested", "review": review}));
        assert_eq!(rt.db.task(t1.id).unwrap().unwrap().status, TaskStatus::Review);
        let report = rt.inject_messages(&lrec, None).unwrap().0;
        assert!(report.contains("report from fx-back-1") && report.contains("LEFT: no index on x"), "{report}");
        assert!(call(&rt, lead, "merge", json!({"branch": "main"})).1.contains("only branches of this feature"));
        assert!(ok(&rt, lead, "merge", json!({"branch": "orch/fx/back-1", "task": t1.id})).contains("is done"));
        assert!(lrec.worktree.join("api.rs").is_file());
        assert_eq!(rt.db.task(t1.id).unwrap().unwrap().status, TaskStatus::Done);
        let audit = rt.db.audit_log(Some(lead), 10).unwrap();
        assert!(audit.iter().any(|a| a.action == "merge" && a.decision == "ok"));
        rt.team_tick();
        let front = "fx-front-1";
        assert!(queued(&rt, front)[0].contains("UI"));
        ok(&rt, front, "sync_integration", json!({}));
        write_commit(&rt, front, "ui.rs", "fn ui() {}");
        ok(&rt, front, "report_done", json!({"summary": "ui done"}));
        ok(&rt, front, "report_done", json!({"summary": "ui done", "review": {"fixed": [], "unfixed": []}}));
        let t2 = rt.db.tasks(None, None, Some(&run.id)).unwrap().into_iter().find(|t| t.title == "UI").unwrap();
        ok(&rt, lead, "merge", json!({"branch": "orch/fx/front-1", "task": t2.id}));
        rt.team_tick();
        assert_eq!(state(&rt, &run.id), RunState::Integrating);
        assert!(queued(&rt, lead).iter().any(|b| b.contains("request_pr")));

        // Pause and resume the team (FR-406).
        rt.run_pause(&run.id).unwrap();
        assert_eq!(state(&rt, &run.id), RunState::Paused);
        assert!(rt.with_governor(|g| g.carry().paused_agents.iter().any(|a| a.0 == back)));
        rt.run_resume(&run.id).unwrap();
        assert_eq!(state(&rt, &run.id), RunState::Integrating);

        // PR gate: declined goes back to integrating.
        ok(&rt, lead, "request_pr", json!({"title": "Fix X"}));
        assert_eq!(state(&rt, &run.id), RunState::PrGate);
        let gate = rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
        assert_eq!(gate.payload["branch"], "orch/fx/integration");
        rt.decide(gate.id, InboxDecision::Reject, None, Some("not yet")).unwrap();
        assert_eq!(state(&rt, &run.id), RunState::Integrating);
        let ev = rt.db.run_events(&run.id, 100).unwrap();
        for k in ["run.launched", "task.created", "task.assigned", "message", "git.merge", "task.done", "run.state"] {
            assert!(ev.iter().any(|e| e.kind == k), "timeline has {k}");
        }
    }

    /// Each task a team agent starts after its first runs in a fresh session,
    /// once the agent is quiet; the first task keeps today's start.
    #[test]
    fn a_second_task_starts_the_same_agent_in_a_fresh_session_once_quiet() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let run = approved(&rt, &pid);
        let (lead, back) = ("fx-lead-1", "fx-back-1");
        ok(&rt, lead, "create_task", json!({"title": "API", "node": "back"}));
        rt.team_tick();
        let first = rt.store.read(|s| s.agents[back].clone());
        let t1 = first.team.as_ref().unwrap().task.unwrap();
        let q = queued(&rt, back);
        assert!(q[0].contains("API") && !q[0].contains("Earlier on this branch"), "{}", q[0]);
        assert!(
            rt.db.events(0, Some(back), Some("fresh_session"), 5).unwrap().is_empty(),
            "a first start is not rotated"
        );
        assert!(!first.start_fresh);

        // T-1 ran in its session and is reported (self-review included).
        let finish_turns = |rt: &Runtime| {
            rt.store
                .write(|s| {
                    let a = s.agents.get_mut(back).unwrap();
                    a.spawns = 1;
                    a.tracker.state = AgentState::Suspended;
                    for t in s.turns.iter_mut().filter(|t| t.agent_id == back) {
                        t.status = TurnStatus::Done;
                    }
                })
                .unwrap()
        };
        finish_turns(&rt);
        write_commit(&rt, back, "api.rs", "fn api() {}");
        ok(&rt, back, "report_done", json!({"summary": "api"}));
        ok(&rt, back, "report_done", json!({"summary": "api", "review": {"fixed": [], "unfixed": []}}));
        assert_eq!(rt.db.task(t1).unwrap().unwrap().status, TaskStatus::Review);
        ok(&rt, lead, "create_task", json!({"title": "Usage endpoint", "node": "back"}));

        // Suspended but not quiet: a nudge is queued, so T-2 waits, and no new seat opens.
        finish_turns(&rt);
        rt.deliver_kind(back, "ORCH: a nudge about T-1", TurnKind::Continue).unwrap();
        rt.team_tick();
        let t2 =
            rt.db.tasks(None, None, Some(&run.id)).unwrap().into_iter().find(|t| t.title == "Usage endpoint").unwrap();
        assert_eq!(t2.status, TaskStatus::Ready);
        assert!(rt.store.read(|s| !s.agents.contains_key("fx-back-2")), "the seat is reused, not doubled");
        assert_eq!(rt.store.read(|s| s.agents[back].session_id.clone()), first.session_id);

        // Quiet: T-2 goes to the same agent in a new session. Its process died
        // mid-turn (in error, the nudge left delivered): that turn never ends
        // and does not hold the task, and the agent is left resumable.
        finish_turns(&rt);
        rt.store
            .write(|s| {
                s.agents.get_mut(back).unwrap().tracker.state = AgentState::Error;
                let nudge = s.turns.iter_mut().rev().find(|t| t.agent_id == back).unwrap();
                nudge.status = TurnStatus::Delivered;
            })
            .unwrap();
        rt.team_tick();
        let a = rt.store.read(|s| s.agents[back].clone());
        assert_eq!(a.team.as_ref().unwrap().task, Some(t2.id));
        assert_ne!(a.session_id, first.session_id);
        assert!(a.start_fresh);
        assert_eq!(a.tracker.state, AgentState::Suspended, "the delivery loop spawns a suspended agent only");
        assert_eq!(rt.db.task(t2.id).unwrap().unwrap().status, TaskStatus::InProgress);
        let q = queued(&rt, back);
        assert_eq!(q.len(), 1);
        assert!(q[0].contains(&format!("Earlier on this branch: T-{t1} (review).")), "{}", q[0]);
        let ev = rt.db.events(0, Some(back), Some("fresh_session"), 5).unwrap();
        assert_eq!(ev[0].detail, json!({"old_session": first.session_id, "new_session": a.session_id, "task": t2.id}));
        let rev: Vec<_> =
            rt.db.run_events(&run.id, 100).unwrap().into_iter().filter(|e| e.kind == "agent.fresh_session").collect();
        assert_eq!(rev.len(), 1);
        assert_eq!(rev[0].agent_id.as_deref(), Some(back));
        assert_eq!(rev[0].detail, json!({"node": "back", "task": t2.id, "title": "Usage endpoint"}));
    }

    #[test]
    fn deleting_a_feature_ends_its_run_and_hides_it_and_its_agents() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let run = rt
            .launch(&LaunchSpec {
                project_id: pid.clone(),
                team_id: "bugfix-squad".into(),
                slug: "fx".into(),
                title: "Fix X".into(),
                brief: "Fix the X bug.".into(),
                base: None,
                off_hours: false,
                intake: None,
                issues: vec![],
                pr_mode: Default::default(),
                pr: None,
            })
            .unwrap();
        let lead = "fx-lead-1";
        let wt = rt.store.read(|s| s.agents[lead].worktree.clone());
        let out = rt.delete_feature(&run.feature_id, true, true).unwrap();
        assert_eq!(out["agents"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(state(&rt, &run.id), RunState::Failed);
        assert_eq!(rt.store.read(|s| s.agents[lead].tracker.state), AgentState::Archived);
        assert!(queued(&rt, lead).is_empty());
        assert!(rt.db.features(Some(&pid)).unwrap().is_empty());
        assert!(!wt.exists(), "integration worktree removed");
        // The lead's worktree is the integration one: removed once, reported once.
        let wts = out["worktrees"].as_array().unwrap();
        assert_eq!(wts.len(), 1, "{out}");
        assert_eq!(wts[0]["worktree_removed"], true, "{out}");
        // The tick starts nothing for a deleted feature.
        let before = rt.store.read(|s| s.agents.len());
        rt.team_tick();
        assert_eq!(rt.store.read(|s| s.agents.len()), before);
        // The slug can be launched again, and the feature comes back.
        let again = rt
            .launch(&LaunchSpec {
                project_id: pid.clone(),
                team_id: "bugfix-squad".into(),
                slug: "fx".into(),
                title: "Again".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(again.feature_id, run.feature_id);
        assert_eq!(rt.db.features(Some(&pid)).unwrap().len(), 1);
    }

    #[test]
    fn a_run_left_active_under_a_deleted_feature_ends_on_the_tick() {
        let (_d, rt, _rd, _repo, pid) = setup();
        let run = rt
            .launch(&LaunchSpec {
                project_id: pid.clone(),
                team_id: "bugfix-squad".into(),
                slug: "fx".into(),
                title: "Fix X".into(),
                brief: "Fix the X bug.".into(),
                base: None,
                off_hours: false,
                intake: None,
                issues: vec![],
                pr_mode: Default::default(),
                pr: None,
            })
            .unwrap();
        // The feature archived under its active run (an older relaunch).
        let mut f = rt.db.feature(&run.feature_id).unwrap().unwrap();
        f.archived = true;
        rt.db.upsert_feature(&f).unwrap();
        let lead = "fx-lead-1";
        assert!(!queued(&rt, lead).is_empty(), "the brief waits for the lead");
        let before = rt.store.read(|s| s.agents.len());
        rt.team_tick();
        assert_eq!(state(&rt, &run.id), RunState::Failed);
        assert_eq!(rt.store.read(|s| s.agents.len()), before, "no seat spawned");
        // Stopped like run_stop: nothing left to work for the ended run.
        assert!(queued(&rt, lead).is_empty(), "queued turns dropped");
        assert!(rt.live(lead).is_none(), "lead not live");
        // The slug is free again, and the feature comes back.
        rt.launch(&LaunchSpec {
            project_id: pid.clone(),
            team_id: "bugfix-squad".into(),
            slug: "fx".into(),
            title: "Again".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(rt.db.features(Some(&pid)).unwrap().len(), 1);
    }

    #[test]
    fn the_watchdog_flags_long_and_silent_turns() {
        let (_d, rt) = test_runtime(false);
        let mut a = rt.store.read(|s| s.agents["a1"].clone());
        let min = 60_000;
        assert_eq!(watchdog_check(&a, 100 * min), None, "no turn running");
        a.tracker.state = AgentState::Working;
        a.tracker.turn_started_ms = Some(0);
        a.last_event_at_ms = Some(10 * min);
        assert_eq!(watchdog_check(&a, 20 * min), None);
        assert_eq!(watchdog_check(&a, 26 * min), Some((Watch::Stalled, 0)));
        a.tracker.background_tasks = 1;
        assert_eq!(
            watchdog_check(&a, 26 * min),
            Some((Watch::Stalled, 0)),
            "§3.2: the count left by the last Stop no longer hides a silent turn"
        );
        a.role.turn_ceiling_minutes = Some(20);
        assert_eq!(watchdog_check(&a, 21 * min), Some((Watch::Ceiling(20), 0)));
        a.tracker.state = AgentState::Idle;
        assert_eq!(watchdog_check(&a, 60 * min), None);
        assert!(rt.watchdog_once("a1:0:Stalled".into()) && !rt.watchdog_once("a1:0:Stalled".into()));
    }

    #[test]
    fn solo_sessions_have_only_the_solo_tools() {
        let (_d, rt) = test_runtime(false);
        assert!(call(&rt, "a1", "send_message", json!({"to": "x", "body": "y"})).1.contains("not one of your tools"));
    }
}
