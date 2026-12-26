// The running machine's screen: a tab for each terminal, and the console as a view of its own beside them.
//
// It starts on the console, which shows the boot, and goes to a first terminal when the guest has one ready.

import { h } from './ui.js';

const THEME = { background: '#0e1116' };

function screen(parent) {
  const term = new Terminal({ convertEol: false, cursorBlink: true, fontFamily: 'ui-monospace, Menlo, Consolas, monospace', fontSize: 14, theme: THEME });
  const fit = new FitAddon.FitAddon();
  const pane = h('div', { class: 'pane' });
  parent.append(pane);
  term.loadAddon(fit);
  term.open(pane);
  return { term, fit, pane };
}

export class Terminals {
  #strip; #panes; #plus; #toggle;
  #machine = null;
  #tabs = [];      // { term, fit, pane, tab, name, shell (null once it ended) }
  #console; #shown; #moved = false; #count = 0;

  /** `strip` gets the tabs, `panes` what they show. */
  constructor(strip, panes) {
    this.#strip = strip;
    this.#panes = panes;
    this.#console = this.#shown = screen(panes);
    // Keyboard -> UART. xterm gives us the exact byte sequences a terminal would send.
    this.#console.term.onData((s) => this.#machine?.write(s));
    this.#plus = h('button', { class: 'plus', title: 'Open another terminal', 'aria-label': 'New terminal', onclick: () => this.open() }, '+');
    this.#toggle = h('button', { class: 'console', role: 'tab', title: 'The machine’s serial console: boot messages, and a shell. Leaving that shell powers the machine off', onclick: () => { this.#moved = true; this.#show(this.#console); } }, 'Console');
    this.#render();
  }

  /** Show a machine that was just started. */
  attach(machine) {
    for (const t of this.#tabs.splice(0)) this.#drop(t);
    this.#machine = machine;
    this.#moved = false;
    this.#count = 0;
    this.#console.term.reset();
    machine.on('output', (m) => this.#console.term.write(m.data));
    this.#show(this.#console);
    this.open({ first: true });
  }

  /** The machine ended or was stopped: what is on the screens can still be read. */
  detach() { this.#machine = null; this.#render(); }

  /** A line of the page's own, on the console. */
  say(text, colour) { this.#console.term.writeln(`\r\n\x1b[${colour}m${text}\x1b[0m`); }

  open({ first = false } = {}) {
    const machine = this.#machine;
    if (!machine) return;
    const t = { ...screen(this.#panes), name: `Terminal ${++this.#count}` };
    t.tab = h('div', { class: 'tab', role: 'tab', onclick: () => { this.#moved = true; this.#show(t); } }, h('span', {}, t.name),
      h('button', { class: 'close', title: 'Close, and end what runs in it', 'aria-label': `Close ${t.name}`, onclick: (e) => { e.stopPropagation(); this.close(t); } }, '✕'));
    t.fit.fit();
    const shell = t.shell = machine.terminal({ cols: t.term.cols, rows: t.term.rows });
    t.term.onData((s) => t.shell?.write(s));
    t.term.onResize((size) => t.shell?.resize(size));
    const add = () => {
      if (this.#tabs.includes(t) || this.#machine !== machine) return;
      this.#tabs.push(t);
      if (first && this.#moved) this.#render(); else this.#show(t);
    };
    if (!first) add();
    shell.on('data', (bytes) => { add(); t.term.write(bytes); });
    shell.exited.then(({ exitCode, signal }) => (signal ? `ended by ${signal}` : `ended with status ${exitCode}`), (e) => e.message).then((how) => {
      if (t.closed) return;
      if (this.#machine === machine && !this.#tabs.includes(t) && first) {
        // An initramfs that cannot do this still has its console.
        this.#drop(t);
        return this.say(`no terminals: ${how}`, 33);
      }
      if (!this.#tabs.includes(t)) return this.#drop(t);
      t.shell = null;
      t.term.writeln(`\r\n\x1b[2m[${how}]\x1b[0m`);
      this.#render();
    });
  }

  close(t) {
    const at = this.#tabs.indexOf(t);
    if (at < 0) return;
    this.#tabs.splice(at, 1);
    this.#drop(t);
    if (this.#shown === t) this.#show(this.#tabs[Math.min(at, this.#tabs.length - 1)] ?? this.#console);
    else this.#render();
  }

  #drop(t) {
    t.closed = true;
    t.shell?.close();
    t.shell = null;
    t.pane.remove();
    t.term.dispose();
  }

  #show(t) {
    this.#shown = t;
    this.#render();
    this.fit();
    t.term.focus();
  }

  #render() {
    for (const t of [this.#console, ...this.#tabs]) t.pane.classList.toggle('active', t === this.#shown);
    for (const t of this.#tabs) {
      t.tab.setAttribute('aria-selected', String(t === this.#shown));
      t.tab.classList.toggle('ended', !t.shell);
    }
    this.#toggle.setAttribute('aria-selected', String(this.#shown === this.#console));
    this.#plus.disabled = !this.#machine;
    this.#strip.replaceChildren(...this.#tabs.map((t) => t.tab), this.#plus, this.#toggle);
  }

  /** Fill the room there is. (Hidden, there is none to measure.) */
  fit() {
    if (!this.#panes.clientHeight) return;
    for (const t of [this.#console, ...this.#tabs]) t.fit.fit();
  }

  focus() { this.#shown.term.focus(); }
}
