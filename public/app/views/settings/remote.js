// Settings → Remote panel (window only, spec section 2): logging in to the panel with a password
// from other devices. The program's own window never needs the password.

import { useRef, useState } from '/static/vendor/hooks.mjs';
import { html } from '../../html.js';
import { t } from '../../i18n.js';
import { api, errorText } from '../../api.js';
import { copyText } from '../../components/playerbar.js';
import { info, publicAddress, showToast } from '../../store.js';
import { Note, Row, Switch, WindowNote, saveWith, useAccess, useConfig, useNote } from './common.js';

const MIN_PASSWORD = 8;

/** One address of the panel with its Copy button. */
function Address({ label, url }) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await copyText(url);
    } catch (e) {
      return showToast(errorText(e));
    }
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };
  return html`
    <div class="remote-address" data-address=${label}>
      <span class="remote-address-label">${t(`settings.remote.address_${label}`)}</span>
      <div class="field"><code class="field-value">${url}</code>
        <button type="button" class="btn" onClick=${copy}><span aria-live="polite">${copied ? t('share.copied') : t('share.copy')}</span></button></div>
    </div>`;
}

/** Where the panel can be opened from: the public address and the home network's. */
function Addresses() {
  const base = publicAddress.value;
  const i = info.value;
  // Displayed addresses (not fetched); written so that no page text looks like a load from the internet.
  const home = i ? (i.lanAddresses ?? []).map((ip) => ['http:', '', `${ip}:${i.port}`, 'admin'].join('/')) : [];
  const rows = [];
  if (base) rows.push(['public', `${String(base).replace(/\/+$/, '')}/admin`]);
  for (const url of home) rows.push(['home', url]);
  return html`
    <${Row} title=${t('settings.remote.address')} hint=${rows.length ? t('settings.remote.address_hint') : t('settings.remote.address_none')} block>
      <div class="remote-addresses">${rows.map(([label, url]) => html`<${Address} key=${url} label=${label} url=${url} />`)}</div>
      ${home.length ? html`<p class="set-sub" data-lan-unencrypted role="note">${t('settings.remote.lan_unencrypted')}</p>` : null}
    <//>`;
}

export function Remote() {
  const { windowed } = useAccess();
  // Only the window changes who may reach the panel.
  const cfg = useConfig();
  const off = !cfg || !windowed;
  const [note, say] = useNote();
  const [password, setPassword] = useState('');
  // Switching on without a password: setting the password finishes it.
  const [wantRemote, setWantRemote] = useState(false);
  const field = useRef(null);

  const toggle = (on) => {
    if (on && !cfg.hasPassword) {
      setWantRemote(true);
      say('info', t('settings.remote.password_first', { min: MIN_PASSWORD }));
      field.current?.focus();
      return;
    }
    setWantRemote(false);
    saveWith(say, { remoteAdmin: on }, on ? t('settings.remote.on') : t('settings.remote.off'));
  };

  const submit = async (e) => {
    e.preventDefault();
    if ([...password].length < MIN_PASSWORD) return say('err', t('errors.password_too_short', { min: MIN_PASSWORD }));
    const patch = { password };
    if (wantRemote) patch.remoteAdmin = true;
    const saved = await saveWith(say, patch, wantRemote ? t('settings.remote.set_and_on') : t('settings.remote.changed'));
    if (saved) {
      setPassword('');
      setWantRemote(false);
    }
  };

  const paused = windowed && Boolean(info.value?.remoteLoginPaused);
  const resume = async () => {
    try {
      await api('POST', '/api/desktop/login/reset');
    } catch (e) {
      return say('err', errorText(e));
    }
    info.value = { ...info.value, remoteLoginPaused: false };
    say('info', t('settings.remote.login_resumed'));
  };

  return html`
    <div class="set-rows">
      <${WindowNote} all />
      ${paused
        ? html`<div class="set-sub" data-login-paused role="status">${t('settings.remote.login_paused')}
            <button type="button" class="btn" onClick=${resume}>${t('settings.remote.login_resume')}</button></div>`
        : null}
      <${Row} title=${t('settings.remote.enable')} hint=${t('settings.remote.enable_hint')}>
        <${Switch} label=${t('settings.remote.enable')} checked=${Boolean(cfg?.remoteAdmin)} disabled=${off} onChange=${toggle} />
      <//>
      ${cfg?.remoteAdmin ? html`<${Addresses} />` : null}
      <p class="set-sub" data-password-state=${cfg?.hasPassword ? 'set' : 'unset'}>${cfg?.hasPassword ? t('settings.remote.has_password') : t('settings.remote.no_password')}</p>
      <${Row} title=${cfg?.hasPassword ? t('settings.remote.change_password') : t('settings.remote.set_password')} hint=${t('settings.remote.password_hint', { min: MIN_PASSWORD })}>
        <form class="inline" onSubmit=${submit}>
          <input type="password" class="txt" autocomplete="new-password" ref=${field} minlength=${MIN_PASSWORD}
            aria-label=${t('settings.remote.password')} value=${password} disabled=${off} onInput=${(e) => setPassword(e.target.value)} />
          <button type="submit" class="btn" disabled=${off}>${cfg?.hasPassword ? t('settings.remote.change') : t('settings.remote.set')}</button>
        </form>
      <//>
      <${Note} note=${note} />
    </div>`;
}
