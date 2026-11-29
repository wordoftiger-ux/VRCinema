// Search results in two sections: films first, then series (a section is left out when empty).
// Anything of another type counts with the films. Order inside a section is the addons' order.

import { t } from './i18n.js';

/** `[{ kind: 'movie' | 'series', label, items }]` for the non-empty sections of `items`. */
export function sectionsOf(items) {
  const movies = (items ?? []).filter((i) => i.type !== 'series');
  const series = (items ?? []).filter((i) => i.type === 'series');
  return [
    { kind: 'movie', label: t('search.group_movies'), items: movies },
    { kind: 'series', label: t('search.group_series'), items: series },
  ].filter((s) => s.items.length);
}
