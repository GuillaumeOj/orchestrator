<script>
  // Renders Markdown (lib/markdown.js mdast tree) as elements, never {@html}:
  // agent-written text can't inject markup (specs-rendering §3.2, D1). Raw
  // HTML shows as muted text, except <br>; ```mermaid fences are diagrams.
  // `feature` enables relative images (feature_asset); `ondoc(name, anchor)`
  // opens a sibling .md doc, without it such links are plain text. `onref(ref)`
  // (the chat's Overwatch text, P4.4) opens a source link: a doc path, `chat:<id>`,
  // `agent:<id>`, `run:<id>`; `refok(ref)` false = no longer available, plain text.
  import { tick } from 'svelte';
  import { openUrl } from '../lib/app.svelte.js';
  import { frontPairs, linkKind, prepare } from '../lib/markdown.js';
  import { refKind } from '../lib/overwatch.js';
  import CodeBlock from './CodeBlock.svelte';
  import Diagram from './Diagram.svelte';
  import MdImage from './MdImage.svelte';

  let { text = '', feature = null, ondoc = null, onref = null, refok = () => true, reflabel = () => null, anchor = null, anchorAsked = 0 } = $props();
  const doc = $derived(prepare(text));
  // Heading and footnote ids are prefixed per instance: two docs on screen don't clash.
  let root;
  const uid = $props.id();
  const prefix = `${uid}-`;

  const BR = /^\s*<br\s*\/?>\s*$/i;

  // A section asked for (a source link's `#slug`): scrolled to once the text is shown, and again
  // on every new ask (`anchorAsked` counts them), also for the same section.
  $effect(() => {
    text;
    anchorAsked;
    if (anchor) tick().then(() => scrollTo(anchor));
  });

  /** Ids (slugs, `fn:1`) are lowercase. */
  function scrollTo(id) {
    if (!id) return;
    let el = document.getElementById(prefix + String(id).toLowerCase());
    // A section number (`#2`, `#2.1`) matches the heading that starts with it ("2. Commands", "§2 …").
    if (!el && /^\d+(\.\d+)*$/.test(String(id))) {
      const lead = new RegExp(`^\\s*(§\\s*)?${String(id).replace(/\./g, '\\.')}(?![\\d.]*\\d)[\\s.):—-]`);
      el = [...root.querySelectorAll('h1,h2,h3,h4,h5,h6')].find((h) => lead.test(h.textContent ?? ''));
    }
    el?.scrollIntoView({ block: 'start', behavior: 'smooth' });
  }

  function follow(e, k) {
    e.preventDefault();
    if (k.kind === 'external') openUrl(k.url);
    else if (k.kind === 'anchor') scrollTo(k.anchor);
    else if (k.kind === 'doc') openDoc(k);
  }

  async function openDoc(k) {
    await ondoc?.(k.name, k.anchor);
    if (!k.anchor) return;
    // The view switches the text on this same instance: scroll once it rendered.
    await tick();
    scrollTo(k.anchor);
  }

  function jump(e, id) {
    e.preventDefault();
    scrollTo(id);
  }

  const imageUrl = (n) => (n.type === 'imageReference' ? (doc.defs.get(n.identifier)?.url ?? '') : n.url);
</script>

