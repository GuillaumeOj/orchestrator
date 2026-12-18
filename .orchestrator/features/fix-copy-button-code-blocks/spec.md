# Fix Copy Button On Code Blocks · Feature spec

> Feature `fix-copy-button-code-blocks` · Integration branch `orch/fix-copy-button-code-blocks/integration`
> Builds on: specs-rendering §3.3 ([spec](../specs-rendering/spec.md), "Each code block shows its language label and a **Copy** button").
> No backend work, no API change, no new design board: this is a UI-only fix that reuses the app's existing icon-button pattern. No `api-contract.md` / `ux-brief.md`.

## 1. Goal

Brief: *"The current state of the copy button on code blocks is weird. User see only a thin button with what seems to be a text. I think we need to increase the height of this button and instead of using a text, an icon only."*

Replace the thin text button "Copy" in the top-right corner of every rendered Markdown code block with a standard **icon-only** button: the copy glyph, 28 px square, the same look as the other icon buttons of the app (e.g. "Copy the id" in Project settings › General).

**Exit criterion**: hovering a code block in a feature doc (or a mermaid fallback) shows a 28 × 28 px copy icon in its top-right corner, readable over the code; clicking it copies the raw code and toasts "Copied"; it has an accessible name and a tooltip; no "Copy" text remains.

## 2. What the code does today

| Item | Today |
|---|---|
| Component | `ui/src/components/CodeBlock.svelte`, used by `Markdown.svelte` (code fences, front-matter YAML) and `Diagram.svelte` (mermaid source fallback). |
| Button | `<button class="copy">Copy</button>` in an absolutely positioned `.bar` (top `--space-xxs`, right `--space-xs`) next to the language label. Styled with `padding: 0 var(--space-xs)`, font `--text-caption` (11 px / 1.45) → about **16–18 px tall**, a 1 px border, `--color-surface-raised`. Hidden (`opacity: 0`) until the block is hovered or the button has `:focus-visible`. No `type`, no tooltip. |
| Copy | `navigator.clipboard.writeText(code)` then `toast('Copied')`; error → `toast('Could not copy: …', {kind: 'error'})`. |
| App pattern | Global `.icon-btn` in `ui/src/styles/app.css`: ghost, `--size-control` (28 px) square, glyph in `--text-icon`, hover `--color-surface-raised`, active `--color-surface-selected`. Icons are Nerd Font glyphs; the copy glyph `\u{F018F}` (md content_copy) is already used by `ProjectGeneral.svelte` with `aria-label` + `use:tooltip` (`lib/tooltip.js`). |
| Test | `ui/test/markdown.test.js` › "colors code with hl- spans and copies the raw text" clicks `getByText('Copy')`. |

## 3. Scope — front (S)

### 3.1 The button
- Markup: `<button type="button" class="icon-btn copy" aria-label="Copy code" use:tooltip={'Copy code'} onclick={copy}>{'\u{F018F}'}</button>`. The glyph is the only content (no visible text).
- Size: the `.icon-btn` default, `--size-control` (28 × 28 px), glyph in `--text-icon`. Drop the component's own padding / border / font for `.copy`; keep only what §3.2 needs.
- Look: as `.icon-btn` (ghost, `--color-text-secondary`, hover `--color-surface-raised` + `--color-text-primary`, active `--color-surface-selected`), **except** its resting background is `--color-surface-chrome` (the `pre` background), so code text running under the corner does not show through the glyph.
- Visibility: unchanged rule — hidden until the code block is hovered, and visible whenever the button has `:focus-visible` (keyboard users). Keep it in the tab order.
- Behaviour: unchanged — copies the raw `code` (not the highlighted HTML), toasts "Copied", error toast unchanged.

### 3.2 Placement
- The `.bar` stays absolutely positioned in the block's top-right corner: `top: var(--space-xxs)`, `right: var(--space-xxs)`, items vertically centred, `gap: var(--space-xs)`.
- The language label stays to the left of the button, same caption style, vertically centred against the 28 px button.
- A one-line block (`pre` = 8 + 16 + 8 = 32 px) must still contain the button entirely (2 px top + 28 px = 30 px ≤ 32 px): no overflow out of the block, no clipping. Do not change `pre` padding or the block layout.

### 3.3 Doc
- Update the component's header comment in `CodeBlock.svelte` ("a Copy button" → "an icon-only copy button"). The specs-rendering spec is a historic doc and stays as it is.

### 3.4 Tests (`ui/test/markdown.test.js`)
- The existing copy test finds the button by role and name (`getByRole('button', { name: 'Copy code' })`) instead of `getByText('Copy')`, and still asserts `writeText(src)` and the "Copied" toast.
- Add assertions: the button has `type="button"`, its text content is the glyph only (no "Copy" word), and it carries the `icon-btn` class.
- Add a test for the error path if cheap: `writeText` rejects → error toast `Could not copy: …`.

## 4. Out of scope
- An icon swap to a check mark after copying (the toast is the confirmation today).
- Making the button always visible (it keeps the hover / focus reveal).
- Any other copy button in the app (Project settings, MCP settings…), any backend change.

## 5. Work split
| Task | Owner | Notes |
|---|---|---|
| T1 CodeBlock icon-only copy button + tests | front | `ui/src/components/CodeBlock.svelte`, `ui/test/markdown.test.js`. `npm test`, `svelte-check`, `biome format` clean. |

`back` has no task in this feature.

## 6. Acceptance
1. No visible "Copy" text on any code block; the button is a single copy glyph.
2. The button is 28 × 28 px, square, with the `.icon-btn` hover / active states and the chrome background at rest.
3. Hover or keyboard focus reveals it; it has `aria-label="Copy code"` and a "Copy code" tooltip.
4. Click copies the raw code and toasts "Copied"; a clipboard failure toasts the error.
5. A one-line code block still shows the whole button inside its box; the language label sits to its left, centred.
6. UI tests, `svelte-check` and `biome` pass.
