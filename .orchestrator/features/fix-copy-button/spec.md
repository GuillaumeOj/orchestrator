# Fix copy button on code blocks · Feature spec

> Feature `fix-copy-button` · Integration branch `orch/fix-copy-button/integration`
> Follows [fix-copy-button-code-blocks](../fix-copy-button-code-blocks/spec.md), which made the button icon-only but did not fix what the user sees.
> UI only: no backend, API or design-board change, so no `api-contract.md` / `ux-brief.md`.

## 1. Problem

Brief: wherever a block of code is displayed in the Orchestrator, the user only sees a thin button. The screenshot shows a strip a few pixels high in the top-right corner of an `sh` block, with the top of the "sh" label cut off inside it and no copy icon.

## 2. Cause

`CodeBlock.svelte` wraps the language label and the copy button in `<div class="bar">`. `ui/src/styles/app.css:307` has a **global** `.bar`, the progress-bar track:

```css
.bar { display: inline-block; position: relative; height: 4px; border-radius: var(--radius-full);
       background: var(--color-border-subtle); overflow: hidden; vertical-align: middle; }
```

The component's scoped `.bar` overrides only `display` and `position`. The height (4px), `overflow: hidden`, pill radius and background still apply, so the 28px button and the label are cut to a 4px strip. The strip is always visible; the button inside it shows only on hover, and only 4px of it.

The earlier fix restyled the button inside the strip. Its tests check markup only and never load `app.css`, so they passed.

## 3. Change (`ui/src/components/CodeBlock.svelte`)

1. **Rename the wrapper class** `bar` → `corner`, a name `app.css` does not use. The global `.bar` stays as it is: real progress bars use it.
2. **Put the corner beside the code, not over it.** With the strip gone, a full-size label and button laid over the block would hide the end of long lines, and on a one-line block (as in the screenshot) nothing could scroll clear of them.
   - `.code` becomes a flex row and carries the background (`--color-surface-chrome`) and the radius (`--radius-sm`).
   - `pre` takes the remaining width (`flex: 1; min-width: 0`) and keeps its padding and horizontal scroll.
   - `.corner` is `flex: none`, aligned to the top right, with `--space-xxs` of space at the top and right. Label on the left, button on the right, vertically centred.
   - No absolute positioning. The `.copy` resting background is no longer needed and goes away.
3. **Unchanged**: the 28 × 28 px `.icon-btn` with the copy glyph, its accessible name and tooltip, reveal on block hover or keyboard focus, copying the raw code, and both toasts. The button keeps its space while hidden, so nothing moves on hover.

Every rendered code block uses this component (Markdown fences in docs, chat and questions, YAML front matter, the Mermaid fallback), so this one change covers them all.

## 4. Tests (`ui/test/markdown.test.js`)

- A regression test that loads the real `app.css` into the document, renders a fenced block, and checks that the computed style of the copy button's wrapper has neither `height: 4px` nor `overflow: hidden`. It must fail on the current code.
- The existing copy, toast and highlighting tests still pass.

## 5. Out of scope

- `<pre>` blocks that have no copy button today (permission calls, terminal tail, errors, diffs).
- Other components with their own scoped `.bar` that may inherit parts of the global one: `DiffSummaryBlock` (its 8px marks may be cut to 4px), `FloatingWindow`, `MissionPane`. Not reported, not verified; a possible follow-up.

## 6. Work split

| Task | Owner | Files |
|---|---|---|
| T1 Fix the code block corner + regression test | front | `ui/src/components/CodeBlock.svelte`, `ui/test/markdown.test.js` |

`back` has no implementation task; it can review T1 if front asks.

## 7. Acceptance

1. No thin strip on any code block. At rest, only the language label shows at the top right, complete.
2. Hovering the block or focusing the button with the keyboard shows the whole 28 × 28 px copy icon; a click copies the raw code and toasts "Copied".
3. The label and the button never cover code, including on a one-line block scrolled to its end. A one-line block is not clipped.
4. A block without a language works the same, with the button alone.
5. The result is checked as rendered by a real browser engine, not only in jsdom. If the sandbox prevents that, the report says so.
6. UI tests, `svelte-check` and `biome ci` pass.
