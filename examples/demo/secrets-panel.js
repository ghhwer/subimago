// <subimago-secrets>: the secrets this browser keeps, by the name layers ask for them. Values are never shown.
//
// Set from outside:  names (of the saved secrets), notice
// Events (bubbling): secret-save {name, value: string | File}, secret-delete {name}

import { Panel, h } from './ui.js';

class SecretsPanel extends Panel {
  #names = [];

  set names(v) { this.#names = v ?? []; this.update(); }

  body() {
    return [
      h('div', { class: 'dim' }, 'A layer can hold files with a {{subimago:NAME}} placeholder. When you boot a stack that asks for a name saved here, it gets the value without asking you.'),
      h('div', { class: 'notice', style: 'margin-top:.5rem' }, 'Secrets are kept in this browser only, not encrypted: anyone who can use this browser profile can get at them. They are never sent to the layer store. A machine you give one to can read it, so check which layers ask before you boot.'),
      h('h4', {}, 'Saved secrets'),
      this.#names.length ? this.#names.map((n) => this.#card(n)) : h('div', { class: 'dim' }, 'None yet.'),
      h('h4', {}, 'Add a secret'),
      this.#form(null),
    ];
  }

  #card(name) {
    return h('div', { class: 'card', 'data-secret': name, style: '--c:#1f6feb' },
      h('div', { class: 'row' }, h('b', { class: 'mono grow' }, name),
        h('button', { class: 'b danger', title: 'forget this value', onclick: () => this.emit('secret-delete', { name }) }, 'delete')),
      h('details', {}, h('summary', { class: 'dim' }, 'Replace the value'), this.#form(name)));
  }

  /** Fields for a value, and for its name unless that is known. */
  #form(known) {
    const name = known ? null : h('input', { class: 'mono', placeholder: 'NAME', 'aria-label': 'name', autocomplete: 'off', spellcheck: 'false', 'data-field': 'name' });
    const value = h('input', { type: 'password', class: 'grow', placeholder: 'value', 'aria-label': 'value', autocomplete: 'off', 'data-field': 'value' });
    const file = h('input', { type: 'file', title: 'read the value from a file (for keys of several lines)' });
    // One or the other, so that it is clear what gets saved.
    value.addEventListener('input', () => { file.value = ''; });
    file.addEventListener('change', () => { value.value = ''; });
    return h('form', { class: 'row', style: 'margin-top:.4rem', onsubmit: (e) => { e.preventDefault(); this.emit('secret-save', { name: known ?? name.value.trim(), value: file.files[0] ?? value.value }); } },
      name, value, file, h('button', { class: 'b' }, 'Save'));
  }
}

customElements.define('subimago-secrets', SecretsPanel);
