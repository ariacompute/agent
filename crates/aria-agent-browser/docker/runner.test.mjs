// Unit tests for `runner.mjs` (node --test; zero dependencies).
//
// Two things are pinned here:
//   * the answer format the control plane refuses to guess at (protocol
//     version, the `version` handshake, error shapes), and
//   * the address rule, against the **same corpus** the Rust test
//     (`crates/aria-agent-browser/tests/runner_rules.rs`) feeds to
//     `agent_core::seams::is_public_ip`. One corpus, two languages: neither
//     side can drift without a red test.

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import {
  RUNNER_PROTOCOL,
  answer,
  denialFor,
  emit,
  isMain,
  isPublicAddress,
  isPublicTarget,
  loadRules,
  nativeArgs,
  withProtocol,
} from "./runner.mjs";

const corpus = JSON.parse(
  readFileSync(new URL("./address-corpus.json", import.meta.url), "utf8")
);

const rules = loadRules();

test("every corpus address is judged exactly like the Rust gate", () => {
  for (const { addr, public: expected } of corpus) {
    assert.equal(
      isPublicAddress(addr, rules),
      expected,
      `${addr} must be ${expected ? "public" : "non-public"}`
    );
  }
});

test("the corpus covers both families and the folded spellings", () => {
  const addresses = corpus.map((entry) => entry.addr);
  assert.ok(addresses.some((a) => a.includes(":")), "IPv6 must be covered");
  assert.ok(addresses.some((a) => !a.includes(":")), "IPv4 must be covered");
  // The two spellings that were the runner's own divergence in v11 F3.
  assert.ok(addresses.includes("::ffff:7f00:1"));
  assert.ok(addresses.includes("::127.0.0.1"));
});

test("address rules are mandatory and fail closed", () => {
  assert.throws(() => loadRules(() => {
    throw new Error("ENOENT");
  }), /unreadable/);
  assert.throws(() => loadRules(() => "{not json"), /not valid JSON/);
  assert.equal(isPublicAddress("not-an-address", rules), false);
});

test("the protocol version is on every answer", () => {
  const answerLine = JSON.parse(JSON.stringify(withProtocol({ ok: true })));
  assert.equal(answerLine.protocol, RUNNER_PROTOCOL);
  assert.equal(RUNNER_PROTOCOL >= 1, true, "the control plane requires >= 1");

  let written = "";
  emit({ ok: false, error: "boom" }, (text) => {
    written += text;
  });
  const parsed = JSON.parse(written);
  assert.equal(parsed.protocol, RUNNER_PROTOCOL);
  assert.equal(parsed.ok, false);
  assert.ok(written.endsWith("\n"), "one line, newline terminated");
});

test("the version op answers without a browser", async () => {
  const result = await answer(
    { engine: "chromium", op: { op: "version" } },
    {
      playwright: {},
      // Any real page work would need this; a version probe must not touch it.
      execFile: () => {
        throw new Error("the version probe must not run a command");
      },
    }
  );
  assert.deepEqual(result, { ok: true, data: {} });
});

test("an image without playwright degrades to a readable error", async () => {
  const result = await answer(
    { engine: "chromium", op: { op: "navigate", url: "https://example.com/" } },
    { playwright: {} }
  );
  assert.equal(result.ok, false);
  assert.match(result.error, /playwright is not installed/);
});

test("unknown and malformed requests never throw", async () => {
  assert.deepEqual(await answer(null), { ok: false, error: "missing request argument" });
  assert.deepEqual(await answer({ engine: "chromium" }), { ok: false, error: "missing op" });

  const unsupported = await answer(
    { engine: "servo", op: { op: "click", selector: "#x" } },
    { execFile: () => "" }
  );
  assert.equal(unsupported.ok, false);
  assert.match(unsupported.error, /unsupported op click for servo/);

  const noUrl = await answer({ engine: "servo", op: { op: "navigate" } }, { execFile: () => "" });
  assert.equal(noUrl.ok, false);
  assert.match(noUrl.error, /unsupported op navigate for servo/);
});

