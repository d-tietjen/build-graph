#!/usr/bin/env node
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { test } = require('node:test');
const { createHash } = require('node:crypto');
const { gzipSync } = require('node:zlib');

const html = fs.readFileSync(path.join(__dirname, '..', 'src', 'viewer.html'), 'utf8');
const start = html.indexOf('var GRAPH_SRC =');
const end = html.indexOf('var RELOAD_BUSY', start);
assert.ok(start >= 0 && end > start, 'external graph loader is present');
const countsStart = html.indexOf('function nativeEvidenceCount(');
const countsEnd = html.indexOf('function nativeEvidence(', countsStart);
assert.ok(countsStart >= 0 && countsEnd > countsStart);
const loader = html.slice(countsStart, countsEnd) + html.slice(start, end);

function harness(inline = '') {
  const requests = [];
  const overlay = { textContent: '', innerHTML: '' };
  const context = {
    Date: { now: () => 123 }, TextDecoder, Uint8Array, Promise,
    location: { protocol: 'http:' },
    document: { getElementById(id) {
      if (id === 'graph-data') return { textContent: inline };
      if (id === 'overlay') return overlay;
      throw new Error('unexpected element ' + id);
    } },
    fetch(url, options) {
      requests.push({ url, options });
      const bytes = new TextEncoder().encode('{"nodes":[{"id":"fresh"}],"edges":[]}');
      return Promise.resolve({ ok: true, arrayBuffer: () => Promise.resolve(bytes.buffer) });
    }
  };
  vm.runInNewContext(loader, context);
  return { context, requests, overlay };
}

function loaded(context, opts) {
  return new Promise((resolve, reject) => context.loadData(resolve,
    Object.assign({ onError: reject }, opts)));
}

test('first external graph fetch bypasses a previously cached graph.json', async () => {
  const { context, requests } = harness();
  const result = await loaded(context, { raw: true });
  assert.match(result, /"fresh"/);
  assert.equal(requests.length, 1);
  assert.equal(requests[0].url, 'graph.json?t=123');
  assert.equal(requests[0].options.cache, 'no-store');
});

test('external gzip name and existing query survive fresh initial and refresh fetches', async () => {
  const { context, requests } = harness();
  context.GRAPH_SRC = 'graph.json.gz?capture=v13';
  await loaded(context);
  await loaded(context, { forceFetch: true, noStore: true, raw: true });
  assert.deepEqual(requests.map(request => request.url), [
    'graph.json.gz?capture=v13&t=123', 'graph.json.gz?capture=v13&t=123'
  ]);
  assert.ok(requests.every(request => request.options.cache === 'no-store'));
});

test('inline graph data stays inline unless a refresh explicitly forces fetch', async () => {
  const { context, requests } = harness('{"nodes":[{"id":"inline"}],"edges":[]}');
  const result = await loaded(context);
  assert.equal(result.nodes[0].id, 'inline');
  assert.equal(requests.length, 0);
  await loaded(context, { forceFetch: true, noStore: true });
  assert.equal(requests.length, 1);
});

test('external fetch errors still report the graph URL and call onError', async () => {
  const { context, requests, overlay } = harness();
  context.GRAPH_SRC = 'graph.json.gz';
  context.fetch = (url, options) => {
    requests.push({ url, options });
    return Promise.reject(new Error('offline'));
  };
  await assert.rejects(loaded(context), /offline/);
  assert.match(overlay.textContent, /could not load graph.json.gz: offline/);
});

