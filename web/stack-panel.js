// <subimago-stack>: the machine's layers. Before boot it shows what can be booted, as a tree by dependency,
// and picking from it puts the stack together; with the `readonly` attribute it only shows what a machine
// is running.
//
// Set from outside:  stack (bottom→top, index 0 is the base), bases ([{ id, name, digest }]), known (the
//                    store listing), kept (digests of the layers this browser has a copy of), notice
// Events (bubbling): layer-use {digest}, layer-add {digest}, layer-remove {digest}, verify-data,
//                    refresh-known, retry-upload

import { fmtBytes, dependencyTree } from '../sdk/index.js';
import { Panel, h, nest, needs, named, colorOf, short } from './ui.js';

class StackPanel extends Panel {
  #stack = [];
  #bases = [];
  #known = [];
  #kept = new Set();

  set stack(v) { this.#stack = v ?? []; this.update(); }
  get stack() { return this.#stack; }
  set bases(v) { this.#bases = v ?? []; this.update(); }
  set known(v) { this.#known = v ?? []; this.update(); }
  set kept(v) { this.#kept = v ?? new Set(); this.update(); }

  body() {
    return this.hasAttribute('readonly') ? this.#renderRunning() : this.#renderPicker();
  }

  #renderRunning() {
    const cards = this.#stack.map((l, i) => this.#card(l.digest)).reverse();
    return [h('h4', {}, 'Running stack'), cards.length ? cards : h('div', { class: 'dim' }, 'Nothing.')];
  }

  /** One layer: what the store says about it, and, if it is in the stack, whether it can be trusted. */
  #card(digest, action) {
    const at = this.#stack.findIndex((l) => l.digest === digest);
    const l = this.#stack[at];
    const k = this.#known.find((x) => x.digest === digest);
    const base = this.#bases.find((b) => b.digest === digest);
    const isBase = !!base || at === 0;
    const bad = l && (!l.usable || l.builtOn === false);
    return h('div', { class: `card ${isBase ? 'base' : ''} ${at >= 0 ? 'in-stack' : ''} ${bad || k?.corrupt ? 'bad' : ''}`, 'data-digest': digest, style: `--c:${at >= 0 ? colorOf(at) : '#30363d'}` },
      h('div', { class: 'row' },
        isBase && h('span', { class: 'chip lock' }, '🔒 base · protected'),
        base ? h('b', {}, base.name) : named(k),
        needs(k?.params),
        !isBase && l?.role === 'session' && h('span', { class: 'chip' }, 'committed'),
        at >= 0 && h('span', { class: 'chip ok' }, `in stack: ${at}`),
        this.#kept.has(digest) && h('span', { class: 'chip', title: 'this browser has a copy, so booting does not download it' }, 'cached'),
        l && !l.usable && h('span', { class: 'chip err' }, l.status),
        !l && k?.corrupt && h('span', { class: 'chip err' }, 'corrupt'),
        l?.builtOn === false && h('span', { class: 'chip err', title: 'it was committed on a different stack than the one below it here' }, 'incompatible'),
        h('span', { class: 'grow' }),
        action),
      h('div', { class: 'mono', title: digest }, short(digest) + '…'),
      h('div', { class: 'dim' }, k ? `${k.entries} entries` : l?.entries ? `${l.entries} entries` : '',
        l?.bytes ? ` · ${fmtBytes(l.bytes)}` : '', k?.mtime ? ` · saved ${new Date(k.mtime * 1000).toLocaleString()}` : '', l?.pending ? ' · not uploaded' : ''),
      l && !l.usable && h('div', { class: 'err' }, l.detail || l.status));
  }

  #button(label, event, digest, title) {
    return h('button', { class: 'b', title, onclick: () => this.emit(event, { digest }) }, label);
  }

  #renderPicker() {
    const top = this.#stack.at(-1)?.digest;
    const inStack = (d) => this.#stack.some((l) => l.digest === d);
    const { roots, children } = dependencyTree(this.#known);
    // A base, or a layer that was committed on something, is a state to boot: picking it brings what is under it.
    // A layer that records no dependency goes on top of whatever is picked.
    const card = (k) => this.#card(k.digest, k.base || k.builtOn
      ? (top === k.digest ? h('span', { class: 'chip ok' }, 'selected') : !k.corrupt && this.#button('select', 'layer-use', k.digest, 'boot this, with everything it was built on'))
      : inStack(k.digest) ? this.#button('remove', 'layer-remove', k.digest, 'take it off the stack')
        : !k.corrupt && this.#button('add', 'layer-add', k.digest, 'put it on top of the stack'));
    const bases = roots.filter((k) => k.base);
    const loose = roots.filter((k) => !k.base && !k.builtOn);
    const listed = new Set(this.#known.map((k) => k.digest));
    const unlisted = this.#stack.slice(1).filter((l) => !listed.has(l.digest));
    const group = (title, cards) => cards.length > 0 && [h('h4', {}, title), cards];
    const bad = this.#stack.find((l) => !l.usable);
    const misfit = this.#stack.find((l) => l.builtOn === false);
    return [
      bad ? h('div', { class: 'notice error' }, `Layer ${this.#stack.indexOf(bad)} (${short(bad.digest)}) is ${bad.status}. Nothing above it can be used: select another state.`)
        : misfit ? h('div', { class: 'notice error' }, `Layer ${this.#stack.indexOf(misfit)} (${short(misfit.digest)}) was built on a different stack. Select another state.`)
          : this.#stack.length ? null : h('div', { class: 'dim' }, 'No base layer found. Run `make layer`.'),
      group('Choose what to boot', nest(bases, children, card)),
      group('Extra layers', nest(loose, children, card)),
      group('In the stack, but not in the store', unlisted.map((l) => this.#card(l.digest, this.#button('remove', 'layer-remove', l.digest, 'take it off the stack')))),
      h('div', { class: 'row', style: 'margin-top:.6rem' },
        h('button', { class: 'b', onclick: () => this.emit('refresh-known') }, 'Refresh list'),
        h('button', { class: 'b', title: 'Download every data chunk of the selected stack and check its hash', onclick: () => this.emit('verify-data') }, 'Verify all data')),
    ];
  }
}

customElements.define('subimago-stack', StackPanel);
