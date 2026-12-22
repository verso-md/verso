<script lang="ts">
  /**
   * The dialog box shared by the comment and suggestion popovers:
   * header (title, extra actions, close button), Escape, outside-press
   * dismissal without a backdrop, and focus in on open and back on close.
   * Positioned by DocumentView's `.popover-anchor` wrapper.
   *
   * Body content is rendered as direct children of `.popover`, which
   * keepPopoverInViewport relies on when it measures and caps the popover.
   */
  import type { Snippet } from 'svelte';
  import { popoverBehavior } from '../lib/popover';

  let {
    label,
    onClose,
    onEscape,
    returnFocus,
    tabAnchor,
    title,
    actions,
    children,
  }: {
    /** Accessible name for the dialog. */
    label: string;
    onClose: () => void;
    /** Escape handler; defaults to onClose. */
    onEscape?: () => void;
    returnFocus?: () => HTMLElement | null;
    /** Where the dialog sits in tab order (see popoverBehavior); defaults to returnFocus. */
    tabAnchor?: () => HTMLElement | null;
    /** Header title (left side). */
    title: Snippet;
    /** Extra header buttons, before Close. Use class="popover-icon-btn". */
    actions?: Snippet;
    children: Snippet;
  } = $props();
</script>

<div
  class="popover"
  role="dialog"
  aria-label={label}
  tabindex="-1"
  use:popoverBehavior={{ onDismiss: onClose, onEscape: onEscape ?? onClose, returnFocus, tabAnchor }}
>
  <div class="popover-header">
    <div class="popover-title">{@render title()}</div>
    {@render actions?.()}
    <button class="popover-icon-btn" onclick={onClose} aria-label="Close" title="Close (Esc)">
      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><line x1="4" y1="4" x2="12" y2="12"/><line x1="12" y1="4" x2="4" y2="12"/></svg>
    </button>
  </div>
  {@render children()}
</div>

<style>
  /* Focused programmatically (tabindex="-1") on open; the popover itself is the visible cue. */
  .popover:focus {
    outline: none;
  }

  .popover {
    position: relative;
    /* --popover-width is set by DocumentView (narrower when docked panels leave
       less room); the viewport cap covers phones. */
    width: min(var(--popover-width, 320px), calc(100vw - 32px));
    background: var(--bg-raised);
    border: var(--border-strong);
    border-radius: 6px;
    box-shadow: 0 4px 24px rgba(0, 0, 0, 0.12);
    margin-top: 6px;
    /* Clip children to the rounded corners. DocumentView overrides overflow-y
       when it caps the height and the popover scrolls. */
    overflow: hidden;
  }

  /* When DocumentView caps the popover's height (short viewport, keyboard open),
     lay the sections out in a column so one of them (e.g. the comment thread)
     can flex to fill what's left; the header always stays visible. */
  :global(.popover-anchor[data-capped]) .popover {
    display: flex;
    flex-direction: column;
  }

  .popover-header {
    display: flex;
    flex-shrink: 0;
    align-items: center;
    gap: 2px;
    padding: 4px 6px 4px 14px;
    border-bottom: var(--border);
  }

  .popover-title {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: 1;
    min-width: 0;
    font-family: var(--font-mono);
    font-size: var(--font-size-xs);
    color: var(--ink-faint);
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }

  .popover :global(.popover-icon-btn) {
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    width: 26px;
    height: 26px;
    padding: 0;
    border: none;
    border-radius: 4px;
    background: none;
    color: var(--ink-faint);
    cursor: pointer;
  }

  .popover :global(.popover-icon-btn svg) {
    width: 14px;
    height: 14px;
  }

  @media (hover: hover) {
    .popover :global(.popover-icon-btn:hover) {
      background: var(--bg-sunken);
      color: var(--ink);
    }
  }

  .popover :global(.popover-icon-btn:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  /* Shared label style for field captions inside a popover ("Current", "Replace with"). */
  .popover :global(.popover-label) {
    font-size: var(--font-size-xs);
    font-family: var(--font-mono);
    color: var(--ink-faint);
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }

  @media (pointer: coarse) {
    .popover :global(.popover-icon-btn) {
      width: 44px;
      height: 44px;
    }
  }
</style>