{#snippet blocks(list, tight = false)}
  {#each list as n, i (i)}{@render block(n, tight)}{/each}
{/snippet}

{#snippet block(n, tight)}
  {#if n.type === 'paragraph'}
    {#if tight}{@render inlines(n.children)}{:else}<p>{@render inlines(n.children)}</p>{/if}
  {:else if n.type === 'heading'}
    <svelte:element this={`h${n.depth}`} id={prefix + n.data.slug}>{@render inlines(n.children)}</svelte:element>
  {:else if n.type === 'thematicBreak'}
    <hr />
  {:else if n.type === 'blockquote'}
    <blockquote class={n.data?.alert ? `alert ${n.data.alert}` : undefined}>
      {#if n.data?.alert}<p class="alert-title">{n.data.alert[0].toUpperCase() + n.data.alert.slice(1)}</p>{/if}
      {@render blocks(n.children)}
    </blockquote>
  {:else if n.type === 'list'}
    {@const loose = n.spread || n.children.some((li) => li.spread)}
    <svelte:element
      this={n.ordered ? 'ol' : 'ul'}
      start={n.start === 1 ? null : n.start}
      class:tasks={n.children.some((li) => li.checked != null)}
    >
      {#each n.children as li, j (j)}
        {#if li.checked != null}
          <li class="task">
            <input type="checkbox" checked={li.checked} disabled aria-label={li.checked ? 'done' : 'to do'} />
            <div>{@render blocks(li.children, !loose)}</div>
          </li>
        {:else}
          <li>{@render blocks(li.children, !loose)}</li>
        {/if}
      {/each}
    </svelte:element>
  {:else if n.type === 'code'}
    {#if n.lang?.toLowerCase() === 'mermaid'}<Diagram source={n.value} />{:else}<CodeBlock code={n.value} lang={n.lang} />{/if}
  {:else if n.type === 'html'}
    {#if BR.test(n.value)}<br />{:else}<div class="raw">{n.value}</div>{/if}
  {:else if n.type === 'table'}
    <div class="table">
      <table>
        <thead>
          <tr>
            {#each n.children[0]?.children ?? [] as c, j (j)}<th style:text-align={n.align?.[j]}>{@render inlines(c.children)}</th>{/each}
          </tr>
        </thead>
        {#if n.children.length > 1}
          <tbody>
            {#each n.children.slice(1) as row, r (r)}
              <tr>
                <!-- As GitHub: every row has the header's cells (short rows padded, extra cells dropped). -->
                {#each n.children[0].children as _, j (j)}<td style:text-align={n.align?.[j]}>{@render inlines(row.children[j]?.children ?? [])}</td>{/each}
              </tr>
            {/each}
          </tbody>
        {/if}
      </table>
    </div>
  {:else if n.type === 'yaml'}
    {@const pairs = frontPairs(n.value)}
    {#if pairs}
      <dl class="front">
        {#each pairs as [k, v], j (j)}<dt>{k}</dt><dd>{v}</dd>{/each}
      </dl>
    {:else}
      <CodeBlock code={n.value} lang="yaml" />
    {/if}
  {:else if n.type === 'definition' || n.type === 'footnoteDefinition'}
    <!-- Definitions resolve links; footnotes render at the end. -->
  {:else if n.children}
    {@render blocks(n.children, tight)}
  {:else if n.value}
    <p>{n.value}</p>
  {/if}
{/snippet}

{#snippet inlines(list, inLink = false)}{#each list as n, i (i)}{@render inline(n, inLink)}{/each}{/snippet}

{#snippet inline(n, inLink)}
  {#if n.type === 'text'}{n.value}{:else if n.type === 'strong'}<strong>{@render inlines(n.children, inLink)}</strong>{:else if n.type === 'emphasis'}<em>{@render inlines(n.children, inLink)}</em>{:else if n.type === 'delete'}<del>{@render inlines(n.children, inLink)}</del>{:else if n.type === 'inlineCode'}<code>{n.value}</code>{:else if n.type === 'break'}<br />{:else if n.type === 'html'}{#if BR.test(n.value)}<br />{:else}<code class="raw">{n.value}</code>{/if}{:else if n.type === 'link'}{@render link(n.url, n.title, n.children)}{:else if n.type === 'linkReference'}{@const d = doc.defs.get(n.identifier)}{#if d}{@render link(d.url, d.title, n.children)}{:else}{@render inlines(n.children)}{/if}{:else if n.type === 'image' || n.type === 'imageReference'}<MdImage url={imageUrl(n)} alt={n.alt ?? ''} {feature} {inLink} />{:else if n.type === 'footnoteReference'}{#if n.data?.num}<sup class="fnref"><a href="#{prefix}fn:{n.data.num}" id="{prefix}{n.data.refId}" onclick={(e) => jump(e, `fn:${n.data.num}`)}>{n.data.num}</a></sup>{:else}[^{n.label ?? n.identifier}]{/if}{:else if n.children}{@render inlines(n.children, inLink)}{:else if n.value}{n.value}{/if}
{/snippet}

{#snippet link(url, title, children)}
  {@const ref = onref ? refKind(url) : null}
  {@const k = linkKind(url, !!ondoc)}
  <!-- hrefs come from the classified target, never the raw string. -->
  {#if ref && !refok(ref)}<span class="gone" title="No longer available">{@render inlines(children)}</span>{:else if ref}<button class="ref" {title} data-ref={ref.kind} onclick={() => onref(ref)}>{#if reflabel(ref)}{reflabel(ref)}{:else}{@render inlines(children, true)}{/if}<span class="arrow" aria-hidden="true">↗</span></button>{:else if k.kind === 'external'}<a class="ext" href={k.url} {title} onclick={(e) => follow(e, k)}>{@render inlines(children, true)}<span class="arrow" aria-hidden="true">↗</span></a>{:else if k.kind === 'anchor' || k.kind === 'doc'}<a href={k.kind === 'anchor' ? `#${k.anchor}` : k.name} {title} onclick={(e) => follow(e, k)}>{@render inlines(children, true)}</a>{:else if k.kind === 'repo'}<span class="repo" title={k.path}>{@render inlines(children)}</span>{:else}<span {title}>{@render inlines(children)}</span>{/if}
{/snippet}


<div class="md" bind:this={root}>
  {@render blocks(doc.root.children)}{#if doc.footnotes.length}
    <section class="footnotes" aria-label="Footnotes">
      <ol>
        {#each doc.footnotes as f (f.num)}
          <li id="{prefix}fn:{f.num}">
            <!-- One paragraph stays inline with ↩; several keep their <p>s, else they run together. -->
            {@render blocks(f.node.children, f.node.children.length === 1)}
            <a class="back" href="#{prefix}fnref:{f.num}" aria-label="Back to the reference" onclick={(e) => jump(e, `fnref:${f.num}`)}>↩</a>
          </li>
        {/each}
      </ol>
    </section>
  {/if}
</div>

<style>
  .md {
    display: flex;
    flex-direction: column;
    gap: var(--space-sm);
    min-width: 0;
    font: var(--text-body);
    color: var(--color-text-secondary);
    user-select: text;
    -webkit-user-select: text;
    overflow-wrap: anywhere;
  }
  h1,
  h2,
  h3,
  h4,
  h5,
  h6 {
    margin: var(--space-xs) 0 0;
    color: var(--color-text-primary);
  }
  h1,
  h2 {
    margin-top: var(--space-md);
    padding-bottom: var(--space-xxs);
    border-bottom: var(--border-width-default) solid var(--color-border-subtle);
  }
  h1:first-child,
  h2:first-child {
    margin-top: 0;
  }
  h1 {
    font: var(--text-heading);
  }
  h2 {
    font: var(--text-title);
  }
  h3,
  h4,
  h5,
  h6 {
    font: var(--text-body-strong);
  }
  p {
    margin: 0;
  }
  a {
    color: var(--color-accent-default);
    text-decoration: none;
  }
  a:hover {
    text-decoration: underline;
  }
  .arrow {
    margin-left: 0.15em;
    font-size: 0.8em;
  }
  .ref {
    display: inline;
    padding: 0;
    border: 0;
    background: none;
    color: var(--color-accent-default);
    font: inherit;
    text-align: inherit;
  }
  .ref:hover {
    text-decoration: underline;
  }
  .gone {
    color: var(--color-text-muted);
    cursor: help;
  }
  .repo {
    color: var(--color-text-muted);
    text-decoration: underline dotted;
    cursor: help;
  }
  strong,
  em {
    color: var(--color-text-primary);
  }
  del {
    color: var(--color-text-muted);
  }
  code {
    padding: 0 var(--space-xxs);
    font: var(--text-mono-sm);
    color: var(--color-text-primary);
    background: var(--color-surface-raised);
    border-radius: var(--radius-sm);
    overflow-wrap: anywhere;
  }
  .raw {
    font: var(--text-mono-sm);
    color: var(--color-text-muted);
    white-space: pre-wrap;
  }
  code.raw {
    background: none;
    padding: 0;
  }
  blockquote {
    display: flex;
    flex-direction: column;
    gap: var(--space-sm);
    margin: 0;
    padding-left: var(--space-md);
    color: var(--color-text-muted);
    border-left: var(--border-width-focus) solid var(--color-border-strong);
  }
  .alert-title {
    font: var(--text-body-strong);
    color: var(--alert);
  }
  .alert {
    border-left-color: var(--alert);
  }
  .alert.note {
    --alert: var(--color-accent-default);
  }
  .alert.tip {
    --alert: var(--color-status-done);
  }
  .alert.important {
    --alert: var(--color-status-at-gate);
  }
  .alert.warning {
    --alert: var(--color-status-waiting-for-you);
  }
  .alert.caution {
    --alert: var(--color-status-error);
  }
  ul,
  ol {
    display: flex;
    flex-direction: column;
    gap: var(--space-xxs);
    margin: 0;
    padding-left: var(--space-xl);
  }
  ul {
    list-style: disc;
  }
  :global(:is(ul, ol)) ul {
    list-style: circle;
  }
  :global(:is(ul, ol) :is(ul, ol)) ul {
    list-style: square;
  }
  li > :global(:is(ul, ol)) {
    margin-top: var(--space-xxs);
  }
  /* Task items are flex (no marker); a plain item in the same list keeps its bullet. */
  ul.tasks {
    padding-left: var(--space-sm);
    list-style-position: inside;
  }
  li.task {
    display: flex;
    align-items: baseline;
    gap: var(--space-xs);
  }
  li.task > div {
    display: flex;
    flex-direction: column;
    gap: var(--space-xxs);
    min-width: 0;
  }
  li.task input {
    margin: 0;
    opacity: 1;
    accent-color: var(--color-accent-default);
  }
  hr {
    width: 100%;
    margin: 0;
    border: 0;
    border-top: var(--border-width-default) solid var(--color-border-subtle);
  }
  .table {
    max-width: 100%;
    overflow-x: auto;
  }
  table {
    border-collapse: collapse;
    overflow-wrap: normal;
  }
  th,
  td {
    padding: var(--space-xs) var(--space-sm);
    text-align: left;
    vertical-align: top;
    border: var(--border-width-default) solid var(--color-border-subtle);
  }
  th {
    font: var(--text-body-strong);
    color: var(--color-text-primary);
    background: var(--color-surface-raised);
  }
  tbody tr:nth-child(even) {
    background: var(--color-surface-chrome);
  }
  td code,
  th code {
    white-space: nowrap;
  }
  .front {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: var(--space-xxs) var(--space-md);
    margin: 0;
    font: var(--text-caption);
  }
  .front dt {
    color: var(--color-text-muted);
  }
  .front dd {
    margin: 0;
  }
  sup.fnref {
    font-size: 0.75em;
    line-height: 0;
  }
  .footnotes {
    padding-top: var(--space-sm);
    font: var(--text-caption);
    border-top: var(--border-width-default) solid var(--color-border-subtle);
  }
  .back {
    margin-left: var(--space-xxs);
  }
</style>