test('evidence pages open directly beside the map and grouped paths retain their tools', () => {
  const start = html.indexOf('function mountSidebarNavigation(');
  const end = html.indexOf('function mountQualityReview(', start);
  const get = (id, hidden = true) => ({
    id, hidden, listeners: {}, attributes: {},
    getAttribute(name) { return this.attributes[name]; },
    setAttribute(name, value) { this.attributes[name] = value; },
    addEventListener(name, handler) { this.listeners[name] = handler; },
    focus() { this.focused = true; }
  });
  const nav = html.slice(html.indexOf('<div id="sidebar-nav"'), html.indexOf('<div id="left-sidebar"'));
  const tabs = Array.from(nav.matchAll(/<button id="([^"]+)"[^>]*aria-label="([^"]+)" aria-controls="([^"]+)"/g),
    ([, id, label, panel]) => Object.assign(get(id, id === 'sidebar-git-comparison'), {
      attributes: { 'aria-controls': panel, 'aria-label': label }
    }));
  assert.deepEqual(tabs.map(tab => tab.attributes['aria-label']), [
    'Network map', 'Paths', 'Code quality', 'Comments and documentation', 'Performance measurements',
    'Compare builds', 'Git changes', 'Dependency advisories'
  ]);
  const right = html.slice(html.indexOf('<aside id="inspector"'), html.indexOf('</aside>'));
  const nodes = new Map(['inspector', 'inspector-content', 'inspector-title', 'inspector-views',
    'inspector-tools', 'inspector-show-tool', 'inspector-show-node', 'node-details-panel', 'node-history',
    'inspector-collapse'].map(id => [id, get(id)]));
  const graph = get('graph-panel', false);
  assert.ok(html.indexOf('id="graph-panel"') < html.indexOf('<div id="stage"'));
  nodes.set(graph.id, graph);
  const panels = [];
  for (const tab of tabs.slice(1)) {
    const id = tab.attributes['aria-controls'];
    const start = right.indexOf('<div id="' + id + '"');
    if (start === -1) {
      assert.ok(right.includes('<section id="' + id + '" class="analysis-panel" role="tabpanel"'));
      const panel = Object.assign(get(id), { querySelector: () => null });
      nodes.set(id, panel);
      panels.push(panel);
      continue;
    }
    const markup = right.slice(start, right.indexOf('</select>', start));
    const options = Array.from(markup.matchAll(/<option\b[^>]*\bvalue="([^"]+)"/g), ([, value]) => ({ value }));
    assert.ok(options.length > 0);
    const menu = Object.assign(get(id + '-select'), { options, value: options[0].value });
    nodes.set(id, Object.assign(get(id), { querySelector: () => menu, menu }));
    for (const { value } of options) {
      assert.ok(right.includes('<section id="' + value + '"'));
      const panel = get(value);
      panels.push(panel);
      nodes.set(value, panel);
    }
  }
  assert.equal(panels.length, 15);
  const doc = { getElementById: id => id === 'sidebar-nav' ? { querySelectorAll: () => tabs } : nodes.get(id) };
  const context = {};
  vm.runInNewContext(html.slice(start, end), context);
  const changes = [];
  const open = context.mountSidebarNavigation(doc, panel => changes.push(panel));
  const shown = () => panels.filter(panel => !panel.hidden).map(panel => panel.id);
  const scroller = nodes.get('inspector-content');
  let prevented = false;
  tabs[0].listeners.keydown({ key: 'ArrowDown', preventDefault() { prevented = true; } });
  assert.ok(prevented && tabs[1].focused);
  assert.deepEqual(shown(), ['request-panel']);
  assert.equal(graph.hidden, false);
  assert.equal(nodes.get('inspector').hidden, false);
  assert.equal(tabs[1].attributes['aria-selected'], 'true');
  assert.equal(nodes.get('inspector-show-node').hidden, true);
  assert.equal(nodes.get('inspector-show-tool').hidden, false);
  open.showDetails(true, true);
  assert.equal(nodes.get('node-details-panel').hidden, false, 'trace selection can reveal node details from Paths');
  assert.equal(nodes.get('node-history').hidden, false);
  const collapse = nodes.get('inspector-collapse');
  collapse.setAttribute('aria-expanded', 'false');
  collapse.click = () => collapse.setAttribute('aria-expanded', 'true');
  nodes.get('inspector-show-tool').listeners.click();
  assert.equal(collapse.getAttribute('aria-expanded'), 'true', 'the tool icon reopens a collapsed inspector');
  assert.equal(nodes.get('inspector-tools').hidden, false);
  assert.equal(nodes.get('node-history').hidden, true);
  const paths = nodes.get('paths-tools').menu;
  paths.value = 'ordered-path-panel';
  paths.listeners.change();
  assert.deepEqual(shown(), ['ordered-path-panel']);
  scroller.scrollTop = 85;
  open('comments-panel');
  assert.deepEqual(shown(), ['comments-panel']);
  assert.equal(scroller.scrollTop, 0);
  tabs[1].listeners.click();
  assert.deepEqual(shown(), ['ordered-path-panel']);
  assert.equal(scroller.scrollTop, 85);
  open.showDetails(true);
  assert.equal(nodes.get('inspector-tools').hidden, true);
  assert.equal(nodes.get('node-details-panel').hidden, false);
  nodes.get('inspector-show-tool').listeners.click();
  assert.equal(nodes.get('inspector-tools').hidden, false);
  assert.equal(scroller.scrollTop, 85);
  tabs[0].listeners.click();
  assert.deepEqual(shown(), []);
  assert.equal(nodes.get('node-details-panel').hidden, false);
  open.showDetails(false);
  assert.equal(nodes.get('inspector').hidden, true);
  assert.equal(graph.hidden, false);
  assert.deepEqual(changes, ['request-panel', 'ordered-path-panel', 'comments-panel', 'ordered-path-panel', 'graph-panel']);
  const compare = tabs.find(tab => tab.id === 'sidebar-revision-comparison');
  compare.listeners.keydown({ key: 'ArrowDown', preventDefault() {} });
  assert.deepEqual(shown(), ['advisory-panel'], 'keyboard skips the Git page until a comparison is loaded');
  const git = tabs.find(tab => tab.id === 'sidebar-git-comparison');
  git.hidden = false;
  open('git-comparison-panel');
  assert.deepEqual(shown(), ['git-comparison-panel']);
  assert.equal(nodes.get('inspector-show-tool').getAttribute('aria-label'), 'Git changes evidence');
});

