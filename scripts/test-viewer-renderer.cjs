#!/usr/bin/env node
// Exercise the Canvas renderer and native placement lifecycle.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const html = fs.readFileSync(path.join(__dirname, '..', 'src', 'viewer.html'), 'utf8');
const refreshFunctionFocusStart = '\nfunction refreshFunctionFocus(';
const supplyBegin = html.indexOf('function supplyGraphVisibility(graph, scopeIds, focusIds) {');
const supplyEnd = html.indexOf(refreshFunctionFocusStart, supplyBegin);
assert.ok(supplyBegin >= 0 && supplyEnd > supplyBegin, 'supply visibility helper found');
const supplyHelper = html.slice(supplyBegin, supplyEnd);
const layoutBegin = html.indexOf('// ---- Rust Network layout ----');
const layoutEnd = html.indexOf('// ---- Canvas renderer', layoutBegin);
assert.ok(layoutBegin >= 0 && layoutEnd > layoutBegin);
const layoutSource = html.slice(layoutBegin, layoutEnd);
const highlightStart = 'var ENTRY_EFFECT_ACTIVE = null, ENTRY_EFFECT_HIGHLIGHT_OWNER = null, ENTRY_EFFECT_HIGHLIGHT_CATALOG = 0;';
const highlightEnd = 'function setupEntryEffectsUI(query) {';
const highlightBegin = html.indexOf(highlightStart), highlightFinish = html.indexOf(highlightEnd, highlightBegin);
assert.ok(highlightBegin >= 0 && highlightFinish > highlightBegin, 'complete shared highlight lease source found');
assert.equal(highlightBegin, html.lastIndexOf(highlightStart), 'shared highlight globals have a unique boundary');
assert.equal(highlightFinish, html.lastIndexOf(highlightEnd), 'shared highlight helpers have a unique end boundary');
const highlightHelper = 'var SIDEBAR_NAV = null;\n' + html.slice(highlightBegin, highlightFinish);
for (const signature of ['function ownsEntryEffectHighlight(owner) {', 'function claimEntryEffectHighlight(actor, generation, panel) {',
  'function resetEntryEffectHighlight() {', 'function applyEntryEffectHighlight(result, owner) {'])
  assert.ok(highlightHelper.includes(signature), `actual shared lease definition found: ${signature}`);

{
  const groups = ['z', '\u{10001}', '\uE000', '\u{10000}', 'app', 'app/a',
    'app/b', 'app/c', 'binary', 'native', 'root', '', '\u{10000}'];
  const context = { linkSourceId: link => link.source, linkTargetId: link => link.target };
  vm.runInNewContext(layoutSource, context);
  const snapshot = {
    nodes: groups.map((group, i) => ({ id: String(i), layoutGroup: group })),
    links: [{ source: '3', target: '1' }, { source: '1', target: '3' }, { source: '3', target: '1' }]
  };
  const ordered = [...new Set(groups)].sort((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)));
  const encoded = JSON.parse(context.encodeRustFieldRequest(snapshot));
  assert.deepEqual(encoded.nodes.map(node => node.group), groups.map(group =>
    String(ordered.indexOf(group)).padStart(2, '0')), 'group ranks preserve Rust UTF-8 order and membership');
  assert.deepEqual(encoded.edges, [{ source: 3, target: 1 }, { source: 1, target: 3 }, { source: 3, target: 1 }]);
  assert.deepEqual(snapshot.nodes.map(node => node.layoutGroup), groups, 'drawing still sees the original groups');
}

{
  const nodes = [
    { id: 'caller', kind: 'function' },
    { id: 'second', kind: 'function' },
    { id: 'missing', kind: 'boundary' },
    { id: 'ffi', kind: 'function', nativeBoundaryKind: 'ffi_symbol' },
    { id: 'library', kind: 'package' },
    { id: 'orphan', kind: 'boundary' }
  ];
  const snapshot = { nodes, byId: Object.fromEntries(nodes.map(node => [node.id, node])),
    links: [
      { source: 'caller', target: 'missing', cat: 'boundary' },
      { source: 'second', target: 'missing', cat: 'boundary' },
      { source: 'caller', target: 'ffi', cat: 'native_call' },
      { source: 'library', target: 'ffi', cat: 'contains' }
    ] };
  const context = {
    linkSourceId: link => link.source, linkTargetId: link => link.target,
    ARCH_FUNCTION_POSITIONS: {}, ARCH_FUNCTION_LAYOUT: 'network',
    applyFunctionPositions(layout) {
      for (const node of nodes) Object.assign(node, context.ARCH_FUNCTION_POSITIONS[layout].get(node.id));
    }
  };
  vm.runInNewContext(layoutSource, context);
  const coordinates = [[80, 80], [120, 80], [6000, 6000], [6001, 6001], [5000, 5000], [5500, 5500]];
  const positions = new DataView(new ArrayBuffer(8 * coordinates.length));
  coordinates.forEach(([x, y], i) => {
    positions.setFloat32(i * 8, x, true);
    positions.setFloat32(i * 8 + 4, y, true);
  });
  context.applyRustFieldLayout(snapshot, { backend: 'Metal', positions }, false);
  assert.equal(snapshot.rustLayoutBackend, 'Metal');
  assert.deepEqual([nodes[0].x, nodes[0].y], [80, 80], 'keep the native layout for captured callers');
  assert.ok(Math.hypot(nodes[2].x - 100, nodes[2].y - 80) < 55, 'shared boundaries stay near their callers');
  assert.ok(Math.hypot(nodes[3].x - 80, nodes[3].y - 80) < 55, 'FFI boundaries follow calls rather than package edges');
  assert.deepEqual([nodes[5].x, nodes[5].y], [5500, 5500], 'boundaries without captured callers keep their placement');
}

function verifySeededNetworkWhileRustRuns() {
  const pending = new Promise(() => {});
  let renderRequest;
  const bootContext = {
    ARCH_ACTIVE: true, STARTED: false, G: {},
    requestRustFieldLayout() { return pending; },
    bootCanvas(request) { renderRequest = request; }
  };
  const start = html.indexOf('function boot() {');
  const end = html.indexOf('function ensureArchitecture()', start);
  vm.runInNewContext(html.slice(start, end) + '\nboot();', bootContext);
  assert.equal(renderRequest, pending, 'mount Canvas while Rust placement is pending');
}

verifySeededNetworkWhileRustRuns();

