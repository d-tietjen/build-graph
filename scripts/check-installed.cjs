// Validate the installed CLI against public fixtures from outside the checkout.
'use strict';
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const zlib = require('node:zlib');

const [cli, capture, fixture] = process.argv.slice(2).map(value => path.resolve(value));
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'build-graph-installed-'));
const graph = path.join(capture, 'graph.json');
const nightly = 'nightly-2026-02-27';
function run(command, args, options = {}) {
  return spawnSync(command, args, { cwd: scratch, encoding: 'utf8', ...options });
}
function checked(command, args, options) {
  const result = run(command, args, options);
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr || result.stdout);
  return result.stdout;
}
function analyze(file, request) {
  return JSON.parse(checked(cli, ['analyze', '--graph', file, '--request', JSON.stringify(request)]));
}
try {
  const data = JSON.parse(fs.readFileSync(graph, 'utf8'));
  assert.equal(data.capture_coverage.references_produced, true);
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(capture, 'graph-export.json'), 'utf8')).capture_coverage, data.capture_coverage);
  const functions = analyze(graph, { op: 'functions', page: { limit: 100 } });
  const procedure = name => {
    const matches = functions.functions.items.filter(item =>
      item.body.status === 'captured' && item.displayPath?.endsWith('::' + name));
    assert.equal(matches.length, 1, name);
    return matches[0].body.procedure;
  };
  const ordered = procedure('ordered'), source = procedure('source'), sink = procedure('sink');
  const repeated = procedure('repeated');
  const paths = new Map(data.nodes.map(node => [node.id, node.attributes.path]));
  assert.ok(data.edges.some(edge => edge.relation === 'calls' &&
    paths.get(edge.source) === 'ordered' && paths.get(edge.target) === 'sink'));
  const request = {
    op: 'orderedPath', function: ordered,
    waypoints: [{ kind: 'procedure', id: source }, { kind: 'procedure', id: sink }]
  };
  const result = analyze(graph, request);
  assert.equal(result.error, undefined, JSON.stringify(result));
  assert.ok(result.witness.steps.length > 0);
  assert.ok(JSON.stringify(result.witness).includes('lib.rs'));
  const replay = analyze(graph, { op: 'replay', replay: result.replay });
  assert.deepEqual(replay.witness, result.witness);

  const repeatedBody = data.nodes.find(node => node.attributes.path === repeated && node.attributes.flow);
  const wrappingCall = JSON.parse(repeatedBody.attributes.flow).blocks.find(block =>
    block.callee_display?.endsWith('::wrapping_sub'));
  assert.ok(wrappingCall, 'compiler captured the call to the toolchain wrapping_sub body');
  const toolchainBody = data.nodes.find(node => node.attributes.path === wrappingCall.callee);
  assert.equal(toolchainBody.attributes.capture_scope, 'toolchain_metadata');
  assert.equal(toolchainBody.attributes.toolchain_artifact, wrappingCall.callee_artifact);
  assert.equal(toolchainBody.attributes.function_id, wrappingCall.callee_id);
  assert.equal(JSON.parse(toolchainBody.attributes.flow).compiler_function_id, wrappingCall.callee_compiler_id);
  const toolchainRoute = analyze(graph, { op: 'orderedPath', function: repeated,
    target: { kind: 'procedure', id: wrappingCall.callee } });
  assert.ok(toolchainRoute.witness?.steps.some(step => step.target === wrappingCall.callee),
    'ordered witness reaches the imported toolchain procedure');

  const gzipGraph = path.join(scratch, 'capture.gz');
  fs.writeFileSync(gzipGraph, zlib.gzipSync(fs.readFileSync(graph)));
  assert.deepEqual(analyze(gzipGraph, request).witness, result.witness);
  const reference = path.join(__dirname, 'query-analysis.cjs');
  const input = JSON.stringify(request) + '\n{"op":"capabilities"}\n';
  const opts = { input };
  assert.equal(checked(cli, ['analyze', '--graph', graph, '--jsonl'], opts),
    checked(process.execPath, [reference, '--graph', graph, '--jsonl'], opts));
  const invalid = run(cli, ['analyze', '--graph', graph], { input: '{' });
  assert.equal(invalid.status, 1);
  assert.equal(JSON.parse(invalid.stdout).error.code, 'INVALID_JSON');
  const missingNode = run(cli, ['analyze', '--graph', graph], { env: { ...process.env, PATH: scratch } });
  assert.notEqual(missingNode.status, 0);
  assert.match(missingNode.stderr, /requires Node\.js 22 or later/);

  // Use a controlled backend to distinguish process success, valid zero-edge
  // output, and missing or malformed output without relying on the runner's PATH.
  const shim = path.join(scratch, 'rust-analyzer');
  const shimSource = [
    '#!/bin/sh',
    'if [ "$1" = "--version" ]; then exit 0; fi',
    'case "$SCIP_FIXTURE_MODE" in',
    "  invalid) printf '\\377' > \"$4\" ;;",
    "  empty) printf '\\012\\000' > \"$4\" ;;",
    '  fail) exit 17 ;;',
    '  missing) : ;;',
    '  *) exit 2 ;;',
    'esac',
    ''
  ].join('\n');
  fs.writeFileSync(shim, shimSource, { mode: 0o755 });
  const out = path.join(scratch, 'strict');
  const target = path.join(scratch, 'target');
  const base = ['build', '--manifest-path', path.join(fixture, 'Cargo.toml'), '--out', out,
    '--nightly', nightly, '--references', '--no-compress'];
  const env = { ...process.env, PATH: scratch + path.delimiter + process.env.PATH, CARGO_TARGET_DIR: target };
  checked(cli, [...base, '--strict-capture'], { env: { ...env, SCIP_FIXTURE_MODE: 'empty' } });
  const artifacts = ['graph.json', 'graph.html', 'graph-export.json', 'GRAPH_REPORT.md'];
  const originals = artifacts.map(name => fs.readFileSync(path.join(out, name)));
  assert.equal(JSON.parse(originals[0]).capture_coverage.references_produced, true);
  // A previously produced valid index at the old conventional path must not be reused.
  fs.writeFileSync(path.join(out, 'index.scip'), Buffer.from([10, 0]));
  for (const mode of ['missing', 'invalid', 'fail']) {
    const strict = run(cli, [...base, '--strict-capture'], { env: { ...env, SCIP_FIXTURE_MODE: mode } });
    assert.notEqual(strict.status, 0, mode);
    assert.match(strict.stderr, /strict capture:.*references skipped/, mode);
    for (const [index, name] of artifacts.entries()) {
      assert.deepEqual(fs.readFileSync(path.join(out, name)), originals[index], name);
    }
  }
  const unavailableDriver = run(cli, [...base, '--strict-capture', '--driver-bin',
    path.join(scratch, 'missing-driver')], { env });
  assert.notEqual(unavailableDriver.status, 0);
  assert.match(unavailableDriver.stderr, /driver|missing-driver/);
  for (const [index, name] of artifacts.entries()) {
    assert.deepEqual(fs.readFileSync(path.join(out, name)), originals[index], name);
  }

  const bestEffort = [...base];
  bestEffort[bestEffort.indexOf(out)] = path.join(scratch, 'best-effort');
  checked(cli, bestEffort, { env: { ...env, SCIP_FIXTURE_MODE: 'missing' } });
  const partial = JSON.parse(fs.readFileSync(path.join(scratch, 'best-effort', 'graph.json'), 'utf8'));
  assert.equal(partial.capture_coverage.references, 'skipped');
  console.log('Installed analysis, replay, and strict-capture controls passed.');
} finally {
  fs.rmSync(scratch, { recursive: true, force: true });
}
