// Teams in the UI (P2): run states, the team timeline's filters and copy,
// and the Board's columns and moves. Pure: tested in test/teams.test.js.

import { locationOf } from './featuredocs.js';
import { plural, spaced } from './format.js';

/** Team-run states (§6.2) → status colors (Penpot 02 Feature card). */
export function runStateColor(s) {
  return (
    {
      draft: 'var(--color-text-muted)',
      spec: 'var(--color-status-working)',
      spec_gate: 'var(--color-status-at-gate)',
      planning: 'var(--color-status-working)',
      executing: 'var(--color-status-working)',
      integrating: 'var(--color-status-working)',
      pr_gate: 'var(--color-status-at-gate)',
      pr_open: 'var(--color-status-working)',
      done: 'var(--color-status-done)',
      paused: 'var(--color-status-paused)',
      deferred: 'var(--color-status-queued)',
      failed: 'var(--color-status-error)',
    }[s] ?? 'var(--color-text-muted)'
  );
}

/** No more work happens in a finished run (orch-team `RunState::finished`). */
export const runFinished = (s) => s === 'done' || s === 'failed';

/** The UI's one label table for run states (sidebar, palette, Feature pane, timeline). */
export function runStateLabel(s) {
  return (
    {
      draft: 'Draft',
      spec: 'Spec',
      spec_gate: 'Spec gate',
      planning: 'Planning',
      executing: 'Executing',
      integrating: 'Integrating',
      pr_gate: 'PR gate',
      pr_open: 'PR open',
      done: 'Done',
      paused: 'Paused',
      deferred: 'Deferred',
      failed: 'Stopped',
    }[s] ?? s
  );
}

/** Timeline filters (FR-408, Penpot 04 Feature): event kinds by family. */
export const TL_FILTERS = [
  { id: 'all', label: 'All' },
  { id: 'messages', label: 'Messages' },
  { id: 'tasks', label: 'Tasks' },
  { id: 'git', label: 'Git' },
  { id: 'gates', label: 'Gates' },
  { id: 'run', label: 'Run' },
  { id: 'delivery', label: 'Delivery' },
];

const DELIVERY_KINDS = new Set(['redelivered', 'delivery_failed', 'recovered', 'stuck', 'tick_panic']);

const RUN_KINDS = new Set([
  'feature.prs',
  'run.state',
  'run.launched',
  'run.team_changed',
  'agent.added',
  'agent.fresh_session',
]);

const FAMILY = (k) =>
  DELIVERY_KINDS.has(k)
    ? 'delivery'
    : k === 'message' || k === 'asked_user'
      ? 'messages'
      : k.startsWith('task.')
        ? 'tasks'
        : k.startsWith('git.') || k.startsWith('pr.')
          ? 'git'
          : RUN_KINDS.has(k)
            ? 'run'
            : 'other';

// Plumbing of a message's lifecycle: its state shows as the glyph on the message line.
const HIDDEN_KINDS = new Set(['handed', 'seen', 'read', 'continue_failed', 'slot_freed']);

export function timelineFilter(id) {
  if (id === 'all') return (e) => !HIDDEN_KINDS.has(e.kind);
  if (id === 'gates')
    return (e) => e.kind === 'run.state' && /gate/.test(`${e.detail?.to} ${e.detail?.from} ${e.detail?.why}`);
  return (e) => !HIDDEN_KINDS.has(e.kind) && FAMILY(e.kind) === id;
}

