# back notes — where the spec lands (read on origin/main d93475b2, not this stale tree)

## §3.1 Launch from a fresh origin/<base>
- `crates/agent-runtime/src/team.rs` `launch_run` (~l.520): `self.create_worktree(&project.path, Integration{..}, Some(&feature.base))`.
  Before it, only when the integration branch does not exist yet: take `pr_watch` lock, `gh::fetch_branches(repo, [&gh::branch_refspec(base)], FETCH_DEADLINE)`
  (as `rebase.rs:75`, explicit refspec so `origin/<base>` is updated), resolve start ref (`origin/<base>` if it exists, else local `<base>`), keep the fetch error.
- `run.launched` event (`team.rs` ~l.554, `json!({team, version, feature})`): add `start_point`, `start_sha`, `fetch_error`.
  Extra lead line on failed fetch goes with the brief built in `start_lead` (`team.rs:572`).
- `crates/orch-git/src/worktree.rs`: `ensure` (l.169) fills `WorktreeRow.base` from the `base` arg; `complete` (l.208) runs
  `worktree add -q -b <branch> <path> <row.base>` (l.226). Needs a start-point separate from `row.base` (row.base must stay `main`)
  and `--no-track`. `complete` is also the reconciler's entry (`reconcile.rs:144`, row `creating`), so a start point must survive a crash:
  simplest is to add `start_point: Option<String>` to the ledger row? That touches `orch_store::WorktreeRow` (persisted) — prefer passing it only through
  `ensure` (new param or a `ensure_from` sibling) and, in `complete`, deriving it from git: `origin/<row.base>` if `refs/remotes/origin/<base>` exists, else `row.base`.
  That derivation alone gives the right start for the reconciler, and the fetch at launch just refreshes the ref. Consider doing only this (no new param).
  Careful: `complete` also serves Solo/specialist worktrees (`Runtime::start`, `team.rs:954` task worktrees) — spec says solo is out of scope and task worktrees
  branch from the integration branch (base = integration branch name, no `origin/` ref) so they are unaffected; limit the `origin/` preference to Integration kind if in doubt.
- `runtime.rs:913` `create_worktree` is the thin wrapper; `ensure` has other callers in tests (`worktree.rs:361+`).

## §3.2 Base sync at spec approval
- `inbox.rs:1046` (`("gate","spec_approval", Approve)`) calls `spec_decided(payload, agent, true, None)`, then `sent = agent.is_some()`.
- `team.rs:2296` `spec_decided`: on approve it does `advance_run(.., Planning, "spec approved")` then delivers the fixed "ORCH: approved: proceed…" text.
  Change: on approve spawn a thread (`self.me.upgrade()`, as `after_rebase` does) that does fetch (pr_watch guard) -> sync -> `advance_run(Planning)` -> deliver. The run stays `spec_gate`
  meanwhile; tasks are refused before Planning. Reject path unchanged.
- New fn (put in `rebase.rs`, shares helpers): checks dirty/rebase-in-progress (`commit::rebase_in_progress`, status), lead busy (`state.rs:257 is_busy` on the lead's tracker),
  tasks in flight (same filter as `rebase.rs:55`, factor it out into one helper), ancestor check (`gh`/cleanup `ahead_behind(onto, head).0 == 0`), then
  `commit::rebase_worktree(lead worktree, "origin/<base>", lead gitconfig)` (`orch-git/commit.rs:366`). Conflict -> `commit::rebase_abort` (l.425) + `git.base_sync_failed`.
  Success -> `after_rebase(cx, lead, from, to, onto)` (`rebase.rs:173`) — add an `auto: bool` param: json at l.~199 gets `"auto": auto`; existing caller passes false.
  Note `after_rebase` calls `pr_check_now` only for PR open/linked runs: fine. It holds `pr_watch` itself, so do not hold it around the call.
- `set_rebase_label` is only for conflicts left in progress; the auto path aborts, so no label.
- Lead agent record/worktree: `cx.feature.integration_worktree`; gitconfig `agent_gitconfig(lead_id)`.

## §3.3 rebase_base from spec
- `rebase.rs:49-51`: the `else if !matches!(state, Integrating | PrOpen)` arm -> `Spec | Planning | Executing | Integrating | PrOpen`; new refusal text (api-contract §4).
  `pr_head` arm (l.45) unchanged. `effective(&cx.run)` (`team.rs:232`) resolves paused/deferred.
  Existing tests asserting the old text: `pr_push_tests.rs:228` ("while integrating") and `pr.rs` ~1392-1414: update.
- Tool text: `orch-mcp/src/lib.rs:207` description (replace per api-contract §4; keep the `pr_head` sentence).
- Lead protocol: `orch-team/src/compile.rs` `lead_protocol` l.325+: step 4 (add one sentence), step 7 (l.345 "once every task is merged" -> from the spec step on). There may be snapshot/golden tests on this text.
- SPEC FR-402 at `docs/SPEC.md:217` (the `rebase_base(abort?)` clause says "once every task is merged"; also the crate README `agent-runtime/README.md:449` "integrating or pr_open", `orch-team/README.md`).

## Risks
- `WorktreeRow.base` readers: `orch-git/cleanup.rs:175-176` (unmerged_commits / merged against base) and `worktree.rs:226`. Keep it the plain branch name or cleanup compares against a stale local `main`
  (pre-existing; fine). Do NOT put `origin/main` in it. `pr_link_tests.rs:198` asserts the row keeps the PR base.
- `spec_decided` currently runs under the inbox decide call: moving to a thread must keep `sent`/`effect` semantics (`inbox.rs:1048`), and tests that assert Planning right after approve (`team.rs:3061-3076`, `inbox.rs:1721,1776`, e2e `e2e_fake_claude.rs:584`) now need a wait.
- Crash/stop during the background sync: the spec gate is already decided but the run is still `spec_gate`. Add a reconcile step at startup
  (decided approved spec gate + run in `spec_gate` -> `advance_run(Planning)` + message to the lead without the sync) and test it.
- Linked features (`feature.pr_link`): skip the launch start point and the base sync (spec §3.1/§3.2); their integration branch is the PR head.
- Lock order: the thread takes `pr_watch` for the fetch, releases, then `after_rebase` retakes it: don't nest (std Mutex, not reentrant).
- Lead busy: by approval time the lead normally ended its turn (it was told to), but its Stop may not be recorded yet: expect flaky `lead_busy`; consider a short wait/retry.
- `intake/work.rs:1075` maps `run.state spec_gate->planning` to `spec_approved`: that now fires after the sync, fine.
- Offline launch with no `origin/<base>` ref at all and no fetch: fall back to local base, no `fetch_error` when there is no `origin` remote (acceptance 3).
- Cleanup compares the branch with local `<base>` (row.base): when local main is ahead/behind origin, "merged"/"unmerged commits" are relative to local main (pre-existing, spec keeps it).
