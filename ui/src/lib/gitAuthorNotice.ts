import { get } from 'svelte/store';
import { effectiveIdentity, pushToast } from './stores';

const KEY = 'verso:git-authors-shown';
const TOAST_MS = 12_000;

/** For when localStorage can't be used. */
const shownHere = new Set<string>();

function stored(): string[] {
  try {
    const emails: unknown = JSON.parse(localStorage.getItem(KEY) ?? '[]');
    return Array.isArray(emails) ? emails : [];
  } catch {
    return [];
  }
}

/**
 * Say so, once for each email, when edits will be recorded with an identity from git
 * config. It wasn't set for verso, a shared document publishes it, and some writes show
 * no form that names the author: ticking an item, the save when the editor loses focus,
 * accepting a suggestion. So this comes as soon as someone sees the page, before any
 * write. The CLI has a notice for the same reason. Returns a cleanup.
 */
export function connectGitAuthorNotice(): () => void {
  function check() {
    const identity = get(effectiveIdentity);
    if (!identity?.fromGit || document.hidden) return;
    const { name, email } = identity;
    const emails = stored();
    if (shownHere.has(email) || emails.includes(email)) return;
    shownHere.add(email);
    try {
      localStorage.setItem(KEY, JSON.stringify([...emails, email]));
    } catch {
      // It is shown again after a reload.
    }
    const who = name.trim() ? `${name} <${email}>` : email;
    pushToast(`Your edits will be recorded as ${who}, from git config. ${identity.howToChange}`, TOAST_MS);
  }
  const stop = effectiveIdentity.subscribe(check);
  document.addEventListener('visibilitychange', check);
  return () => {
    stop();
    document.removeEventListener('visibilitychange', check);
  };
}
