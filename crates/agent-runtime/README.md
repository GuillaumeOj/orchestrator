# agent-runtime

The headless agent runtime of the Rust core (SPEC §4.2, §6.2–6.5, §8, J0, J9, J10). Each agent is a
real interactive `claude` process in a PTY owned by the core, configured with generated per-agent
files, observed through hooks and the statusline, and steered through hook decisions and PTY input.
No UI, no Tauri: [`orchd`](../orchd/README.md) drives it from the command line.

| Module | What it does | SPEC |
|---|---|---|
| `role`, `compile` | Role → per-agent dir (`settings.json`, `mcp.json`, `gitconfig`) + command line | §6.3, FR-702, ADR-009 |
| `env` | Environment built from scratch; PATH from the login shell; OTEL; no credentials | §6.3, FR-703, FR-1201 |
| `preflight` | `claude` version range, git ≥ 2.48, helper binaries at a stable path | NFR-7, FR-1201 |
| `pty` | `claude` in a PTY (portable-pty): own session/group, close-on-exec master, pull buffer | FR-201, FR-207, ADR-001 §4 |
| `delivery` | FR-206 input rules: idle only, `/ ! #` escape, < 900 chars or file, start delay, turn marker | FR-206, R4 |
| `state` | Agent state machine from hook events | §6.2, §6.4, §9.5 |
| `worktree` | Re-export of [`orch_git::worktree`](../orch-git/README.md) (moved there): sibling folder next to the **main checkout** (also when the project folder is a linked worktree), relative paths, lock, idempotent create | FR-105, ADR-003 |
| `procs` | Process table (ps + lsof cwd), kill by argv + cwd, phys_footprint via `proc_pid_rusage` | FR-207, NFR-1b |
| `transcript` | Transcripts by session id across `~/.claude/projects/*/` (read only) | FR-209 |
| `reconcile` | Startup reconciler in J10 step 2 order | J10, NFR-2 |
| `usage` | Statusline samples merged by recency → Governor `UsageSample` | FR-801, R3 |
| `store` | The runtime's rows in memory, written through to SQLite ([orch-store](../orch-store/README.md)) per change | ADR-005, NFR-2 |
| `runtime` | The core: hooks → state → Governor, PreToolUse holds, delivery pump, lifecycle, housekeeping | FR-202–207, FR-806 |
| `inbox` | PermissionRequest from rules or the Inbox, decisions, always-allow rules, PR gate | FR-705, FR-707–709 |
| `permissions` | The FR-708 rule pattern grammar (`Tool`, `Tool(prefix:*)`, `Tool(dir/**)`…) | FR-705, FR-708 |
| `policy` | The permission policy: the core's hard lists (`policy::hard`), `policy.toml` files (global, per project) read, watched and written in place, evaluation (deny > user > overwatch > allow, then `[defaults]`), migration 15 of the store's rules | FR-1308 |
| `mcp` | orch-mcp tool calls: `commit` and `request_pr`, under the rules, audited | FR-702 gap, ADR-009 |
| `overwatch` | The Overwatch (P4.4): fixed role, session per working day in `<app data>/overwatch/<day>/` with a briefing, the event queue and wake scheduler, deciding hand-over, status in `now`, `overwatch.turn` measurements; its 11 tools are declared (B3 implements them) | FR-1306, FR-1307 |
| `resources` | Memory-pressure live cap and idle auto-suspend (pure policy + probe) | FR-203, FR-204 |
| `live_cap` | The base live cap (`governor.live_cap`) and the off-hours cap: read at start, `set_live_caps`, `pacing_settings` | FR-203, FR-816 |
| `otlp` | Local OTLP/HTTP JSON receiver (`api_request` events → usage samples) | FR-801, NFR-4 |
| `projects` | Projects and git through the runtime (register, status, diff, cleanup, J11, relocate) | FR-101–111 |
| `server` | Bus server on the Unix socket + control requests, loops (pump, tick, housekeeping, fetch) | NFR-3 |

## Compile (§6.3)

`compile(role, ctx)` is pure and returns the files and the command; `Compiled::write` writes them.

- **Hooks**: every event in `HookEvent::REGISTERED` (§6.3 list + PostCompact) → `<app>/bin/orch-hook`,
  matcher `*`, `timeout: 600`.
- **statusLine**: `<app>/bin/orch-status`, `refreshInterval: 5`. The user's own `statusLine.command`
  (read from `~/.claude/settings.json`) is passed in `ORCH_USER_STATUSLINE` and chained by orch-status.
- **Sandbox**: `enabled`, `failIfUnavailable`, `autoAllowBashIfSandboxed`, `allowUnsandboxedCommands: false`,
  `network.allowedDomains` from the role (package registries by default) then the sandbox allowances
  (below). `filesystem.denyRead`:
  credential stores (`~/.ssh`, `~/.config/gh`, `~/.netrc`, `~/.git-credentials`, `~/.aws`, gcloud, azure,
  kube, docker config, gnupg, `.npmrc`, `.pypirc`, cargo credentials, pass, Keychains; never
  `~/.gitconfig`), the main checkout **entry by entry except its `.git`**, the other worktrees, and the
  core's `state/`. `allowRead`/`allowWrite`: the git common dir.