test('node history replays available selections and persists the cursor per capture tab', () => {
  const start = html.indexOf('function mountNodeHistory(');
  const end = html.indexOf('function mapMenu(', start);
  const location = { pathname: '/capture/graph.html', search: '' };
  const stored = new Map();
  const window = { sessionStorage: { getItem: key => stored.get(key) ?? null,
    setItem: (key, value) => stored.set(key, value) } };
  const context = { location, window };
  vm.runInNewContext(html.slice(start, end), context);
  const controls = Object.fromEntries(['back', 'forward'].map(direction => ['node-history-' + direction, {
    addEventListener(_event, click) { this.click = click; }
  }]));
  const doc = { getElementById: id => controls[id] };
  const back = controls['node-history-back'], forward = controls['node-history-forward'];
  const nodes = new Map(['entry', 'parse', 'write', 'log'].map(label => [label, { label }]));
  const visited = [];
  const mount = () => context.mountNodeHistory(doc, id => nodes.get(id), id => visited.push(id));
  const history = mount();
  for (const id of ['entry', 'parse', 'parse', 'write']) history.record(id);
  assert.equal(forward.disabled, true);
  back.click();
  assert.equal(history.current(), 'parse');
  assert.equal(back.title, 'Previous node: entry', 'repeated selections create a single stop');
  assert.equal(forward.disabled, false);
  const reopened = mount();
  assert.equal(reopened.current(), 'parse');
  forward.click();
  assert.equal(reopened.current(), 'write');
  nodes.delete('parse');
  back.click();
  assert.equal(reopened.current(), 'entry', 'stale node IDs are skipped');
  reopened.record('log');
  assert.equal(forward.disabled, true, 'following a different node ends the forward branch');
  assert.deepEqual(visited, ['parse', 'write', 'entry']);
  location.pathname = '/another-capture/graph.html';
  assert.equal(mount().current(), undefined);
});

test('automatic findings respect the saved setting and discard results after switching off', async () => {
  const start = html.indexOf('function mountQualityReview(');
  const end = html.indexOf('var MEASUREMENT_HEAT', start);
  assert.ok(start > 0 && end > start);
  const controls = new Map();
  const timer = new Map();
  let stored = 'false', next = 0, runs = 0, complete;
  const context = {
    document: { getElementById(id) {
      if (!controls.has(id)) controls.set(id, {
        addEventListener(_, listener) { this.change = listener; },
        setAttribute(name, value) { this[name] = value; },
        replaceChildren() {}
      });
      return controls.get(id);
    } },
    localStorage: { getItem: () => stored, setItem(_, value) { stored = value; } },
    setTimeout(fn) { timer.set(++next, fn); return next; },
    clearTimeout(id) { timer.delete(id); },
    UIAPI: null
  };
  vm.runInNewContext(html.slice(start, end), context);
  const ui = context.mountQualityReview(() => {
    runs++;
    return new Promise(resolve => { complete = resolve; });
  }, () => {});
  const toggle = controls.get('quality-automatic'), status = controls.get('quality-status');
  ui.ready();
  assert.equal(toggle.checked, false);
  assert.equal(timer.size, 0);
  toggle.checked = true; toggle.change();
  assert.equal(stored, 'true');
  timer.get(next)();
  assert.equal(runs, 1);
  toggle.checked = false; toggle.change();
  assert.equal(stored, 'false');
  complete({ procedures: 1, findings: [], otherRecursion: [] });
  await Promise.resolve();
  assert.equal(status.textContent, 'Automatic checks are off.');
  assert.equal(controls.get('quality-badge').hidden, true);
  toggle.checked = true; toggle.change();
  timer.get(next)();
  complete({ procedures: 1, findings: [], otherRecursion: [], skipped: { tests: 2, benchmarks: 1 } });
  await Promise.resolve();
  assert.equal(status.textContent, '0 alerts · 0 warnings · 1 captured body reviewed · Skipped 2 test bodies and 1 benchmark body');
});