{
  const frames = [], baseRects = [], overlayEvents = new Map(), navigations = [];
  const baseCtx = new Proxy({}, { get(_target, key) {
    return key === 'fillRect' ? (...args) => baseRects.push(args) : () => {};
  } });
  const overlayCtx = new Proxy({}, { get() { return () => {}; } });
  let canvases = 0;
  const context = {
    Map,
    ArchitectureOrganization: require('../src/architecture-organization.js'),
    KIND_COLORS: { function: '#fff' }, DEFAULT_COLOR: '#fff',
    performance: { now() { return 1000; } }, requestAnimationFrame(fn) { frames.push(fn); },
    window: { addEventListener() {}, removeEventListener() {} },
    document: { createElement(tag) {
      if (tag !== 'canvas') return { appendChild() {}, setAttribute() {}, remove() {} };
      const index = canvases++;
      return { width: 220, height: 130, className: '', setAttribute() {},
        getContext() { return index === 0 ? baseCtx : overlayCtx; },
        addEventListener(name, fn) { if (index === 1) overlayEvents.set(name, fn); },
        getBoundingClientRect() { return { left: 0, top: 0, width: 220, height: 130 }; } };
    } }, ARCH_MINIMAP: null
  };
  const start = html.indexOf('function mountArchitectureMinimap(stage, hooks) {');
  const finish = html.indexOf('// The writer bakes in the filename', start);
  assert.ok(start >= 0 && finish > start);
  vm.runInNewContext(html.slice(start, finish), context);
  const mini = context.mountArchitectureMinimap({ appendChild() {} }, {
    positions() { return new Map([['a', { x: 10, y: 10 }], ['b', { x: 90, y: 80 }]]); },
    viewport() { return { x0: 0, y0: 0, x1: 100, y1: 100 }; },
    focusId() { return 'b'; }, navigate(_point, points) { navigations.push(Array.from(points, p => p.id)); }
  });
  mini.setGraph({ nodes: [{ id: 'a', kind: 'function' }, { id: 'b', kind: 'function' }] });
  while (frames.length) frames.shift()();
  assert.equal(baseRects.filter(rect => rect[2] === 1.6).length, 2);
  baseRects.length = 0;
  mini.setVisibleIds(['a']);
  assert.equal(baseRects.filter(rect => rect[2] === 1.6).length, 1,
    'minimap draws only eye-visible nodes');
  overlayEvents.get('pointerdown')({ stopPropagation() {}, pointerId: 1, clientX: 90, clientY: 80 });
  assert.deepEqual(navigations.at(-1), ['a'], 'minimap navigation ignores hidden nodes');
  mini.setVisibleIds([]);
  const before = navigations.length;
  overlayEvents.get('pointerdown')({ stopPropagation() {}, pointerId: 1, clientX: 90, clientY: 80 });
  assert.equal(navigations.length, before, 'Hide all disables minimap navigation');
}

