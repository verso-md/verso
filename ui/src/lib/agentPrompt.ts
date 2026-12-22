/**
 * Builds the text the help popover copies for a user to hand to their AI
 * agent. It points the agent at the HTTP API, not the CLI, and at the agent
 * quickstart (served by the hosted server at `/agents/v1.md`).
 */

/** Public copy of the agent quickstart, for servers that don't serve their own. */
export const PUBLIC_AGENT_GUIDE_URL = 'https://vso.pub/agents/v1.md';

export interface AgentPromptContext {
  /** `window.location.origin`, e.g. `https://vso.pub` or `http://localhost:3773`. */
  origin: string;
  /** API path prefix: `/d/{doc_id}` on a hosted server, `''` on `verso serve`. */
  apiBase: string;
  /** Local ID of the document when `verso serve` has it open at `/d/<id>`, else null. */
  docId: string | null;
  /**
   * True when `verso serve` opened a folder. Its default document is at
   * `/api/...`, but `GET /` may return the document list instead.
   */
  workspace?: boolean;
  /** True when the local daemon serves the page: it refuses requests without its token. */
  daemon?: boolean;
  title: string;
  /** The hosted server rejects every write to a read-only document with 403. */
  readOnly: boolean;
}

/**
 * A hosted server serves the quickstart itself, so its guide
 * matches its own version. `verso serve` doesn't, so it gets the public copy.
 */
export function agentGuideUrl(ctx: Pick<AgentPromptContext, 'origin' | 'apiBase'>): string {
  return ctx.apiBase ? `${ctx.origin}/agents/v1.md` : PUBLIC_AGENT_GUIDE_URL;
}

/** Quote the title, switching to single quotes if it already contains a double quote. */
function quoteTitle(title: string): string {
  return title.includes('"') && !title.includes("'") ? `'${title}'` : `"${title}"`;
}

export function buildAgentPrompt(ctx: AgentPromptContext): string {
  const guide = agentGuideUrl(ctx);
  const intro =
    `${quoteTitle(ctx.title)} is a verso document: Markdown with revision history, inline comments, ` +
    `and suggested edits, served over HTTP.`;
  const hostname = new URL(ctx.origin).hostname;
  const local =
    hostname === 'localhost' ||
    hostname.endsWith('.localhost') ||
    /^127\.\d+\.\d+\.\d+$/.test(hostname) ||
    hostname === '0.0.0.0' ||
    hostname === '[::1]';
  const localNote = local
    ? ['This server runs on my computer, so you can reach it only if you run on the same machine.']
    : [];

  const docPrefix = ctx.docId === null ? ctx.apiBase : `/d/${encodeURIComponent(ctx.docId)}`;
  const docUrl = `${ctx.origin}${docPrefix || '/'}`;
  // In folder mode `GET /` may serve the web app, so read through the API.
  const readLine =
    ctx.workspace && !docPrefix
      ? `Read it: GET ${ctx.origin}/api/doc returns JSON with the Markdown in "content" and the current revision ID in "head".`
      : `Read it as Markdown: GET ${docUrl} with the header "Accept: text/markdown".`;
  const lines = [intro, '', `Document: ${docUrl}`, readLine];
  if (ctx.daemon) {
    lines.push('Send the header "Authorization: Bearer $(verso daemon token)" on every request to this server.');
  }
  if (ctx.readOnly) {
    lines.push(
      'This document is read-only. You can read it, its comments, and its revisions, but the server rejects every write with 403.',
      ...localNote,
      `Reading endpoints: ${guide}`,
    );
    return lines.join('\n');
  }
  lines.push(`How to comment, suggest edits, and edit: ${guide}`);
  if (!docPrefix) {
    lines.push(
      `That guide writes paths as {base}/d/{doc_id}/api/... On this server, leave out /d/{doc_id}: for example, ${ctx.origin}/api/comments.`,
    );
  }
  lines.push(
    ...localNote,
    '',
    'Read the guide before you change anything. Use the HTTP endpoints, and skip its "Push a new revision" section, which needs the verso CLI.',
    'On every write, send your own name (for example, claude) in the X-Contributor-Agent header, and my name and email in X-Contributor-Name and X-Contributor-Email, so the change is recorded as made by you for me. ' +
      'If you don\'t know my name and email, ask me. If you act for nobody, send your own name and email there, and still send X-Contributor-Agent.',
  );
  return lines.join('\n');
}