test('request destinations sort by minimum captured call steps across branches and cycles', () => {
  const start = html.indexOf('function requestPathDistances(');
  const end = html.indexOf('function mountRequestPaths(', start);
  assert.ok(start > 0 && end > start);
  const context = {};
  vm.runInNewContext(html.slice(start, end), context);
  const graph = new Map([['root', ['a', 'b']], ['a', ['b', 'c']], ['b', ['c']], ['c', ['root', 'd']]]);
  const distances = context.requestPathDistances('root', graph);
  assert.deepEqual(Array.from(distances, ([path, steps]) => [path, steps]), [['a', 1], ['b', 1], ['c', 2], ['d', 3]]);
  const paths = Array.from(distances, ([path, steps]) => ({ fn: { path, label: path }, steps }));
  const sort = order => Array.from(context.requestPathOrder(paths, order), route => route.fn.path);
  assert.deepEqual(sort('most'), ['d', 'c', 'a', 'b']);
  assert.deepEqual(sort('fewest'), ['a', 'b', 'c', 'd']);
  assert.deepEqual(sort('name'), ['a', 'b', 'c', 'd']);
});

test('tools keep the full filtered map until they have graph evidence', () => {
  const begin = html.indexOf('var FIELD_PANEL =');
  const end = html.indexOf('function mountSidebarNavigation(', begin);
  assert.ok(begin >= 0 && end > begin);
  const linksStart = html.indexOf('function architectureLinkEnabled(');
  const linksEnd = html.indexOf('function architectureLinkDirected(', linksStart);
  const context = {
    FIELD_SCOPE: null, ARCH_EDGE_FILTER: null, linkSourceId: link => link.source, linkTargetId: link => link.target
  };
  vm.runInNewContext(html.slice(begin, end) + html.slice(linksStart, linksEnd), context);
  const graph = { byId: {
    app: { kind: 'package', packageId: 'application' },
    dep: { kind: 'package', packageId: 'dependency' },
    run: { kind: 'function', path: 'app::run', bodyStatus: 'captured_mir', source_file: 'app.rs' },
    helper: { kind: 'method', path: 'app::helper', flowPaths: ['helper::monomorphized'] },
    boundary: { kind: 'boundary' },
    type: { kind: 'struct', source_file: 'app.rs' }
  } };
  assert.equal(Object.keys(context.FIELD_PANELS).length, 13);
  const base = new Set(['app', 'dep', 'run', 'helper', 'type']);
  const scope = (panel, evidence) => context.fieldScope(graph, panel, evidence, base);
  assert.equal(scope('graph-panel'), null);
  for (const panel of Object.keys(context.FIELD_PANELS)) assert.equal(scope(panel), null);
  assert.equal(scope('call-paths-panel', { nodes: new Set() }), null);
  assert.deepEqual(Array.from(scope('advisory-panel', { nodes: new Set(['package:dependency']) }).visible), ['dep']);
  assert.deepEqual(Array.from(scope('comments-panel', { nodes: new Set(['type']) }).visible), ['type']);
  context.FIELD_SCOPE = scope('comments-panel', {
    nodes: new Set(['type', 'run']),
    selection: { nodes: new Set(['type']), label: 'Selected comment source', pairs: new Set() }
  });
  assert.equal(context.FIELD_SCOPE.context, true);
  assert.equal(context.FIELD_SCOPE.selected, true);
  assert.deepEqual(Array.from(context.FIELD_SCOPE.visible), ['type']);
  const ambient = { source: 'run', target: 'helper', cat: 'call' };
  assert.ok(context.architectureLinkEnabled(ambient), 'evidence keeps ambient edges visible');
  assert.ok(!context.evidenceLinkMatches(context.FIELD_SCOPE, ambient, ambient.cat), 'ambient edges are outside the highlight');
  assert.equal(context.MAP_CONTEXT_OPACITY, 0.2);
  context.FIELD_SCOPE = scope('call-paths-panel', {
    nodes: new Set(['app::run', 'helper::monomorphized', 'boundary']),
    pairs: new Set(['run\thelper'])
  });
  assert.deepEqual(Array.from(context.FIELD_SCOPE.visible), ['run', 'helper']);
  assert.ok(context.architectureLinkEnabled({ source: 'run', target: 'helper', cat: 'call' }));
  assert.ok(!context.architectureLinkEnabled({ source: 'helper', target: 'run', cat: 'call' }));
  assert.ok(!context.architectureLinkEnabled({ source: 'run', target: 'helper', cat: 'contains' }));
  context.ARCH_EDGE_FILTER = new Set(['contains']);
  assert.ok(!context.architectureLinkEnabled({ source: 'run', target: 'helper', cat: 'call' }));
  assert.deepEqual(Array.from(base), ['app', 'dep', 'run', 'helper', 'type']);
  let activations = 0;
  Object.assign(context, { G: null, UIAPI: null, ARCH_ACTIVE: false, applyTreeVisibility() {},
    FLOW_UI: { activateArchitecture() { activations++; } } });
  context.showFieldPanel('comments-panel');
  assert.equal(activations, 0, 'early tabs do not start a second graph load');
  context.G = graph;
  context.showFieldPanel('comments-panel');
  assert.equal(activations, 1, 'reselecting a tab returns to Field from a drilldown');
});