/** `PR #12 CI failed (ci / test, ci / e2e) · behind main by 3`: only the parts that changed. */
function prStatusText(d) {
  const parts = [];
  if (d.ci) {
    if (d.ci.to === 'error') {
      const jobs = (d.ci.failed_jobs ?? []).map((j) => (j.workflow ? `${j.workflow} / ${j.name}` : j.name));
      const shown = jobs.slice(0, 3).join(', ');
      const more = jobs.length > 3 ? `, +${jobs.length - 3}` : '';
      parts.push(`CI failed${jobs.length ? ` (${shown}${more})` : ''}`);
    } else if (d.ci.to === 'ok') parts.push('CI ok');
    else parts.push(d.ci.to === 'running' ? 'CI running' : 'CI waiting');
  }
  if (d.position) {
    const { to, behind } = d.position;
    if (to === 'behind') parts.push(`behind ${d.base ?? 'main'} by ${behind}`);
    else if (to === 'conflicts') parts.push(`conflicts with ${d.base ?? 'main'}`);
    else if (to === 'up_to_date') parts.push('up to date');
  }
  return `PR #${d.number}${forIssue(d)}${parts.length ? ` ${parts.join(' · ')}` : ''}`;
}

/** ` (#12)` after a PR number in per-issue mode; the key is absent in single mode. */
const forIssue = (d) => (d.issue ? ` (${d.issue})` : '');

/** `feature.prs` (ux-brief §6): what the user set, from the full state the event carries. */
function featurePrsText(d) {
  const list = (d.issues ?? []).join(', ');
  if (d.pr_mode === 'per_issue') return `You set one PR per issue${list ? ` (${list})` : ''}`;
  return list ? `You changed the issues: ${list}` : 'You set one PR for the feature';
}

/** `pr.build` (api-contract §5): a failed build names the conflict; a good one says what it replayed. */
function prBuildText(d) {
  const c = d.conflict;
  if (!d.ok || c) {
    const who = c?.task != null ? `T-${c.task}` : c?.commit ? String(c.commit).slice(0, 7) : 'a commit';
    return `PR for ${d.issue} can't be built: ${who} conflicts in ${(c?.files ?? []).join(', ')}`;
  }
  const bits = [plural(d.commits ?? 0, 'commit')];
  if (d.shared) bits.push(`${d.shared} shared`);
  if (d.skipped) bits.push(`${d.skipped} already there`);
  return `built the PR branch for ${d.issue} (${bits.join(', ')})`;
}

/** `run.launched` (api-contract §1): where the integration branch started, and a failed fetch. */
function runLaunchedText(d) {
  let t = `launched ${d.team} v${d.version} on ${d.feature}`;
  if (d.start_point) {
    t += ` from ${d.start_point}${d.start_sha ? ` @${String(d.start_sha).slice(0, 7)}` : ''}`;
  }
  if (d.fetch_error) {
    if (!d.start_point) {
      // A reused integration branch: nothing says what the launch fell back to.
      t += ` · could not fetch origin${d.base ? `/${d.base}` : ''}`;
    } else {
      const remote = d.start_point.startsWith('origin/');
      const base = remote ? d.start_point.slice('origin/'.length) : d.start_point;
      t += ` · could not fetch origin/${base}, used ${remote ? 'the last fetched copy' : `the local ${base}`}`;
    }
  }
  return t;
}

/** `git.base_sync_failed` (api-contract §2): one text per reason, the base from the event. */
function baseSyncFailedText(d) {
  const base = d.base ?? 'main';
  const onto = d.onto ?? `origin/${base}`;
  const skipped = `did not bring ${base} in before the tasks`;
  switch (d.reason) {
    case 'conflict':
      return `could not bring ${base} in before the tasks: ${d.files?.length ? `conflicts in ${d.files.join(', ')}` : 'conflicts'}; the lead rebases`;
    case 'fetch':
      return `could not fetch ${onto} before the tasks${d.error ? `: ${d.error}` : ''}`;
    case 'dirty':
      return `${skipped}: the integration worktree has changes`;
    case 'lead_busy':
      return `${skipped}: the lead was working`;
    case 'tasks_in_flight':
      return `${skipped}: tasks in flight${d.tasks?.length ? ` (${d.tasks.join(', ')})` : ''}`;
    default:
      return `${skipped}${d.reason ? `: ${spaced(d.reason)}` : ''}`;
  }
}