- **Sandbox allowances** (`[[sandbox]]` in the policy files, `policy::sandbox`, `CompileCtx::sandbox`):
  the user widens what Bash reaches, globally or per project, optionally for one role id.
  - **Effective sandbox** of an agent: the role's `network_allow` (defaults, plus a team node's), then the
    global file's entries, then its project's, keeping those whose `role` is absent or equals the
    agent's role. `network` → `allowedDomains` (deduplicated, in that order); `write` → `allowWrite`;
    `local_ports` → `network.allowLocalBinding: true`; `unix_socket` → `network.allowUnixSockets`.
    The last two keys are absent when unused. The hard list's `network_allow` is the same host list.
  - The Overwatch gets none.
  - Allowances only add: every deny stays, and `excludedCommands` / `allowUnsandboxedCommands` stay off.
  - Paths: `~` expanded, canonicalised (the nearest existing ancestor for a folder not created yet)
    and **re-validated at each spawn**; one that now fails is skipped with a warning.
  - **Never allowed** (`sandbox::validate`, shared by add, check, file load and spawn; the reason is a
    sentence the UI shows verbatim):
    - `*` or an empty host; a scheme, path or port in a host; `*.<tld>`;
    - a path that is `/`, home or one of its ancestors, or names with pattern characters;
    - a credential store; the app's data (its socket too);
    - any `.git` / `.claude` component, the `project_files::UNSANDBOXED*` paths;
    - inside or around a project's main checkout or worktree root (the agent's own worktree: "already
      writable");
    - system folders (`/System`, `/usr`, `/etc`, `/Library`, `/var`, … except `/var/folders`, `/tmp`);
    - container engine sockets (docker, podman, colima, orbstack, lima) and key agent sockets
      (`$SSH_AUTH_SOCK`, `*ssh*`, `gpg-agent`, launchd listeners).
  - A hand-written entry that fails is **skipped** and listed in the file's `warnings`.
  - **CLI support** (checked in Claude Code **2.1.325**'s binary, the installed CLI): the settings schema
    has `sandbox.network.allowLocalBinding`, `allowUnixSockets` (and `allowAllUnixSockets`, never
    used). Its text says `allowUnixSockets` is read "from managed, --settings and user settings only",
    so `sandbox_kinds` offers all four kinds (`SandboxKind::SUPPORTED`).
  - **When a change applies**: the CLI says a changed `allowLocalBinding` in user settings applies
    without a restart. A live reload of the `--settings` file itself was **not verified**, so
    `SETTINGS_RELOAD_LIVE = false` and commands report `applies: "next_start"`.
  - On every change (an add, a remove, a hand edit seen by the watcher), the running agents in scope
    still get their `settings.json` rewritten (`rewrite_live_settings`), and the now topic `sandbox` is
    touched.
- **Project files** (FR-112, `CompileCtx::project_files`): `Runtime::spawn` reads the agent's project's
  `external_files` and re-checks each (`project_files::at_spawn`: re-canonicalized; one that now fails the
  validation is skipped with a `project_file_skipped` event; a missing one is kept for the prompt only).
  Each present entry: `Read(//p/**)` (folder) or `Read(//p)` (file) allowed; `write`: `Edit(...)` allowed and
  the path in `sandbox.filesystem.allowWrite`; `read`: `Edit(...)` denied and the path in
  `sandbox.filesystem.denyWrite`, so a read entry inside a write folder stays unwritable from Bash too
  (`denyWrite` is in the settings schema of Claude Code 2.1.317, the installed CLI, "merged with paths from
  Edit(...) deny rules"; not checked against 2.1.302). Each `write` folder also gets `Edit(//p/**/.claude/**)` and
  `Edit(//p/**/.git/hooks/**)` denied (and `Edit(//p/**/.git/config)`), and `p/**/.claude`, `p/**/.git/hooks`, `p/**/.git/config` in `denyWrite` (untested with the CLI, like
  the read entries' `denyWrite`). Folders also get `--add-dir <p>`. The system prompt
  gets a `## Project files` section after the role prompt (omitted when the list is empty). Validation
  refuses a write entry inside a read folder: the read folder's Edit deny would win.
- **MCP**: `mcpServers.orch` = `<app>/bin/orch-mcp` (stdio, `ORCH_AGENT_ID`/`ORCH_SOCK` in its env),
  always present, on top of the role's servers. The preamble tells the model to commit with
  `mcp__orch__commit` and ask for PRs with `mcp__orch__request_pr`.
- **Permissions**: `deny` = `Bash(git push:*)`, `Read(//…)` for each credential store, `Read`/`Edit` on the
  main checkout and the other worktrees, `Read` on `state/`, `Edit` on all of app data, plus the
  role's rules. Absolute paths always use `//`. `allow` = the role's rules + `mcp__orch__commit`,
  `mcp__orch__request_pr` (the core applies its own rules to them).
- **Command line**: `--settings`, `--mcp-config`, `[--strict-mcp-config]`, `[--setting-sources]`,
  `[--model]`, `[--effort]`, `--permission-mode` (always), `[--add-dir <p>]…` (project folders),
  `--append-system-prompt` (ORCH preamble, the role prompt, then the Project files section), `-n <id>`, then `--session-id <uuid>` | `--resume <id>` | `--resume <id> --fork-session`.
  `--session-id` for a first start, a fresh restart (FR-415) and each new task of a team agent
  (session per task, below).
  Never `--bare`, `--safe-mode` or `bypassPermissions` (not representable in `PermissionMode`).

## Environment

Nothing is inherited. `HOME USER LOGNAME SHELL LANG TERM=xterm-256color COLORTERM PATH TMPDIR`,
`ORCH_AGENT_ID ORCH_SOCK ORCH_AGENT_DIR ORCH_HOOK_DEADLINE_MS [ORCH_USER_STATUSLINE]`,
`DISABLE_AUTOUPDATER=1`, `GIT_CONFIG_GLOBAL=<agent dir>/gitconfig` (the user's name/email, empty
credential helper), `GIT_TERMINAL_PROMPT=0`, and with a receiver (the bundled one, or `--otel URL`)
`CLAUDE_CODE_ENABLE_TELEMETRY=1`, `OTEL_*` (http/json, no compression) and
`OTEL_RESOURCE_ATTRIBUTES=orch.agent_id=<id>`.
PATH comes from `$SHELL -l -i -c` with a marker (5 s deadline, fallback PATH), plus `~/.local/bin`.
`ANTHROPIC_API_KEY` is never set; a warning is raised if the app's own env has one.

## Spawn, kill, suspend

- Every spawn checks the `claude` version (range: min 2.1.302 refuses below, newer warns), the
  helpers (exist, executable, not inside an `.app`), the worktree, and recompiles the files.
- portable-pty runs `setsid` + `TIOCSCTTY`: own session and process group. The master fd gets
  `FD_CLOEXEC` explicitly.
- **Pull transport**: the reader appends to a per-agent buffer. With a consumer attached it blocks
  above 2 MB (backpressure); with none it keeps the last 256 KB (replayed on attach) and answers
  cursor/DA queries itself. `read()` drains everything buffered.
- **Kill** (FR-207): SIGTERM to `claude`'s group and to the group and pid of every **tty-less**
  process whose cwd is inside the worktree (`lsof -d cwd`), SIGKILL after 5 s. **Suspend** SIGTERMs
  `claude`'s group only (it cleans up its own shells) and records the intent; the exit callback then
  sets `suspended` (or `killed`; an exit nobody asked for is `error`).

## Delivery (FR-206)

A turn is queued, admitted by the Governor (admission point 1, only once the agent can take it),
then pasted: `ESC[200~[t:<8 hex>] <body>ESC[201~`, Enter 300 ms later. Rules: agent `idle` with no
running background task, ≥ 1.5 s after SessionStart (0.5 s after Stop), no user keystroke for 2 s,
no trust dialog. A body starting with `/`, `!` or `#` gets a leading space; tabs become spaces; a
paste over 900 chars puts the body in `<agent dir>/messages/<turn>.md` and pastes a pointer. The
marker comes back in UserPromptSubmit (→ `delivered`) and the reconciler looks for it in the
transcript. A suspended agent with queued work is resumed through the Governor first.

## State machine (§6.2, §6.4)

`SessionStart` → idle (not for `source: compact`) · `UserPromptSubmit` → working, unless its
`prompt_id` is the running turn's (a **queued message**, not a turn); origin = app (marker), user,
or self-started (`<task-notification>`, FR-410) · `PreToolUse` → working + current tool ·
`PermissionRequest` / Notification `permission_prompt` → waiting_for_you · `Stop` → idle, or
**working** when `background_tasks` has running entries · `StopFailure` → blocked_by_limit
(`rate_limit`) or error · SubagentStart/Stop tracked, internal SubagentStop (empty `agent_type`)
ignored · `SessionEnd` ignored (the process exit and the core's intent decide).

## Governor wiring

- User turns → `request_turn(interactive)`; self-started → `request_turn(self_started)`; app turns
  are requested before delivery. `Stop`/`StopFailure`/exit → `turn_ended`; StopFailure `rate_limit`
  → `rate_limit_hit` with the window that reads 100 % in the agent's last statusline, then Esc to
  cancel the CLI's auto-continue (J9).
- **PreToolUse**: `tool_call`. Admitted → no output (the CLI's own permission flow applies).
  Otherwise the hook is **held** up to `hold` (default 5 s, always 1 s inside orch-hook's deadline)
  while `tick` runs; a release for that agent allows the tool, otherwise the answer is deny
  "ORCH: paused by governor (<cause>)…". During the hold the connection is watched: EOF (Esc killed
  orch-hook) ends the hold as `interrupted`.
- PermissionRequest: see "Inbox and permissions" below.
- The usage collector sends the Governor only **new responses** (readings or cost changed), with
  `ts` = receive time and the cost delta from `cost.total_cost_usd`. The first weekly reading
  re-aligns the plan week on `seven_day.resets_at` (`new_week`).
- Shadow mode (FR-812) is the default: decisions are logged with the proposed verdict. The memory
  cap on processes is enforced in shadow mode too (see "Live cap").
- User controls (FR-809–812): `pause_all`, `resume_all`, `pause_agent`, `resume_agent`, `run_now`,
  `cancel` (drops the entry and cancels its waiting turn), `undo`, `sprint`, `answer_ask`,
  `set_shadow` (a replan with the shadow flag). Each goes through `governor_act`, which handles the
  releases and stores the carry-over state.
- `reserve_exhausted` (FR-807) becomes a `budget` Inbox item, once per plan week (also in shadow
  mode: it is a warning).

## Inbox and permissions (FR-705, FR-707–709, FR-1308)

- **Hard lists** (`policy::hard`, code constants): always denied — paths in a credential store or
  the app's `state/` (`~`, `$HOME`, relative paths and symlinks resolved), Edit / Write outside the
  worktree and `extra_write`, and in any Bash segment `git push`, `gh pr create`, `gh pr merge`, a
  `git merge` into a protected branch (main, master, the base, a specialist's integration branch);
  user only — `gh` calls that write, destructive git (`reset --hard`, `clean`, `branch -D`, …),
  WebFetch / curl / wget to a host outside `network_allow` (or one that can't be read), tools of
  external MCP servers that write. A hard deny answers at once (actor `core`, a settled chat line
  `by: core` with the reason); a user-only call always waits for the user.
- **Policy files**: `<app data>/policy.toml` and per project `.orchestrator/policy.toml` (when the
  project tracks `.orchestrator/`) or `<app data>/projects/<id>/policy.toml`; `[[rule]]` tables
  (`match`, `effect` allow | deny | overwatch | user, optional `id`, `role`, `agent`, `note`) and the
  global `[defaults]` (team `overwatch`, solo `user`). Read at start and on change (watcher, 500 ms
  debounce); a parse error keeps the last good version and raises one `alert` (`policy_parse`, file
  and line). Always allow, `rule add` / `rule revoke` write the files with `toml_edit` (comments and
  order kept). The store's `permission_rules` were exported once (migration 15, `id = "r<row>"`) and
  are no longer read. `[[sandbox]]` tables (one of `network`, `write`, `local_ports = true`,
  `unix_socket`; optional `id` (`s<n>`, positional when absent), `role`, `note`) live in the same files
  (see Compile). A new file's header documents both table kinds with commented examples.
- **Settings commands** (ctl = Tauri):
  - `policy_rules` rows carry a plain-language `summary` (`permissions::rule_summary`).
  - `add_rule {scope: global | project | role | agent, scope_id, pattern, effect, role?, note?}`.
  - `rule_preview {tool: bash | read | edit | webfetch | mcp | any, value}` → `{pattern, summary}`.
  - `policy_test {project?, role?, solo?, tool, value}`: the core builds the call.
  - `sandbox_list {project?}`: per file, entries plus read-only `defaults` (global: the core's
    registries; project: its team roles' extra hosts as `role:<id>`).
  - `sandbox_kinds`.
  - `sandbox_check {kind, value?, scope, project?}` → `{ok, value}` | `{ok: false, reason}`.
  - `sandbox_add {scope, project?, kind, value?, role?, note?}` → `{entry, file, path, applies,
    running, created}`. A duplicate returns the existing entry with `created: false`.
  - `sandbox_remove {id, file}`.
  - Adds and removes are audited (`sandbox_add` / `sandbox_remove`, actor `user`).
  - `WebFetch(domain:x)` patterns match the URL's host (`*.x`: its subdomains).
- **PermissionRequest**: the hard deny list answers first, then a one-shot allow (below; for a
  user-only call only one the user's decision made), then the policy (global and project rules
  merged, the most restrictive wins: `deny` > `user` > `overwatch` > `allow`; no rule: the default
  effect). Allow / deny answer at once (actor `rule:<id>`, a chat line `by: policy`). `user` and
  `overwatch` create an Inbox item `permission`
  (priority 30, payload: `tool`, `tool_input`, `cwd`, `tool_use_id`, `summary`, `description`,
  `ask_rule`, `always`, `effect`, `effect_source`, `asks_because`, project, role). Orchestrator MCP
  tools take no default (no rule: they run); the hard lists apply to them too. The item is created and the hook is **held** (a `gate` hold row with the
  item id) for `permission_hold` (default 300 s, setting `permissions.hold_secs`, always 2 s inside
  orch-hook's deadline; MCP `ask` rules use the same budget). Approve → `allow`; Reject → `deny` "the
  user denied this in the Inbox"; Reply → `deny` with the user's words; Always allow → `allow` + a
  scoped rule (default project) created from `always`. The CLI shows its own dialog in the pane while
  the hook is held: the call's next hook (PostToolUse, PostToolUseFailure, PermissionDenied) or the
  end of the turn closes the item as "answered in the pane"; Esc in the pane (EOF on the hook
  connection) closes it as `interrupted`. Both are decided by `pane`.
- **Parking** (FR-705): no answer in time → the hook denies with "ORCH: awaiting the user's approval.
  Stop here; …", the item and its hold become `parked` (still open), and at the turn's Stop the agent
  is suspended (unless it has a reserved slot, or other work); queued work does not resume it.
  Approve / Always allow → a **one-shot allow** (agent + tool + canonical `tool_input`, consumed on
  first match, 1 h) and the user turn "ORCH: approved: retry the call <tool> <summary>"; Reject →
  "ORCH: denied: <tool> <summary>. <reason>". A restart parks a still-held prompt (`restarted: true`);
  a legacy hold with no item becomes a `restart_gate` gate (Approve → "ORCH: approved: proceed").
- **Sandbox access** (`policy::sandbox_ask`, api-contract §5): the orch-mcp tool
  `request_sandbox_access {kind, value?, why}` (`why` required, ≤ 500 chars; in `SOLO_TOOLS` and every
  team node's tools, never the Overwatch's; the preamble tells agents to use it). The value is
  validated like `sandbox_check`: never allowed → a tool error with the reason. Already in the agent's
  effective sandbox (role hosts and `*.` wildcards included) → "already allowed", plus "; it applies
  when you restart: stop your turn" when the settings its process started with (`Live::sandbox`) lack
  it (then restarted at its Stop). The same open request (agent, kind, value) → "already asked; stop
  and wait". Else an Inbox item `sandbox` (priority 30, payload `{kind, value, why, project, role,
  agent}`), **parked at once** (no hold; its Stop suspends it like a parked permission), audited
  `sandbox_request`, never routed to the Overwatch, and the tool returns "ORCH: asked the user; stop
  your turn and wait". The card: decision id `sandbox-<id>`, level 1, title `Sandbox · <kind> <value>`.
  - Only the user decides (`decide_as` by anyone else is refused). `inbox_act {item, action, scope?,
    message?}`: `approve` with `scope` `project` (default) | `global` | `role` (project file, `role`
    = the agent's) → `sandbox_add` (note = `why`, actor `user`); the item's `payload.outcome` (and the
    result's `outcome`) is `{entry: {id, file, …}, created, scope}`. A value no longer valid at
    decision time refuses the Approve with the reason, set as `payload.invalid`. `reject` →
    "ORCH: denied: sandbox access to <kind> <value>."; `reply` → the same plus "The user said: …";
    `dismiss` → the agent is told it was dismissed. Audited (action `sandbox`) with an
    `inbox_outcome`.
  - **Restart**: an approved agent restarts at its turn's Stop (at once when it is idle or not
    running; nothing interrupts a turn): suspended, then the user turn "ORCH: approved: <kind>
    <value>[, …] is (are) now allowed by the sandbox. Retry." resumes it with `--resume` on recompiled
    settings. Approvals before its Stop coalesce into one restart and one message (event
    `sandbox_restart`). With `SETTINGS_RELOAD_LIVE` the message is sent without the restart.
    The approved item keeps `payload.restart_pending: true` (and `approved`, its label) until the
    restart happens, so a restart of the core does not lose it: `recover` restarts or tells each
    agent still there (one message per agent), then clears the flag.
- **Who decided** (FR-709): every answer is one audit row whose actor is `user`, `pane`, `rule:<id>`,
  `expired` or `core`, the item keeps `decided_by`, and an `inbox_outcome` event `{item, kind, tool,
  decided_by, effect, created_at_ms, at_ms}` is recorded (and given to `set_outcome_sink`).
- `decide(item, InboxDecision, scope, message)` is logged in the audit log before it acts. Alerts
  are dismissed; a Reply to a non-permission item becomes a turn for the agent.
- **PR gate**: `request_pr` (orch-mcp) creates a `gate` item (one pending per agent). Approve →
  `git push --set-upstream origin <branch>` and `gh pr create` with the user's credentials (a
  thread), audited, then the agent gets "ORCH: … opened <url>". Reject → the agent is told.
- Every rule decision, user decision, rule change, commit and PR is in the audit log (FR-709).

## The Overwatch (P4.4, FR-1306)

- **Role** (`Role::overwatch`, `overwatch/role.md` compiled in): model from the settings (Sonnet),
  `dontAsk`, `--strict-mcp-config` with only `orch`, `--setting-sources project`, no network, its 11
  tools (`orch_team::compile::OVERWATCH_TOOLS`). Compiled with `CompileCtx::overwatch` = what it
  reads: `Read(//…/**)` for every registered project's checkout and every known worktree, its day
  folder and its `messages/`; credential stores and `state/` denied, and `Edit`, `Write`,
  `NotebookEdit`, `Bash`, `WebFetch`, `WebSearch`, `Task`, `Agent` denied by name (`dontAsk` refuses
  the rest). Its MCP calls skip the policy gate (`overwatch_tool`, `not_implemented` until B3); a
  PermissionRequest of its own is denied.
- **Session**: agent `overwatch` (allocation `overwatch`, `Tier::Critical`, `reserved_slot`: its
  own slot, never park-suspended, rotated or held by the live cap). Started **lazily** by the first
  due event of the working day (`digest::today`): a new record (new session id, folder
  `<app data>/overwatch/<YYYY-MM-DD>/`) and `briefing.md` (hard lists in words, the user's messages
  kept while it was away, the `now` snapshot and open decisions, the week, projects and running
  features with their docs, policy files; ≤ 32 000 chars). The next day's first wake kills the old
  session (never mid-turn) and starts a new one; usage stays on the same id.
- **Folder trust** (`overwatch/trust.rs`, fix-overwatch-trust-folder): the day folder is new every
  day, so Claude Code shows its trust dialog at the day's first spawn. When the record
  `is_overwatch()` and its worktree, canonicalised, is `<root>/overwatch/<YYYY-MM-DD>`, the pump
  answers it itself, keys straight to the PTY (not a turn). The dialog is read from a screen model
  (`vt100`, fed the raw PTY bytes until SessionStart), so a diff render reads like a full one:
  Enter only once `❯` is on "Yes, I trust this folder", else Up and up to 1 s for the selection to
  move, at most 3 arrows; never Esc; an unknown layout gets no key. After Enter, the dialog gone
  from the screen means it took (the trust watch ends; a later block is FR-415's). During the
  10 s window the record's `trust_dialog` stays down (no Inbox card, no `trust-overwatch`
  decision, no notification) and delivery waits on the PTY flag. Events `overwatch.trust_answered {dir}`, `overwatch.trust_failed {dir, why}`.
  **Fallback** (window over or gave up): the flag goes up, the `trust-overwatch` card ("Claude Code
  asks to trust today's Overwatch folder") and `paused` / `waiting for folder trust`, all cleared
  by SessionStart. Every other agent keeps J0: the app never answers their dialog.
- **Events** (`overwatch_enqueue`, api-contract §2.1): ids `ev-<n>`, the counter kept in the day
  folder (`events.seq`) so ids never repeat within a day across restarts. Producers: `add_item`
  (deciding permission and question: blocking; gates, user-only permissions, budget, startup:
  `decision_open`), `outcome_with` (closed by the user: `decision_closed`), `now_pump` (new
  outcomes: `outcome`), `overwatch_user_message(chat, text)` (`chat_send`). B3 enqueues `stuck` and
  `rule_candidate` the same way. `off` / `down`: dropped, except user messages (kept, delivered on
  restart and in the next briefing).
- **Scheduler** (`overwatch_pump_at(now)`: on a blocking event, at a turn's end, on the tick): a
  blocking event or the oldest batched one past `batch_secs` makes a turn of everything queued;
  one turn in flight; the text is `ORCH: Overwatch · <n> event(s) · HH:MM:SS` then one line per
  event `- [ev-3] permission inbox-42 back-1 · <summary> · until HH:MM:SS` (a new session first:
  `ORCH: Read briefing.md, then handle these events.`), delivered as a Message turn (long ones go
  to `messages/`, FR-206). Pause all and limits hold it (`paused`). Idle `idle_secs` after a turn →
  suspended; the next wake resumes it (`--resume`). Each turn records `overwatch.turn {events,
  queued_at_ms, started_at_ms, first_tool_ms, ended_at_ms, how: spawned|fresh|resumed|live,
  cache_warm, ids}`.
- **Deciding** (F1): a permission with effect `overwatch` while the status is asleep / waking /
  working gets `deciding_until_ms` = now + `permission_secs` (decision `waits_on: overwatch`, not in
  the badge, no notification, the agent not needs-you). The hold waits through it, then hands over
  (`overwatch_hand_over`: `asks_because: overwatch_unsure`) and holds again for `hold_secs`, all
  within the hook's deadline. Hand-over also when the turn that carried it ends undecided, on
  `down` / `off` / Pause all at once, and for B3 on `annotate` / `not_allowed`.
  `overwatch_deciding(item)` says `stale` / `not_allowed` / `too_late`; `decide_as(…, "overwatch")`
  decides as it.
- **Status** (`now.overwatch {status, events, why, since_ms, agent, has_session}`, topic
  `overwatch`): off · asleep · waking · working · paused (`Pause all`, `limit reached`, `waiting for folder
  trust`) · down
  (`could not start`, `stopped unexpectedly`, `login expired`, `limit reached`, `too slow, 2 turns
  over 10 min`). `down` raises no card; `overwatch_restart` starts a fresh session. Settings
  `overwatch` `{enabled, model, batch_secs 30, permission_secs 60, idle_secs 120, rule_threshold 3}`
  (`permission_secs` < `hold_secs`). `orchd overwatch [--json] [restart]`.

### The Overwatch's tools, learned rules and undo (T-225, FR-1307–1310)

- **Tools** (`overwatch::tools`, routed from `on_mcp` before the policy: each checks the core's
  lists itself; errors `{code, message}`, every acting call audited with actor `overwatch`):
  `world` / `inspect` (api-contract §2.2 shapes), `decide_permission` (effect `overwatch`, inside
  `deciding_until_ms`; a call on the hard or user-only list is `not_allowed` and hands the card to
  the user; `decide_as(…, "overwatch")`), `answer_question` (grounded, below), `annotate`
  (≤ 280 chars, `recommend` one of the card's actions; on the decision's payload, for a
  synthesized card in memory; a deciding permission is handed over), `nudge` / `resume_agent` /
  `restart_fresh` (the lead's handlers, `supervise::nudge_agent` / `resume_member`,
  `restart_fresh(…, "overwatch")`), `reprioritize` (`Governor::set_tier`: low / normal / high,
  never above the allocation's tier), `propose_rule`, `post`.
- **Grounding** (`overwatch::ground`): a source is `chat:<id>` of a question or gate the user
  answered, or a file under the run's feature folder or the project's `docs/` on the integration
  worktree (`path#section`, canonicalized: no `..` or link out). No valid source: `ungrounded`.
  The agent gets `ORCH: the Overwatch answered your question (source: …)`; a multi-question
  decision needs an answer per question.
- **Learned rules** (`overwatch::rules`): the user's Allow once / Deny count per (project, role,
  tool, `always` pattern, answer) in the `overwatch.rules` setting; at `rule_threshold` a
  `rule_candidate` event; `propose_rule` (or the core, when the Overwatch is off / down / paused
  or its turn ended without one) makes a `rule_proposal` decision (`rule-<n>`, level 4, payload
  `match`, `effect`, `scope`, `project`, `role`, `file`, `links`, `count`, `threshold`,
  `declined_before`). `inbox_act` `add` writes the project's file and closes it `added`, `not_now`
  resets the count (two declines: never again), `edit` appends the rule commented out and closes
  the card as `added` / "by hand" once the file holds it.
- **Stuck events** (`overwatch::stuck`, on the 30 s tick): FR-411 signals for every agent, once
  per episode; a team member after its lead has had it 5 min; failed starts and answers given
  but not acted on (3 min). The tick also lifts a `limit reached` down at the window's reset and
  ends a turn with no Stop 1 min past the ceiling (the session is suspended first).
- **Chat** (`overwatch::chatw`): `chat_send` (a `user` text entry, `delivery` waking | pending |
  delivered; `chat_discard` for pending ones), `post` (an `overwatch` text entry, `reply_to` the
  user message of its turn), `action` entries (nudged, resumed, restarted, reprioritized). Entry
  extras live in `chat_entries.meta` (migration 16); keys starting with `_` stay in the core.
- **Undo** (`overwatch::undo`, `chat_undo {entry, text?}`): a settled line offers `undo {id,
  label, until}` while it means something: Revoke rule (policy answer), Tell the agent (a one-shot
  deny of that call for 1 h and a note), Allow instead (a one-shot allow and a note), Correct the
  answer (`text`), Restore tier, Remove rule. A used one reads `undone_at_ms` (answers:
  `corrected_at_ms`); one that can no longer work reads `undo_gone` ("back-1 already moved on");
  read lazily when a day is read.

## Commits for agents (FR-702 gap, R10)

Sandboxed git can't write `<repo>/.git/worktrees/<name>/` under 2.1.302, so agents commit through
`mcp__orch__commit(message, paths?)`: orch-mcp → bus → `Runtime::on_mcp` → rules (`deny` refuses,
`ask` holds for an Inbox approval, otherwise it runs) → `orch_git::commit::commit_in_worktree` in
that agent's worktree with its generated gitconfig, hooks off. The result (sha, branch, files) goes
back to the model as text; the audit log records actor (`agent:<id>`, `rule:<n>` or `user`),
decision and files. `Runtime::commit_for(agent, req, "user")` is the same path for the UI.

## Teams (P2: SPEC §4.4, J3)

`team.rs` runs a team on a feature; `team_admin.rs` is the user's side (library, run details, the
user's task and message actions). Teams, roles and the rules come from `orch-team`; tasks go
through `orch-tasks` (Local or GitHub Issues, FR-501–503).

- **Launch** (`launch(LaunchSpec)`): validates the team, snapshots it with its roles
  (`team_versions`, FR-308), creates or reuses the Feature, creates `orch/<slug>/integration` and
  the lead (`<slug>-<node>-1`) on it, queues the brief as its first turn and moves the run
  `draft → spec`. A new integration branch (not a linked feature's) starts from `origin/<base>`,
  fetched first (explicit refspec, under the PR watcher's guard; no `origin`: no fetch, the local
  base), `--no-track`; the worktree row's `base` stays the branch name. `run.launched` has
  `start_point`, `start_sha` and, offline, `fetch_error` (the lead's brief then says to call
  `rebase_base`). A reused integration branch is not moved. A team agent is **not started** until its first turn is admitted: `pump_one`
  spawns a never-started agent (`--session-id`) the way it resumes a suspended one, within the
  live cap and the memory cap.
- **Agents**: `AgentRecord.team = TeamSeat { run_id, node, feature_id, project_id, task }`. The role
  comes from `orch_team::compile_node` (`Role::from_node`): prompt with the lead protocol (FR-401)
  or the specialist's rules, permission profile, denied tools (`Agent` unless subagents are allowed,
  FR-410), and `orch_tools`, the orchestrator tools it may call. `compile` allows exactly those
  (`mcp__orch__<tool>`) and passes them as `ORCH_TOOLS` (mcp.json and the agent's env); `on_mcp`
  refuses any other.
- **Dispatch** (`team_tick`, from `housekeeping` on its own thread): a Ready task of a node whose
  dependencies are Done goes to a free agent of that node, or to a new one
  (`orch/<slug>/<node>-<n>` branched from the integration branch, up to the node's concurrency);
  the task turns In progress and the agent gets an `ORCH: task …` turn. `Planning → Executing` at
  the first dispatch; `Executing → Integrating` when every task is Done (the lead is told to check
  and ask for the PR).
- **Session per task**: a free agent that has already run starts each new task in a **fresh
  session** (same agent, worktree, branch and role). Only a quiet agent is rotated: idle (nothing in the
  background, pane closed) or stopped, with no turn queued, being pasted or running (a nudge, the end of its `report_done` turn);
  otherwise the task stays Ready for a later tick, and no new seat opens while a free agent is
  busy. A live idle agent is suspended first, inline (SIGTERM, bounded by the stop's grace and its
  wait for the exit callback); the tick never waits on a busy one. `rotate_for_task` writes the
  new session id and `start_fresh` together, so the delivery loop spawns it with `--session-id
  <new>`, not `--resume`. Nothing is re-queued and it is not a failed start (unlike
  `restart_fresh`). The task turn then lists the agent's earlier tasks of the run (`Earlier on this
  branch: T-1 (done), …`). The lead and never-started agents are never rotated. Events: agent
  `fresh_session` `{old_session, new_session, task}` and run event `agent.fresh_session`
  `{node, task, title}` (agent column: the agent id). Messages, nudges and reviews keep going into
  the current session; the old session's transcript stays indexed.
- **Messages** (FR-403): `post_message` checks the team rules (`orch_team::rules`), one row per
  agent of the recipient node. A busy agent gets them at its next tool call (PostToolUse
  `additionalContext`, "ORCH: n new message(s): …"); an idle or suspended one as a turn through
  the Governor. The text is in the note itself (no extra `inbox` call needed).
- **Tools** (`team_tool`): `send_message`, `inbox`, `list_tasks`, `handoff` (Artifact row +
  message), `request_review`, `ask_user` (an Inbox question; the reply becomes a turn),
  `create_task` (lead; only once the spec is approved), `update_task` (specialists: their own
  tasks, not Done), `report_done` (refused with uncommitted changes; task → Review, report to the
  node it reports to), `request_spec_approval` (lead; docs committed; a `gate` item with action
  `spec_approval`; run → `spec_gate`), `merge` (lead; only `orch/<slug>/*`; the core merges
  outside the sandbox like a commit, hooks off; a conflict aborts and the branch's owner is told to
  sync; with `task`, the task → Done), `sync_integration` (specialist; a conflict is left in
  progress and the agent's `commit` concludes it).
- **Gates**: spec approve → base sync, then `planning` and "ORCH: approved: proceed…" (worded with
  what the sync did). The sync (`rebase::base_sync`, on a thread: the decision returns at once and
  the run stays `spec_gate` meanwhile; none for a linked feature or with no `origin`) fetches
  `origin/<base>` and, unless it is already in, rebases the integration branch onto it (`git.rebase`
  with `auto: true`); skipped when the worktree is dirty, the lead stays in a turn past 10 s, or a
  task is in flight, and a conflict is aborted: `git.base_sync_failed {reason}`, and the lead is
  told to call `rebase_base`. At startup a run still in `spec_gate` whose spec gate was approved
  goes on to `planning` (the lead told the sync did not run). Reject/reply → `spec` with
  the user's words. A lead's `request_pr` → `pr_gate`; approved and opened → `pr_open` with the PR
  URL and number; declined or failed → `integrating`.
- **Open PR** (`pr`): `pr_tick` (fetch thread, every 60 s, through `server::NetClock::step` in orchd and the app alike; none offline or on battery below 20 %)
  runs `gh pr view` per `pr_open` run, fetches the base and PR head at most every 5 min, and stores
  `run.pr` (state, CI jobs, position, `pushed_sha`, unpushed, rewritten). Changes against the stored
  status (so a restart repeats nothing): CI → error, behind on a new base head, conflicts → one ORCH
  turn to the lead; merged → `done`, closed → `integrating` (lead told, an `info` Inbox item, a
  pending update gate withdrawn). Every stored check raises the `feature:<id>` `now` topic, a gh failure
  included (it keeps the status with `error`), so an open Feature pane follows background checks. `pr_refresh(feature)`
  checks now. `request_pr` in `pr_open` → a `push_pr_update` gate (new commits since `pushed_sha`;
  refused when there are none, or while a rebase is in progress); approved → push of the approved
  head (fast-forward, or after a rebase `--force-with-lease` on the PR head the gate saw: a remote
  that moved refuses it), audit `pr_update`, `pr.pushed`, an immediate check, the lead told. Commits
  pushed outside the app and already in the base (GitHub's "Update branch") are replaced
  (`foreign_replaced`); others refuse the request and the lead asks the user. A `gh pr create` URL
  with no number is looked up (`gh pr view <branch>`), else the run goes back to `integrating`. The
  run stays `pr_open` throughout; a merge moves it to `done` even while paused.
- **Rebase** (`rebase`): the lead's `rebase_base` (spec, planning, executing, integrating or pr_open; no PR or update gate
  pending; every task done, or ready with no branch) fetches `origin/<base>` and rebases the
  integration branch (`--rebase-merges`); a conflict stops it, the lead's `commit` continues it,
  `abort` restores it. Once done, under the PR watcher's guard: each specialist branch of the run
  whose head is in the old integration head is reset to the new one (clean worktree only; else its
  owner is told to sync), `git.rebase` on the timeline, audit `rebase`, and the open PR checked.
- **Controls** (FR-406): `run_pause` (run `paused`, every member paused in the Governor; new members
  of a paused run start paused), `run_resume`, `run_stop` (queued turns dropped, live members
  suspended, run `failed` "stopped by the user"), `reassign_task`, `add_node` (a new team version,
  existing nodes kept), and the user's `user_create_task`, `user_update_task`, `user_message`
  (FR-409).
- **Timeline** (FR-408): `run.*`, `agent.added`, `agent.fresh_session`, `task.*`, `message`, `git.merge`, `git.sync`,
  `asked_user` events tagged with the run (`events.team_run_id`).
- **Remote tasks**: every 5 minutes `sync_task_backends` syncs the GitHub backend of projects with
  an active run; a conflict keeps GitHub's version and adds an `info` Inbox item.
- **Intake** (P4.5, FR-1312, `intake.rs`): the `orch-intake` thread refreshes each project's intake
  source (GitHub label / milestone / Projects v2, Linear, repo docs) into the `intake_items` cache
  every `intake.refresh_secs` (600), staggered 2 s per project at start, at once on a source change
  or `intake_refresh`, and for repo docs when the local branch tip moves (checked once a
  minute by the same thread). One refresh in flight per project; an error keeps the last good items. `now.intake` is
  built from the cache (snapshot, and the delta whole when it changed). Read-only to the sources.
  Each item's estimate (`intake/estimate.rs`) comes from the last 8 weeks of finished runs and ended
  solo sessions, re-read on a refresh (at most once a minute) or when `k` moves by 10 %; the rooms
  follow the week on the minute tick. Starts (`intake/start.rs`): `launch` and `start_solo` claim
  the item or brief first (`stale`), record it after (`intake.started` / `intake.planned_started`,
  else `intake.untracked_start`); a run deleted or a solo session killed before any outcome gives
  its item back. Briefs (`intake/brief.rs`): the Overwatch's `propose_brief` makes a level-4
  `brief` card; its Launch and Edit only open the prefilled dialog. Nothing here starts work.
- **Watchdog** (FR-407, every housekeeping pass, any live agent): a turn past its role's
  `turn_ceiling_minutes` is interrupted (Esc) with an Inbox alert; a working agent with no hook for
  15 minutes (and no background work) gets an alert. Once per turn each (`Tracker.turn_started_ms`
  is stamped when a turn starts). The ceiling in weekly pp is not enforced yet: it needs a per-turn
  usage delta.

## Live cap and idle suspend (FR-203, FR-204)

`housekeeping()` (every 5 s): reads macOS memory pressure (`kern.memorystatus_vm_pressure_level`,
behind `MemoryProbe`); the live cap is the base cap when normal, one less on warn (≥ 1), 1 when
critical, and recovers when the pressure ends. Idle agents (no queued turn, no background task, not
attached) are suspended after `idle_suspend` (default 10 min), and while more agents are live than
the cap, the least recently active idle ones are suspended too. **Working agents are never
stopped.** The live processes and the cap go to the Governor (`set_process_slots`, every
housekeeping pass and before a suspended agent's turn is asked); the turn of a suspended agent asks
with `needs_spawn`, so it waits in the Governor's queue as `memory_pressure` (reason, Run now, in
the UI like any queued turn) and is released when a slot frees. The cap is checked **again at
spawn time** (processes start and stop between admission and spawn, and a restored or released
turn may already be admitted): without a slot the turn goes back to the queue
(`Governor::hold_spawn`, event `spawn_held`). Run now marks the agent so its next spawn may
exceed the cap (FR-203).
`note_user_activity(id)` resets the idle clock (pane focus).

The **base cap** (`Runtime::base_cap`) is `RuntimeConfig::base_cap` when set (`orchd serve --cap N`,
checked against 1–20, not stored), else the setting `governor.live_cap` (1–20; a stored value out
of range is ignored with a warning), else 3. It also gives the Governor's `LiveCaps::from_base`.
`set_live_caps(live_cap, off_hours)` (Settings › Pacing policy) checks both values first
(`live agents {n}: use 1–20`, `off-hours live agents {n}: use 0–20`), stores them (the setting, the
policy's `off_hours_live_cap`), rebuilds the Governor once through `replan` (accounting, queue,
pauses and sprints carry over), re-syncs the process slots (work held for a slot starts if the cap
went up), logs `live_cap_set` / `off_hours_live_cap_set` `{from, to, by: "user"}` and touches the
`usage` and `planner` topics. An unchanged value is a no-op. Lowering it stops nothing that works:
idle agents above the cap are suspended by housekeeping with the reason `live_cap` while memory is
normal (`memory_pressure` only under pressure; the weekly report counts only those).

## OTLP receiver (FR-801)

`start_otlp(port)` binds 127.0.0.1 (ephemeral by default) and points agents spawned afterwards at
it. `claude_code.api_request` log events become `otel` usage samples (tokens in/out/cache, cost,
model) attributed by `orch.agent_id`; metrics and traces are accepted and dropped. Protobuf and
compressed bodies get 415.

## Persistence and restart (NFR-2)

- The runtime's rows (agents, worktrees, turns, holds, Inbox) live in `state/orch.db`, written per
  change; a `state/state.json` from the JSON stand-in is imported once (`state.json.imported`).
- Events go to the `events` table (30-day retention) instead of `events.jsonl`.
- The Governor at start: the active plan if its week is still running (else the default week), the
  stored policy (live caps from the base cap), and this week's statusline samples **replayed with the
  cost class and allocation they had** (`Governor::replay`), so W, the governed share and the
  calibration survive a restart. Then the **carry-over state** (`Governor::carry`, kv key
  `governor.carry`, stored on every control and tick when it changed) is restored: pauses, limits,
  this week's deferrals, pending ask and sprints, and every queue entry whose agent still exists:
  no queued work is lost, including entries with no turn row (a tool call held mid-turn, a
  rate-limit reschedule), which become a "continue" turn on release. Running turns are not
  restored (their processes ended with the old core; the reconciler resumes those agents). The
  Governor ticks after the restore, so a carried ask is not replaced by a fresh one. A replan
  (plan edit, enforce on/off) restores the live carry the same way, **running turns included**, so
  the rebuilt Governor still counts them against its caps; it is no longer refused while turns
  are queued or a sprint is on.
- The enforce choice (FR-812) is the kv key `governor.enforce`, written by `set_shadow` (the app,
  `orchd enforce on|off`) and read at every start (`serve --enforce` / `ORCH_ENFORCE` force
  enforcement; the app's earlier `ui.governor.enforce` still counts). Each tick saves the last 50 actions
  and the queue view; a forecast snapshot every 5 min, the estimator on each fit change (at most
  once a minute, `calibrations` kind `fit`); retention purge daily.
- **Estimator carry-over (FR-814)**: each plan week stores the estimator it starts with
  (`calibrations` kind `week`, with the state). At start the Governor restores this week's, then
  replays the week's samples, so `k`, `u` and the confidence are the live run's. When the app did
  not run through the reset, the last stored week's estimator is restored on a Governor of that
  week and its samples replayed first. A week switches when a reading names the next reset
  (FR-802) or, without one, at the tick after `reset_at`. Per-model weights
  (`PacingPolicy::per_model_weights`) are set with the plan form (`plan_set`'s `per_model_weights`).
- **Linear (`linear.rs`) and Notion (`notion.rs`)**: the core is their only client. Linear: the
  task backend's GraphQL transport (`orch_tasks::linear`) with the Keychain's `linear` key;
  `sync_tasks` runs a project's sync (background every 5 min for projects with an active run, and
  `board_sync`), keeps `tasks.last_sync.<project>` and turns conflicts into Inbox info items.
  Notion (FR-505): `notion_publish` (one page per feature, a child page per doc of the integration
  branch, refreshed in place), `notion_poll` (comments → level-3 Inbox items, once each; every
  15 min while the feature has an active run), `notion_status`; state in
  `notion.feature.<id>`. Both transports are traits with in-memory fakes for tests.
- **P3 pacing (`pacing.rs`, `power.rs`)**: the statusline's extra `rate_limits.<name>` windows
  go to the Governor and are stored with the sample (FR-815); a StopFailure whose message names a
  model ("… Opus limit …") marks that model's window exhausted instead of the 5h/week window.
  Each turn request carries the model it runs on. At a **task boundary** (a pending `task` turn
  whose seat task differs from `Live.task`, the task `Live.model` was chosen for) the model of the
  task is, in order: the task's own `flow.model` (set by the lead with `create_task` /
  `update_task`, validated by `model_arg`: trimmed, `""` = none, no spaces, 64 chars at most), the
  downgrade in force (a role with `downgrade` asks `task_boundary_model`; an explicit task model
  wins, and the Governor is not asked then), then the node's or role's model. An agent running
  another model is suspended while idle and the pump resumes it with `--model <to>`; the
  `model_switch` event carries `{from, to, why}` with `why` = `task`, `downgrade` or `restore`
  (back to the role's model at the next task without one). A task keeps its model between its
  turns (self-review included: no prompt-cache loss), so an `update_task` model on a running
  task applies to its next run (`free_seat` resets `Live.task`). The FR-815 hold on a Red model
  window is unchanged.
  **Off-hours** (FR-816): `queue_off_hours(entry | task, off)`; task and run marks (team launch
  `off_hours`) live in the kv key `governor.off_hours` and re-mark the agent at each decision.
  `power_tick` (housekeeping; `pmset` read at most once a minute, only while work waits) holds the
  `PowerAssertion` (real: `caffeinate -s -w <core pid>`, AC only; tests: `FakePower`) while
  off-hours work waits or runs on AC, releases it otherwise, and on battery raises one Inbox alert
  per night and the `not_on_ac` banner (`power_json`).
- **Weekly report (FR-818, `report.rs`)**: at the switch to the next week the ended week's report
  is built from the stored samples (pp with the week's `k`, per family when per-model weights are
  on; `cost_usd` is the statusline's API-price estimate, decision D7), the plan's allocations, the
  logged actions (queue waits pair `queue` and `release`), the forecast snapshots (time per
  state) and stored in `weekly_reports`, with a level-4 "Weekly report ready" digest in the Inbox.
  A start after a reset the app missed builds it then. `report_view("current")` builds the
  current week's on demand (not stored).
- Transcripts of known agents and registered projects are indexed for search (FTS5) at start,
  then after each turn end (at most once a minute).

## Reconciler (J10 step 2)

`reconcile(&ReconcileEnv)` is a dry run with `apply: false`. With `apply: true`, in order:
1. replay each agent's `spool.jsonl` through the state machine, then rename it `*.replayed.<ts>`;
2. worktrees: finish `creating` rows (add + lock + row); a row whose folder exists but whose links
   are broken gets a **targeted `git worktree repair` + re-lock**; a project whose checkout is gone
   raises one "relocate it" alert; report `missing` (Inbox) and `unknown`;
3. merge/rebase/cherry-pick/revert in progress → **flag** (error + Inbox alert);
4. remove a stale `index.lock` when no git process has its cwd in the worktree (and after killing one);
5. kill leftovers by pgid, argv (agent dir) and cwd;
6. transcript by session id: busy states, unfinished tool uses or running background tasks →
   **resume** (a queued `ORCH: the orchestrator restarted…` turn, durable across another crash);
   else **suspend**; turns whose marker is in the transcript are `delivered`, others go back to the
   queue (and through the Governor again);
7. held gates → pending Inbox item (a permission hold closes its own item as `interrupted`: the
   agent was denied by orch-hook); held governor holds → `interrupted` (the resume continues);
   queued turns waiting in the Governor's queue keep their entry (the core restored it before the
   reconciler runs, or already reset the turn to be asked again).

An agent whose worktree is missing is flagged (error + Inbox), never resumed blindly.
`Runtime::relocate_project(id, new_path)` handles a moved repo: rows and agents are pointed at the
new place, the known worktrees are repaired (targeted) and re-locked.

## Readings of the spec (simplest reading taken)

- **Persistence**: SQLite through orch-store, with the runtime's rows mirrored in memory (written
  through per change). Other writers change those rows through the runtime only.
- **Main checkout deny**: denying the whole checkout makes the CLI drop the `.git` grants it needs
  for worktrees (it ignores an `allowWrite` under a `denyRead`), so the checkout is denied **entry by
  entry** (top-level entries at spawn time; new ones are covered at the next spawn).
- **Kill by cwd** leaves out processes that have their own terminal and another group: the user's
  shell `cd`'d into the worktree is not the agent's.
- **Background tasks**: Stop with running `background_tasks` keeps the agent `working` (§6.2 has no
  separate state); delivery waits for the next real Stop.
- **Default plan**: weekdays 09:00–19:00 local, reserve 10 %, one allocation `default`, until the
  Week planner exists.
- **PreToolUse admitted** returns no decision rather than `allow`: an `allow` would skip the user's
  permission prompts.
- **Hold length**: "a few seconds" = 5 s by default (`--hold-secs`).

## More readings (P1 core services)

- **Commit default**: `mcp__orch__commit` is allowed in the generated settings and runs unless a
  rule says `deny`/`ask` (committing in its own worktree is the agent's normal work, FR-701).
- **Hooks off for agent commits**: a pre-commit hook would run agent-editable code outside the
  sandbox (SPEC FR-702, ADR-009 decision 5).
- **Permission hold** default 300 s: long enough to answer from the Inbox, then the pane's own
  dialog takes over (FR-705 leaves the length open).
- **Live cap**: user-started or user-resumed agents may exceed the cap (the user's action wins);
  automatic resumes wait for a slot, and pressure only ever suspends idle agents.
- **Idle**: "attached" (a terminal attached through `attach`) protects an agent; the UI marks focus
  with `note_user_activity`.

## MCP registry, integrations and auth status (P3: FR-601, FR-604, FR-1202, FR-1203, NFR-3)

- **Registry refs** (`Role.mcp_refs`, from `RoleDef.mcp_refs`) are resolved at **each spawn**
  (`registry.rs`, project override > global) into the agent's `mcpServers`; the agent record keeps
  the ids only, so a registry edit applies at the next spawn. A launch checks them too
  (`add_team_agent`). A **connector** (claude.ai) is never put in `--mcp-config` (Claude Code loads
  it from the user's login); on a strict-MCP role it turns `--strict-mcp-config` off (it would hide
  the connector) and `teams_view` lists it under the team's `warnings`.
- **Secrets** live in the Keychain (`orch-secrets`, `RuntimeConfig.secrets`). An MCP `env` value
  `keychain:<account>` (Keychain account `mcp:<account>`, set with `mcp_secret_set`, apart from the
  integrations' tokens) is resolved into that server's entry of `mcp.json` only when the entry's
  `allow_secret_env` is on; otherwise the spawn (and the launch) is refused. Nothing else of an
  agent (env, argv, settings, gitconfig) ever carries a token: `no_integration_token_reaches_an_agent`.
- **Integrations** (`integrations.rs`): GitHub from `gh auth status`; Linear (`POST
  api.linear.app/graphql`, `{ viewer organization }`) and Notion (`GET api.notion.com/v1/users/me`)
  with the Keychain token; Penpot, Figma and FigCraft from the registry entries tagged `design_tool`
  (FigCraft's is a local stdio server, so its status comes from a real probe). Only the
  status is stored (`integrations` table).
- **Network**: `net.rs` runs `/usr/bin/curl` (system TLS and proxies, no TLS stack in the app) with
  the headers on **stdin** (`-H @-`), so a token is never on a command line. Tests use `FakeNet`.

### What the probe can see (verified 2026-10-27, Claude Code **2.1.311**, not 2.1.302)

- **OAuth remote servers answer 401 to the core whatever the user's sign-in.** `initialize` without
  a token to `mcp.linear.app/mcp`, `mcp.notion.com/mcp` and `mcp.figma.com/mcp` all return `401`
  with `WWW-Authenticate: Bearer … resource_metadata=…`. Claude Code keeps the OAuth token (FR-1206),
  the app never has it, so the spec's "401/403 → needs_auth" would flag every OAuth server forever.
  The probe therefore maps a 401/403 **that announces OAuth** (`resource_metadata` or `OAuth` in
  `WWW-Authenticate`) to `unknown` ("Claude Code keeps the sign-in"), and a 401/403 without it to
  `needs_auth`. 2xx → `connected`; anything else → `error`.
- **Claude Code doesn't fail the calls of a server that needs a sign-in: it replaces its tools.**
  An unauthenticated OAuth server or claude.ai connector shows up as `mcp__<server>__authenticate`
  (and `__complete_authentication`) instead of its own tools. So the runtime marks a server
  `needs_auth` when an agent's hook shows a call to one of those (PreToolUse/PostToolUse), or a
  `PostToolUseFailure` on `mcp__<server>__*` whose error looks like auth (401, 403, unauthorized,
  token expired, …); a successful `PostToolUse` on one of its tools marks it `connected` (which
  closes the alert). This is also how a **connector** gets a status (the probe says `unknown`).
- **Tool names**: a connector "claude.ai Penpot Perso" appears as `mcp__claude_ai_Penpot_Perso__…`
  (non `[A-Za-z0-9_-]` → `_`). An entry's `connector_name` matches that prefix and longer names
  ("claude.ai Penpot" matches "claude.ai Penpot Perso"), so the seeded `penpot` entry works with a
  personal connector name.
- **Claude Code's names**: a call to `mcp__<server>__…` that no entry owns by id is credited to a
  stdio entry with the same `command` and `args` as Claude Code's stdio server `<server>` in
  `~/.claude.json` (the agent's project's `mcpServers` first, then the top-level ones; read only,
  again only when its size or mtime changes; only command and args are kept).
- `claude mcp list` health-checks the user's own servers (and prints their URLs, tokens in query
  strings included): not used, it would read the user's config and is slow.
- **stdio**: spawned with its env (Keychain values only with the opt-in), `initialize`, then
  `notifications/initialized` + `tools/list`, all within 10 s, then killed. An auth-looking error
  or stderr line → `needs_auth`.
- **When**: on `mcp_server_test` / `integration_test` (Settings, Test), at each agent spawn (a thread,
  the refs of that agent, connectors skipped), and every 30 min (the first time at the first
  housekeeping after the core starts) for the servers of running agents. A design-tool entry that
  isn't a connector (FigCraft, an http Figma) is probed on its own, used by a role or not: in that
  sweep, in every scope, and in the background after `mcp_server_save` (the save reset it).
  The background probes skip a server probed in the last 60 s (`PROBE_FRESH_MS`: the agents of a
  team spawn together) or being probed now; Test always probes.
- **Inbox**: `needs_auth` raises one alert per server (`{"alert":"mcp_needs_auth","server","name",
  "roles"}`, level 2), not repeated while one is pending; `connected` (probe or a successful call)
  closes it. The app answers its `open` / `reconnect` with where to go (decisions D3).

## Design artifacts and presets (P3: FR-602, FR-603, FR-306)

- **Artifacts** (`artifacts.rs`): a hand-off stores what its URI points at (`meta`, parsed by
  `orch_team::artifact`: Penpot file/page/frame ids, Figma file key and node id, a FigCraft `*.figcraft` path
  with an optional node id, a repo-relative file, another URL); rows from before P3 are parsed when read. `artifact_open` sends a link to the browser, a file to
  Quick Look and a FigCraft file (`OpenTarget::App`) to `open` (its app); a blob extracted from a
  branch that is a Git LFS pointer goes through `git lfs smudge`. `feature_view` adds
  `on_integration` for files (`git cat-file -e orch/<slug>/integration:<path>` in the project repo).
- **Previews** read the image with `git cat-file` from the integration branch, else from the
  sender's own branches (`orch/<slug>/<node>-*`, newest first); never from a worktree on disk.
  Over 5 MB → `too large`; nowhere → `not found on branch`; not png/jpg/webp/svg → `not previewable`.
  SVG is returned as data for an `<img>`, never inlined.
- **Open**: http(s) links with `open`; files with `qlmanage -p`, the integration worktree's copy,
  else one extracted from the branch into `<app>/previews/`.
- **Design hand-off message**: `handoff(kind="design")` tells the recipient the repo paths of every
  image the sender exported in the run, that they arrive through the lead's merge and
  `sync_integration`, and flags a link-only hand-off (agents can't open it).
- **Starters** (`presets.rs`): each installed starter records its origin (starter id, version,
  fingerprint of what was installed). At start, a copy older than `STARTER_VERSION` whose
  fingerprint is unchanged is replaced in place (its version goes up only if the content changed);
  a modified one is left alone and `teams_view` shows `update_available`. P2 installs carry no
  origin and are recognised by the P2 fingerprints (`V1_FINGERPRINTS`). `preset_update` re-copies an
  unmodified starter and refuses a modified one. Duplicates get `<id>-copy` (then `-2`…), version 1,
  no origin, not a preset; roles the target scope can't see are copied with the team.
  Version 4 gives the backend, frontend and UX roles `sonnet` (UI and the reviewer stay on `opus`,
  as does the lead): an unmodified v3 copy upgrades in place (its role version goes up only when
  the content changed), a modified one is left alone. The lead can still pass a per-task `model`
  (see P3 pacing).
  The v0.11 auto-mode migration (gated roles move to `autonomous` once, key
  `roles.auto_mode_v011`) runs after the starter upgrades; a starter moved from gated to
  autonomous still counts as unmodified.

## Known gaps

- **Sandbox approval racing a spawn**: an approval landing between a spawn's settings compile and
  its insertion among the live agents is treated as "not running": the agent is told to retry
  without a restart and its new process lacks the allowance until its next restart. The window is a
  few milliseconds.

- **Commits from a sandboxed worktree fail** (worked around: the core commits, see above) (measured 2026-10-21, Claude Code 2.1.302): sandboxed
  Bash cannot create `<repo>/.git/worktrees/<name>/index.lock`, whatever `allowWrite` says (plain
  or `//` spelling, the whole `.git` or its subfolders), with relative or absolute worktree links,
  with no read-deny on the checkout, and with `--add-dir`. The docs say linked worktrees get this
  grant automatically. The same runs show the CLI also blocks reads outside the working directory
  by default now (`<repo>/README.md`, `<repo>/.git/worktrees/`), which P0 did not see on the same
  version: probably a server-side switch. `allowRead` on the git dir restores reads. Until this is
  resolved, agents can edit but not commit; the core (or a gated MCP tool) has to commit for them.
- **No Stop "continue"** (§6.4): blocking the Stop hook with the next task would leave the state
  machine at Idle and the Governor without a running turn while the agent works on. The next task
  (or message) goes through the normal delivery instead: pasted once the agent is idle after its
  Stop (1.5 s), admitted by the Governor like any app turn.
- The Week planner UI (FR-802) is not here: `set_plan` takes a confirmed `WeeklyPlan`.

## Tests

- Unit tests per module, including fixture worktrees/transcripts/spools for the reconciler and the
  P0 recovery hook samples replayed through the state machine.
- `tests/contract_cli.rs`, `live_claude.rs`, `live_command.rs`: the **contract tests** against the real `claude`
  (opt-in, `ORCH_LIVE_CLAUDE=1`; `make contract` runs them): see [docs/app/CONTRACT-TESTS.md](../../docs/app/CONTRACT-TESTS.md).
- `tests/e2e_fake_claude.rs`: real bus server, PTYs and helper binaries, with `tests/fake_claude.sh`
  in place of `claude` (no quota): start, delivery (marker, `/` escape), usage → Governor, a commit
  through the real orch-mcp, suspend, resume (`--resume`), kill; memory pressure (cap 1, LRU idle
  agent suspended, queued work waits in the Governor's queue as `memory_pressure`, resumes when
  pressure ends); idle auto-suspend and
  resume on new work; orch-hook with the core down; a **team run** (launch, the lead started on
  admission, spec gate, a task dispatched to a new specialist in its own worktree, tools by role, a
  message delivered as a turn, report, merge, integrating, PR gate). The fake reads a bracketed
  paste as one message and runs `ORCHTOOL <tool> <json>` through the real orch-mcp.
- `team::tests`: the whole run lifecycle through `on_mcp` (both gates, a send-back, dependencies,
  message injection, merge, pause/resume, the timeline).
- Unit tests for the Inbox (rules, approve, reply, always-allow, Esc, expiry), orch-mcp tools (commit
  with deny/ask rules, PR gate), restart (Governor rebuilt from stored samples; pauses and waiting
  turns kept across a replan and a restart; cancel), OTLP, and the reconciler (repair, missing
  project, waiting turns, permission items).
- `orchd/tests/crash_restart.rs`: `kill -9` of `orchd serve` mid-turn, restart, resume by id, no
  double delivery.
- `tests/live_claude.rs` (opt-in, uses quota):
  `ORCH_LIVE_CLAUDE=1 cargo test -p agent-runtime --test live_claude -- --ignored --nocapture`.
  It stops after the first response if the weekly window is above 90 %. See the file header for
  `ORCH_LIVE_REPO` and `ORCH_LIVE_ANSWER_TRUST`.

## Rust API for the UI (stable for P1)

The Tauri core embeds `Runtime` directly (no socket needed for its own calls; the bus stays for
helpers and `orchd`).

```rust,ignore
let mut cfg = RuntimeConfig::new(AppPaths::new(AppPaths::default_root()));
let rt = Runtime::new(cfg)?;                 // opens state/orch.db, restores the Governor
rt.start_otlp(0)?;                           // local receiver for agents spawned from now on
rt.recover(true)?;                           // J10 reconciler, then resumes
std::thread::spawn({ let rt = rt.clone(); move || server::serve(rt, bus::bind_listener(&sock)?, stop) });
```

| Area | Calls |
|---|---|
| Agents | `start(&AgentSpec)`, `resume`, `suspend`, `kill`, `interrupt`, `deliver`, `attach`/`read_output`/`resize`, `note_user_activity`, `state_json`, `live_ids`, `live_cap` |
| Governor | `usage_json`, `governor_json`, `pause_all`, `resume_all`, `pause_agent`, `resume_agent`, `run_now`, `cancel`, `undo`, `sprint`, `answer_ask`, `set_shadow`, `set_plan`, `replan`, `tick` (the server loop calls it) |
| Inbox | `inbox()`, `decide(id, InboxDecision, scope, message)`, `decide_as(…, by)` |
| Overwatch | `chat_send`, `chat_discard`, `chat_undo`, `rule_proposal_act`, `overwatch_status`, `overwatch_settings` / `merge_overwatch_settings` / `set_overwatch_settings`, `overwatch_restart`, `overwatch_report`, `overwatch_user_message`, `overwatch_pending`, `overwatch_enqueue`, `overwatch_deciding`, `overwatch_hand_over` |
| Policy | `add_rule`, `revoke_rule(id, file)` (audited, written to the files), `policy_rules`, `policy_files`, `policy_defaults` / `set_policy_defaults`, `policy_open`, `policy_test`, `hard_check(rec, tool, input, cwd)` |
| Commits | `commit_for(agent, &CommitRequest, "user")` |
| Projects | `add_project`, `clone_project`, `projects_overview`, `project_detail(id, with_prs)`, `fetch_project`, `diff`, `remove_worktree`, `removal_plan`, `remove_project`, `relocate_project` |
| Data | `rt.db` (`orch_store::Store`): `events`, `audit_log`, `search_transcripts`, `usage_since`, `forecasts_since`, `actions`, `terminals`… (read freely; change runtime-owned tables through `rt`) |

Every control request on the bus (`orch_protocol::CtlRequest`) maps to one of these calls
(`server::ctl`), so the UI can also drive a separate core process.
