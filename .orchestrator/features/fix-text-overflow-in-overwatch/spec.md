# Fix text overflow in Overwatch questions

## Problem

Some questions in the Overwatch chat column spill out of their decision card.
The user's example is a team question (`ask_user` with options) whose Markdown
holds a fenced code block with long lines
(`cd /Users/…/fusily.worktrees/tests-eager-mode-green-for-dispatch-laye/back-1/backend`,
`docker compose --env-file .env --file docker/tests/docker-compose.yml down -v --remove-orphans`).
The text runs past the card's right edge instead of wrapping or scrolling.

## Root cause

1. **The question is in a `<fieldset>`.** `OptionsBlock.svelte` renders each
   question as `<fieldset class="q">`. Browsers give a fieldset
   `min-width: min-content`, so it never shrinks below its widest unbreakable
   content. `CodeBlock`'s `<pre>` (`white-space: pre; overflow-x: auto`) should
   scroll on its own, but the fieldset grows to the longest code line first, so
   nothing scrolls and the whole question overflows the card (336 px column).
   The plain `markdown` block (`section.blk`, `min-width: 0`) does not have this
   problem, which is why only *some* questions overflow: those with options.
2. **Inline code never wraps.** `Markdown.svelte` sets `overflow-wrap: normal`
   on inline `code`, overriding the `.md` / `.card` `overflow-wrap: anywhere`.
   A long path or command in backticks (`backend/.dispatch-coverage/report.txt`,
   a long worktree path) overflows its line wherever Markdown is rendered in
   the column (question, markdown block, chat text).

## Change (UI only, CSS)

- `ui/src/components/blocks/OptionsBlock.svelte`: `.q { min-width: 0; }` so the
  question shrinks to the card; a code block in it scrolls horizontally inside
  its own `<pre>`, as everywhere else.
- `ui/src/components/Markdown.svelte`: inline `code` wraps when a token cannot
  fit the line (`overflow-wrap: anywhere`). Code in table cells keeps
  `white-space: nowrap` (the table already scrolls in `.table`), so tables do not
  change.
- Check the other wrappers on the question's path (DecisionCard → ContextBlocks
  → OptionsBlock → Markdown → CodeBlock, and ChatText → Markdown) for another
  `min-width: auto` flex/grid item or fieldset that would keep the same bug;
  fix any found the same way.

No backend, protocol or design change. Fenced code keeps `white-space: pre`
(code is not reflowed): long lines scroll inside the block.

## Acceptance

- A team question with options whose Markdown contains a fenced code block with
  a 150-character line stays within the card; the code block scrolls
  horizontally; the Copy button stays at the block's top-right.
- A long inline-code path in a question, a markdown block or a chat message wraps
  inside the card.
- Tables in Markdown still scroll horizontally and their cell code does not wrap.
- Short questions and option rows look the same as before.
- `bun run test`, `bun run check`, `bun run lint` pass in `ui/`. Layout is not
  measurable in jsdom: the front checks it in the running app (or a
  screenshot of the component with the example text) and says how in its report.

## Team

One task, `front`. `back` has no work in this feature.
