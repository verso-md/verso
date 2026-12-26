import type { Contributor } from './types';

/** How an author is shown. Render it with `AuthorName.svelte`. */
export interface AuthorLabel {
  label: string;
  title: string | undefined;
  /** An agent acted for the person, so mark the label with an icon. */
  agent?: boolean;
}

export const UNKNOWN_AUTHOR = 'unknown author';

/**
 * The contributor's display name, or null when none is known. A name that is
 * empty or equal to the ID is treated as unknown: older servers returned the
 * ID as the name for revision-only authors.
 */
export function knownName(id: string, contributors: Contributor[]): string | null {
  const name = contributors.find(c => c.id === id)?.name;
  return name && name !== id ? name : null;
}

/**
 * Whether a live comment or suggestion has an author missing from
 * `contributors`. The item carries the person's name but not the agent's, so
 * the list has to be fetched again. Reserved identities are never listed.
 */
export function isUnlisted(id: string, contributors: Contributor[]): boolean {
  return !isReserved(id) && !contributors.some(c => c.id === id);
}

function isReserved(id: string): boolean {
  return id === 'anonymous' || id === 'verso-merge' || id.startsWith('session:');
}

/**
 * Whether `email` is the author's of a suggestion, so that they can undo its rejection. The
 * registry decides, as on the server. The inline email fills in if it has none, as for an
 * author who was registered since it was fetched. A person and their agents
 * have the same email.
 */
export function isAuthor(
  item: { contributor: string; contributor_email?: string | null },
  contributors: Contributor[],
  email: string | null | undefined,
): boolean {
  if (!email || isReserved(item.contributor)) return false;
  const registered = contributors.find(c => c.id === item.contributor)?.email;
  return (registered || item.contributor_email)?.toLowerCase() === email.toLowerCase();
}

/** The label for `id`, given the best name known for the person. */
function authorLabel(id: string, contributors: Contributor[], name: string | null): AuthorLabel {
  const record = contributors.find(c => c.id === id);
  if (record?.agent) {
    const person = name || record.email || unknownAuthor(id);
    const label = `${record.agent} for ${person}`;
    // Long enough to be cut off in the side panels, so hovering shows it all.
    return { label, title: label, agent: true };
  }
  if (name) return { label: name, title: undefined };
  if (id === 'anonymous') return { label: 'Anonymous', title: undefined };
  if (isReserved(id)) return { label: id, title: undefined };
  return { label: unknownAuthor(id), title: id };
}

function unknownAuthor(id: string): string {
  return `${UNKNOWN_AUTHOR} (${id.slice(0, 8)})`;
}

/**
 * Label and hover title for a contributor ID. `inlineName` is a name carried
 * on the object itself (e.g. a suggestion's `contributor_name`) and wins over
 * the registry when usable. It is only the person's name: an agent, which only
 * the registry knows, is always shown as `claude for Alice`. Unknown
 * contributors read "unknown author" plus a short ID so two of them stay
 * distinguishable, with the full ID in the title; reserved identities
 * (`anonymous`, `verso-merge`, `session:*`) keep their readable ID.
 *
 * For a comment's author use `commentAuthorLabel`, where the registry name
 * wins over the inline name (the server's `/api/contributors` precedence).
 */
export function contributorLabel(
  id: string,
  contributors: Contributor[],
  inlineName?: string | null,
): AuthorLabel {
  const inline = inlineName && inlineName !== id ? inlineName : null;
  return authorLabel(id, contributors, inline ?? knownName(id, contributors));
}

/**
 * An author in a highlight's tooltip. An agent reads the same as in
 * `contributorLabel`; anyone else without a name is just a short ID.
 */
export function highlightAuthor(id: string, contributors: Contributor[], inlineName?: string | null): string {
  const author = contributorLabel(id, contributors, inlineName);
  if (author.agent) return author.label;
  return inlineName || contributors.find(c => c.id === id)?.name || id.slice(0, 8);
}

/**
 * Label for a comment's author. The registry name wins, matching the
 * server's `/api/contributors` precedence; the comment's inline
 * `contributor_name` fills in when the registry has no usable name, so a
 * just-posted reply is named before the contributors list is refetched
 *.
 */
export function commentAuthorLabel(
  comment: { contributor: string; contributor_name?: string | null },
  contributors: Contributor[],
): AuthorLabel {
  const { contributor: id, contributor_name: inlineName } = comment;
  return contributorLabel(id, contributors, knownName(id, contributors) ?? inlineName);
}
