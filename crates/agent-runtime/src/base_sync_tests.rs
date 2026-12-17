//! fix-rebase-on-base spec §5: the launch from a fresh `origin/<base>`
//! (§3.1), the base sync at spec approval (§3.2) and `rebase_base` from the
//! spec step on (§3.3), with a local bare repo as `origin`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use orch_git::fixtures::{commit_file, git as g};
use orch_protocol::InboxDecision;
use orch_store::{InboxStatus, TeamRun};
use orch_team::RunState;
use serde_json::{Value, json};

use crate::runtime::Runtime;
use crate::state::AgentState;
use crate::team::LaunchSpec;
use crate::team::tests::{call, ok, queued, setup, wait_planned, write_commit};

const LEAD: &str = "fx-lead-1";
const SPEC: &str = ".orchestrator/features/fx/spec.md";

struct Fx {
    _d: tempfile::TempDir,
    _rd: tempfile::TempDir,
    rt: Arc<Runtime>,
    repo: PathBuf,
    pid: String,
    /// A clone of `origin` that moves `main` as someone else would.
    other: PathBuf,
}

/// The team setup, its repo with a bare `origin` (fetched once) and another clone.
fn fx() -> Fx {
    let (d, rt, rd, repo, pid) = setup();
    let origin = rd.path().join("origin.git");
    g(rd.path(), &["clone", "-q", "--bare", repo.to_str().unwrap(), origin.to_str().unwrap()]);
    g(&repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
    g(&repo, &["fetch", "-q", "origin"]);
    let other = rd.path().join("other");
    g(rd.path(), &["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
    Fx { _d: d, _rd: rd, rt, repo, pid, other }
}

impl Fx {
    /// Someone pushes `file` to `origin/main`; its new sha.
    fn main_moves(&self, file: &str, body: &str) -> String {
        commit_file(&self.other, file, body, &format!("main: {file}"));
        g(&self.other, &["push", "-q", "origin", "main"]);
        rev(&self.other, "HEAD")
    }

    fn launch(&self) -> TeamRun {
        self.rt
            .launch(&LaunchSpec {
                project_id: self.pid.clone(),
                team_id: "bugfix-squad".into(),
                slug: "fx".into(),
                title: "Fix X".into(),
                brief: "Fix the X bug.".into(),
                ..Default::default()
            })
            .unwrap()
    }

    /// Launched, its spec committed and sent to the gate (`spec_gate`).
    fn at_gate(&self) -> TeamRun {
        let run = self.launch();
        write_commit(&self.rt, LEAD, SPEC, "# Fix X\n");
        ok(&self.rt, LEAD, "request_spec_approval", json!({"summary": "s"}));
        run
    }

    fn approve(&self, run: &TeamRun) {
        let gate = self.rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
        self.rt.decide(gate.id, InboxDecision::Approve, None, None).unwrap();
        wait_planned(&self.rt, &run.id);
    }

    /// The run's events of `kind`, oldest first.
    fn events(&self, run: &TeamRun, kind: &str) -> Vec<Value> {
        self.rt.db.flush().unwrap();
        let mut v: Vec<Value> = self
            .rt
            .db
            .run_events(&run.id, 500)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.detail)
            .collect();
        v.reverse();
        v
    }

    /// The run's event kinds, oldest first.
    fn kinds(&self, run: &TeamRun) -> Vec<String> {
        self.rt.db.flush().unwrap();
        let mut v: Vec<String> = self.rt.db.run_events(&run.id, 500).unwrap().into_iter().map(|e| e.kind).collect();
        v.reverse();
        v
    }

    fn approval_text(&self) -> String {
        queued(&self.rt, LEAD).into_iter().find(|b| b.contains("approved: proceed")).expect("the lead was told")
    }
}

fn rev(dir: &Path, r: &str) -> String {
    g(dir, &["rev-parse", r]).trim().to_string()
}

fn lead_wt(rt: &Runtime) -> PathBuf {
    rt.store.read(|s| s.agents[LEAD].worktree.clone())
}

fn state(rt: &Runtime, run: &TeamRun) -> RunState {
    rt.db.run(&run.id).unwrap().unwrap().status
}

/// §5.1: local `main` behind `origin/main`: the branch starts at the commit
/// fetched now, tracks nothing, and its row keeps `main` as its base.
#[test]
fn a_launch_branches_from_the_fetched_origin_base_without_tracking_it() {
    let fx = fx();
    let local = rev(&fx.repo, "main");
    let moved = fx.main_moves("m1.txt", "1");
    assert_eq!(rev(&fx.repo, "origin/main"), local, "not fetched yet");
    let run = fx.launch();
    let wt = lead_wt(&fx.rt);
    assert_eq!(rev(&wt, "HEAD"), moved);
    assert_eq!(rev(&fx.repo, "main"), local, "the user's main is not moved");
    let tracking = std::process::Command::new("git")
        .args(["-C", fx.repo.to_str().unwrap(), "config", "--get", "branch.orch/fx/integration.merge"])
        .output()
        .unwrap();
    assert!(!tracking.status.success(), "no upstream: {}", String::from_utf8_lossy(&tracking.stdout));
    let row = fx.rt.store.read(|s| s.worktrees.get(&wt).cloned().unwrap());
    assert_eq!(row.base, "main");
    let launched = &fx.events(&run, "run.launched")[0];
    assert_eq!(launched["start_point"], "origin/main");
    assert_eq!(launched["start_sha"], json!(moved));
    assert!(launched.get("fetch_error").is_none(), "{launched}");
    assert!(!queued(&fx.rt, LEAD)[0].contains("could not fetch"));
}

/// §5.2: offline, the last fetched `origin/main` is used and the lead told.
#[test]
fn an_offline_launch_uses_the_last_fetched_origin_and_tells_the_lead() {
    let fx = fx();
    let fetched = fx.main_moves("m1.txt", "1");
    g(&fx.repo, &["fetch", "-q", "origin"]);
    fx.main_moves("m2.txt", "2");
    g(&fx.repo, &["remote", "set-url", "origin", "/nonexistent/origin.git"]);
    let run = fx.launch();
    assert_eq!(rev(&lead_wt(&fx.rt), "HEAD"), fetched);
    let launched = &fx.events(&run, "run.launched")[0];
    assert_eq!(
        (launched["start_point"].as_str(), launched["start_sha"].as_str()),
        (Some("origin/main"), Some(&*fetched))
    );
    assert!(launched["fetch_error"].as_str().is_some_and(|e| !e.is_empty()), "{launched}");
    let brief = &queued(&fx.rt, LEAD)[0];
    assert!(brief.starts_with("ORCH: you lead the team"), "{brief}");
    assert!(
        brief.contains("The core could not fetch origin/main (")
            && brief.contains("the integration branch starts from origin/main as last fetched; call mcp__orch__rebase_base before creating tasks once the network is back."),
        "{brief}"
    );
}

/// §5.3: no `origin`: no fetch, the local base, as before.
#[test]
fn with_no_origin_the_launch_uses_the_local_base() {
    let (_d, rt, _rd, repo, pid) = setup();
    let run = rt
        .launch(&LaunchSpec {
            project_id: pid,
            team_id: "bugfix-squad".into(),
            slug: "fx".into(),
            title: "Fix X".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rev(&lead_wt(&rt), "HEAD"), rev(&repo, "main"));
    rt.db.flush().unwrap();
    let launched = rt.db.run_events(&run.id, 50).unwrap().into_iter().find(|e| e.kind == "run.launched").unwrap();
    assert_eq!(launched.detail["start_point"], "main");
    assert_eq!(launched.detail["start_sha"], json!(rev(&repo, "main")));
    assert!(launched.detail.get("fetch_error").is_none());
    // Approved with no origin: straight to Planning, the usual words.
    write_commit(&rt, LEAD, SPEC, "# Fix X\n");
    ok(&rt, LEAD, "request_spec_approval", json!({"summary": "s"}));
    let gate = rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
    rt.decide(gate.id, InboxDecision::Approve, None, None).unwrap();
    assert_eq!(rt.db.run(&run.id).unwrap().unwrap().status, RunState::Planning);
}

/// §5.4: `origin/main` moved since the launch: rebased (the docs on top),
/// `git.rebase {auto}`, then Planning, then the lead told the count.
#[test]
fn an_approval_brings_the_moved_base_in_before_planning() {
    let fx = fx();
    let run = fx.at_gate();
    let moved = fx.main_moves("m1.txt", "1");
    fx.main_moves("m2.txt", "2");
    fx.approve(&run);
    let wt = lead_wt(&fx.rt);
    assert!(orch_git::cleanup::is_merged(&wt, &moved, "HEAD"));
    assert_eq!(g(&wt, &["log", "-1", "--format=%s"]).trim(), format!("add {SPEC}"), "the docs on top");
    let rebase = &fx.events(&run, "git.rebase")[0];
    assert_eq!((rebase["auto"].as_bool(), rebase["base_commits"].as_u64()), (Some(true), Some(2)));
    assert_eq!(rebase["onto"], "origin/main");
    let kinds = fx.kinds(&run);
    let at = |k: &str| kinds.iter().rposition(|x| x == k).unwrap();
    assert!(at("git.rebase") < at("run.state"), "rebased before planning: {kinds:?}");
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    let text = fx.approval_text();
    assert!(
        text.contains(
            "The integration branch was rebased onto origin/main (2 new commits from main). Create the tasks"
        ),
        "{text}"
    );
    assert!(fx.events(&run, "git.base_sync_failed").is_empty());
}

/// §5.5: already up to date: no rebase, the usual message.
#[test]
fn an_approval_with_the_base_already_in_changes_nothing() {
    let fx = fx();
    let run = fx.at_gate();
    let head = rev(&lead_wt(&fx.rt), "HEAD");
    fx.approve(&run);
    assert_eq!(rev(&lead_wt(&fx.rt), "HEAD"), head);
    assert!(fx.events(&run, "git.rebase").is_empty() && fx.events(&run, "git.base_sync_failed").is_empty());
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    assert!(fx.approval_text().starts_with("ORCH: approved: proceed. The user approved the spec. Create the tasks"));
}

/// §5.6: a conflicting base: aborted, `git.base_sync_failed {conflict}`,
/// Planning, and the lead told to call `rebase_base`.
#[test]
fn a_conflicting_base_is_aborted_and_the_lead_told_to_rebase() {
    let fx = fx();
    let run = fx.launch();
    write_commit(&fx.rt, LEAD, "README.md", "# ours\n");
    write_commit(&fx.rt, LEAD, SPEC, "# Fix X\n");
    ok(&fx.rt, LEAD, "request_spec_approval", json!({"summary": "s"}));
    fx.main_moves("README.md", "# theirs\n");
    let wt = lead_wt(&fx.rt);
    let head = rev(&wt, "HEAD");
    fx.approve(&run);
    assert_eq!(rev(&wt, "HEAD"), head, "the branch is unchanged");
    assert!(!orch_git::commit::rebase_in_progress(&wt), "no rebase left in progress");
    assert_eq!(orch_git::worktree::inspect(&wt).dirty, 0);
    let failed = &fx.events(&run, "git.base_sync_failed")[0];
    assert_eq!(failed["reason"], "conflict");
    assert_eq!(failed["files"], json!(["README.md"]));
    assert_eq!((failed["base"].as_str(), failed["onto"].as_str()), (Some("main"), Some("origin/main")));
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    let text = fx.approval_text();
    assert!(
        text.contains("could not be brought up to date with origin/main (conflicts in README.md). Call mcp__orch__rebase_base (fix any conflict, then mcp__orch__commit) before creating tasks. Then create the tasks"),
        "{text}"
    );
}

/// §5.7: a dirty worktree is never rebased.
#[test]
fn a_dirty_worktree_skips_the_sync() {
    let fx = fx();
    let run = fx.at_gate();
    fx.main_moves("m1.txt", "1");
    let wt = lead_wt(&fx.rt);
    std::fs::write(wt.join("scratch.txt"), "wip").unwrap();
    let head = rev(&wt, "HEAD");
    fx.approve(&run);
    assert_eq!(rev(&wt, "HEAD"), head);
    assert_eq!(fx.events(&run, "git.base_sync_failed")[0]["reason"], "dirty");
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    assert!(fx.approval_text().contains("Call mcp__orch__rebase_base"));
}

/// §5.7: a lead still in its turn past the wait: skipped; one whose turn
/// ends within it: synced.
#[test]
fn a_working_lead_skips_the_sync_unless_its_turn_ends_within_the_wait() {
    let fx = fx();
    let run = fx.at_gate();
    fx.main_moves("m1.txt", "1");
    let set =
        |rt: &Runtime, s: AgentState| rt.store.write(|st| st.agents.get_mut(LEAD).unwrap().tracker.state = s).unwrap();
    set(&fx.rt, AgentState::Working);
    *fx.rt.lead_idle_wait.lock().unwrap() = Duration::ZERO;
    let head = rev(&lead_wt(&fx.rt), "HEAD");
    fx.approve(&run);
    assert_eq!(rev(&lead_wt(&fx.rt), "HEAD"), head);
    let failed = &fx.events(&run, "git.base_sync_failed")[0];
    assert_eq!(failed["reason"], "lead_busy");
    assert!(fx.approval_text().contains("(you were working)"));

    // The same with the lead's Stop landing 300 ms after the approval.
    let fx = self::fx();
    let run = fx.at_gate();
    fx.main_moves("m1.txt", "1");
    set(&fx.rt, AgentState::Working);
    *fx.rt.lead_idle_wait.lock().unwrap() = Duration::from_secs(10);
    let rt = fx.rt.clone();
    let stop = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        set(&rt, AgentState::Idle);
    });
    fx.approve(&run);
    stop.join().unwrap();
    assert_eq!(fx.events(&run, "git.rebase")[0]["auto"], true);
    assert!(fx.events(&run, "git.base_sync_failed").is_empty());
}

/// §5.7: the fetch fails: skipped with its error, approval through.
#[test]
fn a_failed_fetch_skips_the_sync() {
    let fx = fx();
    let run = fx.at_gate();
    g(&fx.repo, &["remote", "set-url", "origin", "/nonexistent/origin.git"]);
    fx.approve(&run);
    let failed = &fx.events(&run, "git.base_sync_failed")[0];
    assert_eq!(failed["reason"], "fetch");
    assert!(failed["error"].as_str().is_some_and(|e| !e.is_empty()), "{failed}");
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    assert!(fx.approval_text().contains("(fetching origin/main failed: "));
}

/// §3.2.8: approved, then the core stopped before the sync: at startup the
/// run goes on to Planning and the lead is told the sync did not run.
#[test]
fn an_approved_spec_gate_left_unadvanced_is_finished_at_startup() {
    let fx = fx();
    let run = fx.at_gate();
    let gate = fx.rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
    // Decided as the user's Approve records it, with no follow-up.
    let word = orch_store::tag(&InboxDecision::Approve);
    fx.rt
        .store
        .write(|s| s.close_inbox(gate.id, InboxStatus::Decided, Some(word), "user").map(|_| ()))
        .unwrap()
        .unwrap();
    fx.rt.finish_approved_spec_gates();
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    let text = fx.approval_text();
    assert!(text.contains("(the core restarted before it ran). Call mcp__orch__rebase_base"), "{text}");
    // Once only.
    fx.rt.finish_approved_spec_gates();
    assert_eq!(queued(&fx.rt, LEAD).iter().filter(|b| b.contains("approved: proceed")).count(), 1);
}

/// A pending spec gate is not an approval.
#[test]
fn a_pending_spec_gate_is_left_alone_at_startup() {
    let fx = fx();
    let run = fx.at_gate();
    fx.rt.finish_approved_spec_gates();
    assert_eq!(state(&fx.rt, &run), RunState::SpecGate);
}

/// §5.8: `rebase_base` from `spec` and `planning`, refused at the spec gate.
#[test]
fn rebase_base_works_from_the_spec_step_and_not_at_the_gate() {
    let fx = fx();
    let run = fx.launch();
    assert_eq!(state(&fx.rt, &run), RunState::Spec);
    write_commit(&fx.rt, LEAD, SPEC, "# Fix X\n");
    let m1 = fx.main_moves("m1.txt", "1");
    let text = ok(&fx.rt, LEAD, "rebase_base", json!({}));
    assert!(text.starts_with("Rebased orch/fx/integration onto origin/main"), "{text}");
    assert!(orch_git::cleanup::is_merged(&lead_wt(&fx.rt), &m1, "HEAD"));
    let manual = &fx.events(&run, "git.rebase")[0];
    assert_eq!(manual["auto"], false, "the lead's own rebase");

    ok(&fx.rt, LEAD, "request_spec_approval", json!({"summary": "s"}));
    let (err, text) = call(&fx.rt, LEAD, "rebase_base", json!({}));
    assert!(err, "{text}");
    assert!(
        text.contains("the base is brought in from the spec step on, while the run is not at a gate, finished or a draft (this run is"),
        "{text}"
    );
    fx.approve(&run);
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    let m2 = fx.main_moves("m2.txt", "2");
    assert!(ok(&fx.rt, LEAD, "rebase_base", json!({})).starts_with("Rebased"));
    assert!(orch_git::cleanup::is_merged(&lead_wt(&fx.rt), &m2, "HEAD"));
    // A task in flight still refuses it (the shared filter).
    ok(&fx.rt, LEAD, "create_task", json!({"title": "API", "node": "back"}));
    fx.rt.team_tick();
    assert!(call(&fx.rt, LEAD, "rebase_base", json!({})).1.contains("still open: T-"));
}

/// The base sync refuses tasks in flight with the same filter as `rebase_base`.
#[test]
fn the_base_sync_skips_tasks_in_flight() {
    let fx = fx();
    let run = fx.at_gate();
    fx.main_moves("m1.txt", "1");
    // A task already in progress (here put there by hand: none can be created at the gate).
    let cx = fx.rt.run_ctx(&run.id).unwrap();
    let t = orch_store::Task {
        id: 0,
        project_id: cx.project.id.clone(),
        backend: "local".into(),
        external_id: None,
        feature_id: Some(cx.feature.id.clone()),
        team_run_id: Some(run.id.clone()),
        title: "API".into(),
        body: String::new(),
        status: orch_team::TaskStatus::InProgress,
        node: Some("back".into()),
        agent_id: None,
        depends_on: vec![],
        branch: Some("orch/fx/back-1".into()),
        pr_url: None,
        notes: vec![],
        created_at_ms: 1,
        updated_at_ms: 1,
        remote_updated_at: None,
        flow: Default::default(),
        issue: None,
        reported_sha: None,
    };
    let id = fx.rt.db.upsert_task(&t).unwrap();
    let busy = format!("{} (In progress)", orch_store::Task { id, ..t }.handle());
    assert_eq!(fx.rt.tasks_in_flight(&run.id).unwrap(), vec![busy.clone()]);
    let sync = fx.rt.base_sync(&cx);
    assert!(matches!(&sync, crate::rebase::BaseSync::Failed(w) if w.starts_with("tasks in flight: ")), "{sync:?}");
    let failed = &fx.events(&run, "git.base_sync_failed")[0];
    assert_eq!((failed["reason"].as_str(), failed["tasks"].clone()), (Some("tasks_in_flight"), json!([busy])));
}

/// The core stopped inside the sync's own rebase: at startup it is aborted
/// (the branch back as it was) before the lead is told; a run whose sync
/// thread is running is left to it.
#[test]
fn a_rebase_left_by_the_sync_is_aborted_at_startup() {
    let fx = fx();
    let run = fx.launch();
    write_commit(&fx.rt, LEAD, "README.md", "# ours\n");
    write_commit(&fx.rt, LEAD, SPEC, "# Fix X\n");
    ok(&fx.rt, LEAD, "request_spec_approval", json!({"summary": "s"}));
    fx.main_moves("README.md", "# theirs\n");
    let wt = lead_wt(&fx.rt);
    let head = rev(&wt, "HEAD");
    g(&fx.repo, &["fetch", "-q", "origin"]);
    let r = orch_git::commit::rebase_worktree(&wt, "origin/main", None).unwrap();
    assert!(matches!(r, orch_git::commit::RebaseOutcome::Conflict { .. }), "{r:?}");
    let gate = fx.rt.store.read(|s| s.inbox.iter().find(|i| i.pending() && i.kind == "gate").cloned().unwrap());
    let word = orch_store::tag(&InboxDecision::Approve);
    fx.rt
        .store
        .write(|s| s.close_inbox(gate.id, InboxStatus::Decided, Some(word), "user").map(|_| ()))
        .unwrap()
        .unwrap();
    // Its sync thread still running: left alone.
    fx.rt.base_syncing.lock().unwrap().insert(run.id.clone());
    fx.rt.finish_approved_spec_gates();
    assert_eq!(state(&fx.rt, &run), RunState::SpecGate);
    fx.rt.base_syncing.lock().unwrap().clear();
    fx.rt.finish_approved_spec_gates();
    assert!(!orch_git::commit::rebase_in_progress(&wt));
    assert_eq!(rev(&wt, "HEAD"), head, "the branch is back where it was");
    assert_eq!(state(&fx.rt, &run), RunState::Planning);
    assert!(fx.approval_text().contains("the core restarted before it ran"));
}