async function verifyCPUColors() {
  const timers = [], fitted = [], minimapEvents = [], toolbarButtons = [], toolbarTooltips = new Map();
  function element(tag) {return {tagName:tag,textContent:'',value:'',style:{},attributes:{},children:[],listeners:{},setAttribute(k,v){this.attributes[k]=v;},addEventListener(k,v){this.listeners[k]=v;},appendChild(v){this.children.push(v);return v;},replaceChildren(){this.children.length=0;}};}
  const measurementPanel=element('div');
  const canvasEvents = new Map(), details = [], drawnLines = [], drawnNodes = [], drawnLabels = [];
  let forceStarts = 0, stageResized;
  const field = { nodes: [{ id: 'field', kind: 'function', x: 1, y: 2 },
    { id: 'outside', kind: 'function', x: 20, y: 30 }],
  links: [{ source: 'field', target: 'outside', cat: 'call' }], byId: {} };
  const functions = { nodes: [{ id: 'fn', kind: 'function', x: 3, y: 4 }], links: [], byId: {} };
  field.byId.field = field.nodes[0]; field.byId.outside = field.nodes[1];
  functions.byId.fn = functions.nodes[0];
  const ctx = new Proxy({}, { get(target, key) {
    if (key === 'lineTo') return (...args) => { drawnLines.push(args); };
    if (key === 'arc') return (...args) => { drawnNodes.push({ color: target.fillStyle, args }); };
    if (key === 'fillText') return (label, x, y) => { drawnLabels.push({ label, x, y }); };
    return target[key] || (() => {});
  } });
  const canvas = { style: {}, addEventListener(name, fn) { canvasEvents.set(name, fn); },
    getContext() { return ctx; }, getBoundingClientRect() { return { left: 0, top: 0 }; } };
  const stage = { firstChild: null, clientWidth: 1000, clientHeight: 700, insertBefore() {}, appendChild() {} };
  const chain = new Proxy({}, { get(_target, key) { return key === 'tick' ? (() => {}) : (() => chain); } });
  class Transform {
    constructor(x = 0, y = 0, k = 1) { this.x = x; this.y = y; this.k = k; }
    translate(x, y) { return new Transform(this.x + x, this.y + y, this.k); }
    scale(k) { return new Transform(this.x, this.y, this.k * k); }
    applyX(x) { return this.x + x * this.k; }
    applyY(y) { return this.y + y * this.k; }
  }
  function zoom() { return zoom; }
  zoom.scaleExtent = zoom.on = () => zoom;
  zoom.transform = (_selection, transform) => fitted.push(transform);
  const context = {
    G: field, ARCH_FIELD_G: field, ARCH_FUNCTION_G: functions,
    ARCH_ORGANIZATION: 'field', ARCH_FUNCTION_LAYOUT: 'network', ARCH_ACTIVE: true,
    ARCH_FOCUS_ID: null, ARCH_LAYOUT_SELECT: null, ENTRY_EFFECT_ACTIVE: null,
    DETAIL_ID: null, DETAIL_TRACE_ITEM: null, NODE_HISTORY: null,
    ARCH_FUNCTION_POSITIONS: { network: new Map([['field', { x: 1, y: 2 }], ['outside', { x: 20, y: 30 }]]),
      radial: new Map([['field', { x: 50, y: 60 }], ['outside', { x: 70, y: 80 }]]),
      tree: new Map([['field', { x: 100, y: 200 }], ['outside', { x: 300, y: 400 }]]) },
    document: { createElement(tag) { return tag==='canvas'?canvas:element(tag); }, getElementById(id) {
      return id === 'stage' ? stage : id === 'overlay' ? { style: {} } : id === 'measurements-content' ? measurementPanel : null;
    } },
    window: { devicePixelRatio: 1, addEventListener() {} },
    ResizeObserver: class {
      constructor(callback) { stageResized = callback; }
      observe(element) { assert.equal(element, stage); }
    },
    d3: {
      zoomIdentity: new Transform(), zoom() { return zoom; },
      select() { return { call(fn, arg) { fn(this, arg); return this; }, on() { return this; } }; },
      quadtree() { return { x() { return this; }, y() { return this; },
        addAll(items) { this.items = items; return this; },
        find() { return this.items[0] || null; } }; },
      forceSimulation() { forceStarts++; return chain; },
      forceLink() { return chain; }, forceManyBody() { return chain; },
      forceX() { return chain; }, forceY() { return chain; }
    },
    performance: { now() { return 0; } },
    setTimeout(fn, delay) { timers.push({ fn, delay }); },
    setEngine() {}, showTip() {}, hideTip() {}, hideDetail() {}, showDetail(id) { details.push(id); },
    KIND_COLORS: { function: '#fff' }, DEFAULT_COLOR: '#fff', EDGE_COLORS: {},
    architectureNodeColor() { return '#fff'; },
    sizeOf() { return 2; }, recordedPinAnalysis() { return false; },
    linkSourceId(link) { return link.source; }, linkTargetId(link) { return link.target; },
    architectureLinkEnabled(link) { return !context.ARCH_EDGE_FILTER || context.ARCH_EDGE_FILTER.has(link.cat); },
    architectureLinkDirected(link) { return link.cat === 'call' || link.cat === 'native_call'; },
    controlBar() { return { appendChild(button) { toolbarButtons.push(button); } }; },
    mkbtn(label, onclick) { return { textContent: label, onclick }; },
    mountToolbarTooltip(_bar, control, _id, textContent) {
      const tooltip = { textContent };
      toolbarTooltips.set(control, tooltip);
      return tooltip;
    },
    mountArchitectureMinimap(_stage, hooks) {
      context.minimapHooks = hooks;
      return { setGraph() {minimapEvents.push('graph');}, setVisibleIds(ids) { context.minimapVisibleIds = ids; },
        refreshPositions() {minimapEvents.push('positions');}, refreshViewport() {minimapEvents.push('viewport');}, setActive() {} };
    },
    mountUI(api) { context.api = context.UIAPI = api; }, openInitialFocus() {}
  };
  const helpersBegin = html.indexOf('function rememberFunctionPositions(layout) {');
  const helpersEnd = html.indexOf('function functionFocusIds()', helpersBegin);
  const canvasBegin = html.indexOf('function bootCanvas(');
  const canvasEnd = html.indexOf('var STARTED = false', canvasBegin);
  vm.runInNewContext(html.slice(html.indexOf('function architectureNodeColor(n) {'), html.indexOf('function esc(s) {')), context);
  vm.runInNewContext(supplyHelper + html.slice(helpersBegin, helpersEnd) + layoutSource + html.slice(canvasBegin, canvasEnd) +
    '\nbootCanvas();', context);
  const [fit, fitSelection, visibility] = toolbarButtons;
  assert.match(toolbarTooltips.get(fit)?.textContent, /visible graph/);
  assert.match(toolbarTooltips.get(fitSelection)?.textContent, /selection/);
  const visibilityTooltip = toolbarTooltips.get(visibility);
  assert.match(visibilityTooltip?.textContent, /^Hide nodes/);
  visibility.onclick();
  assert.equal(visibility.textContent, 'show others');
  assert.match(visibilityTooltip.textContent, /^Show nodes/);
  context.api.setIsolation(false);
  assert.equal(visibility.textContent, 'hide others');
  assert.match(visibilityTooltip.textContent, /^Hide nodes/);
  context.switchArchitectureLayout('tree');
  const fitBefore = fitted.length;
  assert.equal(field.nodes[0].x, 100);
  assert(fitBefore > 1, 'CPU Tree fits after applying its positions');
  const currentScale = fitted.at(-1).k;
  context.minimapHooks.navigate({ x: 100, y: 200 });
  assert.equal(fitted.at(-1).k, currentScale, 'CPU minimap pans without changing zoom');
  assert.equal(fitted.at(-1).x, 500 - 100 * currentScale);
  assert.equal(fitted.at(-1).y, 350 - 200 * currentScale);
  while (timers.length) timers.shift().fn();
  assert.equal(forceStarts, 0, 'stale Field ticks cannot run in CPU Tree');
  context.api.setActive(false); context.api.setActive(true);
  assert.equal(forceStarts, 0, 'CPU Tree reactivation does not start force');
  context.ARCH_FOCUS_ID = 'field';
  context.api.select(['field']); context.api.setIsolation(true);
  const pinState = { nodeIds: new Set(['field']) };
  context.ARCH_PIN_ACTIVE = pinState;
  context.api.setSupplyChainScope(['field']);
  context.api.setSupplyChainScope([]);
  canvasEvents.get('click')({ clientX: 0, clientY: 0 });
  assert.deepEqual(details, [], 'hidden CPU node is excluded from hit testing');
  const emptyFits = fitted.length;
  context.api.fitSelection();
  assert.equal(fitted.length, emptyFits, 'empty CPU scope does not fit the full graph');
  context.api.setSupplyChainScope(null);
  canvasEvents.get('click')({ clientX: 0, clientY: 0 });
  assert.deepEqual(details, ['field'], 'visible CPU node is selectable without a preceding mousemove');
  stage.clientWidth = 750;
  stageResized();
  assert.equal(canvas.width, 750, 'CPU canvas follows stage width when the request panel opens');
  context.api.fitSelection();
  assert(fitted.length > emptyFits, 'clearing CPU scope restores prior focus fit');
  assert.equal(context.ARCH_PIN_ACTIVE, pinState, 'CPU scope changes preserve pin proof state');
  context.switchArchitectureLayout('network');
  assert.equal(field.nodes[0].x, 1, 'CPU Network restores its own coordinates');
  assert(fitted.length > fitBefore, 'CPU layout switch fits the retained isolation');
  context.switchArchitectureLayout('tree');
  assert.equal(field.nodes[0].x, 100, 'CPU Tree positions survive a focused round trip');
  assert.equal(forceStarts, 0, 'focused layout switching does not start CPU force');
  drawnLines.length = 0;
  context.api.setTreeVisibility(['field']);
  assert.equal(drawnLines.length, 0, 'CPU drops an edge incident on a hidden node');
  assert.deepEqual(Array.from(context.minimapVisibleIds), ['field']);
  context.api.setTreeVisibility([]);
  const detailsBefore = details.length, fitsBefore = fitted.length;
  canvasEvents.get('click')({ clientX: 0, clientY: 0 });
  context.api.fitSelection();
  assert.equal(details.length, detailsBefore, 'hidden CPU nodes leave the hit tree');
  assert.equal(fitted.length, fitsBefore, 'Hide all cannot fit hidden CPU data');
  assert.equal(context.minimapVisibleIds.size, 0);
  context.api.clear(); context.api.setIsolation(false);
  drawnLines.length = 0;
  context.api.setTreeVisibility(['field', 'outside']);
  assert.ok(drawnLines.length > 0, 'Show all restores CPU incident edge drawing');
  field.byId.field.label = 'first'; field.byId.outside.label = 'second';
  context.DETAIL_ID = 'field'; context.api.setTraceSelection('field');
  context.DETAIL_ID = 'outside'; drawnLabels.length = 0;
  context.api.focusInspectedNode(); context.api.refreshRouteEdges();
  assert.ok(drawnLabels.some(label => label.label === 'second'), 'the map highlights the inspected node');
  assert.ok(!drawnLabels.some(label => label.label === 'first'), 'the last trace step does not keep the inspector highlight');
  assert.equal(context.minimapHooks.focusId(), 'outside');
  context.DETAIL_ID = null; context.api.setTraceSelection(null);
  drawnLines.length = 0;
  context.ARCH_EDGE_FILTER = new Set(); context.api.setConnectionVisibility();
  assert.equal(drawnLines.length, 0, 'CPU connection mask suppresses drawing');
  assert.equal(field.links.length, 1);
  assert.equal(context.ARCH_PIN_ACTIVE, pinState);
  context.ARCH_EDGE_FILTER = null; context.api.setConnectionVisibility();
  drawnNodes.length = 0;
  context.ENTRY_EFFECT_ACTIVE = { nodes: new Set(['field']), edges: new Set(['field\toutside']) };
  context.api.refreshRouteEdges();
  assert(drawnNodes.some(n => n.color === '#fff'), 'CPU route keeps selected callable color');
  assert(drawnNodes.some(n => n.color === '#30363d'), 'CPU route ghosts other callables without deleting them');
  context.ENTRY_EFFECT_ACTIVE = null; drawnNodes.length = 0; context.api.refreshRouteEdges();
  assert(!drawnNodes.some(n => n.color === '#30363d'), 'CPU route clear restores graph colors');
  assert.equal(field.nodes.length, 2); assert.equal(field.links.length, 1);

  // Start and finish an ordinary Network layout, then exercise the real import
  // panel against the real CPU renderer. No route or scope branch paints nodes.
  context.ARCH_FOCUS_ID=null;context.switchArchitectureLayout('network');
  while(timers.length)timers.shift().fn();assert.equal(forceStarts,1,'initial ordinary CPU layout finished');
  const F=require('../tests/fixtures/performance-measurements/fixture-graphs.cjs'),Measurements=require('../src/performance-measurements.js'),Evidence=require('../src/analysis-evidence.js');
  const q=F.request(),b=F.benchmark();b.target={nodeId:'outside'};
  q.input.sources=[{id:'bench',format:'generic-benchmark-v1',text:JSON.stringify({schemaVersion:1,benchmarks:[b]})},
    {id:'cpu',format:'folded-stacks-v1',unit:'samples',weightKind:'samples',text:'field-frame;outside-frame 1\nfield-frame 3\n',frameIdentities:{'field-frame':{target:{nodeId:'field'},inlined:false,provenance:'Explicit test identity'},'outside-frame':{target:{nodeId:'outside'},inlined:false,provenance:'Explicit test identity'}}}];
  const engine=Measurements.create({capture:{contentSha256:Evidence.digest(F.graph())},functions:()=>field.nodes.map(n=>({id:n.id})),edges:[{source:'field',target:'outside',kind:'call'}]});
  context.AnalysisSnapshot=require('../src/analysis-snapshot.js');
  const measurementBegin=html.indexOf('var SIDEBAR_NAV = null;');
  vm.runInNewContext(html.slice(measurementBegin,highlightBegin),context);
  const ui=context.setupMeasurementsUI(request=>engine.query(request),()=>{});
  const results=measurementPanel.children.find(e=>e.className==='sidebar-results');
  const dataset=results.children.flatMap(e=>e.children).find(e=>e.attributes['aria-label']==='Measured dataset');
  assert(dataset);const positions=field.nodes.map(n=>[n.x,n.y]),fits=fitted.length,minimap=minimapEvents.length,filter=new Set(['call']);
  context.ARCH_EDGE_FILTER=filter;
  const colors=()=>Object.fromEntries(field.nodes.map(n=>[n.id,drawnNodes.filter(p=>p.args[0]===n.x&&p.args[1]===n.y).at(-1).color]));
  drawnNodes.length=0;await ui.run(q);assert.deepEqual(colors(),{field:'rgb(255,70,40)',outside:'rgb(255,160,85)'},'import updates actual settled CPU fill colors');
  drawnNodes.length=0;dataset.value='benchmark:0';dataset.listeners.change();assert.deepEqual(colors(),{field:'#fff',outside:'rgb(255,70,40)'},'benchmark switch replaces actual CPU palette');
  drawnNodes.length=0;dataset.value='profile:0';dataset.listeners.change();assert.deepEqual(colors(),{field:'rgb(255,70,40)',outside:'rgb(255,160,85)'},'profile switch restores actual CPU palette');
  drawnNodes.length=0;ui.reset();assert.deepEqual(colors(),{field:'#fff',outside:'#fff'},'clear restores actual CPU kind colors');
  assert.deepEqual(field.nodes.map(n=>[n.x,n.y]),positions);assert.equal(fitted.length,fits);assert.equal(forceStarts,1);assert.equal(timers.length,0);assert.equal(minimapEvents.length,minimap);assert.equal(context.ARCH_PIN_ACTIVE,pinState);assert.equal(context.ARCH_EDGE_FILTER,filter);assert.deepEqual(Array.from(context.minimapVisibleIds),['field','outside']);
  await ui.run(q);const owner={nodes:new Set(['field']),edges:new Set(['field\toutside'])};context.ENTRY_EFFECT_ACTIVE=owner;drawnNodes.length=0;context.api.refreshRouteEdges();
  assert.deepEqual(colors(),{field:'rgb(255,70,40)',outside:'#30363d'},'independent route keeps measured membership and ghosts other nodes');
  drawnNodes.length=0;ui.reset();assert.equal(context.ENTRY_EFFECT_ACTIVE,owner);assert.deepEqual(colors(),{field:'#fff',outside:'#30363d'});

  const diffWithoutGeometryChanges = { nodesAdded: 0, nodesRemoved: 0, linksAdded: 0, linksRemoved: 0 };
  Object.assign(context, {
    DETAIL_ID: null,
    console: { warn() {} },
    location: { hostname: '127.0.0.1', search: '?layout=rust' },
    URLSearchParams,
    diffNeedsRenderer(diff) { return diff.nodesAdded !== 0; },
    mergeGraph(_prev, next) { return { graph: next, diff: next.diff }; },
    async fetch() { return { ok: false, status: 503 }; }
  });
  context.G.rustLayoutBackend = 'CPU';
  const resizeSnapshot = { ...field, diff: { ...diffWithoutGeometryChanges, nodesAdded: 1 } };
  const metadataSnapshot = { ...field, diff: diffWithoutGeometryChanges };
  context.api.updateGraph(resizeSnapshot);
  context.api.updateGraph(metadataSnapshot);
  await context.requestRustFieldLayout(metadataSnapshot);
  while (timers.length) timers.shift().fn();
  assert.equal(metadataSnapshot.rustLayoutBackend, null);
  assert.equal(forceStarts, 2, 'canvas settles after a failed Rust refresh superseded by metadata');
}
const pendingCPUColors=verifyCPUColors();

