//! The lead's `rebase_base` (feature improve-end-of-feature §3.4): brings
//! `origin/<base>` into the integration branch by a rebase run by the core
//! (hooks off, the lead's identity), continued by the lead's `commit` on a
//! conflict; once done, the specialists' merged branches follow it.
//! A feature on someone else's PR can also bring the PR head in (`onto:
//! "pr_head"`, allow-launch-team-on-update-pr §5.4).

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use governor::TurnKind;
use orch_git::commit::{self, RebaseOutcome};
use orch_git::gh;
use orch_protocol::InboxDecision;
use orch_team::{RunState, TaskStatus};
use serde_json::{Value, json};

use crate::pr::FETCH_DEADLINE;
use crate::runtime::Runtime;
use crate::state::AgentState;
use crate::store::AgentRecord;
use crate::team::{RunCtx, effective};

/// How long the base sync waits for the lead's turn to end (spec §3.2.4).
pub(crate) const LEAD_IDLE_WAIT: Duration = Duration::from_secs(10);

/// The states `rebase_base` brings the base in from (spec §3.3).
fn base_rebase_allowed(state: RunState) -> bool {
    matches!(
        state,
        RunState::Spec | RunState::Planning | RunState::Executing | RunState::Integrating | RunState::PrOpen
    )
}

/// What runs between a spec approval and the move to Planning (spec §3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpecSync {
    /// No base sync: a linked feature, or no `origin` remote.
    Skip,
    /// The base sync runs.
    Run,
    /// The core restarted before it ran (the startup reconcile).
    Missed,
}

/// What the base sync did: nothing to bring in, `n` new base commits
/// rebased in, or why it was skipped (worded for the lead).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BaseSync {
    UpToDate,
    Rebased(u32),
    Failed(String),
}

impl Runtime {
    /// The run's tasks a rebase would leave on the old history: anything
    /// but Done, or Ready/Backlog with no branch yet (`rebase_base` and the
    /// base sync).
    pub(crate) fn tasks_in_flight(&self, run_id: &str) -> Result<Vec<String>> {
        Ok(self
            .db
            .tasks(None, None, Some(run_id))?
            .into_iter()
            .filter(|t| {
                !(t.status == TaskStatus::Done
                    || matches!(t.status, TaskStatus::Ready | TaskStatus::Backlog) && t.branch.is_none())
            })
            .map(|t| format!("{} ({})", t.handle(), t.status.label()))
            .collect())
    }

    /// The spec was approved: the base sync (when `how` says so), then
    /// Planning, then the lead is told, in that order (spec §3.2).
    pub(crate) fn spec_approved(&self, run_id: &str, agent: Option<&str>, how: SpecSync) {
        let cx = match self.run_ctx(run_id) {
            Ok(cx) => cx,
            Err(e) => return self.event("-", "team_error", json!({"run": run_id, "error": e.to_string()})),
        };
        let onto = format!("origin/{}", cx.feature.base);
        let sync = match how {
            SpecSync::Skip => BaseSync::UpToDate,
            SpecSync::Run => {
                let s = self.base_sync(&cx);
                self.base_syncing.lock().unwrap_or_else(|e| e.into_inner()).remove(run_id);
                s
            }
            SpecSync::Missed => BaseSync::Failed("the core restarted before it ran".into()),
        };
        // The existing "Create the tasks…" sentence closes every variant.
        const TASKS: &str = "the tasks with mcp__orch__create_task (each to one node, with depends_on); they start by \
                             themselves.";
        let text = match sync {
            BaseSync::UpToDate => format!("ORCH: approved: proceed. The user approved the spec. Create {TASKS}"),
            BaseSync::Rebased(n) => format!(
                "ORCH: approved: proceed. The user approved the spec. The integration branch was rebased onto {onto} \
                 ({n} new commits from {}). Create {TASKS}",
                cx.feature.base
            ),
            BaseSync::Failed(why) => format!(
                "ORCH: approved: proceed. The user approved the spec. The integration branch could not be brought up \
                 to date with {onto} ({why}). Call mcp__orch__rebase_base (fix any conflict, then mcp__orch__commit) \
                 before creating tasks. Then create {TASKS}"
            ),
        };
        match self.advance_run(run_id, RunState::Planning, "spec approved") {
            Ok(_) => {
                if let Some(a) = agent {
                    let _ = self.deliver_user(a, &text);
                }
            }
            Err(e) => self.event("-", "team_error", json!({"run": run_id, "error": e.to_string()})),
        }
    }

