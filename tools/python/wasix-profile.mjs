import assert from 'node:assert/strict';
import { readFile, readdir, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, join, normalize, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

// Experiment: CPU-profile the engine's worker while it runs one Python program many times.
//   node wasix-profile.mjs <dist dir> <ours|wasix> <runtime dir> [out.cpuprofile]
// Prints the functions with the most self time, and total time under a few named roots.
assert.ok(process.env.PLAYWRIGHT_MODULE, 'Set PLAYWRIGHT_MODULE to an installed Playwright module');
const { chromium } = await import(pathToFileURL(resolve(process.env.PLAYWRIGHT_MODULE)).href);
const [dist, mode, runtime, out] = process.argv.slice(2);
const CDN = 'https://cdn.yousefabuhashem.com/python/3.15.2-glassjar1/';
const source = process.env.SOURCE ?? 'print("hi")';
const runs = Number(process.env.RUNS ?? 30);

const html = `<script type="module">
import { Engine } from '/dist/glassjar.js';
const engine = await Engine.create('python', { wasmUrl: '/dist/engine_bg.wasm' });
engine.debugger.enabled = false;
let mounted = {};
window.mount = async (names, root) => {
  await Promise.all(names.map(async (name) => (mounted[root + '/' + name] = new Uint8Array(await (await fetch('/site/' + name)).arrayBuffer()))));
};
window.run = async (files, env) => {
  engine.fs = files;
  engine.binaryFiles = mounted;
  engine.program = { env };
  const started = performance.now();
  const result = await engine.run();
  return { ms: performance.now() - started, exitCode: result.exitCode, error: result.error?.message };
};
window.ready = true;
</script>`;
const types = { '.js': 'text/javascript', '.wasm': 'application/wasm' };
const roots = { '/dist/': dist, '/runtime/': runtime, '/site/': process.env.SITE_DIR };
const server = createServer(async (request, response) => {
  response.setHeader('Cross-Origin-Opener-Policy', 'same-origin');
  response.setHeader('Cross-Origin-Embedder-Policy', 'require-corp');
  const path = decodeURIComponent(new URL(request.url, 'http://x').pathname);
  if (path === '/') return response.setHeader('Content-Type', 'text/html'), response.end(html);
  const root = Object.keys(roots).find((r) => path.startsWith(r) && roots[r]);
  if (!root) return response.writeHead(404).end();
  try {
    const file = join(roots[root], normalize(path.slice(root.length)).replace(/^(\.\.[/\\])+/, ''));
    response.setHeader('Content-Type', types[extname(file)] ?? 'application/octet-stream');
    response.end(await readFile(file));
  } catch {
    response.writeHead(404).end();
  }
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const origin = `http://127.0.0.1:${server.address().port}`;
const browser = await chromium.launch(process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : {});
try {
  const context = await browser.newContext();
  await context.route(CDN + '**', async (route) => {
    await route.fulfill({
      body: await readFile(join(runtime, 'ours-' + route.request().url().slice(CDN.length))),
      headers: { 'Access-Control-Allow-Origin': '*', 'Cross-Origin-Resource-Policy': 'cross-origin' }
    });
  });
  const page = await context.newPage();
  const cdp = await context.newCDPSession(page);
  // Workers are child targets; talk to each through the parent session.
  const workers = new Map();
  let nextId = 1;
  const pending = new Map();
  const send = (sessionId, method, params = {}) =>
    new Promise((done) => {
      const id = nextId++;
      pending.set(id, done);
      cdp.send('Target.sendMessageToTarget', { sessionId, message: JSON.stringify({ id, method, params }) }).catch(() => done(null));
    });
  cdp.on('Target.receivedMessageFromTarget', ({ message }) => {
    const parsed = JSON.parse(message);
    if (parsed.id && pending.has(parsed.id)) pending.get(parsed.id)(parsed.result), pending.delete(parsed.id);
  });
  cdp.on('Target.attachedToTarget', async ({ sessionId, targetInfo }) => {
    if (targetInfo.type !== 'worker') return;
    workers.set(sessionId, targetInfo.url);
    await send(sessionId, 'Profiler.enable');
    await send(sessionId, 'Profiler.setSamplingInterval', { interval: 50 });
    await send(sessionId, 'Profiler.start');
  });
  await cdp.send('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: false });
  await page.goto(origin + '/');
  await page.waitForFunction(() => window.ready, null, { timeout: 120_000 });
  const env = mode === 'wasix'
    ? { GLASSJAR_PYTHON_WASM: origin + '/runtime/' + (process.env.WASIX_WASM ?? 'python.wasm'), GLASSJAR_PYTHON_STDLIB: origin + '/runtime/' + (process.env.WASIX_STDLIB ?? 'python-stdlib.tar.gz'), GLASSJAR_PYTHON_SITE: '/usr/local/lib/python3.13/site-packages' }
    : mode === 'dyn'
      ? { GLASSJAR_PYTHON_WASM: origin + '/runtime/' + (process.env.DYN_WASM ?? 'python-dyn.wasm'), GLASSJAR_PYTHON_STDLIB: origin + '/runtime/python-dyn-stdlib.tar.gz', GLASSJAR_PYTHON_SITE: '/usr/local/lib/python3.15/site-packages' }
      : {};
  if (process.env.SITE_DIR) {
    // Mount every file of the packages named in PACKAGES under site-packages.
    const walk = async (directory, prefix) => (await Promise.all((await readdir(directory, { withFileTypes: true }))
      .filter((e) => e.name !== 'tests' && !e.name.endsWith('.pyi'))
      .map((e) => e.isDirectory() ? walk(join(directory, e.name), prefix + e.name + '/') : [prefix + e.name]))).flat();
    const names = (await Promise.all((process.env.PACKAGES ?? 'numpy').split(',').map((name) => walk(join(process.env.SITE_DIR, name), name + '/')))).flat();
    await page.evaluate(([names, root]) => window.mount(names, root), [names, env.GLASSJAR_PYTHON_SITE]);
  }
  Object.assign(env, JSON.parse(process.env.GUEST_ENV ?? '{}'));
  const times = [];
  for (let i = 0; i < runs; i++) {
    const result = await page.evaluate(([files, env]) => window.run(files, env), [{ 'main.py': source }, env]);
    assert.equal(result.exitCode, 0, result.error);
    times.push(result.ms);
  }
  console.log(`${mode}: ${runs} runs, median ${times.sort((a, b) => a - b)[runs >> 1].toFixed(1)} ms, ${workers.size} worker(s)`);
  for (const [sessionId] of workers) {
    const result = await Promise.race([send(sessionId, 'Profiler.stop'), new Promise((r) => setTimeout(() => r(null), 5000))]);
    if (!result?.profile) continue;
    const { nodes, samples, timeDeltas } = result.profile;
    if (out) await writeFile(out, JSON.stringify(result.profile));
    const byId = new Map(nodes.map((n) => [n.id, n]));
    const parent = new Map();
    for (const node of nodes) for (const child of node.children ?? []) parent.set(child, node.id);
    const self = new Map();
    samples.forEach((id, i) => self.set(id, (self.get(id) ?? 0) + (timeDeltas[i] ?? 0) / 1000));
    const label = (n) => n.callFrame.functionName || `(anonymous ${n.callFrame.url.split('/').pop()}:${n.callFrame.lineNumber})`;
    // Self time by function name, per run.
    const bySelf = new Map();
    const byTotal = new Map();
    for (const [id, ms] of self) {
      const name = label(byId.get(id));
      bySelf.set(name, (bySelf.get(name) ?? 0) + ms);
      const seen = new Set();
      for (let at = id; at !== undefined; at = parent.get(at)) {
        const ancestor = label(byId.get(at));
        if (seen.has(ancestor)) continue;
        seen.add(ancestor);
        byTotal.set(ancestor, (byTotal.get(ancestor) ?? 0) + ms);
      }
    }
    const top = (map, count) => [...map].sort((a, b) => b[1] - a[1]).slice(0, count);
    const show = (name) => name.length > 110 ? name.slice(0, 107) + '...' : name;
    console.log('\nself time, ms per run:');
    for (const [name, ms] of top(bySelf, Number(process.env.TOP ?? 30))) console.log(`${(ms / runs).toFixed(2).padStart(8)}  ${show(name)}`);
    console.log('\ntotal time (including callees), ms per run:');
    for (const [name, ms] of top(byTotal, Number(process.env.TOP ?? 30))) console.log(`${(ms / runs).toFixed(2).padStart(8)}  ${show(name)}`);
  }
} finally {
  await browser.close();
  server.close();
}
