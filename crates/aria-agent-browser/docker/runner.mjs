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
 *     { "ok": true,  "data": { ..., "url": "..." }, "protocol": 1 }
 *     { "ok": false, "error": "...",                "protocol": 1 }
 *
 * `protocol` is the version of this file's answer format. The control plane
 * refuses to execute a runner that cannot prove a protocol it understands
 * (`RUNNER_PROTOCOL_MIN` in `crates/aria-agent-browser/src/engine.rs`), because
 * an image built before `data.url` existed cannot be re-checked after the page
 * may have moved. Keep the two constants in step.
 *
 * The address rule lives in `address-rules.json` (one table, shared with the
 * Rust gate through `crates/aria-agent-browser/tests/runner_rules.rs`); this
 * file implements no address logic of its own.
 *
 * Native engines (servo, gosub) only support navigate + extract; every other
 * op returns { "ok": false, "error": "unsupported ..." } so the Rust side maps
 * it to BrowserError::Unsupported instead of panicking.
 */

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import child_process from "node:child_process";
import dns from "node:dns";
import net from "node:net";

/** Protocol version this file speaks. Mirrors `RUNNER_PROTOCOL_MIN` in Rust. */
export const RUNNER_PROTOCOL = 1;

const RULES_URL = new URL("./address-rules.json", import.meta.url);

let cachedRules;

/**
 * Load and compile the shared rule table.
 *
 * `read` is injected so tests can answer without a file. A missing or
 * unparsable table **throws**: an empty rule set would silently mean "every
 * address is public", which is the one failure mode this table exists to
 * prevent.
 */
export function loadRules(read = (url) => readFileSync(url, "utf8")) {
  let raw;
  try {
    raw = read(RULES_URL);
  } catch (e) {
    throw new Error(`address rules are unreadable: ${e.message}`);
  }
  let table;
  try {
    table = JSON.parse(raw);
  } catch (e) {
    throw new Error(`address rules are not valid JSON: ${e.message}`);
  }
  const v4 = new net.BlockList();
  for (const entry of table.deny_v4 ?? []) {
    const [address, prefix] = splitCidr(entry, 32);
    v4.addSubnet(address, prefix, "ipv4");
  }
  const v6 = new net.BlockList();
  for (const entry of table.deny_v6 ?? []) {
    const [address, prefix] = splitCidr(entry, 128);
    v6.addSubnet(address, prefix, "ipv6");
  }
  // `Ipv6Addr::to_ipv4` folds `::ffff:a.b.c.d` (mapped) and `::a.b.c.d`
  // (compatible) into an IPv4 address, so the same v4 rules must judge them.
  // Expressing the fold as IPv6 subnets (96 + the IPv4 prefix) means the check
  // works for any textual spelling the URL parser or `page.url()` produces.
  const folded = table.fold_ipv4_mapped ? new net.BlockList() : null;
  if (folded) {
    for (const entry of table.deny_v4 ?? []) {
      const [address, prefix] = splitCidr(entry, 32);
      folded.addSubnet(`::ffff:${address}`, 96 + prefix, "ipv6");
      folded.addSubnet(`::${address}`, 96 + prefix, "ipv6");
    }
  }
  return { v4, v6, folded, version: table.version ?? 0 };
}

function splitCidr(entry, defaultPrefix) {
  const text = String(entry).trim();
  const slash = text.lastIndexOf("/");
  if (slash < 0) return [text, defaultPrefix];
  return [text.slice(0, slash), Number(text.slice(slash + 1))];
}

function rules() {
  cachedRules ??= loadRules();
  return cachedRules;
}

/**
 * May a request be sent to this literal address?
 *
 * `net.isIP` returns 0 for anything that is not an address, which is a
 * refusal: the caller resolves names separately.
 */
export function isPublicAddress(address, table = rules()) {
  const kind = net.isIP(address);
  if (kind === 4) return !table.v4.check(address, "ipv4");
  if (kind === 6) {
    if (table.folded && table.folded.check(address, "ipv6")) return false;
    return !table.v6.check(address, "ipv6");
  }
  return false;
}

/** Strip the brackets a URL keeps around an IPv6 literal. */
function bareHost(hostname) {
  const host = hostname.toLowerCase().replace(/\.$/, "");
  if (host.startsWith("[") && host.endsWith("]")) return host.slice(1, -1);
  return host;
}

