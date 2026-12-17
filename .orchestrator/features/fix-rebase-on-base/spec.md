# Fix rebase on base — spec

## 1. Problem

A team's integration branch often starts out of date, and the user has to bring
the base in by hand before any task can start. The Overwatch reports it like this:

> Before the settings tasks (#37) can start, the integration branch needs rebasing
> onto the current main. It's 29 commits behind my local origin/main (it's missing
> #35 and #38), and #36 isn't in my local refs at all. The sandbox can't fetch from GitHub.

(#35, #36, #37 and #38 were merged PRs; that feature was missing all of them.)

This very feature shows the problem: `orch/fix-rebase-on-base/integration` was
created on `067445c2` (PR #82), the tip of the user's **local** `main`, while
`origin/main` is at PR #93, **124 commits ahead**.

### Root causes (in the code)

1. **The integration branch starts from the local base branch.**
   `Runtime::launch` (`agent-runtime/src/team.rs`) calls `create_worktree(...,
   Some(&feature.base))` with `feature.base = "main"`, and `orch_git::worktree::complete`
   runs `git worktree add -b <integ> <path> main`. That is the local `main`,
   which nobody pulls: the app only fetches (`fetch --all`, FR-103), so `origin/main`
   moves but `refs/heads/main` does not. Nothing is fetched at launch either.
2. **Nothing catches up before the tasks start.** Between launch and the spec
   approval (hours, sometimes days) the base keeps moving, and a feature launched
   again reuses its existing integration branch as it is.
3. **The lead can't do it either.** `rebase_base` is refused before `Integrating`
   (`rebase.rs`: "the base is brought in while integrating or once the PR is open").
   Today's workaround is to merge a throw-away docs task first so the run reaches
   Integrating, then rebase, then create the real tasks. Agents can't fetch from
   GitHub in their sandbox, so they can't help themselves.

## 2. Goal

Tasks always start from an integration branch that contains the current
`origin/<base>`, with no action from the user, and the lead can bring the base in
itself at any time no task is in flight.

## 3. Behaviour

### 3.1 Launch: branch from a fresh `origin/<base>`

When a launch **creates** the integration branch (it doesn't exist yet):

1. The core fetches `origin/<base>` in the project's repository
   (`gh::fetch_branches(repo, &[&gh::branch_refspec(base)], FETCH_DEADLINE)`: the
   explicit refspec updates `origin/<base>` even in a single-branch clone; under the
   `pr_watch` guard like `rebase_base`, so it never runs beside the PR watcher's
   fetch). A repository with no `origin` remote gets no fetch and no `fetch_error`.
2. Start point: `origin/<base>` when that ref exists (fetched now, or as last
   fetched when the fetch failed); otherwise the local `<base>` (a repository with
   no `origin`, or a base that exists only locally).
   - The PR targets `origin/<base>`, so it wins over a local branch that is
     behind it **or** ahead of it (unpushed local commits must not leak into the PR).
3. The branch is created with `--no-track`: it must not track `origin/<base>`.
4. `feature.base` stays the branch name (`main`), and so does the worktree row's
   `base` (cleanup uses it for "merged"/"unmerged commits"). Only the start point
   changes.
5. A failed fetch never blocks a launch. The `run.launched` event records what was
   used (api-contract §1), and when the fetch failed the lead's first turn gets one
   extra line: `The core could not fetch origin/<base> (<error>): the integration
   branch starts from <ref> as last fetched; call mcp__orch__rebase_base before
   creating tasks once the network is back.`

A feature linked to an existing pull request (`pr_link`) is left out of §3.1 and
§3.2: its integration branch is the PR's own head, which the core never rewrites
on its own (the PR watcher and `rebase_base` handle "behind" as today).

A launch that **reuses** an existing integration branch (feature launched again)
does not move it at launch: §3.2 brings it up to date.

### 3.2 Spec approval: catch up before the tasks

When the user approves the spec, before the run moves to Planning and before the
lead is told to create tasks, the core brings `origin/<base>` into the integration
branch ("base sync"):

1. Fetch `origin/<base>` (same call and guard as §3.1).
2. Already contained (`origin/<base>` is an ancestor of the integration head): nothing
   to do.
3. Otherwise rebase the integration branch onto `origin/<base>` with the same core
   path as `rebase_base` (`commit::rebase_worktree` in the integration worktree,
   the lead's gitconfig, hooks off), then `after_rebase` (moves merged specialist
   branches, emits `git.rebase` — now with `auto: true`).
4. It is skipped, never forced, when:
   - the fetch fails (`reason: "fetch"`);
   - the integration worktree is dirty, or a rebase/merge is already in progress
     there (`reason: "dirty"`);
   - the lead is in a turn (its agent is working: it could be writing to the
     worktree) (`reason: "lead_busy"`). The lead's Stop may land just after the
     approval, so the thread waits up to 10 s for the lead to be idle (polling,
     clock injectable in tests) before it reports `lead_busy`;
   - a task of the run is in flight (same rule as `rebase_base`: anything but Done,
     or Ready/Backlog with no branch) (`reason: "tasks_in_flight"`).
5. On a conflict the core **aborts** the rebase (the branch is back where it was)
   and records `reason: "conflict"` with the files. It never leaves a rebase stopped
   for the lead to find.
6. Skipped or conflicted: `git.base_sync_failed` is emitted on the timeline (api-contract §2)
   and the approval still goes through.
7. The approval message tells the lead what happened (api-contract §3), so a lead
   whose sync failed calls `rebase_base` (§3.3) before creating tasks.
8. The decision call does not wait on the network: the user's Approve returns at
   once; the sync, the move to Planning and the message to the lead follow on a
   background thread, in that order. The run stays in `spec_gate` until then, so
   no task can be created on the old history (tasks are refused before Planning).
   The approval is recorded before the thread starts, so a core restart (or a
   thread that dies) must not leave the run in `spec_gate` with no gate left to
   answer: at startup the reconciler finishes any run still in `spec_gate` whose
   spec gate is decided as approved (move to Planning, then tell the lead that
   the base sync did not run).

### 3.3 `rebase_base` from the spec step on

`rebase_base` is allowed in `spec`, `planning`, `executing`, `integrating` and
`pr_open` (paused/deferred runs use their resume state, as today). It stays refused
in `draft`, `spec_gate`, `pr_gate`, `done` and `failed`. Every other rule is
unchanged: lead only, no PR or update request waiting, every task merged or not
started, conflicts continued with `commit`, `abort` restores.

Its text, its MCP description, the lead's protocol (`orch-team/src/compile.rs`
step 7, plus one sentence in step 4 that tasks start from an up-to-date branch and
that `rebase_base` brings the base in before creating them when told so) and SPEC
FR-402 say so.

### 3.4 UI (timeline)

The run timeline (`ui/src/lib/teams.js` `eventText`) words the new details:

- `run.launched` with `start_point`: `launched <team> v<n> on <feature> from origin/main @ab12cd3`;
  with `fetch_error`: `… · could not fetch origin/main, used the last fetched copy`
  (or `the local main` when `start_point` is the local branch).
- `git.rebase` with `auto: true`: `brought main into the feature before the tasks (N new commits)`
  (moved-branches suffix as today).
- `git.base_sync_failed`: per reason —
  - `conflict`: `could not bring main in before the tasks: conflicts in a, b; the lead rebases`
  - `fetch`: `could not fetch origin/main before the tasks: <error>`
  - `dirty`: `did not bring main in before the tasks: the integration worktree has changes`
  - `lead_busy`: `did not bring main in before the tasks: the lead was working`
  - `tasks_in_flight`: `did not bring main in before the tasks: tasks in flight (T-1, T-2)`
  It is in the `git` family (its kind starts with `git.`); it shows as a warning
  where the timeline already has a warning style (follow existing conflict rows).

No new screen, no new setting.

## 4. Out of scope

- Solo agents (`Runtime::start`) also branch from the local branch; not changed here.
- Keeping the integration branch up to date *during* execution (the PR watcher
  already handles "behind" once the PR is open).
- Fast-forwarding the user's local `main`.

## 5. Acceptance

1. A launch on a repo whose local `main` is behind `origin/main` creates the
   integration branch at `origin/main`'s commit (fetched at launch), not tracking it.
2. Offline launch: launches from the last fetched `origin/main`; `run.launched`
   carries `fetch_error`; the lead's first turn has the extra line.
3. No `origin` remote: launches from the local base, as today.
4. Approving a spec when `origin/main` moved since launch rebases the integration
   branch (docs commits on top), emits `git.rebase` with `auto: true`, then Planning,
   then the approval message naming the count.
5. Approving when already up to date: no rebase, Planning, the usual message.
6. Approving with a conflicting base: the branch is unchanged (aborted, no rebase in
   progress), `git.base_sync_failed {reason: "conflict", files}`, Planning, and the
   message tells the lead to call `rebase_base`.
7. Dirty worktree / lead working / fetch failure: skipped with the matching reason,
   approval still goes through.
8. `rebase_base` succeeds in `spec` and `planning` (and still in `integrating`/`pr_open`),
   is refused in `spec_gate`/`pr_gate`, and still refuses tasks in flight.
9. Rust: unit tests in `agent-runtime` for 1–8 (local bare repo as `origin`, as the
   existing `pr.rs` rebase tests do); `orch-git` test for the `--no-track` start point.
   UI: vitest for every new `eventText` case. clippy `-D warnings`, rustfmt, biome,
   svelte-check clean.

## 6. Tasks (planned)

- **back** (Rust): §3.1–§3.3, docs (SPEC FR-402, MCP description, lead protocol), tests.
- **front** (UI): §3.4 timeline copy and tests, against api-contract.md. No
  dependency on back (the event shapes are fixed by the contract).