test('Git diff preserves both revision paths, line numbers and both versions on the map', () => {
  const start = html.indexOf('function gitWorkspacePath(');
  const end = html.indexOf('function renderGitPatch(', start);
  const context = { linkSourceId: link => link.source, linkTargetId: link => link.target, relCat: () => 'call' };
  vm.runInNewContext(html.slice(start, end), context);
  const files = [
    { status: 'renamed', before: 'workspace/src/old.rs', after: 'workspace/src/new.rs' },
    { status: 'deleted', before: 'workspace/src/deleted.rs', after: null },
    { status: 'added', before: null, after: 'workspace/src/added.rs' },
    { status: 'modified', before: 'other/src/new.rs', after: 'other/src/new.rs' }
  ];
  const workspacePath = 'workspace';
  const paths = side => Array.from(context.gitWorkspaceFiles({ workspacePath, side, files }).keys());
  assert.deepEqual(paths('base'), ['src/old.rs', 'src/deleted.rs']);
  assert.deepEqual(paths('head'), ['src/new.rs', 'src/added.rs']);
  const tree = context.gitChangedTree(files, 'old.rs');
  assert.equal(tree.get('workspace/').children.get('src/').children.get('new.rs').index, 0);
  const rows = context.gitDiffRows("--- a/old.rs\n+++ b/new.rs\n@@ -2,2 +3,3 @@\n line\n-old\n+new\n+last\n");
  assert.deepEqual(Array.from(rows, row => [row.kind, row.before, row.after]), [
    ['hunk', undefined, undefined], ['context', 2, 3], ['removed', 3, undefined],
    ['added', undefined, 4], ['added', undefined, 5]
  ]);
  const nodes = [{ id: 'caller' }, { id: 'changed', label: 'new' }, { id: 'callee' }];
  const links = [
    { source: 'caller', target: 'changed', rel: 'calls' },
    { source: 'changed', target: 'callee', rel: 'calls' },
    { source: 'caller', target: 'callee', rel: 'calls' }
  ];
  const delta = {
    currentNodes: [{ id: 'changed', file: 0 }],
    peerNodes: [{ node: { id: 'changed', label: 'old', attributes: { kind: 'function' } }, file: 0 }],
    currentEdges: [],
    peerEdges: [
      { source: 'caller', target: 'changed', relation: 'calls', changed: false },
      { source: 'changed', target: 'callee', relation: 'calls', changed: false }
    ]
  };
  const overlay = context.gitOverlay(nodes, links, { side: 'head', delta });
  assert.deepEqual(Array.from(overlay.nodes, node => [node.id, node.gitStatus]), [
    ['caller', undefined], ['changed', 'added'], ['callee', undefined], ['@git-peer:changed', 'removed']
  ]);
  assert.deepEqual(Array.from(overlay.links, link => [link.source, link.target, link.gitStatus]), [
    ['caller', 'changed', 'added'],
    ['changed', 'callee', 'added'],
    ['caller', 'callee', undefined],
    ['caller', '@git-peer:changed', 'removed'],
    ['@git-peer:changed', 'callee', 'removed']
  ]);
  const base = context.gitOverlay(nodes, links, { side: 'base', delta });
  assert.deepEqual(Array.from(base.links, link => link.gitStatus), ['removed', 'removed', undefined, 'added', 'added']);
  assert.equal(context.gitChangeColor('removed', 0), '#ff7b72');
  context.GIT_CHANGE_SELECTION = 1;
  assert.equal(context.gitChangeColor('removed', 0), null);
});

