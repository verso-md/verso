import { describe, it, expect } from 'vitest';
import { isVsoPubHost, landingUrl, showHomeIntro } from './vsoPub';

describe('isVsoPubHost', () => {
  it('is vso.pub and its subdomains', () => {
    expect(isVsoPubHost('vso.pub')).toBe(true);
    expect(isVsoPubHost('staging.vso.pub')).toBe(true);
  });

  it('is not anything else', () => {
    expect(isVsoPubHost('localhost')).toBe(false);
    expect(isVsoPubHost('vso.fly.dev')).toBe(false);
    expect(isVsoPubHost('notvso.pub')).toBe(false);
  });
});

describe('landingUrl', () => {
  it('tags the landing page with where the link was', () => {
    expect(landingUrl('home')).toBe('https://vso.pub/?ref=home');
    expect(landingUrl('doc-end')).toBe('https://vso.pub/?ref=doc-end');
    expect(landingUrl('help')).toBe('https://vso.pub/?ref=help');
  });
});

describe('showHomeIntro', () => {
  it('shows for a newcomer with zero or one recent documents', () => {
    expect(showHomeIntro(0)).toBe(true);
    expect(showHomeIntro(1)).toBe(true);
  });

  it('not for a returning visitor', () => {
    expect(showHomeIntro(2)).toBe(false);
    expect(showHomeIntro(10)).toBe(false);
  });
});
