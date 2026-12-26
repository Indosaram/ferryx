import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { JSDOM } from 'jsdom';
import { describe, expect, it } from 'vitest';

// Executes the real Chromium-tab media probe (crates/ferryx-browser-desktop/src/browser/codec_media_probe.js) in a
// jsdom page of its own. jsdom plays no media, so each test sets the media state the engine
// would report (networkState, error) on the elements and answers canPlayType for the engine.
const PROBE_PATH = resolve(__dirname, '../../../crates/ferryx-browser-desktop/src/browser/codec_media_probe.js');
const NETWORK_NO_SOURCE = 3;

type Probe = { document: Document; reports: string[]; install: () => void; window: JSDOM['window'] };

function probePage(body: string, playable: (type: string) => boolean = () => true): Probe {
  const dom = new JSDOM(`<!doctype html><html><body>${body}</body></html>`, {
    url: 'https://de.wikipedia.org/wiki/Hauskatze',
    runScripts: 'outside-only',
  });
  const { window } = dom;
  const reports: string[] = [];
  Object.assign(window, { ferryxMediaUnsupported: (kind: string) => reports.push(kind) });
  window.HTMLMediaElement.prototype.canPlayType = (type: string) => (playable(type) ? 'maybe' : '');
  const source = readFileSync(PROBE_PATH, 'utf8');
  return { document: window.document, reports, window, install: () => window.eval(source) };
}

function setMediaState(element: Element, state: { networkState?: number; error?: { code: number } | null }) {
  if (state.networkState !== undefined) Object.defineProperty(element, 'networkState', { value: state.networkState });
  if (state.error !== undefined) Object.defineProperty(element, 'error', { value: state.error });
}

describe('Chromium media probe', () => {
  it('does not report media still selecting its resource on a page that is loading (a restored tab)', () => {
    const page = probePage(
      '<audio preload="none"><source src="https://upload.test/meow.mp3" type="audio/mpeg"></audio>'
      + '<video preload="none"><source src="https://upload.test/jump.webm" type=\'video/webm; codecs="vp9, opus"\'></video>',
    );
    // The resource selection algorithm's first step: every element reads NETWORK_NO_SOURCE until
    // selection has run, with no media error.
    for (const media of page.document.querySelectorAll('audio, video')) setMediaState(media, { networkState: NETWORK_NO_SOURCE, error: null });

    page.install();

    expect(page.reports).toEqual([]);
  });

  it('reports media whose every source names a type the engine cannot play', () => {
    const page = probePage(
      '<video><source src="https://h264.test/a.mp4" type=\'video/mp4; codecs="avc1.42E01E"\'></video>',
      (type) => !type.includes('avc1'),
    );
    setMediaState(page.document.querySelector('video')!, { networkState: NETWORK_NO_SOURCE, error: null });

    page.install();

    expect(page.reports).toEqual(['decode']);
  });

  it('reports media that already failed with a media error', () => {
    const page = probePage('<video src="https://h264.test/a.mp4"></video>');
    setMediaState(page.document.querySelector('video')!, { error: { code: 4 } });

    page.install();

    expect(page.reports).toEqual(['decode']);
  });

  it('reports a failing last source once per page address', () => {
    const page = probePage('<video><source src="https://h264.test/a.mp4"></video>');
    page.install();
    const source = page.document.querySelector('source')!;
    const fail = () => source.dispatchEvent(new page.window.Event('error'));

    fail();
    fail();
    expect(page.reports).toEqual(['decode']);

    // A single-page app moving to another video is another page, whose bar starts over.
    page.window.history.pushState(null, '', '/wiki/Katze');
    fail();
    expect(page.reports).toEqual(['decode', 'decode']);
  });
});