test("native engines get an argv, never a shell string", async () => {
  const hostile = "https://x.test/; id";
  assert.deepEqual(nativeArgs("servo", { op: "navigate", url: hostile }), ["servo", hostile]);
  assert.deepEqual(nativeArgs("gosub", { op: "extract" }), ["gosub", "--dump"]);
  assert.equal(nativeArgs("servo", { op: "screenshot" }), null);

  // A hostile URL stays one argument: `execFile` never sees a shell string.
  let seen;
  const result = await answer(
    { engine: "gosub", op: { op: "navigate", url: hostile } },
    {
      execFile: (bin, argv) => {
        seen = [bin, ...argv];
        return "";
      },
    }
  );
  assert.deepEqual(seen, ["gosub", hostile]);
  assert.equal(result.ok, true);
  assert.equal(result.data.url, hostile);

  const extract = await answer(
    { engine: "servo", op: { op: "extract" } },
    { execFile: () => "page text" }
  );
  assert.equal(extract.ok, true);
  assert.equal(extract.data.text, "page text");

  const broken = await answer(
    { engine: "servo", op: { op: "navigate", url: "https://x.test/" } },
    {
      execFile: () => {
        throw new Error("servo: not found");
      },
    }
  );
  assert.equal(broken.ok, false);
  assert.match(broken.error, /servo failed: servo: not found/);
});

test("isPublicTarget refuses internal spellings and resolves names", async () => {
  const publicLookup = async () => [{ address: "93.184.216.34" }];
  assert.equal(await isPublicTarget("https://example.com/", { table: rules, lookup: publicLookup }), true);
  assert.equal(await isPublicTarget("https://example.com./", { table: rules, lookup: publicLookup }), true);
  assert.equal(
    await isPublicTarget("https://example.com/", { table: rules, lookup: async () => [] }),
    false,
    "an empty answer is a refusal"
  );
  assert.equal(
    await isPublicTarget("https://example.com/", {
      table: rules,
      lookup: async () => {
        throw new Error("no dns");
      },
    }),
    false,
    "a failed lookup is a refusal"
  );

  const privateLookup = async () => [{ address: "10.0.0.5" }];
  assert.equal(await isPublicTarget("https://localtest.me/", { table: rules, lookup: privateLookup }), false);

  for (const url of [
    "http://localhost:8080/",
    "http://app.localhost/",
    "http://printer.local/",
    "http://metadata.internal/",
    "http://intranet/",
    "ftp://example.com/",
    "https://user:pass@example.com/",
    "not a url",
  ]) {
    assert.equal(
      await isPublicTarget(url, { table: rules, lookup: publicLookup }),
      false,
      `${url} must be refused`
    );
  }

  // Literal addresses skip the lookup entirely.
  assert.equal(await isPublicTarget("http://127.0.0.1:8080/", { table: rules, lookup: privateLookup }), false);
  assert.equal(await isPublicTarget("http://[::1]/", { table: rules, lookup: privateLookup }), false);
  assert.equal(await isPublicTarget("http://[2606:4700:4700::1111]/", { table: rules, lookup: privateLookup }), true);
});

test("denialFor names the page it refused", async () => {
  const publicLookup = { table: rules, lookup: async () => [{ address: "93.184.216.34" }] };
  assert.equal(await denialFor("https://example.com/", publicLookup), null);

  const privateLookup = { table: rules, lookup: async () => [{ address: "10.0.0.5" }] };
  const denial = await denialFor("http://10.0.0.5/admin", privateLookup);
  assert.equal(denial.ok, false);
  assert.match(denial.error, /refusing non-public page URL: http:\/\/10\.0\.0\.5\/admin/);
});

test("isMain distinguishes import from execution", () => {
  assert.equal(isMain("file:///runner/runner.mjs", "/runner/runner.mjs"), true);
  assert.equal(isMain("file:///runner/runner.mjs", "/tmp/other.mjs"), false);
  assert.equal(isMain("file:///runner/runner.mjs", undefined), false);
  assert.equal(isMain("not a url", "/runner/runner.mjs"), false);
});
