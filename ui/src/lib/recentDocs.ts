const STORAGE_KEY = 'verso:recent';

export interface RecentEntry {
  url: string;
  title: string;
  visitedAt: string;
}

/**
 * Extracts the doc_id segment from a /d/{doc_id} or /d/{doc_id}/{slug} pathname.
 * The slug is decorative — both URL forms refer to the same document.
 */
export function docIdFromPathname(pathname: string): string | null {
  const match = pathname.match(/^\/d\/([^/]+)/);
  return match ? match[1] : null;
}

/** Same as docIdFromPathname, but takes a full URL string. Returns null on parse failure. */
export function docIdFromUrl(url: string): string | null {
  try {
    return docIdFromPathname(new URL(url).pathname);
  } catch {
    return null;
  }
}

function isSafeUrl(url: string, origin: string): boolean {
  try {
    const parsed = new URL(url);
    return parsed.origin === origin && docIdFromPathname(parsed.pathname) !== null;
  } catch {
    return false;
  }
}

function isRecentEntry(e: unknown): e is RecentEntry {
  return (
    !!e &&
    typeof e === 'object' &&
    typeof (e as RecentEntry).url === 'string' &&
    typeof (e as RecentEntry).title === 'string' &&
    typeof (e as RecentEntry).visitedAt === 'string'
  );
}

function readEntries(): unknown[] {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    const parsed = raw ? JSON.parse(raw) : [];
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

/**
 * Records a document visit, keyed by doc_id so a bare /d/{doc_id} URL and a
 * slugged /d/{doc_id}/{slug} URL for the same document collapse to one entry.
 * `url` may be either form; it's stored as-is and deduped by doc_id.
 */
export function recordRecentDoc(url: string, title: string, visitedAt: string): void {
  try {
    const docId = docIdFromUrl(url) ?? url;
    const existing = readEntries().filter(isRecentEntry);
    const deduped = existing.filter(e => (docIdFromUrl(e.url) ?? e.url) !== docId);
    localStorage.setItem(STORAGE_KEY, JSON.stringify([{ url, title, visitedAt }, ...deduped].slice(0, 20)));
  } catch {
    // Ignore storage errors
  }
}

/**
 * Loads the recent-documents list, deduped by doc_id (newest-first, so the
 * first occurrence per doc_id wins). Older localStorage data may contain
 * duplicate or unsafe rows written before dedup was keyed on doc_id — those
 * are dropped here and the cleanup is persisted so it isn't redone on every
 * load.
 */
export function loadRecentDocs(origin: string): RecentEntry[] {
  try {
    const parsed = readEntries();
    const valid = parsed.filter((e): e is RecentEntry => isRecentEntry(e) && isSafeUrl(e.url, origin));
    const seen = new Set<string>();
    const deduped: RecentEntry[] = [];
    for (const entry of valid) {
      const docId = docIdFromUrl(entry.url) ?? entry.url;
      if (seen.has(docId)) continue;
      seen.add(docId);
      deduped.push(entry);
    }
    if (deduped.length !== valid.length) {
      localStorage.setItem(STORAGE_KEY, JSON.stringify(deduped));
    }
    return deduped.slice(0, 20);
  } catch {
    return [];
  }
}