{
  const ArchitectureOrganization = require('../src/architecture-organization.js');
  const counts = { textContent: 'Field counts' };
  const detailPanel = { hidden: true };
  const endpointCalls = [];
  const detail = {
    innerHTML: '', style: {},
    querySelector(selector) {
      if (selector === '.close') return {};
      if (selector === '#function-actions')
        return { appendChild(button) { detail.actions.push(button); } };
      return { appendChild() {} };
    },
    actions: []
  };
  const context = {
    ArchitectureOrganization,
    ARCH_MODEL: null, ARCH_PIN_ANALYSIS: null, ARCH_PIN_ACTIVE: null, ARCH_ANALYSIS_KEY: '',
    ARCH_ORGANIZATION: 'field', ARCH_ORG_SELECT: null, ARCH_FOCUS_ID: null,
    ARCH_FUNCTION_LAYOUT: 'network', ARCH_FUNCTION_POSITIONS: { network: new Map(), tree: new Map() },
    ARCH_PROJECTION: null, ARCH_FUNCTION_G: null, SUPPLY_INDEX: null,
    STATE_UI: { pins: [], hasProcedure() { return true; } },
    FLOW_UI: { setCallEndpoint(kind, id) { endpointCalls.push([kind, id]); } },
    UIAPI: { fitSelection() {} },
    SIDEBAR_NAV: { showDetails(visible) { detailPanel.hidden = !visible; } },
    document: {
      getElementById(id) {
        return { counts, detail, 'node-details-panel': detailPanel }[id] || null;
      },
      createElement() { return { textContent: '', className: '' }; }
    },
    buildG(data) {
      const nodes = data.nodes.map(n => ({ id: n.id, label: n.label, kind: n.attributes.kind,
        crate: n.attributes.crate, source_file: n.source_file, source_location: n.source_location }));
      return { nodes, byId: Object.fromEntries(nodes.map(n => [n.id, n])),
        links: data.edges.map(e => ({ source: e.source, target: e.target, cat: e.relation === 'calls' ? 'call' : 'reference' })) };
    },
    installUnifiedGraph() {},
    refreshFunctionFocus() {},
    recordedPinAnalysis() { return !!context.ARCH_PIN_ANALYSIS; },
    esc(value) { return String(value).replaceAll('<', '&lt;').replaceAll('>', '&gt;'); },
    mkbtn(label, onclick) { return { textContent: label, onclick }; }
  };
  function assertEndpointActions(id) {
    assert.deepEqual(detail.actions.map(button => button.textContent),
      ['Use as call-path start', 'Use as call-path destination'],
      'unavailable MIR allows only graph endpoints; no pin, entry-effect, ordered-path, flamegraph, UML, or execution-flow actions');
    endpointCalls.length = 0;
    detail.actions.forEach(button => button.onclick());
    assert.deepEqual(endpointCalls, [['from', id], ['to', id]],
      'actual buttons dispatch the projected endpoint ID with start/destination intent');
  }
  const projectBegin = html.indexOf('function setFunctionProjection(overview, model) {');
  const projectEnd = html.indexOf('function functionFocusIds()', projectBegin);
  const focusEnd = html.indexOf(refreshFunctionFocusStart, projectEnd);
  const detailBegin = html.indexOf('\nfunction setDetailPanelVisible(');
  const detailEnd = html.indexOf('\nfunction showDetail(', detailBegin);
  assert.ok(projectBegin >= 0 && projectEnd > projectBegin && focusEnd > projectEnd &&
    detailBegin >= 0 && detailEnd > detailBegin);
  const helpersBegin = html.indexOf('function rememberFunctionPositions(layout) {');
  const metadataBegin = html.indexOf('function supplyPackageType(pkg) {');
  const metadataEnd = html.indexOf('function supplyCaptureDescription(pkg)', metadataBegin);
  vm.runInNewContext(html.slice(metadataBegin, metadataEnd) +
    html.slice(projectBegin, projectEnd) + html.slice(helpersBegin, focusEnd) +
    html.slice(detailBegin, detailEnd), context);
  const overview = {
    nodes: [
      { id: 'body', kind: 'function', label: 'entry', crate: 'app', path: 'app::entry', x: 0, y: 0, flowPaths: ['app::entry'] },
      { id: 'boundary', kind: 'boundary', label: 'Uncaptured foo', crate: 'external',
        path: 'external::foo', calleeId: 'opaque-symbol-id',
        calleePaths: ['external::foo', 'external::foo::<T>'], x: 50, y: 50, flowPaths: [] },
      { id: 'method', kind: 'method', label: 'visit', crate: 'app', path: 'app::Selected::visit',
        x: 60, y: 70, flowPaths: ['app::Selected::visit'] },
      { id: 'native', kind: 'function', label: 'EVP_Digest', crate: 'crypto',
        path: 'native::EVP_Digest', language: 'native', body_status: 'native_disassembly',
        native_symbol: 'EVP_Digest', native_artifact: 'libcrypto.so',
        native_direct_calls: JSON.stringify([{ symbol: 'helper', evidence: 'disassembly' }]),
        native_call_diagnostics: '[]', native_call_coverage: 'partial',
        native_analysis_scope: 'direct call instructions only', x: 80, y: 80, flowPaths: [] },
      { id: 'ffiBoundary', kind: 'function', label: 'missing_native', crate: '',
        path: 'native:missing_native', display_path: 'missing_native', boundaryKind: 'native_symbol',
        native_boundary_kind: 'ffi_symbol', package_role: 'ffi_declaration',
        native_declaration_package_id: 'appPkg', native_abi: 'C', package_id: 'appPkg',
        language: 'native', body_status: 'unavailable', native_symbol: 'missing_native',
        x: 90, y: 90, flowPaths: [] }
    ],
    edges: [
      { source: 'body', target: 'boundary', kind: 'boundary', callsites: [{ id: 'call1' }] },
      { source: 'body', target: 'method', kind: 'candidate',
        referenceKind: 'trait_method_reference', callsites: [{ id: 'call1', source_file: 'src/lib.rs',
          source_location: 23, reference: { kind: 'trait_method_reference', index: 1,
            receiver_type: 'app::Selected', trait: 'app::Visitor', trait_id: 'opaque-trait-id',
            target_function_id: 'opaque-method-id' } }] },
      { source: 'body', target: 'native', kind: 'native_call', execution: true,
        callsites: [{ id: 'native-call', native_call: { symbol: 'EVP_Digest', abi: 'C', libraries: ['crypto'] } }] },
      { source: 'body', target: 'native', kind: 'call', execution: true,
        callsites: [{ id: 'other-call' }] },
      { source: 'body', target: 'ffiBoundary', kind: 'boundary', boundaryKind: 'native_symbol',
        callsites: [{ id: 'call2', native_call: { symbol: 'missing_native', abi: 'C', libraries: [] } }] }
    ],
    aliases: [['app::entry', 'body'], ['app::Selected::visit', 'method']],
    boundaryCallsites: [['call1', 'boundary'], ['call2', 'ffiBoundary']]
  };
  const model = { nodes: [{ id: 'block1', procedure: 'app::entry' }],
    calls: [{ id: 'call1', procedure: 'app::entry', from: 'block1' },
      { id: 'call2', procedure: 'app::entry', from: 'block1' }] };
  context.setFunctionProjection(overview, model);
  const boundary = context.ARCH_FUNCTION_G.byId.boundary;
  assert.equal(boundary.kind, 'boundary', 'boundary is not labeled as a captured function');
  assert.deepEqual(Array.from(boundary.flowPaths), [], 'boundary identity has no captured MIR procedure');
  assert.deepEqual(Array.from(boundary.calleePaths), ['external::foo', 'external::foo::<T>']);
  assert.equal(boundary.calleeId, 'opaque-symbol-id', 'opaque ID is retained for identity');
  assert.equal(context.ARCH_FUNCTION_G.links[0].cat, 'boundary', 'known named call has its own grey edge');
  assert.equal(context.ARCH_FUNCTION_G.links[1].cat, 'trait_reference',
    'trait capability reference has a distinct nonexecution edge');
  assert.equal(context.ARCH_FUNCTION_G.links.find(l => l.target === 'native').cat, 'native_call',
    'proven native call remains a directed execution edge');
  assert.deepEqual(context.ARCH_FUNCTION_G.links.filter(l => l.target === 'native').map(l => l.cat).sort(),
    ['call', 'native_call'], 'parallel alternatives to one target remain separate projected links');
  context.G = context.ARCH_FUNCTION_G;
  context.showFunctionDetail('boundary');
  assert.equal(detailPanel.hidden, false, 'opening function details shows the docked panel');
  assert.match(detail.innerHTML, /Body unavailable · named MIR callee/);
  assert.match(detail.innerHTML, /external::foo::&lt;T&gt;/);
  assert.doesNotMatch(detail.innerHTML, /opaque-symbol-id/, 'opaque ID is not shown as a human callee');
  assertEndpointActions(boundary.id);
  context.showFunctionDetail('method');
  assert.match(detail.innerHTML, /No captured callers/);
  assert.match(detail.innerHTML, /trait callback capability reference\(s\); invocation unproven/);
  assert.match(detail.innerHTML, /receiver app::Selected · trait app::Visitor/);
  assert.match(detail.innerHTML, /passed by app::entry at src\/lib\.rs:23/);
  assert.doesNotMatch(detail.innerHTML, /opaque-trait-id|opaque-method-id|index 1/);
  assert.equal(context.ARCH_PROJECTION.edges.find(e => e.target === 'method').execution, false);
  detail.actions = [];
  context.showFunctionDetail('native');
  assert.match(detail.innerHTML, /native\/system · package owner unknown/);
  assert.match(detail.innerHTML, /native disassembly captured · MIR unavailable/);
  assert.match(detail.innerHTML, /native symbol EVP_Digest/);
  assert.match(detail.innerHTML, /artifact libcrypto\.so/);
  assert.match(detail.innerHTML, /1 identified direct native call\(s\) from disassembly/);
  assert.match(detail.innerHTML, /partial native call scan; absence of identified calls does not prove no calls/);
  assert.match(detail.innerHTML, /scan scope: direct call instructions only/);
  assertEndpointActions(context.ARCH_FUNCTION_G.byId.native.id);
  detail.actions = [];
  context.showFunctionDetail('ffiBoundary');
  assert.match(detail.innerHTML, /FFI declaration · implementation unavailable/);
  assert.match(detail.innerHTML, /Rust declaration in exact package appPkg · native implementation package unknown/);
  assert.match(detail.innerHTML, /FFI symbol declaration · native implementation unavailable · MIR unavailable/);
  assert.match(detail.innerHTML, /ABI C/);
  assert.doesNotMatch(detail.innerHTML, /artifact libcrypto/,
    'Rust declaration package does not imply a native implementation artifact');
  assert.match(detail.innerHTML, /FFI symbol missing_native · ABI C/);
  assertEndpointActions(context.ARCH_FUNCTION_G.byId.ffiBoundary.id);
  context.STATE_UI.pins = ['app::entry'];
  context.ARCH_PIN_ANALYSIS = { status: 'exact' };
  context.ARCH_PIN_ACTIVE = ArchitectureOrganization.activeProjection(model,
    { activeNodeIds: ['block1'], activeCallTargets: [] }, context.ARCH_PROJECTION.aliases,
    context.ARCH_PROJECTION.boundaryCallsites);
  assert.deepEqual(Array.from(context.functionFocusIds()).sort(), ['body', 'boundary', 'ffiBoundary'],
    'active callsite keeps unavailable Rust/native callees visible without adding body proof');
  assert.equal(context.functionEdgeActive('body\tboundary'), true, 'boundary context edge stays visible');
  assert.equal(context.functionEdgeActive('body\tmethod'), false, 'trait reference is excluded from exact call proof');
  assert.equal(context.ARCH_PIN_ACTIVE.nodeIds.has('method'), false,
    'trait reference alone does not prove method execution');
  assert.equal(context.functionEdgeActive('body\tother'), false, 'unrelated edges stay filtered');
  detail.actions = [];
  context.showFunctionDetail('boundary');
  assert.match(detail.innerHTML, /1 functions on captured routes satisfying shared AND pins/);
  assert.match(detail.innerHTML, /2 named callees with unavailable bodies shown as callsite context/);
  assertEndpointActions(boundary.id);
}

