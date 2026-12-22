import { describe, expect, it } from 'vitest';
import { agentGuideUrl, buildAgentPrompt, PUBLIC_AGENT_GUIDE_URL } from './agentPrompt';

describe('agentGuideUrl', () => {
  it('uses the hosting server’s own guide', () => {
    expect(agentGuideUrl({ origin: 'https://vso.pub', apiBase: '/d/abc' })).toBe('https://vso.pub/agents/v1.md');
  });

  it('falls back to the public guide on verso serve', () => {
    expect(agentGuideUrl({ origin: 'http://localhost:3773', apiBase: '' })).toBe(PUBLIC_AGENT_GUIDE_URL);
  });
});

describe('buildAgentPrompt', () => {
  it('points a hosted document at its URL and the server’s guide', () => {
    const prompt = buildAgentPrompt({ origin: 'https://vso.pub', apiBase: '/d/abc', docId: null, title: 'Plan', readOnly: false });
    expect(prompt).toContain('"Plan" is a verso document');
    expect(prompt).toContain('GET https://vso.pub/d/abc with the header "Accept: text/markdown"');
    expect(prompt).toContain('https://vso.pub/agents/v1.md');
    expect(prompt).toContain('X-Contributor-Name');
    expect(prompt).toContain('X-Contributor-Email');
    expect(prompt).toContain('your own name (for example, claude) in the X-Contributor-Agent header');
    expect(prompt).toContain('skip its "Push a new revision" section');
    expect(prompt).not.toContain('leave out /d/{doc_id}');
    expect(prompt).not.toContain('runs on my computer');
  });

  it('tells the agent a read-only document rejects writes', () => {
    const prompt = buildAgentPrompt({ origin: 'https://vso.pub', apiBase: '/d/spec', docId: null, title: 'Spec', readOnly: true });
    expect(prompt).toContain('read-only');
    expect(prompt).not.toContain('X-Contributor-');
    expect(prompt).not.toContain('How to comment');
  });

  it('maps guide paths onto a single-document verso serve', () => {
    const prompt = buildAgentPrompt({ origin: 'http://localhost:3773', apiBase: '', docId: null, title: 'Notes', readOnly: false });
    expect(prompt).toContain('Document: http://localhost:3773/');
    expect(prompt).toContain(PUBLIC_AGENT_GUIDE_URL);
    expect(prompt).toContain('http://localhost:3773/api/comments');
    expect(prompt).toContain('runs on my computer');
  });

  it('gives a document opened by local ID its own URL and the full guide', () => {
    const prompt = buildAgentPrompt({ origin: 'http://localhost:3773', apiBase: '', docId: 'Ab3xYz09QrSt', workspace: true, title: 'A', readOnly: false });
    expect(prompt).toContain('GET http://localhost:3773/d/Ab3xYz09QrSt with the header "Accept: text/markdown"');
    expect(prompt).toContain(PUBLIC_AGENT_GUIDE_URL);
    expect(prompt).toContain('X-Contributor-Name');
    // Its routes are laid out as the guide writes them.
    expect(prompt).not.toContain('leave out /d/{doc_id}');
  });

  it('tells the agent to send the token only on the daemon', () => {
    const ctx = { origin: 'http://127.0.0.1:3773', apiBase: '', docId: 'Ab3xYz09QrSt', title: 'A', readOnly: false };
    const header = 'Authorization: Bearer $(verso daemon token)';
    expect(buildAgentPrompt({ ...ctx, daemon: true })).toContain(header);
    expect(buildAgentPrompt(ctx)).not.toContain(header);
  });

  it('warns that a hosted server on localhost is reachable only from this machine', () => {
    const prompt = buildAgentPrompt({ origin: 'http://127.0.0.1:8080', apiBase: '/d/abc', docId: null, title: 'Plan', readOnly: false });
    expect(prompt).toContain('http://127.0.0.1:8080/agents/v1.md');
    expect(prompt).toContain('runs on my computer');
    expect(prompt).not.toContain('leave out /d/{doc_id}');
  });

  it('keeps the localhost note on a read-only local document', () => {
    const prompt = buildAgentPrompt({ origin: 'http://localhost:8080', apiBase: '/d/spec', docId: null, title: 'Spec', readOnly: true });
    expect(prompt).toContain('rejects every write with 403');
    expect(prompt).toContain('runs on my computer');
  });

  it('reads the default document of a folder through /api/doc', () => {
    const prompt = buildAgentPrompt({ origin: 'http://localhost:3773', apiBase: '', docId: null, workspace: true, title: 'Index', readOnly: false });
    expect(prompt).toContain('GET http://localhost:3773/api/doc returns JSON');
    expect(prompt).not.toContain('Accept: text/markdown');
    expect(prompt).toContain('http://localhost:3773/api/comments');
    expect(prompt).toContain('X-Contributor-Name');
  });

  it.each(['http://0.0.0.0:3773', 'http://[::1]:3773', 'http://127.0.0.2:3773'])('treats %s as local', (origin) => {
    const prompt = buildAgentPrompt({ origin, apiBase: '', docId: null, title: 'N', readOnly: false });
    expect(prompt).toContain('runs on my computer');
  });

  it('does not treat a public hostname starting with 127. as local', () => {
    const prompt = buildAgentPrompt({ origin: 'https://127.example.com', apiBase: '/d/abc', docId: null, title: 'N', readOnly: false });
    expect(prompt).not.toContain('runs on my computer');
  });

  it('switches to single quotes for a title that contains a double quote', () => {
    const prompt = buildAgentPrompt({ origin: 'https://vso.pub', apiBase: '/d/abc', docId: null, title: 'The "v2" plan', readOnly: false });
    expect(prompt).toContain(`'The "v2" plan' is a verso document`);
  });
});