test('the trace shown on the network map keeps ordered calls and unavailable targets', () => {
  const start = html.indexOf('function tracePathSteps(');
  const end = html.indexOf('function showMapTrace(', start);
  const context = {};
  vm.runInNewContext(html.slice(start, end), context);
  const projection = {
    aliases: new Map([['root', 'node-root'], ['helper', 'node-helper']]),
    boundaryCallsites: new Map([['missing-site', 'boundary-node']]),
    byId: new Map([
      ['node-helper', { label: 'helper' }],
      ['boundary-node', { label: 'External function' }]
    ])
  };
  const steps = context.tracePathSteps({ events: [
    { type: 'enter', function: 'root' },
    { type: 'call', function: 'root', callee: 'helper', source_file: 'src/lib.rs', source_location: 10 },
    { type: 'branch', function: 'helper' },
    { type: 'tail_call', function: 'helper', callee: 'missing', callsiteId: 'missing-site' }
  ] }, null, projection);
  assert.deepEqual(Array.from(steps, step => [step.from, step.id, step.label, step.line]), [
    [undefined, 'node-root', 'root', undefined],
    ['node-root', 'node-helper', 'helper', 10],
    ['node-helper', 'boundary-node', 'External function', undefined]
  ]);
});

for (const external of [false, true]) test(`Architecture bootstrap uses ${external ? 'the worker URL' : 'inline data'}`, () => {
  const begin = html.lastIndexOf('function openArchitecture(parsed) {');
  const end = html.indexOf('</script>', begin);
  assert.ok(begin >= 0 && end > begin, 'final graph bootstrap callback found');
  const actions = [];
  const data = { nodes: [{ id: 'fresh' }], edges: [] };
  const { context, requests } = harness(external ? '' : JSON.stringify(data));
  Object.assign(context, {
    location: { protocol: 'http:', href: 'http://localhost/graph.html' },
    URL,
    Worker: function () {},
    showCaptureCoverage(data) { actions.push('coverage:' + data.nodes.length); },
    setSupplyCatalog(data) { actions.push('catalog:' + data.nodes.length); },
    setupFlowUI(capture, ready, workerSource) {
      assert.equal(typeof ready, 'function');
      assert.match(workerSource, /function displayCapture/);
      if (external) {
        assert.equal(capture.url, 'http://localhost/graph.json?t=123');
        actions.push('worker');
        queueMicrotask(() => capture.onArchitecture(data));
      } else assert.equal(capture, JSON.stringify(data));
      return { activateArchitecture() { actions.push('activate'); } }; },
    buildG(data) { actions.push('build:' + data.nodes.length); return { nodes: data.nodes }; },
    seedLayout(graph) { actions.push('seed:' + graph.nodes.length); },
    setEngine() {}
  });
  vm.runInContext('"use strict";\nvar G = null, ARCH_FIELD_G = null, FLOW_UI = null, ARCH_ACTIVE = false;\n' +
    html.slice(begin, end), context);
  return Promise.resolve().then(() => {
    assert.deepEqual(actions, [...(external ? ['worker'] : []), 'coverage:1', 'catalog:1', 'build:1', 'seed:1', 'activate']);
    assert.equal(requests.length, 0);
    assert.equal(context.G, context.ARCH_FIELD_G);
    assert.equal(context.G.nodes[0].id, 'fresh');
  });
});

