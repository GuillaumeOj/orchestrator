//! The lead keeps its team moving (the user talks to the lead only): the core
//! tells it when a member is stuck, and gives it `team_status`, `nudge` and
//! `resume_agent` to act. Permission prompts stay the user's (ADR-009).

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use orch_protocol::now_ms;
use orch_store::PrMode;

use crate::issues::PrView;

use serde_json::{Value, json};

use crate::attention::{Level, Status, WaitKind, WaitingOn};
use crate::runtime::Runtime;
use crate::state::AgentState;
use crate::store::AgentRecord;
use crate::team::{RunCtx, str_arg};

/// A permission prompt nobody answered this long is worth the lead's note.
pub const WAITING_FOR_USER_MS: u64 = 3 * 60 * 1000;
/// Work queued (or a task idle) this long.
pub const STUCK_MS: u64 = 10 * 60 * 1000;

/// One member's state as the lead sees it: its attention record (P4.1).
#[derive(Clone, Debug, PartialEq)]
pub struct MemberStatus {
    pub agent: String,
    pub node: String,
    pub state: AgentState,
    pub task: Option<u64>,
    pub level: Level,
    pub status: Status,
    /// The record's reason (what it waits on), may be empty.
    pub reason: String,
    /// Since when it is at this level and wait, ms.
    pub since_ms: u64,
    /// Who or what it waits on.
    pub waiting_on: Option<WaitingOn>,
}

impl MemberStatus {
    /// What is wrong, with the start of the episode (one note each). A
    /// member waiting on another agent or a task is waiting, not stuck.
    pub fn stuck(&self, now: u64) -> Option<(&'static str, u64, String)> {
        let mins = crate::now::duration(now.saturating_sub(self.since_ms));
        let waited = |ms: u64| now.saturating_sub(self.since_ms) >= ms;
        let who = &self.agent;
        let why = if self.reason.is_empty() { String::new() } else { format!(" ({})", self.reason) };
        let what = match self.level {
            Level::NeedsYou if waited(WAITING_FOR_USER_MS) => {
                ("waiting_for_user", format!("{who} has waited {mins} for the user{why}"))
            }
            Level::Error => ("error", format!("{who} is in error{why}; resume it or reassign its task")),
            // A pause is the user's choice, not a stuck member.
            Level::Queued if self.status != Status::Paused && waited(STUCK_MS) => {
                ("queued", format!("{who} has had work waiting for {mins}{why}"))
            }
            Level::Idle if self.task.is_some() && waited(STUCK_MS) => (
                "idle_with_task",
                format!(
                    "{who} has been idle for {mins} with task T-{} not reported done",
                    self.task.unwrap_or_default()
                ),
            ),
            _ => return None,
        };
        Some((what.0, self.since_ms, what.1))
    }

    fn line(&self, now: u64) -> String {
        let task = self.task.map(|t| format!(" · T-{t}")).unwrap_or_default();
        let label = self.status.label();
        let reason = if self.reason.is_empty() {
            String::new()
        } else {
            format!(" · {} · {}", self.reason, crate::now::duration(now.saturating_sub(self.since_ms)))
        };
        format!("- {} (`{}`): {label}{reason}{task}", self.agent, self.node)
    }
}

impl Runtime {
    /// Every member of the run but the lead, with its queue facts.
    pub(crate) fn members(&self, cx: &RunCtx) -> Vec<MemberStatus> {
        self.members_of(cx, &self.run_agents(&cx.run.id))
    }

    fn members_of(&self, cx: &RunCtx, agents: &[AgentRecord]) -> Vec<MemberStatus> {
        self.now_pump(false);
        agents
            .iter()
            .filter_map(|a| {
                let seat = a.team.as_ref()?;
                if cx.team.is_lead(&seat.node) {
                    return None;
                }
                let r = self.attention_of(&a.id)?;
                Some(MemberStatus {
                    agent: a.id.clone(),
                    node: seat.node.clone(),
                    state: a.tracker.state,
                    task: seat.task,
                    level: r.level,
                    status: r.status,
                    reason: r.reason,
                    since_ms: r.waiting_on.as_ref().map(|w| w.since_ms).unwrap_or(r.since_ms),
                    waiting_on: r.waiting_on,
                })
            })
            .collect()
    }