    /// Brings `origin/<base>` into the integration branch before the tasks
    /// (spec §3.2): fetched, then rebased by the core when nothing can be
    /// on the old history; skipped (never forced) otherwise, and a conflict
    /// aborted. A skip is on the timeline (`git.base_sync_failed`).
    pub(crate) fn base_sync(&self, cx: &RunCtx) -> BaseSync {
        let base = &cx.feature.base;
        let onto = format!("origin/{base}");
        let Some(lead) = self.lead_of(cx) else { return BaseSync::UpToDate };
        let wt = &lead.worktree;
        let fail = |reason: &str, extra: Value, why: String| {
            let mut detail = json!({"base": base, "onto": onto, "reason": reason});
            if let (Some(d), Value::Object(m)) = (detail.as_object_mut(), extra) {
                d.extend(m);
            }
            self.run_event(&cx.run.id, Some(&lead.id), "git.base_sync_failed", detail);
            BaseSync::Failed(why)
        };
        let fetched = {
            let _watch = self.pr_watch.lock().unwrap_or_else(|e| e.into_inner());
            gh::fetch_branches(wt, &[&gh::branch_refspec(base)], FETCH_DEADLINE)
        };
        if let Err(e) = fetched {
            let e = format!("{e:#}");
            return fail("fetch", json!({"error": e}), format!("fetching {onto} failed: {e}"));
        }
        if orch_git::cleanup::is_merged(wt, &onto, "HEAD") {
            return BaseSync::UpToDate;
        }
        let insp = orch_git::worktree::inspect(wt);
        if !insp.in_progress.is_empty() || insp.dirty > 0 {
            return fail(
                "dirty",
                json!({}),
                "the integration worktree has uncommitted changes or a git operation in progress".into(),
            );
        }
        if !self.lead_goes_idle(&lead.id) {
            return fail("lead_busy", json!({}), "you were working".into());
        }
        match self.tasks_in_flight(&cx.run.id) {
            Ok(busy) if busy.is_empty() => {}
            Ok(busy) => {
                let why = format!("tasks in flight: {}", busy.join(", "));
                return fail("tasks_in_flight", json!({"tasks": busy}), why);
            }
            Err(e) => {
                return fail("tasks_in_flight", json!({"tasks": []}), format!("the tasks could not be read: {e:#}"));
            }
        }
        let gitconfig = self.agent_gitconfig(&lead.id);
        let r = commit::rebase_worktree(wt, &onto, gitconfig.as_deref());
        let integ = cx.feature.integration_branch();
        let audit = |decision: &str, detail: Value| {
            let _ = self.db.audit("core", Some(&lead.id), "rebase", Some(&integ), decision, detail);
        };
        match r {
            Ok(RebaseOutcome::Rebased { from, to }) => {
                let n = orch_git::cleanup::ahead_behind(wt, &onto, &from).0;
                let moved = self.after_rebase(cx, &lead, &from, &to, &onto, true);
                audit("ok", json!({"from": from, "to": to, "auto": true, "branches_moved": moved}));
                BaseSync::Rebased(n)
            }
            Ok(RebaseOutcome::Conflict { files, .. }) => {
                // Never left stopped for the lead to find: the branch is back where it was.
                let aborted = commit::rebase_abort(wt, gitconfig.as_deref());
                audit("conflict", json!({"files": files, "auto": true}));
                let mut why = format!("conflicts in {}", files.join(", "));
                if let Err(e) = aborted {
                    // Left stopped: the lead must abort it before `rebase_base` can run again.
                    why.push_str(&format!(
                        "; the rebase could not be aborted ({e:#}): call mcp__orch__rebase_base with abort first"
                    ));
                }
                fail("conflict", json!({"files": files}), why)
            }
            Ok(RebaseOutcome::UpToDate | RebaseOutcome::Aborted) => BaseSync::UpToDate,
            // A change or operation that appeared since the check.
            Err(e) => fail("dirty", json!({"error": format!("{e:#}")}), format!("{e:#}")),
        }
    }