/** One line per timeline event. */
export function timelineText(e) {
  const d = e.detail ?? {};
  switch (e.kind) {
    case 'message':
      return `${d.kind && d.kind !== 'message' ? `${String(d.kind).replace('_', ' ')} ` : ''}→ ${d.to}: ${d.body ?? ''}`;
    case 'redelivered':
      return `redelivered to ${d.agent}${d.attempt ? ` (attempt ${d.attempt})` : ''}${d.why ? ` · ${spaced(d.why)}` : ''}`;
    case 'delivery_failed':
      return `${d.agent} did not receive ${plural((d.messages ?? []).length || 1, 'message')}`;
    case 'recovered':
      return `${d.agent} recovered from ${spaced(d.from_state)}${d.how ? ` (${spaced(d.how)})` : ''}`;
    case 'stuck':
      return `${d.agent} looks stuck${d.episode ? ` · ${spaced(d.episode)}` : ''}`;
    case 'tick_panic':
      return `scheduler step failed${d.step ? ` (${d.step})` : ''}${d.message ? `: ${d.message}` : ''}`;
    case 'run.state':
      return `${runStateLabel(d.from)} → ${runStateLabel(d.to)}${d.why ? ` (${d.why})` : ''}`;
    case 'run.launched':
      return runLaunchedText(d);
    case 'agent.added':
      return `${d.node} joined on ${d.branch}`;
    case 'agent.fresh_session':
      return `T-${d.task} starts in a fresh session`;
    case 'task.created':
      return `created T-${d.task}: ${d.title}${d.node ? ` → ${d.node}` : ''}${d.by === 'user' ? ' (you)' : ''}`;
    case 'task.assigned':
      return `T-${d.task} assigned: ${d.title}`;
    case 'task.reported':
      return `reported T-${d.task} done`;
    case 'task.done':
      return `T-${d.task} merged and done`;
    case 'task.updated':
      return `T-${d.task} → ${String(d.status).replace('_', ' ')}${d.by === 'user' ? ' (you)' : ''}`;
    case 'task.reassigned':
      return `T-${d.task} reassigned to ${d.node}`;
    case 'git.merge': {
      const r = d.result ?? {};
      if (r.outcome === 'conflict') return `merge of ${d.branch}: conflicts in ${(r.files ?? []).join(', ')}`;
      if (r.error) return `merge of ${d.branch} failed: ${r.error}`;
      return `merged ${d.branch}`;
    }
    case 'git.sync':
      return d.outcome === 'conflict'
        ? `synced integration: conflicts in ${(d.files ?? []).join(', ')}`
        : 'synced integration';
    case 'git.rebase': {
      const n = d.base_commits ?? 0;
      const base = d.base ?? 'main';
      const moved = d.branches_moved?.length ?? 0;
      if (d.auto) {
        return `brought ${base} into the feature before the tasks (${n} new commit${n === 1 ? '' : 's'})${moved ? ` · moved ${moved} branch${moved === 1 ? '' : 'es'}` : ''}`;
      }
      return `rebased the feature onto ${base} (${n} new commit${n === 1 ? '' : 's'} from ${base})${moved ? ` · moved ${moved} branch${moved === 1 ? '' : 'es'}` : ''}`;
    }
    case 'git.base_sync_failed':
      return baseSyncFailedText(d);
    case 'pr.opened':
      return `opened PR #${d.number}${forIssue(d)}`;
    case 'pr.status':
      return prStatusText(d);
    case 'pr.pushed':
      return d.force
        ? `force-pushed PR #${d.number}${forIssue(d)} (rebased)`
        : `pushed ${d.commits} commit${d.commits === 1 ? '' : 's'} to PR #${d.number}${forIssue(d)}`;
    case 'pr.merged':
      return `PR #${d.number}${forIssue(d)} merged`;
    case 'pr.closed':
      return `PR #${d.number}${forIssue(d)} closed without merge`;
    case 'feature.prs':
      return featurePrsText(d);
    case 'pr.build':
      return prBuildText(d);
    case 'pr.error':
      return `PR check failed: ${d}`;
    case 'asked_user':
      return `asked you: ${d.question}`;
    case 'run.team_changed':
      return `team changed (v${d.version})`;
    default:
      return e.kind;
  }
}

