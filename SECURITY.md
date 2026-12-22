# Security Policy

Thanks for helping keep verso and its users safe.

## Reporting a Vulnerability

Please report security issues **privately** rather than opening a public issue.

- **Preferred:** Use [GitHub's private vulnerability reporting](https://github.com/verso-md/verso/security/advisories/new) to file a security advisory. This keeps the report confidential until a fix is ready.
- **Last resort:** If private reporting is unavailable, open a minimal public issue that asks for a private contact channel — do **not** include the vulnerability details — and we'll follow up off-thread.

When reporting, please include:

- A description of the issue and its impact
- Steps to reproduce, or a proof-of-concept
- The affected component (CLI, core library, server, UI) and version or commit SHA
- Any suggested remediation, if you have one in mind

## Supported Versions

verso is **pre-1.0** and under active development. Only the tip of `main` is supported — there are no backported patches to earlier tags or branches. If you're running verso, please track `main`.

## Response Expectations

This is a small project with no formal SLA. We'll:

- Acknowledge reports on a best-effort basis, typically within a few days.
- Work with you to understand, reproduce, and remediate the issue.
- Aim for coordinated disclosure once a fix is available.
- Credit you in the release notes or advisory, unless you'd prefer to remain anonymous.

We appreciate your patience while we work toward 1.0.

## Scope

In scope:

- The `verso` CLI (`crates/verso-cli`)
- The `verso-core` library (`crates/verso-core`) — canonicalization, merge, storage, reanchoring
- The Svelte SPA embedded in the CLI (`ui/`)
- Any client-facing surface area that could affect a researcher's local document or machine

The hosted server at `vso.pub` is in scope too, though its code isn't in this repository.

`vso.pub` has no accounts. A document's URL is its only access control: anyone with the link can read and write the document. Treat the hosted instance as a demo. Don't upload sensitive documents, and don't rely on it for availability or confidentiality.

It limits document size, write rates and total storage, and rejects writes over those limits.

Worth reporting against the server:

- Guessing or enumerating document links
- Getting around the per-document caps, the rate limits or the storage ceiling
- Reading or writing one document through another document's URL, or any other cross-document access

Out of scope: plain volumetric denial of service, such as flooding the server with traffic from many addresses.

If you're unsure whether something is in scope, report it anyway and we'll sort it out.
