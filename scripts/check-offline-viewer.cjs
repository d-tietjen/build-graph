// Real-browser smoke for the release workflow. Only loopback requests are allowed.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { pathToFileURL } = require('node:url');
const { chromium } = require('playwright');

const [cli, capture] = process.argv.slice(2).map(value => path.resolve(value));
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'build-graph-viewer-'));
const nativePath = '/_build-graph/field-layout';

function startViewer(directory) {
  const child = spawn(cli, ['view', '--out', directory], { stdio: ['ignore', 'ignore', 'pipe'] });
  let output = '';
  const address = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('Viewer did not start: ' + output)), 10000);
    child.stderr.setEncoding('utf8').on('data', text => {
      output += text;
      const match = output.match(/http:\/\/127\.0\.0\.1:\d+\/graph\.html\?layout=rust/);
      if (match) {
        clearTimeout(timer);
        resolve(match[0]);
      }
    });
    child.once('error', error => { clearTimeout(timer); reject(error); });
    child.once('exit', code => { clearTimeout(timer); reject(new Error(`Viewer exited ${code}: ${output}`)); });
  });
  return { child, address };
}

async function check() {
  const browser = await chromium.launch();
  const viewers = [];
  const externalRequests = [];
  try {
    const context = await browser.newContext();
    const pageErrors = [];
    context.on('page', page => page.on('pageerror', error => pageErrors.push(error.message)));
    await context.addInitScript(() => {
      window.forceStarts = 0;
      window.d3 = new Proxy({}, {
        set(target, key, value) {
          target[key] = key === 'forceSimulation'
            ? (...args) => { window.forceStarts++; return value(...args); }
            : value;
          return true;
        }
      });
    });
    await context.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.protocol === 'file:' || url.hostname === '127.0.0.1') return route.continue();
      externalRequests.push(url.href);
      return route.abort();
    });

    const page = await context.newPage();
    await page.goto(pathToFileURL(path.join(capture, 'graph.html')).href);
    await page.locator('#cv').waitFor({ state: 'visible' });
    await page.waitForFunction(() => window.forceStarts > 0);
    assert.match(await page.locator('#capture-coverage').textContent(), /captured/);
    const toolbar = page.locator('.architecture-bar');
    assert.equal(await toolbar.getByRole('tooltip').count(), 0);
    await toolbar.locator('summary').hover();
    assert.match(await toolbar.getByRole('tooltip').innerText(), /coverage is limited/);
    await toolbar.getByRole('button', { name: 'fit', exact: true }).hover();
    assert.match(await toolbar.getByRole('tooltip').innerText(), /visible graph/);
    await toolbar.getByRole('button', { name: 'fit sel', exact: true }).focus();
    assert.match(await toolbar.getByRole('tooltip').innerText(), /current selection/);
    await page.keyboard.press('Escape');
    assert.equal(await toolbar.getByRole('tooltip').count(), 0);
    const hideOthers = toolbar.getByRole('button', { name: 'hide others', exact: true });
    await hideOthers.hover();
    assert.match(await toolbar.getByRole('tooltip').innerText(), /^Hide nodes/);
    await hideOthers.click();
    const showOthers = toolbar.getByRole('button', { name: 'show others', exact: true });
    assert.match(await toolbar.getByRole('tooltip').innerText(), /^Show nodes/);
    await showOthers.click();
    assert.match(await toolbar.getByRole('tooltip').innerText(), /^Hide nodes/);
    assert.equal(await page.getByText('Graph controls', { exact: true }).count(), 0);
    assert.equal(await page.locator('#graph-intro').isVisible(), true);
    assert.equal(await page.getByRole('heading', { name: 'Packages and source files', exact: true }).isVisible(), true);
    const packageRows = page.locator('.source-tree-rows');
    assert.equal(await packageRows.evaluate(rows => getComputedStyle(rows).overflowY), 'visible');
    const firstFolder = packageRows.locator('button[aria-expanded="true"]').first();
    const expandedLabel = await firstFolder.getAttribute('aria-label');
    await firstFolder.click();
    const collapsedFolder = packageRows.getByRole('button', { name: expandedLabel.replace(/^Collapse /, 'Expand '), exact: true });
    assert.equal(await collapsedFolder.getAttribute('aria-expanded'), 'false');
    assert.equal(await collapsedFolder.evaluate(button => document.activeElement === button), true);
    await collapsedFolder.click();
    assert.equal(await page.getByRole('heading', { name: 'Kinds', exact: true }).isVisible(), true);
    assert.equal(await page.getByRole('heading', { name: 'Connections', exact: true }).isVisible(), true);
    const callsEye = page.locator('#connectionlist [data-v="call"] button');
    await callsEye.click();
    assert.equal(await callsEye.getAttribute('aria-pressed'), 'false');
    await callsEye.click();
    assert.equal(await callsEye.getAttribute('aria-pressed'), 'true');

    // Use a real compiled capture to exercise the same request query and map in
    // standalone mode, without depending on a server or an external script.
    const requestPanel = page.locator("#request-panel");
    const canvas = page.locator("#cv");
    assert.equal(await requestPanel.isVisible(), false);
    const mapWidth = (await canvas.boundingBox()).width;
    const detailsPanel = page.locator("#node-details-panel");
    assert.equal(await detailsPanel.isVisible(), false);
    const standaloneGraph = JSON.parse(fs.readFileSync(path.join(capture, "graph.json"), "utf8"));
    const packageNode = standaloneGraph.nodes.find(node => node.attributes.kind === "crate");
    assert.ok(packageNode, "the capture contains a package node");
    await page.evaluate(id => window.__showDetail(id), packageNode.id);
    assert.equal(await detailsPanel.isVisible(), true);
    assert.equal(await page.locator("#stage #detail").count(), 0);
    const detailHeading = detailsPanel.locator(".dh");
    assert.ok((await detailHeading.textContent()).includes(packageNode.label));
    await page.waitForFunction(width => document.querySelector("#cv").clientWidth < width, mapWidth);
    await page.getByRole("button", { name: "Collapse inspector", exact: true }).click();
    assert.equal(await detailHeading.isVisible(), false);
    await page.getByRole("button", { name: "Expand inspector", exact: true }).click();
    assert.equal(await detailHeading.isVisible(), true);
    await page.getByRole("tab", { name: "Paths", exact: true }).click();
    assert.equal(await requestPanel.isVisible(), true);
    assert.equal(await detailsPanel.isVisible(), false);
    await page.getByRole("tab", { name: "Network map", exact: true }).click();
    assert.equal(await detailHeading.isVisible(), true);
    await page.getByRole("button", { name: "Close node details", exact: true }).click();
    assert.equal(await detailsPanel.isVisible(), false);
    await page.waitForFunction(width => document.querySelector("#cv").clientWidth === width, mapWidth);

    await page.getByRole("button", { name: "Collapse navigation", exact: true }).click();
    assert.equal(await page.locator("#sidebar-graph .nav-label").isVisible(), false);
    assert.equal(await page.getByRole("tab", { name: "Network map", exact: true }).isVisible(), true);
    await page.waitForFunction(width => document.querySelector("#cv").clientWidth > width, mapWidth);
    await page.getByRole("button", { name: "Expand navigation", exact: true }).click();
    assert.equal(await page.locator("#sidebar-graph .nav-label").isVisible(), true);
    await page.getByRole("button", { name: "Collapse network filters", exact: true }).click();
    assert.equal(await page.locator("#graph-panel").isVisible(), false);
    await page.getByRole("tab", { name: "Paths", exact: true }).click();
    await page.locator("#paths-tool").selectOption("ordered-path-panel");
    const orderedTool = page.locator("#inspector #ordered-path-panel");
    assert.equal(await orderedTool.isVisible(), true);
    assert.equal(await page.locator("#graph-panel").isVisible(), false);
    await page.getByRole("button", { name: "Expand network filters", exact: true }).click();
    assert.equal(await page.locator("#graph-panel").isVisible(), true);
    assert.equal(await orderedTool.isVisible(), true);
    await page.evaluate(id => window.__showDetail(id), packageNode.id);
    assert.equal(await detailsPanel.isVisible(), true);
    await page.getByRole("button", { name: "Paths tools", exact: true }).click();
    assert.equal(await orderedTool.isVisible(), true);
    await page.getByRole("button", { name: "Node details", exact: true }).click();
    await page.getByRole("button", { name: "Close node details", exact: true }).click();
    assert.match(await page.locator("#ordered-path-panel .sidebar-lead").textContent(), /captured execution path/);
    await page.getByRole("tab", { name: "Network map", exact: true }).click();
    await page.waitForFunction(width => document.querySelector("#cv").clientWidth === width, mapWidth);

    await page.getByRole("tab", { name: "Paths", exact: true }).click();
    assert.equal(await page.locator("#paths-tool").inputValue(), "ordered-path-panel");
    await page.locator("#paths-tool").selectOption("request-panel");
    assert.equal(await requestPanel.isVisible(), true);
    assert.equal(await page.locator("#graph-intro").isVisible(), true);
    await page.waitForFunction(width => document.querySelector("#cv").clientWidth < width, mapWidth);
    await page.locator("#request-search").fill("ordered_fixture::ordered");
    await page.getByRole("button", { name: /ordered$/ }).click();
    assert.equal(await page.locator("#request-dependencies").evaluate(details => details.open), true);
    const dependents = await page.locator("#request-target option").allTextContents();
    assert.ok(dependents.some(name => /^\d+ steps? .*::sink$/.test(name)));
    await page.locator("#request-target").selectOption("ordered_fixture::sink");
    await page.waitForFunction(() => document.querySelector("#request-status").textContent.startsWith("One recorded"));
    const calls = await page.locator("#request-order li").allTextContents();
    assert.match(calls.join("\n"), /ordered[\s\S]*source[\s\S]*identity[\s\S]*sink/);
    const pathSteps = () => page.locator('#request-target option[data-steps]').evaluateAll(options =>
      options.map(option => Number(option.dataset.steps)));
    await page.locator("#request-sort").selectOption("most");
    const descending = await pathSteps();
    assert.deepEqual(descending, descending.slice().sort((a, b) => b - a));
    await page.locator("#request-sort").selectOption("fewest");
    assert.deepEqual(await pathSteps(), descending.slice().sort((a, b) => a - b));
    assert.equal(await page.locator("#request-target").inputValue(), "ordered_fixture::sink");
    assert.deepEqual(await page.locator("#request-order li").allTextContents(), calls);
    assert.equal(await canvas.isVisible(), true);
    assert.equal(await page.locator("#stage").evaluate(stage => stage.classList.contains("state-active")), false);
    const requestWidth = (await canvas.boundingBox()).width;
    await page.getByRole("button", { name: "Collapse inspector", exact: true }).click();
    assert.equal(await page.locator("#request-search").isVisible(), false);
    await page.waitForFunction(width => document.querySelector("#cv").clientWidth > width, requestWidth);
    await page.getByRole("button", { name: "Expand inspector", exact: true }).click();
    assert.equal(await page.locator("#request-target").inputValue(), "ordered_fixture::sink");
    assert.deepEqual(await page.locator("#request-order li").allTextContents(), calls);
    await page.getByRole("tab", { name: "Network map", exact: true }).click();
    assert.equal(await requestPanel.isVisible(), false);
    await page.waitForFunction(width => document.querySelector("#cv").clientWidth === width, mapWidth);
    await page.getByRole("tab", { name: "Paths", exact: true }).click();
    assert.deepEqual(await page.locator("#request-order li").allTextContents(), calls);
    await page.getByRole("button", { name: "Clear path", exact: true }).click();
    assert.equal(await page.locator("#request-order li").count(), 0);

    await page.getByRole("tab", { name: "Code quality", exact: true }).click();
    assert.equal(await requestPanel.isVisible(), false);
    const automatic = page.getByRole("switch", { name: "Scan automatically", exact: true });
    assert.equal(await automatic.isChecked(), true);
    await page.waitForFunction(() => /captured bodies reviewed/.test(document.querySelector("#quality-status").textContent));
    await automatic.uncheck();
    assert.match(await page.locator("#quality-status").textContent(), /checks are off/);
    assert.equal(await page.locator("#quality-badge").isVisible(), false);
    await automatic.check();
    await page.waitForFunction(() => /captured bodies reviewed/.test(document.querySelector("#quality-status").textContent));
    assert.equal(await page.locator("#graph-intro").isVisible(), true);
    await page.locator("#quality-tool").selectOption("failure-obligations-panel");
    assert.equal(await page.getByLabel("Acquire callsite", { exact: true }).isVisible(), true);
    assert.equal(await page.getByLabel("Release callsite", { exact: true }).isVisible(), true);
    assert.equal(await page.locator("#failure-obligations-panel textarea").count(), 0);

    const native = startViewer(capture);
    viewers.push(native.child);
    const url = await native.address;
    const rustPage = await context.newPage();
    let release;
    const pending = new Promise(resolve => { release = resolve; });
    await rustPage.route('**' + nativePath, async route => { await pending; await route.continue(); });
    try {
      await rustPage.goto(url);
      await rustPage.locator('#cv').waitFor({ state: 'visible' });
      await rustPage.waitForFunction(() => document.querySelector('#engine').textContent.includes('Computing Rust layout'));
      assert.equal(await rustPage.evaluate(() => window.forceStarts), 0);
    } finally {
      release();
    }
    await rustPage.waitForFunction(() => document.querySelector('#engine').textContent.includes('Rust layout ('));
    assert.equal(await rustPage.evaluate(() => window.forceStarts), 0);

    const fallback = await context.newPage();
    await fallback.route('**' + nativePath, route => route.fulfill({ status: 503 }));
    await fallback.goto(url);
    await fallback.waitForFunction(() => window.forceStarts > 0);
    assert.match(await fallback.locator('#engine').textContent(), /CPU \(canvas\)/);

    // Force the separately served capture path with graph data large enough to
    // exceed the inline limit, while retaining the same known graph topology.
    standaloneGraph.hyperedges = [' '.repeat(33 * 1024 * 1024)];
    fs.writeFileSync(path.join(scratch, 'graph.json'), JSON.stringify(standaloneGraph));
    fs.writeFileSync(path.join(scratch, 'graph.html'), '<title>Legacy capture</title>');
    const external = startViewer(scratch);
    viewers.push(external.child);
    const largePage = await context.newPage();
    await largePage.goto(await external.address);
    await largePage.locator('#cv').waitFor({ state: 'visible' });
    assert.match(await largePage.locator('#capture-coverage').textContent(), /captured/);

    const size = 12000;
    const field = {
      nodes: Array.from({ length: size }, (_, index) => ({ group: String(Math.floor(index / 300)) })),
      edges: Array.from({ length: size - 1 }, (_, index) => ({ source: index, target: index + 1 }))
    };
    const endpoint = new URL(nativePath, url).href;
    const origin = new URL(endpoint).origin;
    const benchmark = async () => {
      const start = performance.now();
      const res = await fetch(endpoint, { method: 'POST', headers: { origin, 'content-type': 'application/json' },
        body: JSON.stringify(field) });
      assert.ok(res.ok);
      const coordinates = Buffer.from(await res.arrayBuffer());
      assert.equal(coordinates.length, size * 8);
      return { coordinates, ms: Math.round(performance.now() - start), backend: res.headers.get('x-build-graph-layout') };
    };
    const cold = await benchmark(), warm = await benchmark();
    assert.deepEqual(warm.coordinates, cold.coordinates);
    assert.deepEqual(pageErrors, []);
    assert.deepEqual(externalRequests, []);
    console.log(`Offline Chromium passed. ${size} nodes, ${cold.backend}: cold ${cold.ms} ms, warm ${warm.ms} ms.`);
  } finally {
    await browser.close();
    for (const child of viewers) child.kill();
  }
}

check().catch(error => { console.error(error); process.exitCode = 1; })
  .finally(() => fs.rmSync(scratch, { recursive: true, force: true }));
