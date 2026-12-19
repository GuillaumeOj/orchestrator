# Fix: feature stuck at "Integrating" while its PR is open

## What happened

In project harvey, the run of feature `settings-window-sections-skeleton-own-ca` shows
**Integrating**, but PR #276 is open on GitHub for its integration branch
(`orch/settings-window-sections-skeleton-own-ca/integration` → `main`).

The lead received this message twice (21:25 and 21:36 on 2026-12-18), each time after the
user approved the PR gate:

> ORCH: the user approved, but pushing or opening the PR failed: gh pr create … a pull
> request for branch "orch/settings-window-sections-skeleton-own-ca/integration" into
> branch "main" already exists: https://github.com/GuillaumeOj/harvey/pull/276

## Root cause

`Runtime::open_pr` (`crates/agent-runtime/src/inbox.rs`) pushes the branch and then
runs `gh pr create`. When `gh pr create` fails, the whole gate counts as failed:
`pr_opened(agent, None)` (`crates/agent-runtime/src/pr.rs`) moves the run back to
`integrating` ("pull request failed"). `pr_number` is never set, so `pr_tick` never
watches the PR. Nothing can move the run on: each new `request_pr` fails the same way,
because the PR is still there.

`gh pr create` refuses when the branch already has an open PR. That happens when an
earlier attempt opened the PR but the app never recorded it: `gh` failed or timed out
after GitHub created the PR, or the app stopped or updated in between. It also happens
when someone opened the PR outside the app. Whichever way the PR got there, the PR the
user approved does exist on GitHub, and the app should follow it.

## Fix (backend only)

1. **Adopt the branch's existing PR.** In `open_pr`, if the push succeeded but
   `gh pr create` failed, look up the branch's PR (`gh pr view <branch> --json
   number,url,state,baseRefName,headRefName`). Adopt it only if it is **OPEN**, its head
   is the gate's branch and its base is the gate's base. Adopting means doing exactly what
   a successful creation does: the gate item reaches `pr_opened`, the audit entry is `ok`,
   `run.pr_opened` goes on the timeline, the run moves to `pr_open` with `pr_number` and
   `pr_url` set, and the first `pr_check_now` runs. The lead is told:
   `ORCH: the user approved; the orchestrator pushed <branch>. It already had PR #N open
   (<url>), which the orchestrator now follows.`
   The adopted PR's title and body are left as they are.
2. **The same in `per_issue` mode.** The issue gate goes through the same `open_pr`
   path. On adoption it goes through `issue_pr_opened` with the found URL.
3. **No adoption otherwise.** If the push failed, if no PR is found, or if the PR found
   is closed, merged, or on another base or head, the behaviour stays as it is today: the
   gate fails, the run goes back to `integrating`, and the lead gets the error.
4. `gh::pr_lookup` / `parse_pr_lookup` return the state, base and head as well. The
   existing caller, the "number unknown" fallback in `pr_opened`, keeps working and
   checks that the PR is open.

## Recovering the stuck harvey run

Once a build with this fix is installed, the lead of
`settings-window-sections-skeleton-own-ca` calls `mcp__orch__request_pr` again, and the
user approves the gate. The push succeeds, `gh pr create` reports that the PR already
exists, the app adopts PR #276, and the run shows **PR open**. No database edit is needed.

## Tests (agent-runtime)

- Gate approved, push ok, create fails "already exists", lookup finds an OPEN PR with the
  same head and base: the run is `pr_open`, `pr_number` = N, the item reaches
  `pr_opened`, and the lead's message names PR #N.
- Same, but the lookup finds a CLOSED (or MERGED) PR, or one on another base: the run is
  `integrating` and the gate failed, as today.
- The push fails: there is no lookup and nothing is adopted.
- `per_issue`: the issue gate adopts the issue branch's open PR, and the issue's
  `RunPr` entry is recorded.
- `parse_pr_lookup` parses the new fields.

## Out of scope

- A startup sweep that links open PRs to `integrating` runs without a gate. Adoption
  happens only when the user has approved opening a PR for that branch.
- UI changes: the status label follows the run state as it does today.
