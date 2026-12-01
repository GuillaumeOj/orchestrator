# Show real agent status · API contract

The attention record (`AgentAttention`, `attention.rs`, served to the UI by the `now` stream and used by `team_status`) changes for one case. No new field, no new enum value.

| Case | Before | After |
|---|---|---|
| live, tracker `idle`, `background_tasks = N > 0`, no earlier rule (error, needs_you, limit, queued) | `level: idle` (or `waiting` via on_agent / on_task), `status: idle`, `activity: null` | `level: running`, `status: working`, `activity: "running N background task(s)"`, `reason`: same text, `waiting_on: null`, `since_ms`: `last_event_at_ms` |
| everything else | unchanged | unchanged |

Copy: `running 1 background task`, `running 2 background tasks` (lowercase, like the other activity strings).

The internal agent state (`tracker.state` in the agents listing) stays `idle`.
