#!/usr/bin/env node
/*
 * Universal browser runner for the aria agent browser sandbox.
 *
 * Invoked by `BrowserSandbox` as:
 *     node /runner/runner.mjs '<BrowserRequest JSON>'
 *
 * where BrowserRequest = { "engine": "chromium"|"camoufox"|"lightpanda"|
 *                          "obscura"|"servo"|"gosub",
 *                          "op": { "op": "navigate", "url": "..." }, ... }
 *
 * It writes a single JSON line to stdout:
 *     { "ok": true, "data": { ... } }            on success
 *     { "ok": false, "error": "..." }            on failure
 *
 * Native engines (servo, gosub) only support navigate + extract; every other
 * op returns { "ok": false, "error": "unsupported ..." } so the Rust side maps
 * it to BrowserError::Unsupported instead of panicking.
 */

const { chromium, firefox } = (() => {
  try {
    return require("playwright");
  } catch {
    return {};
  }
})();

const child_process = require("child_process");
const dns = require("dns");
const net = require("net");

function send(result) {
  process.stdout.write(JSON.stringify(result) + "\n");
}

// The control plane checks the URL it was handed and the address that name
// resolves to before the container starts. A page can still leave that URL via
// `location` in evaluate, a click or a form submit, so every op re-checks the
// page it actually ended on. Keep the address rules in step with
// `core/src/seams/web.rs::is_public_ip`.
function isPublicAddress(addr) {
  const kind = net.isIP(addr);
  if (kind === 4) {
    const b = addr.split(".").map(Number);
    if (b[0] === 0 || b[0] === 10 || b[0] === 127) return false;
    if (b[0] === 169 && b[1] === 254) return false;
    if (b[0] === 172 && b[1] >= 16 && b[1] <= 31) return false;
    if (b[0] === 192 && b[1] === 168) return false;
    if (b[0] === 100 && b[1] >= 64 && b[1] <= 127) return false;
    if (b[0] === 192 && b[1] === 0 && b[2] === 0) return false;
    if (b[0] === 198 && (b[1] === 18 || b[1] === 19)) return false;
    return b[0] < 224;
  }
  if (kind === 6) {
    const v6 = addr.toLowerCase();
    const mapped = v6.match(/^::ffff:(\d+\.\d+\.\d+\.\d+)$/);
    if (mapped) return isPublicAddress(mapped[1]);
    if (v6 === "::" || v6 === "::1") return false;
    if (/^(fc|fd|fe[89ab])/.test(v6)) return false;
    if (v6.startsWith("64:ff9b::") || v6.startsWith("2002:")) return false;
    return true;
  }
  return false;
}

