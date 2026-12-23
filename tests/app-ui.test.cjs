'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const appJs = fs.readFileSync(path.join(__dirname, '..', 'app', 'ui', 'app.js'), 'utf8');

function makeUpdates(items) {
  return {
    checked: true, checking: false, running: false, warnings: [], items,
    sources: [{ source: 'Apps', title: 'Apps', done: true, absent: false }],
  };
}

function hiddenUpdate(key, displayName) {
  return {
    key, id: key, source: 'Apps', displayName, hidden: true, selectable: false,
    status: 'Idle', current: '1.0', available: '2.0', note: 'Left out for safety.',
  };
}

async function loadApp({ startPage = 'path', updates = makeUpdates([]), pathWhich } = {}) {
  const listeners = {};
  const calls = [];
  const elements = new Map();
  const element = selector => {
    if (!elements.has(selector)) {
      elements.set(selector, {
        dataset: {}, innerHTML: '', textContent: '', value: '', scrollTop: 0,
        focus() {},
        setSelectionRange() {},
      });
    }
    return elements.get(selector);
  };
  const document = {
    activeElement: { dataset: {} },
    documentElement: { dataset: {}, removeAttribute() {} },
    head: { appendChild() {} },
    querySelector: element,
    querySelectorAll: () => [],
    createElement: () => ({ id: '', textContent: '' }),
    addEventListener(name, callback) {
      (listeners[name] ||= []).push(callback);
    },
  };
  const settings = {
    theme: 'System', backdrop: 'Mica', accent: 'Never',
    checkUpdatesOnOpen: false, lastPage: 'home',
  };
  const pathState = { entries: [], commands: [], broken: [], backup: null };
  const invoke = async (command, args) => {
    calls.push({ command, args });
    if (command === 'app_info') return { startPage };
    if (command === 'get_settings') return settings;
    if (command === 'accent') return null;
    if (command === 'upd_state') return updates;
    if (command === 'cln_state') return { scanned: true, rules: [] };
    if (command === 'path_state') return pathState;
    if (command === 'path_which') {
      if (pathWhich) return pathWhich(args.command);
      return null;
    }
    if (command === 'home_state') return null;
    if (command === 'health_snapshot') {
      return { crashes: [], drives: [], batteries: [], antivirus: [], restartPending: false };
    }
    if (command === 'repair_list') return [];
    return null;
  };
  const window = {
    __TAURI__: { core: { invoke }, event: { listen: async () => {} } },
    FluentDesktop: { init() {} },
    addEventListener() {},
  };
  const context = {
    window, document, CSS: { escape: value => value },
    console, setTimeout, clearTimeout, Promise, Date, Intl, Array, String, Math,
  };
  vm.runInNewContext(appJs, context, { filename: 'app/ui/app.js' });
  for (let i = 0; i < 6; i++) await new Promise(resolve => setImmediate(resolve));
  return { listeners, calls, element, settings };
}

async function settle() {
  for (let i = 0; i < 5; i++) await new Promise(resolve => setImmediate(resolve));
}

function fire(listeners, name, event) {
  for (const listener of listeners[name] || []) listener(event);
}

// A reload would throw away page state, such as the output of a repair that is still running.
test('F5 and Ctrl+R stay blocked on pages with no refresh action', async () => {
  for (const startPage of ['home', 'repair']) {
    const { listeners } = await loadApp({ startPage });
    for (const keyEvent of [
      { key: 'F5' },
      { key: 'r', ctrlKey: true },
    ]) {
      let prevented = false;
      fire(listeners, 'keydown', { ...keyEvent, preventDefault() { prevented = true; } });
      assert.equal(prevented, true, `${keyEvent.key} on ${startPage}`);
    }
  }
});

test('F5 still runs refresh actions on pages that have one', async () => {
  const { listeners, calls } = await loadApp();
  let prevented = false;
  fire(listeners, 'keydown', { key: 'F5', preventDefault() { prevented = true; } });
  await settle();
  assert.equal(prevented, true);
  assert.equal(calls.filter(call => call.command === 'path_state').length, 2);
});

test('a failed PATH lookup is reported as an error, not as a missing command', async () => {
  const { listeners, element } = await loadApp({
    pathWhich: async () => { throw new Error('Access denied <lookup>'); },
  });
  element('#path-cmd').value = 'bad-command';
  fire(listeners, 'submit', {
    target: { dataset: { sub: 'pathWhich' }, closest() { return this; } },
    preventDefault() {},
  });
  await settle();
  assert.match(element('#page').innerHTML, /The command lookup failed/);
  assert.match(element('#page').innerHTML, /Access denied &lt;lookup&gt;/);
  assert.doesNotMatch(element('#page').innerHTML, /bad-command was not found on PATH\./);
});

test('a successful lookup with no result still says the command was not found', async () => {
  const { listeners, element } = await loadApp({
    pathWhich: async () => null,
  });
  element('#path-cmd').value = 'missing<&';
  fire(listeners, 'submit', {
    target: { dataset: { sub: 'pathWhich' }, closest() { return this; } },
    preventDefault() {},
  });
  await settle();
  assert.match(element('#page').innerHTML, /missing&lt;&amp; was not found on PATH\./);
});

test('matching updates left out for safety do not show the no-matches message', async () => {
  const items = ['one', 'two', 'three', 'four'].map((key, index) =>
    hiddenUpdate(key, index === 0 ? 'Safety target' : `Other update ${key}`));
  const { listeners, element } = await loadApp({ startPage: 'updates', updates: makeUpdates(items) });
  fire(listeners, 'input', {
    target: { dataset: { inp: 'updFilter' }, value: 'safety target', closest() { return this; } },
  });
  await settle();
  const html = element('#page').innerHTML;
  assert.match(html, /Left out for safety \(1\)/);
  assert.match(html, /Safety target/);
  assert.doesNotMatch(html, /No updates match/);
});

test('the no-matches message remains when neither safe nor left-out updates match', async () => {
  const items = ['one', 'two', 'three', 'four'].map(key => hiddenUpdate(key, `Update ${key}`));
  const { listeners, element } = await loadApp({ startPage: 'updates', updates: makeUpdates(items) });
  fire(listeners, 'input', {
    target: { dataset: { inp: 'updFilter' }, value: 'nothing like these', closest() { return this; } },
  });
  await settle();
  assert.match(element('#page').innerHTML, /No updates match "nothing like these"\./);
});
