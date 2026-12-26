// What the layer panels share. All text from layers is untrusted and is only ever inserted with textContent.

const PALETTE = ['#8b949e', '#58a6ff', '#3fb950', '#d29922', '#bc8cff', '#f778ba', '#39c5cf', '#ff9b6b'];
export const colorOf = (i) => PALETTE[i % PALETTE.length] ?? '#30363d';
export const short = (d) => d.slice(0, 12);

export const CSS = `
:host { display: flex; flex-direction: column; min-height: 0; background: #161b22; color: #e6edf3; font: 13px/1.4 system-ui, sans-serif; }
* { box-sizing: border-box; }
nav { display: flex; border-bottom: 1px solid #30363d; }
nav button { flex: 0 0 8rem; background: none; color: #8b949e; border: 0; border-bottom: 2px solid transparent; padding: .5rem; font: inherit; cursor: pointer; }
nav button[aria-selected=true] { color: #e6edf3; border-color: #58a6ff; }
.content { max-width: var(--content, none); margin-inline: auto; }
nav { justify-content: center; }
section { flex: 1; min-height: 0; overflow: auto; padding: 1rem; }
.card { border: 1px solid #30363d; border-left: 4px solid var(--c); border-radius: 6px; padding: .5rem .6rem; margin-bottom: .5rem; background: #0e1116; }
.children { margin-left: .5rem; padding-left: .7rem; border-left: 2px solid #30363d; }
.card.current { border-color: #3fb950; }
.card.bad { border-color: #f85149; background: #1b1113; }
.card.base { border-style: double; border-width: 3px 3px 3px 5px; }
.lock { color: #58a6ff; border-color: #1f6feb; }
button.danger:hover:not(:disabled) { border-color: #f85149; color: #ff7b72; }
.row { display: flex; gap: .4rem; align-items: center; flex-wrap: wrap; }
.grow { flex: 1; }
.mono { font: 12px ui-monospace, Menlo, Consolas, monospace; }
.dim { color: #8b949e; }
.chip { font-size: 11px; padding: 0 .4rem; border-radius: 9px; border: 1px solid #30363d; }
.ok { color: #3fb950; border-color: #238636; } .err { color: #ff7b72; border-color: #f85149; } .warn { color: #d29922; border-color: #9e6a03; }
button.b, select, input, textarea { background: #0e1116; color: #e6edf3; border: 1px solid #30363d; border-radius: 5px; padding: .2rem .5rem; font: inherit; }
button.b { cursor: pointer; } button.b:hover:not(:disabled) { border-color: #58a6ff; } button.b:disabled { opacity: .5; cursor: default; }
input { min-width: 0; }
.notice { padding: .4rem .6rem; border-radius: 6px; margin-bottom: .5rem; border: 1px solid #30363d; }
.notice.error { border-color: #f85149; color: #ff7b72; } .notice.info { color: #58a6ff; }
table { width: 100%; border-collapse: collapse; }
td { padding: .15rem .3rem; white-space: nowrap; } tr.item:hover { background: #1f242c; cursor: pointer; }
td.name { width: 100%; max-width: 0; overflow: hidden; text-overflow: ellipsis; }
.crumbs span { cursor: pointer; color: #58a6ff; } .crumbs span:hover { text-decoration: underline; }
pre { margin: .4rem 0 0; padding: .5rem; background: #0e1116; border: 1px solid #30363d; border-radius: 6px; max-height: 14rem; overflow: auto; white-space: pre-wrap; word-break: break-all; font: 12px ui-monospace, monospace; }
.dot { display: inline-block; width: .6rem; height: .6rem; border-radius: 50%; background: var(--c); margin-right: .3rem; }
.A { color: #3fb950; } .M { color: #d29922; } .D { color: #ff7b72; text-decoration: line-through; }
h4 { margin: .8rem 0 .3rem; font-size: 12px; color: #8b949e; font-weight: 600; text-transform: uppercase; letter-spacing: .04em; }
`;

/** Nest `card(layer)` elements by dependency. */
export const nest = (layers, children, card) => layers.map((l) => [card(l), children.has(l.digest) && h('div', { class: 'children' }, nest(children.get(l.digest), children, card))]);

/** Says which values a layer needs before it can boot. */
export const needs = (params) => params?.length > 0 && h('span', { class: 'chip warn', title: 'files in this layer are completed with these values when a machine boots' }, `needs ${params.join(', ')}`);

/** What the server calls a layer. */
export const named = (layer) => layer?.names?.length > 0 && h('b', { class: 'name' }, layer.names.join(', '));

export function h(tag, props = {}, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === 'class') el.className = v;
    else if (k === 'style') el.style.cssText = v;
    else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else if (v !== undefined && v !== false) el.setAttribute(k, v === true ? '' : v);
  }
  for (const kid of kids.flat(Infinity)) if (kid != null && kid !== false) el.append(kid);
  return el;
}

/** A shadow-DOM panel: set properties, it re-renders; it answers with bubbling events. */
export class Panel extends HTMLElement {
  #root = this.attachShadow({ mode: 'open' });
  #notice = null;

  connectedCallback() { this.update(); }
  set notice(v) { this.#notice = v; this.update(); }

  emit(name, detail) { this.dispatchEvent(new CustomEvent(name, { detail, bubbles: true, composed: true })); }

  update() {
    if (!this.isConnected) return;
    const n = this.#notice;
    this.#root.replaceChildren(
      h('style', {}, CSS),
      ...[this.header()].flat().filter(Boolean),
      h('section', {}, h('div', { class: 'content' }, n && h('div', { class: `notice ${n.kind ?? 'info'}` }, n.text, n.action && h('button', { class: 'b', style: 'margin-left:.5rem', onclick: () => this.emit(n.action.event) }, n.action.label)), this.body())),
    );
  }

  header() { return null; }
  body() { return null; }
}