test('worker transport preserves Field topology, source previews and native evidence counts', () => {
  const { context } = harness();
  const nodes = [
    { id: 'method', label: 'method', source_file: 'src/lib.rs', source_location: 10,
      attributes: { kind: 'method', crate: 'app', path: 'app::method', package_id: 'app' } },
    { id: 'body', label: 'body', attributes: { kind: 'flow_function', symbol_id: 'method', flow: 'body data' } },
    { id: 'native', label: 'native', attributes: { kind: 'function', language: 'native',
      native_direct_calls: '[{"symbol":"one"},{"symbol":"two"}]', native_call_diagnostics: '[]' } }
  ];
  const edges = [{ source: 'body', target: 'native', relation: 'native_calls', weight: 1 },
    { source: 'method', target: 'outside-capture', relation: 'uses' }];
  const capture_coverage = { items: "complete", references: "partial", references_produced: true };
  const source_previews = { 'src/lib.rs': 'fn new() {}' };
  const peer_source_previews = { 'src/lib.rs': 'fn old() {}' };
  const packed = context.displayCapture({ nodes, edges, capture_coverage, source_previews, peer_source_previews });
  assert.equal(packed.edges.byteLength, edges.length * 3 * 4);
  const result = context.expandDisplayCapture(packed);
  assert.deepEqual(result.capture_coverage, capture_coverage);
  assert.deepEqual(result.source_previews, source_previews);
  assert.deepEqual(result.peer_source_previews, peer_source_previews);
  assert.deepEqual(Array.from(result.nodes, n => n.id), nodes.map(n => n.id));
  assert.deepEqual({ ...result.nodes[0].attributes }, nodes[0].attributes);
  assert.equal(result.nodes[1].attributes.symbol_id, 'method');
  assert.equal(nodes[1].attributes.flow, 'body data');
  assert.equal(result.nodes[1].attributes.flow, undefined);
  assert.equal(result.nodes[2].attributes.native_direct_calls, 2);
  assert.equal(result.nodes[2].attributes.native_call_diagnostics, 0);
  assert.deepEqual(JSON.parse(JSON.stringify(result.edges)), edges.map(({ source, target, relation }) => ({ source, target, relation })));
});

test('streamed captures preserve nested records, UTF-8 and the original digest for plain and gzip input', async () => {
  const text = JSON.stringify({ meta: { revision: '☕🌱', delimiters: '"}],:\\' },
    edges: [{ source: 'x', target: 'y', weights: [1, 2] }], nodes: [{ id: 'x' }, { id: 'y' }], output_tokens: 0 });
  const original = Buffer.from(text);
  const sha256 = createHash('sha256').update(original).digest('hex');
  for (const bytes of [original, gzipSync(original)]) {
    const { context } = harness();
    Object.assign(context, { ReadableStream, DecompressionStream, AnalysisEvidence: require('../src/analysis-evidence.js'),
      fetch: async () => ({
        ok: true, body: new ReadableStream({
          start(controller) {
            for (const byte of bytes) controller.enqueue(Uint8Array.of(byte));
            controller.close();
          }
        }),
        arrayBuffer() { throw new Error('stream must not allocate the complete response'); }
      })
    });
    const { data, sha256: actual } = await context.readWorkerCapture('http://localhost/graph.json');
    assert.equal(JSON.stringify(data), text);
    assert.equal(actual, sha256);
  }
  const { context } = harness();
  for (const invalid of ['{"nodes":[1,]}', '{"nodes":[],"edges":[', '{"nodes":[],"edges":[]} more']) {
    const parser = context.captureParser();
    assert.throws(() => { for (const char of invalid) parser.append(char); parser.finish(); }, /Invalid|Unexpected/);
  }
});