/** Board columns (FR-502). */
export const COLUMNS = [
  { id: 'backlog', label: 'Backlog', state: 'queued' },
  { id: 'ready', label: 'Ready', state: 'idle' },
  { id: 'in_progress', label: 'In progress', state: 'working' },
  { id: 'review', label: 'Review', state: 'waiting_gate' },
  { id: 'done', label: 'Done', state: 'done' },
];

/** ⇧h / ⇧l on the board: the previous / next column's status (null at the edges). */
export function shiftStatus(status, delta) {
  const i = COLUMNS.findIndex((c) => c.id === status);
  const j = i + delta;
  return i < 0 || j < 0 || j >= COLUMNS.length ? null : COLUMNS[j].id;
}

/** A task's handle: `#12` for a GitHub issue, `ENG-142` for a Linear one, `T-3` locally. */
export const handle = (t) =>
  t.backend === 'github' && t.external_id
    ? `#${t.external_id}`
    : t.backend === 'linear' && t.external_id
      ? t.external_id
      : `T-${t.id}`;

/** Dependencies of a task not done yet (FR-404). */
export function blockedBy(task, tasks) {
  return task.depends_on.filter((d) => tasks.find((t) => t.id === d)?.status !== 'done');
}

/** Board keyboard cursor: { col, row } moved by h/j/k/l over the visible columns. */
export function moveCursor(cols, cur, key) {
  let { col, row } = cur;
  if (key === 'h') col = Math.max(0, col - 1);
  if (key === 'l') col = Math.min(cols.length - 1, col + 1);
  if (key === 'j') row += 1;
  if (key === 'k') row -= 1;
  const n = cols[col]?.length ?? 0;
  row = n ? Math.max(0, Math.min(n - 1, row)) : 0;
  return { col, row };
}

/** A feature slug from a title (the Launch dialog's default). */
export function slugify(s) {
  return (
    String(s)
      .toLowerCase()
      .normalize('NFKD')
      .replace(/[̀-ͯ]/g, '')
      .replace(/[^a-z0-9]+/g, '-')
      .replace(/^-+|-+$/g, '')
      .slice(0, 30) || ''
  );
}

/** The fields of an edit form that differ from the task (null = unchanged), as `task_update` takes them. */
export function editPatch(task, form) {
  const title = (form.title ?? '').trim();
  const body = (form.body ?? '').trimEnd();
  return {
    title: title !== (task.title ?? '').trim() ? title : null,
    body: body !== (task.body ?? '').trimEnd() ? body : null,
  };
}

/** The card-menu / `g` label for a task's remote page, or null without a `remote_url`. */
export function remoteLinkLabel(task) {
  if (!task?.remote_url) return null;
  return task.backend === 'linear' ? 'Open in Linear' : 'Open on GitHub';
}

/** The repo-relative path of a feature doc (R10: the line under the doc tabs), or null when the
 *  doc is not in the repo: no integration worktree yet, or a name that is not a plain file of the
 *  feature's folder. */
export function docRepoPath(feature, name, loc) {
  if (!feature?.integration_worktree || !feature.slug || !name) return null;
  if (name.startsWith('/') || name.split('/').includes('..') || /^[a-z]+:/i.test(name)) return null;
  const docs = locationOf(feature, loc).docs;
  // Docs that are not saved in the repository have no repo path.
  return docs.kind === 'repo' ? `${docs.dir}/${name}` : null;
}
