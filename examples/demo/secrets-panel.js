// <subimago-secrets>: the secrets this browser keeps, each for one release of one server. Values are never shown.
//
// Set from outside:  secrets [{name, release: {server, name} | null}], release (the chosen one, or null), notice
// Events (bubbling): secret-save {name, value: string | File, release}, secret-delete {name, release}

import { Panel, h } from './ui.js';

class SecretsPanel extends Panel {
  #secrets = [];
  #release = null;

  set secrets(v) { this.#secrets = v ?? []; this.update(); }
  set release(v) { this.#release = v ?? null; this.update(); }

  body() {
    const own = this.#secrets.filter((s) => s.release), unassigned = this.#secrets.filter((s) => !s.release);
    return [
      h('div', { class: 'dim' }, 'A release can hold files with a {{subimago:NAME}} placeholder. A value saved here is for one release from one server, in all its versions: booting it gives it the value without asking you. No other release gets it.'),
      h('div', { class: 'notice', style: 'margin-top:.5rem' }, 'Secrets are kept in this browser only, not encrypted: anyone who can use this browser profile can get at them. They are never sent to the server. A machine you give one to can read it, so check what asks before you boot.'),
      h('h4', {}, 'Saved secrets'),
      own.length ? own.map((s) => this.#card(s)) : h('div', { class: 'dim' }, 'None yet.'),
      unassigned.length ? [
        h('h4', {}, 'Saved by name only'),
        h('div', { class: 'dim', style: 'margin-bottom:.5rem' }, 'Saved before secrets belonged to a release. No release gets these unless you choose it: a button next to the field of a release that asks for the name does.'),
        unassigned.map((s) => this.#card(s)),
      ] : null,
      h('h4', {}, this.#release ? `Add a secret for ${this.#release.name}` : 'Add a secret'),
      this.#release ? this.#form(null, this.#release) : h('div', { class: 'dim' }, 'Choose a release under Machine first.'),
    ];
  }

  #card({ name, release }) {
    return h('div', { class: 'card', 'data-secret': name, 'data-for': release?.name, style: '--c:#1f6feb' },
      h('div', { class: 'row' }, h('b', { class: 'mono' }, name),
        h('span', { class: 'dim grow' }, release && `for ${release.name} from ${release.server}`),
        h('button', { class: 'b danger', title: 'forget this value', onclick: () => this.emit('secret-delete', { name, release }) }, 'delete')),
      release && h('details', {}, h('summary', { class: 'dim' }, 'Replace the value'), this.#form(name, release)));
  }

  /** Fields for a value, and for its name unless that is known. */
  #form(known, release) {
    const name = known ? null : h('input', { class: 'mono', placeholder: 'NAME', 'aria-label': 'name', autocomplete: 'off', spellcheck: 'false', 'data-field': 'name' });
    const value = h('input', { type: 'password', class: 'grow', placeholder: 'value', 'aria-label': 'value', autocomplete: 'off', 'data-field': 'value' });
    const file = h('input', { type: 'file', title: 'read the value from a file (for keys of several lines)' });
    // One or the other, so that it is clear what gets saved.
    value.addEventListener('input', () => { file.value = ''; });
    file.addEventListener('change', () => { value.value = ''; });
    return h('form', { class: 'row', style: 'margin-top:.4rem', onsubmit: (e) => { e.preventDefault(); this.emit('secret-save', { name: known ?? name.value.trim(), value: file.files[0] ?? value.value, release }); } },
      name, value, file, h('button', { class: 'b' }, 'Save'));
  }
}

customElements.define('subimago-secrets', SecretsPanel);