    /// The lead is not in a turn, or its turn ends within
    /// [`Runtime::lead_idle_wait`] (its Stop may land just after the approval).
    fn lead_goes_idle(&self, lead: &str) -> bool {
        let wait = *self.lead_idle_wait.lock().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        loop {
            let state = self.store.read(|s| s.agents.get(lead).map(|a| a.tracker.state));
            if !state.is_some_and(|s| crate::state::is_busy(s) || s == AgentState::Starting) {
                return true;
            }
            let left = wait.saturating_sub(start.elapsed());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    /// At startup: a run left in `spec_gate` whose spec gate was approved
    /// (the core stopped during the base sync) goes on to Planning, and its
    /// lead is told the sync did not run (spec §3.2.8).
    pub(crate) fn finish_approved_spec_gates(&self) {
        let approve = [orch_store::tag(&InboxDecision::Approve), orch_store::tag(&InboxDecision::AlwaysAllow)];
        for run in self.db.runs(None, true).unwrap_or_default() {
            // Not one whose sync runs now (the app recovers after it is live).
            if effective(&run) != RunState::SpecGate
                || self.base_syncing.lock().unwrap_or_else(|e| e.into_inner()).contains(&run.id)
            {
                continue;
            }
            // The run's latest spec gate: approved, not pending again since.
            let gate = self.store.read(|s| {
                s.inbox
                    .iter()
                    .filter(|i| {
                        i.kind == "gate" && i.payload.get("action").and_then(Value::as_str) == Some("spec_approval")
                    })
                    .filter(|i| i.payload.get("run").and_then(Value::as_str) == Some(run.id.as_str()))
                    .max_by_key(|i| i.id)
                    .cloned()
            });
            if let Some(g) = gate.filter(|g| !g.pending() && g.decision.as_ref().is_some_and(|d| approve.contains(d))) {
                // The core may have stopped inside the sync's own rebase: the
                // lead found the worktree clean at its gate, so a rebase left
                // in progress is the core's, and the branch goes back as it was.
                if let Some((cx, lead)) = self.run_ctx(&run.id).ok().and_then(|cx| self.lead_of(&cx).map(|l| (cx, l)))
                    && commit::rebase_in_progress(&lead.worktree)
                {
                    let r = commit::rebase_abort(&lead.worktree, self.agent_gitconfig(&lead.id).as_deref());
                    // Audited only: the timeline's reasons are the contract's (api-contract §2).
                    let _ = self.db.audit(
                        "core",
                        Some(&lead.id),
                        "rebase",
                        Some(&cx.feature.integration_branch()),
                        if r.is_ok() { "aborted" } else { "failed" },
                        json!({"auto": true, "restart": true, "error": r.err().map(|e| format!("{e:#}"))}),
                    );
                }
                self.spec_approved(&run.id, g.agent_id.as_deref(), SpecSync::Missed);
            }
        }
    }

    /// `rebase_base {abort?, onto?}` (lead only; checked by the caller).
    pub(crate) fn rebase_base(&self, cx: &RunCtx, rec: &AgentRecord, args: &Value) -> Result<(String, Value)> {
        let gitconfig = self.agent_gitconfig(&rec.id);
        if args.get("abort").and_then(Value::as_bool).unwrap_or(false) {
            let r = commit::rebase_abort(&rec.worktree, gitconfig.as_deref());
            // The rebase is over: its recorded target goes with it.
            commit::set_rebase_label(&rec.worktree, None);
            return self.rebase_reply(cx, rec, r, &format!("origin/{}", cx.feature.base));
        }
        // The branch brought in: the base, or (a linked feature) the PR head.
        let pr_head = match args.get("onto").and_then(Value::as_str).unwrap_or("base") {
            "base" => false,
            "pr_head" => true,
            o => bail!("onto is \"base\" or \"pr_head\", not {o:?}"),
        };
        let target = match (&cx.feature.pr_link, pr_head) {
            (_, false) => cx.feature.base.clone(),
            (Some(l), true) => l.head_ref.clone(),
            (None, true) => {
                bail!("onto \"pr_head\" is for a feature on someone else's PR: this one has its own branch")
            }
        };
        let state = effective(&cx.run);
        if pr_head {
            // G4: a head moved while the tasks run can come in between them.
            if !matches!(state, RunState::Planning | RunState::Executing | RunState::Integrating | RunState::PrOpen) {
                bail!("the PR head is brought in once the spec is approved (this run is {})", state.label());
            }
        } else if !base_rebase_allowed(state) {
            bail!(
                "the base is brought in from the spec step on, while the run is not at a gate, finished or a draft \
                 (this run is {})",
                state.label()
            );
        }
        if self.pending_pr_gate(&rec.id, Some(&cx.run.id)) {
            bail!("a pull request or update request is waiting for the user: the rebase would change what it pushes");
        }
        // A task in progress would be built on the old history.
        let busy = self.tasks_in_flight(&cx.run.id)?;
        if !busy.is_empty() {
            bail!("every task must be merged first; still open: {}", busy.join(", "));
        }
        {
            // Not beside the PR watcher's own fetch in the same repo (ref locks).
            let _watch = self.pr_watch.lock().unwrap_or_else(|e| e.into_inner());
            // An explicit refspec: `origin/<head>` is updated even when the
            // remote's fetch refspec leaves the PR branch out.
            let spec = gh::branch_refspec(&target);
            gh::fetch_branches(&rec.worktree, &[&spec], FETCH_DEADLINE)
                .map_err(|e| anyhow!("fetching origin/{target} failed: {e:#}"))?;
        }
        // Behind only (no team commit yet): git fast-forwards.
        let onto = format!("origin/{target}");
        let r = commit::rebase_worktree(&rec.worktree, &onto, gitconfig.as_deref());
        // A stop on conflicts is continued later: remember what it brings in.
        if matches!(r, Ok(RebaseOutcome::Conflict { .. })) {
            commit::set_rebase_label(&rec.worktree, Some(&onto));
        }
        self.rebase_reply(cx, rec, r, &onto)
    }

    /// The lead's `commit` while its rebase is in progress: continues it.
    /// Any other agent's rebase (not one `rebase_base` started) is only
    /// continued: it never moves the run's branches.
    pub(crate) fn rebase_continue_for(&self, rec: &AgentRecord) -> Result<(String, Value)> {
        // Loaded before the rebase moves: a failure here leaves it untouched.
        let lead_cx = match rec.team.as_ref() {
            Some(seat) => Some(self.run_ctx(&seat.run_id)?).filter(|cx| cx.team.is_lead(&seat.node)),
            None => None,
        };
        // What the rebase replays onto, as recorded when it started (base or PR head).
        let onto = lead_cx
            .as_ref()
            .map(|cx| commit::rebase_label(&rec.worktree).unwrap_or_else(|| format!("origin/{}", cx.feature.base)));
        let r = commit::rebase_continue(&rec.worktree, self.agent_gitconfig(&rec.id).as_deref());
        if !matches!(r, Ok(RebaseOutcome::Conflict { .. })) {
            commit::set_rebase_label(&rec.worktree, None);
        }
        match lead_cx {
            Some(cx) => self.rebase_reply(&cx, rec, r, onto.as_deref().unwrap_or_default()),
            None => {
                let r = r?;
                Ok((format!("Rebase: {}", json!(r)), json!(r)))
            }
        }
    }

    /// Audits a rebase step and words its outcome for the lead; a finished
    /// rebase moves the specialists' branches ([`Runtime::after_rebase`]).
    fn rebase_reply(
        &self,
        cx: &RunCtx,
        rec: &AgentRecord,
        r: Result<RebaseOutcome>,
        base: &str,
    ) -> Result<(String, Value)> {
        let integ = cx.feature.integration_branch();
        let (decision, mut detail) = match &r {
            Ok(o) => (
                match o {
                    RebaseOutcome::Rebased { .. } => "ok",
                    RebaseOutcome::UpToDate => "up_to_date",
                    RebaseOutcome::Conflict { .. } => "conflict",
                    RebaseOutcome::Aborted => "aborted",
                },
                json!(o),
            ),
            Err(e) => ("failed", json!({"error": format!("{e:#}")})),
        };
        let moved = match &r {
            Ok(RebaseOutcome::Rebased { from, to }) => self.after_rebase(cx, rec, from, to, base, false),
            _ => vec![],
        };
        if !moved.is_empty() {
            detail["branches_moved"] = json!(moved);
        }
        let _ = self.db.audit(
            &format!("agent:{}", rec.id),
            Some(&rec.id),
            "rebase",
            Some(&integ),
            decision,
            detail.clone(),
        );
        // Before the tasks are merged (spec to executing), a PR is not the next step.
        let next = if matches!(effective(&cx.run), RunState::Integrating | RunState::PrOpen) {
            "Run the tests, then call mcp__orch__request_pr to push."
        } else {
            "Run the tests, then carry on with the spec and the tasks (no pull request yet)."
        };
        let text = match r? {
            RebaseOutcome::Rebased { to, .. } => format!(
                "Rebased {integ} onto {base} ({}){}. {next}",
                &to[..to.len().min(12)],
                if moved.is_empty() { String::new() } else { format!("; moved {}", moved.join(", ")) }
            ),
            RebaseOutcome::UpToDate => format!("{integ} already contains {base}: nothing to rebase."),
            RebaseOutcome::Conflict { files, step, of } => format!(
                "Conflicts in {} (commit {step} of {of}). Fix them (remove the markers), then call mcp__orch__commit to \
                 continue the rebase; mcp__orch__rebase_base {{\"abort\": true}} gives up and restores the branch.",
                files.join(", ")
            ),
            RebaseOutcome::Aborted => format!("Aborted: {integ} is back where it was."),
        };
        Ok((text, detail))
    }

    /// After a finished rebase `from` → `to`: each specialist branch of the
    /// run whose work is all in `from` moves to `to` (its worktree clean),
    /// the others' owners are told to sync; `git.rebase` on the timeline; the
    /// open PR checked. Under the PR watcher's guard, so a check never
    /// interleaves. `auto`: the core's base sync at spec approval. The moved branches.
    fn after_rebase(
        &self,
        cx: &RunCtx,
        lead: &AgentRecord,
        from: &str,
        to: &str,
        onto: &str,
        auto: bool,
    ) -> Vec<String> {
        let guard = self.pr_watch.lock().unwrap_or_else(|e| e.into_inner());
        let prefix = format!("orch/{}/", cx.feature.slug);
        let integ = cx.feature.integration_branch();
        let (mut moved, mut to_sync) = (vec![], vec![]);
        for a in self.run_agents(&cx.run.id).into_iter().filter(|a| a.id != lead.id) {
            let branch = self.branch_of(&a);
            // Only this run's specialist branches, never the integration branch.
            if !branch.starts_with(&prefix) || branch == integ {
                continue;
            }
            let merged = gh::rev_sha(&lead.worktree, &format!("refs/heads/{branch}"))
                .is_some_and(|h| orch_git::cleanup::is_merged(&lead.worktree, &h, from));
            // `reset_worktree` refuses a worktree on any other branch, or not clean.
            if merged
                && commit::reset_worktree(&a.worktree, &branch, to, self.agent_gitconfig(&a.id).as_deref()).is_ok()
            {
                moved.push(branch);
            } else {
                to_sync.push(a.id);
            }
        }
        let base_commits = orch_git::cleanup::ahead_behind(&lead.worktree, onto, from).0;
        self.run_event(
            &cx.run.id,
            Some(&lead.id),
            "git.rebase",
            json!({"from": from, "to": to, "onto": onto, "base": cx.feature.base, "base_commits": base_commits,
                   "branches_moved": moved, "auto": auto}),
        );
        drop(guard);
        for id in to_sync {
            let _ = self.deliver_kind(
                &id,
                &format!(
                    "ORCH: {integ} was rebased onto {onto}. Call mcp__orch__sync_integration before your next task."
                ),
                TurnKind::Continue,
            );
        }
        // A linked PR is watched from launch: its foreign head clears now.
        let linked = cx.feature.pr_link.is_some() && cx.run.pr_number.is_some();
        if (effective(&cx.run) == RunState::PrOpen || linked)
            && let Some(me) = self.me.upgrade()
        {
            let run = cx.run.id.clone();
            // The single PR, or each open issue PR (now `rewritten`).
            let issues = if cx.run.pr_number.is_some() {
                vec![None]
            } else {
                crate::pr::open_issues(&cx.run).into_iter().map(Some).collect()
            };
            std::thread::spawn(move || {
                for i in issues {
                    me.pr_check_now(&run, i.as_deref(), None);
                }
            });
        }
        moved
    }
}

#[cfg(test)]
#[path = "base_sync_tests.rs"]
mod tests;
