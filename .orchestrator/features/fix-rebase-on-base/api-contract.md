# Fix rebase on base — API contract (core ↔ UI, core ↔ lead)

All events are run events (`run_event`, shown on the run timeline). Fields not
listed are unchanged.

## 1. `run.launched` (extended)

```json
{
  "team": "dev-team", "version": 3, "feature": "fix-rebase-on-base",
  "start_point": "origin/main",          // the ref the integration branch was created from:
                                          // "origin/<base>" or "<base>" (local); absent when the
                                          // launch reused an existing integration branch
  "start_sha": "6b0ce7d4…",              // full sha of that ref; present exactly when start_point is
  "fetch_error": "git fetch: timed out"  // only when the fetch at launch failed
}
```

## 2. Base sync at spec approval

### `git.rebase` (extended)

Emitted by `after_rebase` as today; the base sync adds `"auto": true`. The lead's
own `rebase_base` emits it without `auto` (or `false`).

```json
{ "from": "…", "to": "…", "onto": "origin/main", "base": "main", "base_commits": 124,
  "branches_moved": [], "auto": true }
```

### `git.base_sync_failed` (new)

```json
{
  "base": "main",
  "onto": "origin/main",
  "reason": "conflict" | "fetch" | "dirty" | "lead_busy" | "tasks_in_flight",
  "files": ["crates/x.rs"],          // reason "conflict" only
  "error": "…",                      // reason "fetch" only
  "tasks": ["T-3 (In progress)"]     // reason "tasks_in_flight" only
}
```

An "already up to date" sync emits nothing.

## 3. Messages to the lead

Spec approved (one of, then the existing "Create the tasks…" sentence):

- rebased: `ORCH: approved: proceed. The user approved the spec. The integration branch was rebased onto origin/main (N new commits from main). Create the tasks …`
- up to date: unchanged text.
- failed: `ORCH: approved: proceed. The user approved the spec. The integration branch could not be brought up to date with origin/main (<why>). Call mcp__orch__rebase_base (fix any conflict, then mcp__orch__commit) before creating tasks. Then create the tasks …`

Launch with a failed fetch: the extra line of spec §3.1.5 after the brief.

## 4. `rebase_base` tool

Arguments unchanged. Refusal text for a wrong state:
`the base is brought in from the spec step on, while the run is not at a gate, finished or a draft (this run is <state>)`.

MCP description (orch-mcp):
`Bring the base branch in: fetch origin/<base> and rebase the integration branch onto it (task merges are kept). From the spec step on, once every task is merged or not started, and with no gate or PR/update request waiting for the user. On a conflict the rebase stops: fix the files, then call commit to continue; `abort` gives up and restores the branch. Then run the tests (and, once the PR is open, call request_pr to push).`
