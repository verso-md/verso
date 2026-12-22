# Verso Demo

Verso is a portable, Markdown-native document format with deterministic
revision history, comments, and suggestions.

## Why Verso

- Local-first authoring: every document is a plain Markdown file plus a
  content-addressed `.verso` store next to it.
- Deterministic merges: revisions and merges are reproducible from their
  inputs, so two people running the same merge get the same result.
- Long-term portability: no proprietary format, no server required to read
  or edit a document.

## Try it

Open this document in the Verso viewer to see its revision history, and
try leaving a comment or a suggestion of your own.

## Under the hood

Each revision is content-addressed: its ID is a hash of the canonicalized
Markdown plus its parents, so history is tamper-evident without a server.
