// Things only vso.pub shows: links that tell someone who opened a shared
// link what verso is. Self-hosted servers and `verso serve` leave them out.

/** Whether `hostname` is vso.pub (or one of its subdomains). */
export function isVsoPubHost(hostname: string): boolean {
  return hostname === 'vso.pub' || hostname.endsWith('.vso.pub');
}

export const IS_VSO_PUB = isVsoPubHost(window.location.hostname);

/** Where a landing-page link sits, carried as `?ref=` so visits from each
 *  place can be told apart later in the server or CDN logs. */
export type LandingRef = 'home' | 'doc-end' | 'help';

/** The vso.pub landing page, tagged with where the link was. */
export function landingUrl(ref: LandingRef): string {
  return `https://vso.pub/?ref=${ref}`;
}

/**
 * Whether /home explains verso above the recent list. A newcomer who opened
 * one shared link has at most that one document there; with two or more the
 * list is the page. (Once sign-in lands, signed-in users count as returning.)
 */
export function showHomeIntro(recentCount: number): boolean {
  return recentCount <= 1;
}
