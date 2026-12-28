// views.js — The parts of the page that load when they are first shown.
import { html, useState, useEffect } from '../vendor/preact-htm.js';
import { Button, EmptyState, Spinner } from './ui.js';

const modules = new Map();
function useModule(file) {
  const [, redraw] = useState(0);
  let m = modules.get(file);
  if (!m) {
    m = { value: null, error: null };
    modules.set(file, m);
    m.wait = import(`./${file}`).then(v => { m.value = v; }, e => { m.error = e; });
  }
  const loaded = !!(m.value || m.error);
  useEffect(() => {
    let on = true;
    // `loaded` is what was drawn: the file can arrive between that and here.
    if (!loaded) m.wait.then(() => { if (on) redraw(n => n + 1); });
    return () => { on = false; };
  }, [file]);
  return m;
}

/** `name` is the export; a project's own name goes in under the same word. */
export function View({ view, onClose }) {
  const { file, name, key, ...props } = view;
  void key;
  const m = useModule(file);
  if (file === 'project.js') { props.name = props.project; delete props.project; }
  if (onClose) props.onClose = onClose;
  if (m.value && m.value[name]) return html`<${m.value[name]} ...${props} />`;
  if (m.error) return html`<${EmptyState} icon="warning" title="This page did not load" text="The connection was lost, or orchestra has a new version. Your drafts are kept."
    action=${html`<${Button} kind="primary" onClick=${() => location.reload()}>Reload<//>`} />`;
  return html`<div class="wait"><${Spinner} size=${20} /></div>`;
}
