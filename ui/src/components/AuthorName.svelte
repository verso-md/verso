<script lang="ts">
  import type { AuthorLabel } from '../lib/contributor';
  import AgentIcon from './AgentIcon.svelte';

  let { author }: { author: AuthorLabel } = $props();
</script>

{#if author.agent}<AgentIcon />{/if}{author.label}