{
  const begin = html.indexOf('function buildG(data) {');
  const end = html.indexOf('function mergeGraph(prev, next) {', begin);
  const catBegin = html.indexOf('function relCat(rel) {');
  const catEnd = html.indexOf('// Human label for a (relation, direction)', catBegin);
  const colorBegin = html.indexOf('function architectureNodeColor(n) {');
  const colorEnd = html.indexOf('function esc(s)', colorBegin);
  const metadataBegin = html.indexOf('function supplyPackageType(pkg) {');
  const metadataEnd = html.indexOf('function supplyCaptureDescription(pkg)', metadataBegin);
  const seedBegin = html.indexOf('function seedLayout(G) {');
  const seedEnd = html.indexOf('// shared control-bar widgets', seedBegin);
  assert.ok(begin >= 0 && end > begin && catBegin >= 0 && catEnd > catBegin &&
    colorBegin >= 0 && colorEnd > colorBegin && seedBegin >= 0 && seedEnd > seedBegin &&
    metadataBegin >= 0 && metadataEnd > metadataBegin);
  const counts = { textContent: '' };
  const context = { Map, Set, SUPPLY_INDEX: null, PALETTE: ['#fff'], KIND_COLORS: { function: '#ff7b72',
    package: '#a371f7', native_library: '#56d4dd' }, DEFAULT_COLOR: '#8b949e',
    document: { getElementById() { return counts; } },
    kindOf(n) { return n.attributes.kind; }, crateOf(n) { return n.attributes.crate || ''; },
    linkSourceId(l) { return l.sid || l.source; }, linkTargetId(l) { return l.tid || l.target; },
    buildSourceTree() { return []; } };
  vm.runInNewContext(html.slice(catBegin, catEnd) + html.slice(colorBegin, colorEnd) +
    html.slice(metadataBegin, metadataEnd) +
    html.slice(begin, end) + html.slice(seedBegin, seedEnd), context);
  const raw = { nodes: [
    { id: 'pkg-v1', label: 'serde', attributes: { kind: 'crate', crate: 'serde',
      package_id: 'registry#serde@1', version: '1.0.0', workspace_member: 'false' } },
    { id: 'pkg-v2', label: 'serde', attributes: { kind: 'crate', crate: 'serde',
      package_id: 'registry#serde@2', version: '2.0.0', workspace_member: 'false' } },
    { id: 'rich', label: 'run', attributes: { kind: 'function', crate: 'serde' } },
    { id: 'flow-rich', label: 'run', attributes: { kind: 'flow_function', crate: 'serde',
      package_id: 'registry#serde@1', symbol_id: 'rich', path: 'pkg1::run', display_path: 'serde::run' } },
    { id: 'closure', label: '{closure#0}', attributes: { kind: 'flow_function', crate: 'serde',
      package_id: 'registry#serde@1', symbol_id: 'rich', path: 'pkg1::run::{closure#0}' } },
    { id: 'flow-only', label: 'visit', attributes: { kind: 'flow_function', crate: 'serde',
      package_id: 'registry#serde@2', path: 'pkg2::visit', display_path: 'serde::visit' } },
    { id: 'lib', label: 'libcrypto.so', attributes: { kind: 'native_library', crate: '',
      native_artifact: 'libcrypto.so' } },
    { id: 'native', label: 'EVP_Digest', attributes: { kind: 'function', crate: '',
      language: 'native', native_symbol: 'EVP_Digest', native_artifact: 'libcrypto.so',
      body_status: 'native_disassembly',
      native_direct_calls: JSON.stringify([{ symbol: 'internal_helper', evidence: 'disassembly' }]),
      native_call_diagnostics: JSON.stringify([{ symbol: 'indirect' }]),
      native_call_coverage: 'partial', native_analysis_scope: 'direct instructions',
      native_instruction_set_status: 'recognized' } },
    { id: 'ffi', label: 'missing_native', attributes: { kind: 'function', crate: 'libc',
      language: 'native', body_status: 'unavailable', native_boundary_kind: 'ffi_symbol',
      package_role: 'ffi_declaration', native_declaration_package_id: 'registry#serde@1',
      package_id: 'registry#serde@1', native_symbol: 'missing_native', native_abi: 'C' } }
  ], edges: [
    { source: 'pkg-v1', target: 'pkg-v2', relation: 'depends_on' },
    { source: 'pkg-v2', target: 'flow-only', relation: 'contains' },
    { source: 'pkg-v1', target: 'flow-rich', relation: 'contains' },
    { source: 'rich', target: 'flow-rich', relation: 'has_flow' },
    { source: 'flow-rich', target: 'flow-only', relation: 'calls' },
    { source: 'rich', target: 'flow-only', relation: 'calls' },
    { source: 'flow-rich', target: 'native', relation: 'native_calls' },
    { source: 'flow-rich', target: 'ffi', relation: 'native_calls' },
    { source: 'native', target: 'flow-only', relation: 'native_calls' },
    { source: 'pkg-v2', target: 'lib', relation: 'links_native' }
  ] };
  const graph = context.buildG(raw);
  assert.equal(graph.nodes.length, 8, 'rich-owned flow does not duplicate its callable node');
  assert.equal(graph.byId['flow-rich'], undefined);
  assert.equal(graph.byId.closure.flowOnly, true, 'closure sharing owner symbol stays distinct');
  assert.equal(graph.byId.rich.packageId, 'registry#serde@1',
    'authoritative flow link supplies exact owner where rich symbol lacks it');
  assert.equal(graph.byId.rich.displayPath, 'serde::run');
  assert.equal(graph.byId['flow-only'].flowOnly, true);
  assert.equal(graph.byId['flow-only'].displayPath, 'serde::visit');
  assert.equal(graph.byId['pkg-v1'].kind, 'package');
  assert.equal(graph.byId.lib.kind, 'native_library');
  assert.equal(graph.byId.native.language, 'native');
  assert.equal(context.packageDescription(graph.byId.ffi), 'FFI declaration · implementation unavailable');
  assert.match(context.declarationDescription(graph.byId.ffi),
    /Rust declaration in exact package registry#serde@1 · native implementation package unknown/);
  assert.equal(graph.byId.ffi.nativeArtifact, null,
    'FFI declaration has no inferred implementation artifact');
  assert.match(context.nativeEvidence(graph.byId.native), /1 identified direct native call\(s\).*1 recorded unresolved/);
  assert.match(context.nativeAnalysisDescription(graph.byId.native), /absence of identified calls does not prove no calls/);
  assert.match(context.nativeAnalysisDescription({ kind: 'native_library',
    nativeInstructionSetStatus: 'unsupported', nativeDiagnostic: 'ISA not decoded' }),
    /instruction set unsupported; native internal calls not analyzed · ISA not decoded/);
  assert.notEqual(graph.byId['pkg-v1'].layoutGroup, graph.byId['pkg-v2'].layoutGroup,
    'same-name versions seed in distinct exact package groups');
  context.seedLayout(graph);
  assert.notEqual(graph.byId['pkg-v1'].cax, graph.byId['pkg-v2'].cax);
  assert.equal(context.architectureNodeColor(graph.byId.native), '#ffa657');
  assert.equal(context.architectureNodeColor(graph.byId['pkg-v2']), '#a371f7');
  assert.equal(graph.links.filter(l => l.source === 'rich' && l.target === 'flow-only' && l.rel === 'calls').length,
    1, 'direct calls remain unique after flow-owner remapping');
  assert.ok(graph.links.some(l => l.source === 'rich' && l.target === 'native' && l.cat === 'native_call'));
  assert.ok(graph.links.some(l => l.source === 'native' && l.target === 'flow-only' && l.cat === 'native_call'));
  assert.ok(graph.links.some(l => l.source === 'pkg-v1' && l.target === 'pkg-v2' &&
    l.cat === 'dependency' && l.cross), 'same-name versions have distinct exact package boundaries');
  assert.ok(graph.links.some(l => l.source === 'pkg-v2' && l.target === 'lib' && l.cat === 'native_link'));
  assert.ok(graph.links.some(l => l.source === 'pkg-v1' && l.target === 'rich' && l.cat === 'contains'));
  assert.equal(graph.links.some(l => l.rel === 'has_flow'), false);
  assert.equal(graph.links.some(l => l.source === 'pkg-v1' && l.target === 'pkg-v2' && l.cat === 'call'), false,
    'Cargo dependency is not presented as a function call');
  const legacy = context.buildG({ nodes: [{ id: 'legacy', label: 'old',
    attributes: { kind: 'function', crate: 'old_crate' } }], edges: [] });
  context.seedLayout(legacy);
  assert.equal(legacy.nodes.length, 1, 'older captures without package/native metadata remain renderable');
  assert.equal(legacy.byId.legacy.layoutGroup, 'old_crate');
}

{
  const context = { Map, Set,
    linkSourceId(link) { return link.sid || link.source; },
    linkTargetId(link) { return link.tid || link.target; } };
  const keyBegin = html.indexOf('function edgeKey(l) {');
  const keyEnd = html.indexOf('function buildG(data) {', keyBegin);
  const mergeBegin = html.indexOf('function mergeGraph(prev, next) {');
  const mergeEnd = html.indexOf('function diffNeedsRenderer(diff)', mergeBegin);
  assert.ok(keyBegin >= 0 && keyEnd > keyBegin && mergeBegin >= 0 && mergeEnd > mergeBegin);
  vm.runInNewContext(html.slice(keyBegin, keyEnd) + html.slice(mergeBegin, mergeEnd), context);
  const node = id => ({ id, label: id, kind: 'function', crate: 'app', x: 1, y: 2 });
  const edge = (target, kind, cat, extra = {}) => ({ source: 'a', target, sid: 'a', tid: target,
    rel: 'calls', kind, cat, ...extra });
  const prior = { nodes: [node('a'), node('b'), node('opaque')], byId: {}, links: [
    edge('b', 'call', 'call', { execution: true }),
    edge('b', 'callback', 'candidate', { execution: true, uncertain: true }),
    edge('opaque', 'boundary', 'boundary', { bodyUnavailable: false })] };
  prior.nodes.forEach(item => { prior.byId[item.id] = item; });
  const next = { nodes: [node('a'), node('b'), node('opaque')], links: [
    edge('b', 'call', 'call', { execution: true, callsites: [{ id: 'direct' }] }),
    edge('b', 'callback', 'candidate', { execution: true, uncertain: true,
      callsites: [{ id: 'possible' }] }),
    edge('opaque', 'boundary', 'boundary', { execution: true, bodyUnavailable: true,
      native_call: { symbol: 'opaque' }, calleeAbi: 'C', callsites: [{ id: 'opaque-call' }] })] };
  next.nodes[0].architecturePath = 'app::a';
  const merged = context.mergeGraph(prior, next).graph;
  assert.equal(merged.links.length, 3);
  assert.notEqual(merged.links[0], merged.links[1],
    'same-pair direct and callback alternatives retain distinct live objects');
  assert.deepEqual(Array.from(merged.links.slice(0, 2), link => link.kind), ['call', 'callback']);
  assert.equal(merged.links[1].uncertain, true);
  assert.equal(merged.links[2].bodyUnavailable, true);
  assert.equal(merged.links[2].native_call.symbol, 'opaque');
  assert.equal(merged.links[2].calleeAbi, 'C');
  assert.equal(merged.byId.a.architecturePath, 'app::a');
}

pendingCPUColors
  .then(()=>console.log('viewer renderer contract: passed'),error=>{console.error(error);process.exitCode=1;});