/**
 * Is this page URL one whose content may reach the model?
 *
 * The control plane already vetted the target it was handed; this re-check
 * exists because a page can leave that URL through `evaluate`, a click or a
 * form submit. The spelling rules mirror `is_public_url` (public scheme, no
 * userinfo, no single-label or `.local`-style host) and the address rule is the
 * shared table, so the two layers cannot disagree.
 *
 * `lookup` is injected (`dns.lookup` in production) and must resolve to
 * `[{ address }]`. A name with **any** non-public answer is refused: the control
 * plane keeps the public answers for dialling, but a page that may have
 * connected to the private one must not report its content here.
 */
export async function isPublicTarget(url, { table = rules(), lookup = dnsLookup } = {}) {
  let parsed;
  try {
    parsed = new URL(url);
  } catch {
    return false;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
  if (parsed.username || parsed.password) return false;
  const host = bareHost(parsed.hostname);
  if (!host || host.includes("%")) return false;
  if (host === "localhost" || host.endsWith(".localhost")) return false;
  if (host.endsWith(".local") || host.endsWith(".internal") || host.endsWith(".home.arpa")) {
    return false;
  }
  if (net.isIP(host)) return isPublicAddress(host, table);
  // A single label never names a public host (`intranet`, `metadata`).
  if (!host.includes(".")) return false;
  let addresses;
  try {
    addresses = await lookup(host);
  } catch {
    return false;
  }
  return addresses.length > 0 && addresses.every((a) => isPublicAddress(a.address, table));
}

function dnsLookup(host) {
  return new Promise((resolve, reject) => {
    dns.lookup(host, { all: true }, (err, addrs) => (err ? reject(err) : resolve(addrs ?? [])));
  });
}

/** `null` when the page may be reported, otherwise the refusal to send back. */
export async function denialFor(pageUrl, deps) {
  if (await isPublicTarget(pageUrl, deps)) return null;
  return { ok: false, error: `refusing non-public page URL: ${pageUrl}` };
}

function pageResult(page, data) {
  return { ok: true, data: { ...data, url: page.url() } };
}

async function loadPlaywright() {
  try {
    return await import("playwright");
  } catch {
    return {};
  }
}

async function runPlaywright(engine, op, deps) {
  const playwright = deps.playwright ?? (await loadPlaywright());
  const { chromium, firefox } = playwright;
  if (!chromium && !firefox) {
    return { ok: false, error: "playwright is not installed in this image" };
  }
  let browserType = chromium;
  const launchOpts = { args: [] };
  if (engine === "camoufox") {
    try {
      // camoufox ships a playwright-compatible launcher.
      const camoufox = await import("camoufox");
      if (camoufox && camoufox.launch) {
        return runWithLauncher(() => camoufox.launch(launchOpts), op, deps);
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
  if (!browserType) {
    return { ok: false, error: "playwright is not installed in this image" };
  }
  return runWithLauncher(() => browserType.launch(launchOpts), op, deps);
}

async function runWithLauncher(launchFn, op, deps) {
  let browser;
  try {
    browser = await launchFn();
  } catch (e) {
    return { ok: false, error: `launch failed: ${e.message}` };
  }
  try {
    const page = await browser.newPage();
    return await dispatch(page, op, deps);
  } catch (e) {
    return { ok: false, error: e.message };
  } finally {
    await browser.close().catch(() => {});
  }
}

async function dispatch(page, op, deps) {
  switch (op.op) {
    case "navigate": {
      if (!op.url) return { ok: false, error: "unsupported: navigate requires url" };
      await page.goto(op.url, { waitUntil: "load", timeout: 30000 });
      const denial = await denialFor(page.url(), deps);
      if (denial) return denial;
      return pageResult(page, { title: await page.title() });
    }
    case "extract": {
      const denial = await denialFor(page.url(), deps);
      if (denial) return denial;
      const text = await page.evaluate(() => document.body?.innerText || "");
      const html = await page.content();
      return pageResult(page, { title: await page.title(), text, html });
    }
    case "click": {
      if (!op.selector) return { ok: false, error: "unsupported: click requires selector" };
      await page.click(op.selector, { timeout: 10000 });
      const denial = await denialFor(page.url(), deps);
      if (denial) return denial;
      return pageResult(page, { title: await page.title() });
    }
    case "fill": {
      if (!op.selector || op.text === undefined)
        return { ok: false, error: "unsupported: fill requires selector + text" };
      await page.fill(op.selector, op.text);
      const denial = await denialFor(page.url(), deps);
      if (denial) return denial;
      return pageResult(page, {});
    }
    case "screenshot": {
      const denial = await denialFor(page.url(), deps);
      if (denial) return denial;
      const buf = await page.screenshot({ type: "png" });
      return pageResult(page, { screenshot: buf.toString("base64") });
    }
    case "evaluate": {
      if (!op.js) return { ok: false, error: "unsupported: evaluate requires js" };
      const value = await page.evaluate(op.js);
      const denial = await denialFor(page.url(), deps);
      if (denial) return denial;
      return pageResult(page, { value });
    }
    case "solve_captcha": {
      // Hook for the playwright-captcha integration. Returns a no-op result when
      // the integration is not wired up so the agent can still proceed.
      const denial = await denialFor(page.url(), deps);
      if (denial) return denial;
      try {
        const cap = await import("playwright-captcha");
        if (cap && typeof cap.solve === "function") {
          const res = await cap.solve(page);
          return pageResult(page, { solved: true, detail: res });
        }
      } catch {
        /* integration absent */
      }
      return pageResult(page, { solved: false, detail: "no captcha solver configured" });
    }
    default:
      return { ok: false, error: `unsupported op: ${op.op}` };
  }
}

/**
 * `argv` for a native engine, or `null` when the op is not supported.
 *
 * The URL is one argv element, never interpolated into a shell string: it comes
 * from the model, and `execSync("bin " + url)` would hand it a command line.
 */
export function nativeArgs(engine, op) {
  const bin = engine === "gosub" ? "gosub" : "servo";
  if (op.op === "navigate") return op.url ? [bin, op.url] : null;
  if (op.op === "extract") return [bin, "--dump"];
  return null;
}

function runNative(engine, op, execFile = child_process.execFileSync) {
  const argv = nativeArgs(engine, op);
  if (!argv) return { ok: false, error: `unsupported op ${op.op} for ${engine}` };
  try {
    const out = execFile(argv[0], argv.slice(1), { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] });
    if (op.op === "navigate") return { ok: true, data: { title: op.url, url: op.url } };
    return { ok: true, data: { text: out ?? "" } };
  } catch (e) {
    return { ok: false, error: `${engine} failed: ${e.message}` };
  }
}

/**
 * Answer one parsed request. Exported so the unit tests exercise the same
 * dispatch the container runs.
 */
export async function answer(request, deps = {}) {
  if (!request || typeof request !== "object") {
    return { ok: false, error: "missing request argument" };
  }
  const { engine, op } = request;
  if (!op || typeof op !== "object") return { ok: false, error: "missing op" };
  // The handshake: answer without loading a browser, so it also works in
  // images where playwright is absent.
  if (op.op === "version") return { ok: true, data: {} };
  if (engine === "servo" || engine === "gosub") {
    return runNative(engine, op, deps.execFile);
  }
  return runPlaywright(engine, op, deps);
}

/** Attach the protocol version to a result, in one place. */
export function withProtocol(result) {
  return { ...result, protocol: RUNNER_PROTOCOL };
}

export function emit(result, write = (text) => process.stdout.write(text)) {
  write(JSON.stringify(withProtocol(result)) + "\n");
}

/** `true` when this file is the process entry point (not an import). */
export function isMain(moduleUrl, argv1) {
  if (!argv1) return false;
  try {
    return fileURLToPath(moduleUrl) === argv1;
  } catch {
    return false;
  }
}

export async function main(argv, write) {
  const raw = argv[2];
  if (!raw) {
    emit({ ok: false, error: "missing request argument" }, write);
    return;
  }
  let request;
  try {
    request = JSON.parse(raw);
  } catch (e) {
    emit({ ok: false, error: `runner error: ${e.message}` }, write);
    return;
  }
  try {
    emit(await answer(request), write);
  } catch (e) {
    emit({ ok: false, error: `runner error: ${e.message}` }, write);
  }
}

if (isMain(import.meta.url, process.argv[1])) {
  await main(process.argv);
}
