import assert from 'node:assert/strict';
import { readFile, readdir } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, join, normalize, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

// Times Python programs in Chromium on one engine build.
//   node bench.mjs <dist dir> <release dir> [site-packages dir]
// <release dir> stands in for the runtime's directory on the CDN (python.wasm,
// python-stdlib.tar.gz, packages/), so no run pays for the network and a runtime can be
// tried before it is published. Files under [site-packages dir] are mounted for the
// packages named in PACKAGES. Prints one JSON object.
//   INSTALL=1   let the engine install what a program imports
//   REAL_CDN=1  fetch from the CDN itself
assert.ok(process.env.PLAYWRIGHT_MODULE, 'Set PLAYWRIGHT_MODULE to an installed Playwright module');
const { chromium } = await import(pathToFileURL(resolve(process.env.PLAYWRIGHT_MODULE)).href);
const [dist, release, site] = process.argv.slice(2);
assert.ok(dist && release);
const CDN = 'https://cdn.yousefabuhashem.com/python/3.15.2-glassjar2/';
const SITE = '/usr/local/lib/python3.15/site-packages';

async function walk(directory, prefix = '') {
  const found = [];
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    if (entry.name === 'tests' || (entry.name === '__pycache__' && !process.env.KEEP_PYC) || entry.name.endsWith('.pyi')) continue;
    const name = prefix + entry.name;
    if (entry.isDirectory()) found.push(...(await walk(join(directory, entry.name), name + '/')));
    else found.push(name);
  }
  return found;
}
const packages = (process.env.PACKAGES ?? 'numpy').split(',');
const siteFiles = [];
if (site) for (const name of packages) siteFiles.push(...(await walk(join(site, name), name + '/')));

