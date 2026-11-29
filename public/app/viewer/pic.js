// A film's picture: the public thumbnail the channel gives, or (without one, or when it does
// not load) a neutral gradient. Loaded without a referrer; never blocks the layout. A picture
// that fails (the server's picture proxy may be busy) is asked for once more after a pause.

import { useEffect, useState } from '/static/vendor/hooks.mjs';
import { html } from '../html.js';

/** How long a failed picture waits before its one more try (ms). */
export const RETRY_MS = 4000;

/** `src` or null; `seed` (an id) picks one of a few navy-toned gradients for the stand-in. */
export function Pic({ src = null, seed = 0, className = '' }) {
  // `{src, tries}`: how many times this `src` failed (0: none, 1: waiting to try again).
  const [failed, setFailed] = useState({ src: null, tries: 0 });
  const [attempt, setAttempt] = useState(0);
  const tries = failed.src === src ? failed.tries : 0;
  useEffect(() => {
    if (tries !== 1) return undefined;
    const timer = setTimeout(() => setAttempt((n) => n + 1), RETRY_MS);
    return () => clearTimeout(timer);
  }, [src, tries]);
  const waiting = tries === 1 && attempt === 0;
  const shown = src && tries < 2 && !waiting;
  const onError = () => {
    setAttempt(0);
    setFailed((f) => ({ src, tries: f.src === src ? f.tries + 1 : 1 }));
  };
  return html`
    <span class=${`v-pic v-pic-${Math.abs(Number(seed) || 0) % 4} ${className}`} aria-hidden="true">
      ${shown
        ? html`<img key=${`${src}#${tries}`} src=${src} alt="" loading="lazy" decoding="async" referrerpolicy="no-referrer" draggable="false"
            onError=${onError} />`
        : null}
    </span>`;
}
