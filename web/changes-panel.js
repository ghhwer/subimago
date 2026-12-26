// <subimago-changes>: what the running guest has changed on disk since boot, which is what a commit saves.
//
// Set from outside:  changes ([{ kind, size, path }] or null)
// Events (bubbling): refresh-changes

import { fmtBytes } from '../sdk/index.js';
import { Panel, h } from './ui.js';

class ChangesPanel extends Panel {
  #changes = null;

  set changes(v) { this.#changes = v; this.update(); }

  body() {
    const c = this.#changes;
    const top = h('div', { class: 'row', style: 'margin-bottom:.4rem' }, h('button', { class: 'b', onclick: () => this.emit('refresh-changes') }, 'Refresh'),
      c && h('span', { class: 'dim' }, `${c.length} change(s)`));
    if (!c) return [top, h('div', { class: 'dim' }, 'Press Refresh.')];
    if (!c.length) return [top, h('div', { class: 'dim' }, 'Nothing changed since boot.')];
    return [top, h('table', {}, c.slice(0, 1000).map((x) => h('tr', {}, h('td', { class: `mono ${x.kind}` }, x.kind), h('td', { class: `mono name ${x.kind}`, title: x.path }, x.path), h('td', { class: 'dim mono' }, x.kind === 'D' || !x.size ? '' : fmtBytes(x.size))))),
      c.length > 1000 && h('div', { class: 'dim' }, `…and ${c.length - 1000} more`)];
  }
}

customElements.define('subimago-changes', ChangesPanel);
