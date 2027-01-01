<script>
  // A fenced code block in a Markdown doc (specs-rendering §3.3): syntax
  // colors from lib/highlight.js runs (elements, never HTML), the language
  // label and an icon-only copy button that copies the raw text.
  import { toast } from '../lib/app.svelte.js';
  import { errText } from '../lib/ipc.js';
  import { highlighter, loadHighlight } from '../lib/markdown.js';
  import { tooltip } from '../lib/tooltip.js';

  let { code = '', lang = null } = $props();
  // Plain text until lib/highlight.js has loaded (once, on the first block with a language).
  let hl = $state(highlighter());
  $effect(() => {
    if (lang && !hl)
      loadHighlight().then(
        (m) => (hl = m),
        () => {}, // the chunk didn't load: the block stays plain
      );
  });
  const runs = $derived(hl ? hl.highlight(code, lang) : null);

  async function copy() {
    try {
      await navigator.clipboard.writeText(code);
      toast('Copied');
    } catch (e) {
      toast(`Could not copy: ${errText(e)}`, { kind: 'error' });
    }
  }
</script>

<div class="code">
  <div class="corner">
    {#if lang}<span class="lang">{lang}</span>{/if}
    <button type="button" class="icon-btn copy" aria-label="Copy code" use:tooltip={'Copy code'} onclick={copy}>{'\u{F018F}'}</button>
  </div>
  <!-- One line: whitespace inside <pre> is part of the code. -->
  <pre><code>{#if runs}{#each runs as r, i (i)}{#if r.t}<span class="hl-{r.t}">{r.v}</span>{:else}{r.v}{/if}{/each}{:else}{code}{/if}</code></pre>
</div>

<style>
  /* The corner sits beside the code, not over it: long lines scroll without running under it. */
  .code {
    display: flex;
    background: var(--color-surface-chrome);
    border-radius: var(--radius-sm);
  }
  pre {
    flex: 1;
    min-width: 0;
    margin: 0;
    padding: var(--space-sm) var(--space-md);
    white-space: pre;
    overflow-x: auto;
  }
  .corner {
    flex: none;
    align-self: flex-start;
    display: flex;
    align-items: center;
    gap: var(--space-xs);
    margin: var(--space-xxs) var(--space-xxs) 0 0;
    font: var(--text-caption);
    color: var(--color-text-muted);
  }
  /* The corner takes its width from the code, and the fence's info string can be anything (a path). */
  .lang {
    max-width: 16ch;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  /* The size, glyph font and hover/active states come from the global .icon-btn. Hidden at rest,
     but it keeps its space, so nothing moves on hover. */
  .copy {
    opacity: 0;
  }
  .code:hover .copy,
  .copy:focus-visible {
    opacity: 1;
  }
  code {
    font: var(--text-mono-sm);
    color: var(--color-text-primary);
  }
  .hl-keyword {
    color: var(--color-syntax-keyword);
  }
  .hl-string {
    color: var(--color-syntax-string);
  }
  .hl-number {
    color: var(--color-syntax-number);
  }
  .hl-comment {
    color: var(--color-syntax-comment);
    font-style: italic;
  }
  .hl-function {
    color: var(--color-syntax-function);
  }
  .hl-type {
    color: var(--color-syntax-type);
  }
  .hl-variable {
    color: var(--color-syntax-variable);
  }
  .hl-constant {
    color: var(--color-syntax-constant);
  }
  .hl-attr {
    color: var(--color-syntax-attr);
  }
  .hl-tag {
    color: var(--color-syntax-tag);
  }
  .hl-meta {
    color: var(--color-syntax-meta);
  }
  .hl-addition {
    color: var(--color-syntax-addition);
    background: var(--color-syntax-addition-bg);
  }
  .hl-deletion {
    color: var(--color-syntax-deletion);
    background: var(--color-syntax-deletion-bg);
  }
  .hl-punctuation {
    color: var(--color-syntax-punctuation);
  }
</style>
