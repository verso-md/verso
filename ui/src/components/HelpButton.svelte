<script lang="ts">
  import { tick } from 'svelte';
  import { doc, currentDocId, workspaceDocs } from '../lib/stores';
  import { BASE, isServedByDaemon } from '../lib/api';
  import { agentGuideUrl, buildAgentPrompt } from '../lib/agentPrompt';
  import { IS_VSO_PUB, landingUrl } from '../lib/vsoPub';

  let {
    open = $bindable(false),
    onopen,
  }: {
    /** Bindable so TopBar can close this when another top-bar popover opens. */
    open?: boolean;
    /** Called on open, so TopBar can close its own popovers. */
    onopen?: () => void;
  } = $props();
  let copied = $state(false);
  let copyFailed = $state(false);
  let copiedTimeout: ReturnType<typeof setTimeout> | null = null;
  let trigger: HTMLButtonElement | null = $state(null);
  let copyButton: HTMLButtonElement | null = $state(null);
  let fallbackText: HTMLTextAreaElement | null = $state(null);

  // Keyboard shortcuts, listed in the popover. The save key reads as the
  // platform writes it.
  const isMac = /Mac|iPhone|iPad/.test(navigator.userAgent);
  const saveKey = isMac ? '⌘S' : 'Ctrl+S';

  const origin = window.location.origin;
  const guideUrl = agentGuideUrl({ origin, apiBase: BASE });

  let daemon = $state(false);
  // Asked ahead of the click: Safari only lets a click copy text it already has.
  $effect(() => {
    isServedByDaemon().then(is => { daemon = is; });
  });

  const prompt = $derived(
    buildAgentPrompt({
      origin,
      apiBase: BASE,
      docId: $currentDocId,
      daemon,
      workspace: $workspaceDocs.length > 0,
      title: $doc?.title ?? 'verso',
      readOnly: $doc?.read_only ?? false,
    }),
  );

  $effect(() => {
    return () => {
      if (copiedTimeout !== null) clearTimeout(copiedTimeout);
    };
  });

  async function toggle() {
    if (open) {
      close();
      return;
    }
    copied = false;
    open = true;
    onopen?.();
    copyFailed = false;
    await tick();
    copyButton?.focus();
  }

  function close(returnFocus = true) {
    open = false;
    if (returnFocus) trigger?.focus();
  }

  let wrapper: HTMLDivElement | null = $state(null);

  // The backdrop starts below the top bar, so catch clicks on other top-bar
  // controls here. Focus stays where the user clicked.
  function handlePointerdown(e: PointerEvent) {
    if (open && wrapper && !wrapper.contains(e.target as Node)) close(false);
  }

  async function copyPrompt() {
    try {
      await navigator.clipboard.writeText(prompt);
      copyFailed = false;
      copied = true;
      if (copiedTimeout !== null) clearTimeout(copiedTimeout);
      copiedTimeout = setTimeout(() => {
        copied = false;
        copiedTimeout = null;
      }, 1500);
    } catch {
      // Clipboard API is unavailable outside secure contexts (e.g. a LAN IP
      // over http). Show the text so it can be copied by hand.
      copied = false;
      copyFailed = true;
      await tick();
      fallbackText?.select();
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (open && e.key === 'Escape') {
      // Capture phase on window runs first, so this keeps the same Escape
      // from also cancelling an edit or comment underneath.
      e.stopPropagation();
      close();
    }
  }
</script>

<!-- On window, not the wrapper: clicking the popover's text moves focus to <body>. -->
<svelte:window onkeydowncapture={handleKeydown} onpointerdowncapture={handlePointerdown} />

<div class="help-wrapper" bind:this={wrapper}>
  <button
    bind:this={trigger}
    class="topbar-btn"
    class:active={open}
    onclick={toggle}
    title="What is verso?"
    aria-label="What is verso?"
    aria-expanded={open}
    aria-haspopup="dialog"
  >
    <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
      <circle cx="8" cy="8" r="6"/>
      <path d="M6.1 6.3a1.95 1.95 0 1 1 2.7 1.8c-.5.2-.8.6-.8 1.1v.5"/>
      <line x1="8" y1="11.2" x2="8" y2="11.3" stroke-linecap="round" stroke-width="1.8"/>
    </svg>
  </button>
  {#if open}
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <div class="help-backdrop" onclick={() => close()}></div>
    <div class="help-popover" role="dialog" aria-label="About verso">
      <p class="help-lede">
        A <strong>verso</strong> document is a Markdown file that carries its own revision
        history, comments, and suggested edits.
      </p>
      <p class="help-body">
        Select text to comment or suggest a change. Open <em>history</em> to see every revision.
      </p>
      <div class="help-section">
        <p class="help-heading" id="help-keys-heading">Keyboard</p>
        <dl class="help-keys" aria-labelledby="help-keys-heading">
          <div><dt><kbd>Tab</kbd></dt><dd>Move to the next comment, suggestion, or control</dd></div>
          <div><dt><kbd>Enter</kbd></dt><dd>Open the comment or suggestion in focus</dd></div>
          <div><dt><kbd>Esc</kbd></dt><dd>Close a popover or panel</dd></div>
          {#if !$doc?.read_only}
            <div><dt><kbd>{saveKey}</kbd></dt><dd>Save while editing</dd></div>
          {/if}
          <div><dt><kbd>[</kbd> <kbd>]</kbd></dt><dd>Previous or next heading, with the outline open; previous or next change, while comparing</dd></div>
        </dl>
      </div>
      <div class="help-section help-agent">
        <p class="help-body">
          Working with an AI agent? Copy a prompt that tells it how to read this document and
          work with it through the API.
        </p>
        <div class="help-actions">
          <button bind:this={copyButton} class="copy-btn" onclick={copyPrompt}>
            {#if copied}
              <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <polyline points="3,8 6.5,11.5 13,5"/>
              </svg>
              <span>copied!</span>
            {:else}
              <svg class="btn-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                <rect x="5.5" y="5.5" width="8" height="8" rx="1"/>
                <path d="M10.5 5.5 V3.5 a1 1 0 0 0 -1 -1 H3.5 a1 1 0 0 0 -1 1 V9.5 a1 1 0 0 0 1 1 H5.5"/>
              </svg>
              <span>copy agent prompt</span>
            {/if}
          </button>
          <a class="help-link" href={guideUrl} target="_blank" rel="noopener">agent guide</a>
          {#if IS_VSO_PUB}
            <!-- New tab, so the reader keeps their place in the document. -->
            <a class="help-link" href={landingUrl('help')} target="_blank" rel="noopener">learn more about verso</a>
          {/if}
        </div>
        {#if copyFailed}
          <p class="help-error" role="alert">Couldn't copy. Select the text below and copy it.</p>
          <textarea bind:this={fallbackText} class="help-fallback" aria-label="Agent prompt" readonly rows="8">{prompt}</textarea>
        {/if}
      </div>
    </div>
  {/if}
  <!-- Outside the popover so the region exists before its text changes. -->
  <span class="visually-hidden" role="status" aria-live="polite">{copied ? 'Agent prompt copied' : ''}</span>
</div>

<style>
  .help-wrapper {
    position: relative;
  }

  /* The trigger (.topbar-btn) is styled by TopBar's .topbar .topbar-btn rules. */

  /* A bordered button: inside the popover it is the primary action, not chrome. */
  .copy-btn {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    line-height: 1;
    padding: 4px 10px;
    border: var(--border-strong);
    background: var(--bg);
    color: var(--ink-dim);
    border-radius: 3px;
    cursor: pointer;
    letter-spacing: 0.02em;
    transition: background-color 0.15s, color 0.15s, border-color 0.15s;
    display: flex;
    align-items: center;
    gap: 5px;
  }

  @media (hover: hover) {
    .copy-btn:hover {
      background: var(--bg-raised);
      color: var(--ink);
      border-color: var(--accent-dim);
    }
  }

  /* The same ring as buttons (app.css), not a link-style offset. */
  .help-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  .btn-icon {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
  }

  .help-backdrop {
    position: fixed;
    top: var(--topbar-height);
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 9;
  }

  .help-popover {
    position: absolute;
    top: 100%;
    right: 0;
    z-index: 10;
    /* body has overflow: hidden, so the popover scrolls itself on short screens. */
    max-height: calc(100vh - var(--topbar-height) - 16px);
    max-height: calc(100dvh - var(--topbar-height) - 16px);
    overflow-y: auto;
    width: 300px;
    max-width: calc(100vw - 24px);
    box-sizing: border-box;
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 6px;
    box-shadow: 0 4px 24px rgba(0, 0, 0, 0.12);
    margin-top: 6px;
    padding: 14px 16px;
  }

  .help-lede,
  .help-body {
    margin: 0 0 8px;
    font-family: var(--font-body);
    font-size: var(--font-size-small);
    line-height: 1.5;
    color: var(--ink);
  }

  .help-body {
    color: var(--ink-dim);
  }

  .help-section {
    border-top: var(--border);
    margin-top: 12px;
    padding-top: 12px;
  }

  .help-heading {
    margin: 0 0 6px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    letter-spacing: 0.02em;
  }

  .help-keys {
    margin: 0;
    display: grid;
    gap: 4px;
    font-size: var(--font-size-small);
    line-height: 1.4;
  }

  .help-keys div {
    display: grid;
    grid-template-columns: 4.5em 1fr;
    gap: 8px;
    align-items: baseline;
  }

  .help-keys dd {
    margin: 0;
    font-family: var(--font-body);
    color: var(--ink-dim);
  }

  .help-keys kbd {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink);
    padding: 0 4px;
    border: var(--border-strong);
    border-radius: 3px;
    background: var(--bg);
  }

  .help-actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 12px;
    margin-top: 4px;
  }

  .help-link {
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-dim);
    text-decoration: underline;
    text-decoration-color: var(--ink-ghost);
    text-underline-offset: 2px;
  }

  @media (hover: hover) {
    .help-link:hover {
      color: var(--accent);
    }
  }

  .help-error {
    margin: 10px 0 6px;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--status-disconnected);
  }

  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip: rect(0 0 0 0);
    white-space: nowrap;
  }

  .help-fallback {
    width: 100%;
    box-sizing: border-box;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    background: var(--bg);
    color: var(--ink);
    border: var(--border-strong);
    border-radius: 3px;
    padding: 6px 8px;
    resize: vertical;
  }

  @media (prefers-reduced-motion: reduce) {
    .copy-btn {
      transition: none;
    }
  }

  @media (pointer: coarse) {
    .copy-btn {
      min-height: 44px;
      padding: 0 10px;
    }
  }
</style>
