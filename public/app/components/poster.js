// The poster of a film or series: the addon's picture, loaded without a referrer, or (without one, or
// when it does not load) a neutral stand-in.

import { useState } from '/static/vendor/hooks.mjs';
import { html } from '../html.js';

/** The address if it is one the window may load as a picture (https, a public-looking host name), else null. */
export function safePicture(url) {
  if (typeof url !== 'string' || url.length > 2048) return null;
  let u;
  try { u = new URL(url); } catch { return null; }
  const host = u.hostname.toLowerCase();
  if (u.protocol !== 'https:' || u.username || u.password) return null;
  if (!host.includes('.') || host.startsWith('[') || /^[0-9.]+$/.test(host)) return null;
  if (/\.(local|lan|home|internal|localhost|home\.arpa)$/.test(host)) return null;
  return u.href;
}

export function Poster({ src: raw = null, className = '' }) {
  const src = safePicture(raw);
  const [failed, setFailed] = useState(null);
  if (src && failed !== src) {
    return html`<span class=${`poster ${className}`} aria-hidden="true">
      <img src=${src} alt="" loading="lazy" decoding="async" referrerpolicy="no-referrer" draggable="false"
        onError=${() => setFailed(src)} />
    </span>`;
  }
  return html`<span class=${`poster poster-none ${className}`} aria-hidden="true"></span>`;
}