test('the execution worker loads the capture once and posts Architecture before indexing', async () => {
  const { context } = harness();
  const start = html.indexOf('function flowWorkerMain() {');
  const end = html.indexOf('function showAnalysisEvidence(', start);
  assert.ok(start >= 0 && end > start);
  const graph = { nodes: [{ id: 'body', attributes: { flow: 'retained in worker' } }], edges: [] };
  const model = { procedures: [{ id: 'p', nodeIds: ['p#bb0'] }],
    nodes: new Array(32769).fill({ id: 'p#bb0', procedure: 'p' }), edges: [{ from: 'p#bb0', to: 'p#bb1' }],
    calls: [{ id: 'call', procedure: 'p', targets: ['target'], condition: 'only needed by the statechart' }] };
  const messages = [];
  let reads = 0;
  Object.assign(context, {
    self: { postMessage(message) { messages.push(message); } },
    async readWorkerCapture(url) {
      assert.equal(url, 'http://localhost/graph.json?t=123');
      reads++;
      return { data: graph, sha256: 'bytes' };
    },
    ExecutionFlow: {
      catalog(data) {
        assert.equal(messages[0].type, 'architecture');
        assert.equal(data.nodes[0].attributes.flow, 'retained in worker');
        return { functions: new Map(), calls: new Map() };
      },
      applyModelTargets() {}
    },
    ExecutionModel: { build: () => model, reviewQuality(value) {
      assert.equal(value, model, 'quality review uses the full worker model');
      return { procedures: 1, groups: [] };
    } },
    ExecutionModelView: { layout: model => model },
    AnalysisEvidence: { create(data, options) {
      assert.equal(data, graph);
      assert.equal(options.sha256, 'bytes');
      assert.equal(options.deferIndexes, true);
      return { graph: { contentSha256: 'capture', sha256: 'bytes' } };
    } },
    CallGraph: { build: () => ({ nodes: [], edges: [] }), layout: graph => graph },
    EntryEffects: { build: () => ({}) },
    CallPaths: { create: () => ({}) },
    AdvisoryExposure: { create: () => ({}) },
    CommentSearch: { create: () => ({}) },
    PerformanceMeasurements: { create: () => ({}) },
    AnalysisSnapshot: { admitCapture() { throw new Error('revision indexing should be lazy'); } }
  });
  vm.runInContext(html.slice(start, end) + '\nflowWorkerMain();', context);
  await context.self.onmessage({ data: { type: 'init', generation: 1, url: 'http://localhost/graph.json?t=123' } });
  assert.equal(reads, 1);
  assert.deepEqual(messages.map(message => message.type), ['architecture', 'ready']);
  assert.equal(messages[0].graph.nodes[0].attributes.flow, undefined);
  assert.equal(messages[1].revisionCapture, 'capture');
  assert.equal(messages[1].deferredStatechart, true);
  assert.equal(messages[1].statechart.nodes.length, 0);
  assert.equal(messages[1].statechart.procedures[0].nodeIds, undefined);
  assert.equal(messages[1].statechart.calls[0].targets[0], 'target');
  assert.equal(messages[1].statechart.calls[0].condition, undefined);
  await context.self.onmessage({ data: { type: 'statechart_request', generation: 0 } });
  assert.equal(messages.length, 2, 'stale requests cannot attach another capture');
  await context.self.onmessage({ data: { type: 'statechart_request', generation: 1 } });
  assert.equal(messages[2].type, 'statechart_ready');
  assert.equal(messages[2].statechart, model);
  await context.self.onmessage({ data: { type: 'quality_review', generation: 0 } });
  assert.equal(messages.length, 3);
  await context.self.onmessage({ data: { type: 'quality_review', generation: 1, requestId: 9 } });
  assert.equal(messages[3].type, 'quality_result');
  assert.equal(messages[3].requestId, 9);
  assert.equal(messages[3].result.procedures, 1);
});

test('flow view starts a single transfer and replays queued actions against complete data', () => {
  const start = html.indexOf('function deferStatechart(');
  const end = html.indexOf('var SIDEBAR_NAV = null;', start);
  assert.ok(start >= 0 && end > start);
  const context = {};
  vm.runInNewContext(html.slice(start, end), context);
  const events = [], pins = [];
  const view = context.deferStatechart({
    setData(model) { events.push('install:' + model.nodes.length); },
    hasProcedure: () => false,
    activate(active) { events.push('active:' + active); },
    focus(id) { events.push('focus:' + id); },
    pin(id) { pins.push(id); events.push('pin:' + id); },
    setAnalysis() { events.push('analysis'); },
    get pins() { return pins.slice(); }
  });
  view.defer([{ id: 'p' }], () => events.push('request'));
  assert.equal(view.hasProcedure('p'), true);
  assert.deepEqual(events, []);
  view.setAnalysis({});
  view.focus('p');
  view.activate(true);
  view.pin('p', () => events.push('pinned'));
  assert.deepEqual(events, ['request', 'active:true']);
  view.setData({ nodes: [{ id: 'p#0' }] });
  assert.deepEqual(events, ['request', 'active:true', 'install:1', 'analysis', 'focus:p', 'pin:p', 'pinned']);
  assert.deepEqual(view.pins, ['p']);
});
