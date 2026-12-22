# Security Policy

Thanks for helping keep verso and its users safe.

## Reporting a Vulnerability

Please report security issues **privately** rather than opening a public issue.

- **Preferred:** Use [GitHub's private vulnerability reporting](https://github.com/verso-md/verso/security/advisories/new) to file a security advisory. This keeps the report confidential until a fix is ready.
- **Last resort:** If private reporting is unavailable, open a minimal public issue that asks for a private contact channel — do **not** include the vulnerability details — and we'll follow up off-thread.

When reporting, please include:

- A description of the issue and its impact
- Steps to reproduce, or a proof-of-concept
- The affected component (CLI, core library, UI or `vso.pub`), and the commit SHA, or for `vso.pub` the date and time you saw it
- Any suggested remediation, if you have one in mind

## Supported Versions

verso is **pre-1.0** and under active development. There are no releases yet, so only the tip of `main` is supported. Once there are, fixes will ship in the newest release. `vso.pub` is updated separately.

## Response Expectations

This is a small project with no formal SLA. We'll:

- Try to acknowledge reports within a week. If you hear nothing after two, please comment on the advisory.
- Work with you to understand, reproduce, and remediate the issue.
- Agree on a disclosure date with you, normally once a fix is available.
- Credit you in the release notes or advisory, unless you'd prefer to remain anonymous.

There is no bug bounty. We appreciate your patience while we work toward 1.0.

## Scope

In scope:

- The `verso` CLI (`crates/verso-cli`)
- The `verso-core` library (`crates/verso-core`) — canonicalization, merge, storage, reanchoring
- The Svelte SPA embedded in the CLI (`ui/`)
- Anything that lets a malicious document, bundle, server or website read or change a user's files, or run code on their machine

The local servers (`verso serve`, and the daemon behind `verso open`) listen on `127.0.0.1` only. Getting past their host, origin, token or session checks is in scope. Two things are known and by design:

- Without `--auth`, `verso serve` trusts every program on the machine.
- Browsers share cookies between ports, so another server the user visits on `127.0.0.1` can receive the daemon's session cookie.

The hosted server at `vso.pub` is in scope too, though its code isn't in this repository.

`vso.pub` has no accounts. A document's URL is its only access control: anyone with the link can read and write the document. Treat the hosted instance as a demo. Don't upload sensitive documents, and don't rely on it for availability or confidentiality.

Size and rate limits apply. They are best-effort, not a guarantee.

Worth reporting against the server:

- Ways to discover or predict document links
- Getting around the size or rate limits
- Reading or writing one document through another document's URL, or any other cross-document access

When you test against `vso.pub`:

- Use only documents you created. Don't open, change or keep anyone else's.
- Keep the request volume low. Don't scan or guess links in bulk.
- Don't try to fill the storage or slow the service down. If you think a limit can be bypassed, show it at the smallest scale, or just describe it.
- If you come across someone else's data, stop and report it.

If you follow these rules in good faith, I consider your testing of `vso.pub` authorized, and I won't take legal action against you or ask anyone else to. If you break a rule by accident, stop and tell me, and I'll treat it the same way. I can't make this promise for third parties, such as the hosting and network providers `vso.pub` runs on. Their own rules still apply. If you're not sure whether something is allowed, ask first through a private report.

Out of scope: plain volumetric denial of service, such as flooding the server with traffic from many addresses.

If you're unsure whether something is in scope, report it anyway and we'll sort it out.