const html = `<script type="module">
import { Engine } from '/dist/glassjar.js';
const engine = await Engine.create('python', { wasmUrl: '/dist/engine_bg.wasm'${process.env.INSTALL ? ', python: { packages: true, onPackageStatus: (s) => console.log(s.kind, s.message) }' : ''} });
const decoder = new TextDecoder();
let stdout = '', stderr = '';
engine.stdout.on('data', (b) => (stdout += decoder.decode(b)));
engine.stderr.on('data', (b) => (stderr += decoder.decode(b)));
let mounted = {};
window.mount = async (names, root) => {
  const started = performance.now();
  let bytes = 0;
  // In batches: thousands of fetches at once fail.
  for (let at = 0; at < names.length; at += 64)
    await Promise.all(names.slice(at, at + 64).map(async (name) => {
      const data = new Uint8Array(await (await fetch('/site/' + name)).arrayBuffer());
      bytes += data.length;
      mounted[root + '/' + name] = data;
    }));
  return { files: names.length, bytes, ms: performance.now() - started };
};
window.run = async (files, env, debug) => {
  stdout = ''; stderr = '';
  engine.debugger.enabled = !!debug;
  engine.fs = files;
  engine.binaryFiles = mounted;
  engine.program = { env };
  const started = performance.now();
  const result = await engine.run();
  return { ms: performance.now() - started, stdout, stderr, exitCode: result.exitCode, type: result.type, error: result.error?.message };
};
window.ready = true;
</script>`;
const types = { '.js': 'text/javascript', '.wasm': 'application/wasm' };
const roots = { '/dist/': dist, '/site/': site };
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
const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];
const report = { dist, browser: browser.version() };
try {
  const context = await browser.newContext();
  if (!process.env.REAL_CDN) await context.route(CDN + '**', async (route) => {
    await route.fulfill({
      body: await readFile(join(release, route.request().url().slice(CDN.length))),
      headers: { 'Access-Control-Allow-Origin': '*', 'Cross-Origin-Resource-Policy': 'cross-origin', 'Content-Type': 'application/octet-stream' }
    });
  });
  const page = await context.newPage();
  page.on('console', (message) => process.env.VERBOSE && console.error('[page]', message.text()));
  await page.goto(origin + '/');
  await page.waitForFunction(() => window.ready, null, { timeout: 120_000 });
  const env = JSON.parse(process.env.GUEST_ENV ?? '{}');
  const run = async (source, debug = false) => {
    const result = await page.evaluate(([files, env, debug]) => window.run(files, env, debug), [{ 'main.py': source }, env, debug]);
    if (result.exitCode !== 0) throw new Error(`exit ${result.exitCode} ${result.type} ${result.error ?? ''}\n${result.stdout}\n${result.stderr}`);
    return result;
  };
  const only = process.env.ONLY?.split(',');
  const timed = async (name, source, repeats = 5, debug = false) => {
    if (only && !only.includes(name)) return;
    try {
      const first = await run(source, debug);
      const rest = [];
      for (let i = 0; i < repeats; i++) rest.push((await run(source, debug)).ms);
      if (process.env.SHOW) console.error(first.stdout + first.stderr);
      report[name] = { first: Math.round(first.ms), warm: Math.round(median(rest)), output: first.stdout.trim().split('\n').slice(-3).join(' | ') };
    } catch (error) {
      report[name] = { error: String(error.message).slice(0, 1500) };
    }
  };

  if (process.env.SOURCE && siteFiles.length) report.mount = await page.evaluate(([names, root]) => window.mount(names, root), [siteFiles, SITE]);
  if (process.env.SOURCE) await timed('custom', process.env.SOURCE, Number(process.env.REPEATS ?? 5));
  await timed('hello', 'import sys\nprint("hello", sys.version.split()[0], sys.platform)');
  await timed('sleep', 'import time, select\ntime.sleep(0)\ntime.sleep(0.01)\nprint(select.select([], [], [], 0))', 1);
  await timed('loop', 'total = 0\nfor i in range(2_000_000): total += i * i % 7\nprint(total)', 3);
  await timed('calls', 'def fib(n): return n if n < 2 else fib(n - 1) + fib(n - 2)\nprint(fib(27))', 3);
  await timed('data', 'words = {}\nfor i in range(300_000): words[str(i % 5000)] = words.get(str(i % 5000), 0) + 1\nprint(len(",".join(sorted(words))))', 3);
  await timed('clock', 'import time\na, b = time.perf_counter(), time.time()\nfor i in range(1_000_000): pass\nprint(f"perf_counter={(time.perf_counter() - a) * 1000:.0f}ms time={(time.time() - b) * 1000:.0f}ms")', 1);
  // The debugger on, no breakpoints: the Python bridge (sys.monitoring) runs the program.
  await timed('debug_loop', 'total = 0\nfor i in range(200_000): total += i * i % 7\nprint(total)', 3, true);
  await timed('stdlib', 'import json, re, decimal, sqlite3, zlib, datetime, collections, dataclasses, pathlib, random\nprint(len(zlib.compress(json.dumps(list(range(1000))).encode())), sqlite3.connect(":memory:").execute("select 6*7").fetchone())');
  if (site && packages.includes('nativepkg')) {
    report.mount = await page.evaluate(([names, root]) => window.mount(names, root), [siteFiles, SITE]);
    await timed('native', [
      'import time',
      'from nativepkg import fastsum, xxlimited',
      'n = 2_000_000',
      't = time.perf_counter(); c = fastsum.sum_squares_mod(n, 7); tc = time.perf_counter() - t',
      't = time.perf_counter(); p = sum(i * i % 7 for i in range(n)); tp = time.perf_counter() - t',
      'assert c == p',
      'x = xxlimited.Xxo(); x.demo_attr = 5',
      'print(fastsum.__file__.split("/")[-1], f"C {tc * 1000:.1f} ms, Python {tp * 1000:.0f} ms", fastsum.norm([3.0, 8.0, 0.0, 0.0]), fastsum.apply(lambda v: v * 2, 21), xxlimited.foo(2, 3), x.demo_attr)'
    ].join('\n'), 3);
  }
  if (site && packages.includes('numpy')) {
    report.mount = await page.evaluate(([names, root]) => window.mount(names, root), [siteFiles, SITE]);
    await timed('hello_with_packages_mounted', 'print("hello")');
    await timed('numpy_import', 'import numpy as np\nprint(np.__version__)', 3);
    await timed('numpy_work', [
      'import numpy as np',
      'a = np.arange(250_000, dtype=np.float64).reshape(500, 500)',
      'b = a @ a.T',
      'values, _ = np.linalg.eigh(b[:60, :60])',
      'print(float(b[1, 1]), np.sort(np.array([3, 1, 2])).tolist(), round(float(values[-1]) / 1e9, 3))'
    ].join('\n'), 3);
    if (packages.includes('pandas'))
      await timed('pandas', [
        'import pandas as pd',
        'frame = pd.DataFrame({"k": [i % 10 for i in range(100_000)], "v": range(100_000)})',
        'print(pd.__version__, frame.groupby("k").v.sum().tolist()[:3])'
      ].join('\n'), 2);
  }
} finally {
  await browser.close();
  server.close();
}
console.log(JSON.stringify(report, null, 2));