async function isPublicTarget(url) {
  let parsed;
  try {
    parsed = new URL(url);
  } catch {
    return false;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
  if (parsed.username || parsed.password) return false;
  const host = parsed.hostname.toLowerCase().replace(/\.$/, "");
  if (!host) return false;
  if (host === "localhost" || host.endsWith(".localhost")) return false;
  if (net.isIP(host)) return isPublicAddress(host);
  const addresses = await new Promise((resolve) => {
    dns.lookup(host, { all: true }, (err, addrs) => resolve(err ? [] : addrs || []));
  });
  return addresses.length > 0 && addresses.some((a) => isPublicAddress(a.address));
}

async function denialFor(page) {
  const url = page.url();
  if (await isPublicTarget(url)) return null;
  return { ok: false, error: `refusing non-public page URL: ${url}` };
}

async function pageResult(page, data) {
  return { ok: true, data: { ...data, url: page.url() } };
}

async function runPlaywright(engine, op) {
  // Select a browser type and launch options per engine.
  let browserType = chromium;
  const launchOpts = { args: [] };
  if (engine === "camoufox") {
    try {
      // camoufox ships a playwright-compatible launcher.
      const camoufox = require("camoufox");
      if (camoufox && camoufox.launch) {
        return runWithLauncher(() => camoufox.launch(launchOpts), op);
      }
    } catch {
      // Fall back to Firefox if camoufox isn't installed.
    }
    browserType = firefox;
  } else if (engine === "obscura") {
    // Stealth / anti-bot fingerprinting mitigations.
    launchOpts.args.push(
      "--disable-blink-features=AutomationControlled",
      "--no-sandbox",
      "--disable-dev-shm-usage"
    );
  } else if (engine === "lightpanda") {
    // Lightpanda exposes a Playwright-compatible protocol; drive via chromium.
    // (Set BROWSER_BIN to the lightpanda binary to use it directly.)
    if (process.env.BROWSER_BIN) {
      launchOpts.executablePath = process.env.BROWSER_BIN;
    }
  }
  return runWithLauncher(() => browserType.launch(launchOpts), op);
}

async function runWithLauncher(launchFn, op) {
  let browser;
  try {
    browser = await launchFn();
  } catch (e) {
    return { ok: false, error: `launch failed: ${e.message}` };
  }
  try {
    const page = await browser.newPage();
    return await dispatch(page, op);
  } catch (e) {
    return { ok: false, error: e.message };
  } finally {
    await browser.close().catch(() => {});
  }
}

async function dispatch(page, op) {
  switch (op.op) {
    case "navigate": {
      if (!op.url) return { ok: false, error: "unsupported: navigate requires url" };
      await page.goto(op.url, { waitUntil: "load", timeout: 30000 });
      const denial = await denialFor(page);
      if (denial) return denial;
      return pageResult(page, { title: await page.title() });
    }
    case "extract": {
      const denial = await denialFor(page);
      if (denial) return denial;
      const text = await page.evaluate(() => document.body?.innerText || "");
      const html = await page.content();
      return pageResult(page, { title: await page.title(), text, html });
    }
    case "click": {
      if (!op.selector) return { ok: false, error: "unsupported: click requires selector" };
      await page.click(op.selector, { timeout: 10000 });
      const denial = await denialFor(page);
      if (denial) return denial;
      return pageResult(page, { title: await page.title() });
    }
    case "fill": {
      if (!op.selector || op.text === undefined)
        return { ok: false, error: "unsupported: fill requires selector + text" };
      await page.fill(op.selector, op.text);
      const denial = await denialFor(page);
      if (denial) return denial;
      return pageResult(page, {});
    }
    case "screenshot": {
      const denial = await denialFor(page);
      if (denial) return denial;
      const buf = await page.screenshot({ type: "png" });
      return pageResult(page, { screenshot: buf.toString("base64") });
    }
    case "evaluate": {
      if (!op.js) return { ok: false, error: "unsupported: evaluate requires js" };
      const value = await page.evaluate(op.js);
      const denial = await denialFor(page);
      if (denial) return denial;
      return pageResult(page, { value });
    }
    case "solve_captcha": {
      // Hook for the playwright-captcha integration. Returns a no-op result when
      // the integration is not wired up so the agent can still proceed.
      try {
        const cap = require("playwright-captcha");
        if (cap && typeof cap.solve === "function") {
          const res = await cap.solve(page);
          const denial = await denialFor(page);
          if (denial) return denial;
          return pageResult(page, { solved: true, detail: res });
        }
      } catch {
        /* integration absent */
      }
      const denial = await denialFor(page);
      if (denial) return denial;
      return pageResult(page, { solved: false, detail: "no captcha solver configured" });
    }
    default:
      return { ok: false, error: `unsupported op: ${op.op}` };
  }
}

async function runNative(engine, op) {
  // Servo / Gosub are driven through their headless CLI for navigate + extract.
  const bin = engine === "gosub" ? "gosub" : "servo";
  if (op.op === "navigate") {
    if (!op.url) return { ok: false, error: "unsupported: navigate requires url" };
    child_process.execSync(`${bin} ${JSON.stringify(op.url)}`, { stdio: "ignore" });
    return { ok: true, data: { title: op.url, url: op.url } };
  }
  if (op.op === "extract") {
    const out = child_process
      .execSync(`${bin} --dump`, { encoding: "utf8" })
      .catch(() => "");
    return { ok: true, data: { text: out } };
  }
  return { ok: false, error: `unsupported op ${op.op} for ${engine}` };
}

(async () => {
  try {
    const raw = process.argv[2];
    if (!raw) {
      send({ ok: false, error: "missing request argument" });
      return;
    }
    const req = JSON.parse(raw);
    const { engine, op } = req;
    if (engine === "servo" || engine === "gosub") {
      send(await runNative(engine, op || {}));
      return;
    }
    if (!chromium && !firefox) {
      send({ ok: false, error: "playwright is not installed in this image" });
      return;
    }
    send(await runPlaywright(engine, op || {}));
  } catch (e) {
    send({ ok: false, error: `runner error: ${e.message}` });
  }
})();
