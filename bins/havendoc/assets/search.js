// Optional search for havendoc pages. Every page is complete without this
// script: it adds a search button to the header, and loads search-index.js
// only when the search is first opened.
(() => {
  const script = document.currentScript;
  const root = (script && script.dataset.root) || '';
  const nav = document.querySelector('header nav');
  if (!nav) return;

  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'search';
  button.title = 'Search (/)';
  nav.append(button);

  let entries = null;
  const load = () => new Promise((resolve) => {
    if (entries) return resolve();
    const index = document.createElement('script');
    index.src = root + 'search-index.js';
    index.onload = () => { entries = window.havenSearchEntries || []; resolve(); };
    index.onerror = () => { entries = []; resolve(); };
    document.head.append(index);
  });

  const dialog = document.createElement('dialog');
  dialog.setAttribute('aria-label', 'Search');
  const input = document.createElement('input');
  input.type = 'search';
  input.placeholder = 'search modules, types, functions';
  input.setAttribute('aria-label', 'Search');
  input.autocomplete = 'off';
  const status = document.createElement('p');
  status.className = 'dim';
  status.setAttribute('aria-live', 'polite');
  const results = document.createElement('ul');
  dialog.append(input, status, results);
  document.body.append(dialog);

  const render = () => {
    const query = input.value.trim().toLowerCase();
    results.replaceChildren();
    if (!query) { status.textContent = ''; return; }
    const matches = (entries || [])
      .filter(([label]) => label.toLowerCase().includes(query))
      .sort(([a], [b]) => {
        const as = a.toLowerCase().split('::').pop().startsWith(query);
        const bs = b.toLowerCase().split('::').pop().startsWith(query);
        return Number(bs) - Number(as) || a.length - b.length || a.localeCompare(b);
      })
      .slice(0, 50);
    status.textContent = matches.length ? '' : 'No results.';
    for (const [label, kind, path] of matches) {
      const item = document.createElement('li');
      const link = document.createElement('a');
      link.href = root + path;
      link.textContent = label;
      const small = document.createElement('small');
      small.textContent = ' ' + kind;
      item.append(link, small);
      results.append(item);
    }
  };

  const open = async () => {
    dialog.showModal();
    input.value = '';
    render();
    input.focus();
    await load();
    render();
  };

  button.addEventListener('click', open);
  input.addEventListener('input', render);
  input.addEventListener('keydown', (event) => {
    if (event.key === 'Enter') {
      const first = results.querySelector('a');
      if (first) first.click();
    }
  });
  dialog.addEventListener('click', (event) => { if (event.target === dialog) dialog.close(); });
  document.addEventListener('keydown', (event) => {
    const t = event.target;
    const editing = t instanceof HTMLElement &&
      (t.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(t.tagName));
    if (!dialog.open && !editing && event.key === '/') {
      event.preventDefault();
      open();
    }
  });
})();