    /// Tells the lead about members stuck for a while (once per episode).
    pub(crate) fn supervise(&self, cx: &RunCtx, now: u64) {
        let agents = self.run_agents(&cx.run.id);
        let lead_node = cx.team.lead().map(|n| n.id.as_str());
        let Some(lead) = agents.iter().find(|a| a.team.as_ref().map(|t| t.node.as_str()) == lead_node) else {
            return;
        };
        // Idle after a Stop with background work (§3.2): it waits for its
        // own shells or subagents, which start its next turn. Not stuck.
        let waits_on_background = |id: &str| agents.iter().any(|a| a.id == id && a.tracker.background_tasks > 0);
        let members = self.members_of(cx, &agents);
        let mut text: BTreeMap<String, String> = members
            .iter()
            .filter_map(|m| {
                let (what, since, line) = m.stuck(now)?;
                let waiting = what == "idle_with_task" && waits_on_background(&m.agent);
                (!waiting).then(|| (format!("{}:{what}:{since}", m.agent), line))
            })
            .collect();
        // §3.7: a member waiting on an idle Lead (an unanswered review request
        // or report) is stuck too; its Lead is told, and the user after 10 min more.
        if lead.tracker.state == crate::state::AgentState::Idle {
            for m in &members {
                let Some(w) =
                    m.waiting_on.as_ref().filter(|w| w.kind == WaitKind::Agent && w.r#ref.as_deref() == Some(&lead.id))
                else {
                    continue;
                };
                let key = format!("{}:stuck_wait:{}", m.agent, w.since_ms);
                // A retry of its decision starts the wait's clock again.
                let since = self.house().retried_keys.get(&key).copied().unwrap_or(0).max(w.since_ms);
                let waited = now.saturating_sub(since);
                if waited < crate::stuck::WAIT_ON_LEAD_MS {
                    continue;
                }
                let line = format!(
                    "{} has waited {} for you ({}); answer it",
                    m.agent,
                    crate::now::duration(waited),
                    m.reason
                );
                text.insert(key, line);
                if waited >= crate::stuck::WAIT_ON_LEAD_MS + crate::stuck::WAIT_ESCALATE_MS
                    && let Some(rec) = agents.iter().find(|a| a.id == m.agent)
                {
                    self.raise_delivery(
                        rec,
                        crate::stuck::Raise {
                            episode: "stuck_wait",
                            blocker: "not_idle:idle".into(),
                            since_ms: w.since_ms,
                            messages: vec![],
                            turns: vec![],
                            key: format!("{}:stuck_wait:{}", m.agent, w.since_ms),
                            stuck_event: true,
                        },
                    );
                }
            }
        }
        let new = self.supervised(&cx.run.id, &text.keys().cloned().collect());
        if new.is_empty() {
            return;
        }
        let lines: String = new.iter().map(|k| format!("\n- {}", text[k])).collect();
        let body = format!(
            "Team status:{lines}\n\nUnblock them yourself: mcp__orch__nudge to tell a member what to do, mcp__orch__resume_agent to restart a suspended one, mcp__orch__update_task to reassign. Only a permission prompt needs the user."
        );
        let to_node = lead.team.as_ref().map(|t| t.node.clone()).unwrap_or_default();
        let to = Some(lead.id.clone());
        let _ = self.add_run_message(cx, "orchestrator", None, &to_node, to, "status", &body, json!({"stuck": new}));
        self.run_event(&cx.run.id, Some(&lead.id), "team.stuck", json!({"members": new}));
    }

    /// Tells `agent` something as its next turn: the one handler behind the
    /// lead's `nudge` (`from` "your lead") and the Overwatch's ("the Overwatch").
    pub(crate) fn nudge_agent(&self, agent: &str, from: &str, text: &str) -> Result<(String, Value)> {
        let turn = self.deliver(agent, &format!("ORCH: from {from}: {text}"))?;
        Ok((format!("Told {agent}; it gets it as its next turn."), json!({"turn": turn})))
    }

    /// Restarts a suspended or failed agent so it carries on with its task:
    /// the one handler behind `resume_agent` of the lead (`by` "your lead")
    /// and of the Overwatch. `state`: the agent's state as the caller sees it
    /// (for the refusal). Returns the text, the data and how it went:
    /// `resumed` | `queued` (Pause all holds it) | `restarted_fresh`.
    pub(crate) fn resume_member(
        &self,
        agent: &str,
        actor: &str,
        by: &str,
        state: &str,
    ) -> Result<(String, Value, &'static str)> {
        if self.live(agent).is_some() {
            bail!("{agent} is running ({state}): nudge it instead");
        }
        // Its last start died at once even fresh, or its resume has no
        // session to resume (FR-415): a fresh session with its brief.
        // Queued, not spawned: the Governor admits it like any resume (FR-411).
        if self.resume_failed(agent) {
            let session = self.queue_fresh_restart(agent, &format!("resumed by {by} after a failed start"))?;
            return Ok((
                format!("{agent} restarts as a fresh session with its brief when admitted."),
                json!({"session_id": session}),
                "restarted_fresh",
            ));
        }
        // §3.5: a crashed agent (its restarts used up or not) resumes
        // with its restart budget reset and its `crash` item closed.
        self.clear_crash(agent, actor);
        // A failed resume flags the agent, and the delivery loop never
        // starts a flagged one: the resume is a new attempt.
        self.store.write(|s| {
            if let Some(a) = s.agents.get_mut(agent) {
                a.flag = None;
            }
        })?;
        // Through the Governor like any work: a continue turn.
        let turn = self.deliver_kind(
            agent,
            &format!("ORCH: you were resumed by {by}. Carry on with your task, or report where you are."),
            governor::TurnKind::Continue,
        )?;
        let held = self.with_governor(|g| g.is_paused_all() || g.paused_agents().iter().any(|a| a.0 == agent));
        Ok((format!("{agent} resumes when admitted."), json!({"turn": turn}), if held { "queued" } else { "resumed" }))
    }

    /// `team_status`'s issues: per feature issue its tasks and PR (data),
    /// and the lines that say so (none for a feature without issues).
    fn issues_status(&self, cx: &RunCtx) -> Result<(Vec<Value>, Vec<String>)> {
        let f = &cx.feature;
        if f.issues.is_empty() {
            return Ok((vec![], vec![]));
        }
        let tasks = self.db.tasks(None, None, Some(&cx.run.id))?;
        let view = crate::issues::prs_view(&cx.run, f, &self.run_pr_gates(&cx.run.id));
        let mut data = vec![];
        let mut lines = vec![];
        lines.push(format!("Pull requests: {}", orch_team::prs_line(&f.issue_refs(), f.pr_mode == PrMode::PerIssue)));
        for i in &f.issues {
            let handles: Vec<String> =
                tasks.iter().filter(|t| t.issue.as_deref() == Some(&i.reference)).map(|t| t.handle()).collect();
            // single mode: the feature's one PR is every issue's.
            let pr = match f.pr_mode {
                PrMode::PerIssue => view.iter().find(|v| v.issue.as_deref() == Some(&i.reference)),
                PrMode::Single => view.first(),
            };
            let pr_text = match pr {
                Some(PrView { number: Some(n), state, .. }) => format!("PR #{n} {state}"),
                Some(v) if v.state == "pending" => "PR waiting for the user".into(),
                _ => "no PR yet".into(),
            };
            lines.push(format!(
                "- {}: {} · {pr_text}",
                i.reference,
                if handles.is_empty() { "no task".to_string() } else { format!("tasks {}", handles.join(", ")) }
            ));
            data.push(json!({
                "ref": i.reference, "tasks": handles,
                "pr": pr.filter(|v| v.state != "none").map(|v| json!({"number": v.number, "state": v.state})),
            }));
        }
        Ok((data, lines))
    }

    /// The lead's tools on its team.
    pub(crate) fn lead_tool(&self, cx: &RunCtx, tool: &str, args: &Value) -> Result<(String, Value)> {
        let now = now_ms();
        let member = |args: &Value| -> Result<MemberStatus> {
            let a = str_arg(args, "agent").unwrap_or("");
            self.members(cx)
                .into_iter()
                .find(|m| m.agent == a || m.node == a)
                .ok_or_else(|| anyhow!("no member {a:?} in this team (use team_status)"))
        };
        match tool {
            "team_status" => {
                let ms = self.members(cx);
                let mut lines: Vec<String> = ms.iter().map(|m| m.line(now)).collect();
                if ms.is_empty() {
                    lines.push("No team members have started yet.".into());
                }
                let members: Vec<Value> = ms
                    .iter()
                    .map(|m| {
                        json!({"agent": m.agent, "node": m.node, "state": m.state, "task": m.task,
                        "queue_reason": (m.level == Level::Queued).then_some(&m.reason), "reason": m.reason})
                    })
                    .collect();
                let (issues, text) = self.issues_status(cx)?;
                lines.extend(text);
                Ok((lines.join("\n"), json!({"members": members, "pr_mode": cx.feature.pr_mode, "issues": issues})))
            }
            "nudge" => {
                let m = member(args)?;
                let text = str_arg(args, "text").ok_or_else(|| anyhow!("`text` is required"))?;
                self.nudge_agent(&m.agent, "your lead", text)
            }
            "resume_agent" => {
                let m = member(args)?;
                let (text, data, _) = self.resume_member(&m.agent, "lead", "your lead", m.state.label())?;
                Ok((text, data))
            }
            other => bail!("unknown lead tool {other}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(level: Level) -> MemberStatus {
        MemberStatus {
            agent: "f-back-1".into(),
            node: "back".into(),
            state: AgentState::Idle,
            task: Some(2),
            level,
            status: Status::Idle,
            reason: String::new(),
            since_ms: 0,
            waiting_on: None,
        }
    }

    #[test]
    fn what_counts_as_stuck() {
        let now = 60 * 60_000;
        assert!(m(Level::Running).stuck(now).is_none());
        let (what, _, line) =
            MemberStatus { reason: "permission: Bash ls".into(), ..m(Level::NeedsYou) }.stuck(now).unwrap();
        assert_eq!(
            (what, line.as_str()),
            ("waiting_for_user", "f-back-1 has waited 1 h 00 min for the user (permission: Bash ls)")
        );
        assert!(m(Level::NeedsYou).stuck(WAITING_FOR_USER_MS - 1).is_none());
        assert_eq!(m(Level::Idle).stuck(now).unwrap().0, "idle_with_task");
        assert_eq!(m(Level::Error).stuck(0).unwrap().0, "error");
        let queued = MemberStatus { reason: "memory pressure · live cap 2/2".into(), ..m(Level::Queued) };
        let (what, since, line) = queued.stuck(now).unwrap();
        assert_eq!((what, since), ("queued", 0));
        assert!(line.contains("memory pressure"));
        assert!(MemberStatus { task: None, ..m(Level::Idle) }.stuck(now).is_none());
        // Waiting on another agent or a task is not stuck.
        assert!(m(Level::Waiting).stuck(now).is_none());
        assert!(MemberStatus { status: Status::Paused, ..m(Level::Queued) }.stuck(now).is_none(), "paused by the user");
    }

    /// An idle member whose background work runs is Working, never stuck.
    #[test]
    fn a_member_with_background_work_is_working_not_stuck() {
        let m = MemberStatus {
            status: Status::Working,
            reason: "running 2 background tasks".into(),
            since_ms: 0,
            ..m(Level::Running)
        };
        let now = 3 * 60_000;
        assert_eq!(m.line(now), "- f-back-1 (`back`): Working · running 2 background tasks · 3 min · T-2");
        assert!(m.stuck(60 * 60_000).is_none());
    }
}
