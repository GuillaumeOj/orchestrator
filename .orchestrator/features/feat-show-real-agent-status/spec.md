# Show real agent status · Feature spec

> Feature `feat-show-real-agent-status` · Integration branch `orch/feat-show-real-agent-status/integration` · Core only (the attention projection); the UI renders the existing `Working` badge as is. No design work. Companion: [api-contract.md](api-contract.md).

## 1. Problem

When an agent ends its turn while background work still runs (a `run_in_background` shell, an async subagent, a Monitor), every surface shows it **Idle**. The process is indeed between turns, but from the outside it is working: we wait for that background work, which will start the agent's next turn by itself (the `<task-notification>` turn). The user wants such an agent shown as **Working**, not a new status.

## 2. Today (HEAD 067445c2)

- `crates/agent-runtime/src/state.rs` `apply(Stop)`: `t.background_tasks = p.running_background_tasks()` and `t.state = Idle` "either way (§3.2)". The internal `Idle` is load-bearing: delivery (`delivery::can_deliver`, `GateInputs.idle`) sends messages to an idle agent while its background runs (the CLI queues them) and holds tasks (`waits_on_background`); auto-suspend (`resources::to_suspend`) and the lead's stuck check (`supervise.rs`, `idle_with_task`) already skip agents with `background_tasks > 0`.
- `crates/agent-runtime/src/attention.rs` `Ctx::record`: the rules are error → needs_you → limit → queued → running → (at rest: on_agent / on_task / done) → Idle. `running()` returns `None` unless the tracker is `Working | Starting`, so an `Idle` tracker with background tasks falls through to `Level::Idle, Status::Idle` (or `Waiting, Idle` via on_agent / on_task).
- That record is what every surface shows: Mission pane lanes and chips, Run inspector, status badges (`ui/src/lib/status.js` keyed by `rec.status`), the lead's `team_status`, the counts.

## 3. Scope

**Do not touch the state machine.** `AgentState::Idle` stays the internal state after such a Stop, so delivery, the Governor, auto-suspend, reconcile and the stuck checks keep their behavior.

Change the **attention projection** only. New rule in `Ctx::record`, right after `running` and before the at-rest rules:

> A **live** agent whose tracker is `Idle` with `background_tasks > 0` is `level: running`, `status: working`.

- `activity` (and `reason`, so the lead's `team_status` line carries it): `running 1 background task` / `running N background tasks`, a new `copy::` function.
- `since_ms`: `last_event_at_ms` (the Stop that left the work running).
- No `waiting_on` (it waits on its own work, not on anyone).
- Earlier rules still win: an error, a decision for the user, a limit, a Governor queue entry show as today.
- It wins over on_agent / on_task / done: an agent with work running is working, even if it also waits on a reply.
- When the background work finishes, the CLI starts the `<task-notification>` turn (tracker `Working`) and its Stop resets the count: the badge goes back to Idle on its own once nothing runs.

Consequences, all wanted:
- Mission pane: the agent moves from the Idle line to the Running lane; its chip and the run's level (max of members) show running.
- `team_status`: `- back-1 (\`back\`): Working · running 2 background tasks · 3 min · T-12`.
- Supervise: `Level::Running` is never "stuck", the same as the existing `idle_with_task` skip.
- The UI row actions follow the record: Suspend (which would kill the background work) is no longer offered; Interrupt is (an Esc on an idle prompt does nothing harmful). Accepted, no UI change.

Out of scope:
- The internal `AgentState` and its `label()` (the debug `agents` listing keeps `state: idle` next to `background_tasks`).
- Refreshing the count between Stops (it is only reported by Stop; a task that ends while others run leaves the count high until the next Stop). The badge is right (still Working); only N may be stale.
- A new status, new colour or icon.

## 4. Edge cases

- **Long-lived background work** (a dev server, a Monitor that never ends): the agent shows Working for as long as it runs. That is its real state.
- **Not live** (suspended, killed, crashed): earlier rules / `Suspended` apply; the rule requires `live`. `on_process_gone` does not reset `background_tasks`, so the `live` check is required, not optional.
- **Background subagent tool calls** after the Stop stay ignored by the state machine (`state.rs`), unchanged.
- **New session** (`SessionStart`) or respawn resets the count (unchanged), so the badge returns to Idle.

## 5. Tasks

One backend task (`back`): the rule, the copy, unit tests in `attention.rs` (idle + bg live → running/working with the copy; not live → not this rule; error / needs_you / queued still win; bg = 0 unchanged), a supervise test that such a member is listed as Working and not stuck. Run `cargo test -p agent-runtime`, `cargo clippy`, `cargo fmt --check`.

No frontend, UI or UX task: the UI shows `status: working` and `activity` already (`shortWait` prints `rec.activity`). If a UI test fixture pins an idle-with-background record, `back` reports it and the lead decides.

## 6. Acceptance

1. An agent that ends a turn with a background shell running shows the **Working** badge and `running 1 background task` in the Mission pane, its chip and the Run inspector, and sits in the Running lane.
2. When the shell finishes and the agent's notification turn ends with nothing left, it shows **Idle** again.
3. Messages are still delivered to it while the background runs; tasks still wait (unchanged behavior).
4. The lead's `team_status` lists it as `Working · running 1 background task`; the lead is not told it is stuck.
5. A suspended agent with a stale count shows Suspended, not Working.
