import assert from "node:assert/strict";
import { test } from "node:test";
import { streamEvents } from "../web/js/api.js";
import { state } from "../web/js/state.js";
import { doSearch, run } from "../web/js/views/list.js";
import { currentRule } from "../web/js/views/collections.js";
import { loadUsage } from "../web/js/views/usage.js";

test("Ask streams preserve split characters, ignore keepalives and cancel on Stop", async context => {
  let cancelled = false;
  const bytes = new TextEncoder().encode(': keep-alive\r\n\r\ndata: {"type":"token","text":"caf\u00e9"}\r\n\r\ndata: {"type":"done"}\n\n');
  const body = new ReadableStream({
    start(controller) { for (const byte of bytes) controller.enqueue(Uint8Array.of(byte)); },
    cancel() { cancelled = true; },
  });
  context.mock.method(globalThis, "fetch", async () => new Response(body));
  for await (const event of streamEvents("/api/ask", { method: "POST" })) {
    assert.deepEqual(event, { type: "token", text: "caf\u00e9" });
    break;
  }
  assert.equal(cancelled, true);
});

function setupList(context) {
  const initial = { ...state };
  const nodes = new Map();
  const select = selector => {
    if (selector === "#loadMore") return null;
    if (!nodes.has(selector)) nodes.set(selector, { classList: { toggle() {} } });
    return nodes.get(selector);
  };
  globalThis.document = { querySelector: select, querySelectorAll: () => [] };
  context.after(() => { delete globalThis.document; Object.assign(state, initial); });
  return select;
}

test("only the newest search may change results, counts or errors", async (context) => {
  const select = setupList(context);
  const requests = [];
  context.mock.method(globalThis, "fetch", () => new Promise((resolve, reject) => {
    requests.push({ resolve, reject });
  }));
  const search = () => doSearch(true, { keepView: true });
  const view = () => [select("#listTitle").textContent, select("#listCount").textContent, select("#results").innerHTML];

  state.q = "clockskewguard";
  const older = search();
  state.q = "Stylesheet";
  const latest = search();
  requests[1].resolve(Response.json({ results: [
    { id: "north", title: "Stylesheet", source: "cli", repository: "north/core" },
    { id: "south", title: "Stylesheet", source: "cli", repository: "south/core" },
  ] }));
  await latest;
  const current = view();
  assert.match(current[0], /Stylesheet/);
  assert.equal(current[1], "2 sessions", current[2]);
  assert.match(current[2], /data-id="north"/);
  assert.match(current[2], /data-id="south"/);
  requests[0].resolve(Response.json({ results: [] }));
  await older;
  assert.deepEqual(view(), current);

  const pending = search();
  state.repo = "north/core";
  run();
  const duringDebounce = view();
  requests[2].reject(new Error("obsolete error"));
  await pending;
  assert.deepEqual(view(), duringDebounce);

  const staleFilter = search();
  state.repo = "south/core";
  const latestFilter = search();
  requests[4].resolve(Response.json({ results: [] }));
  await latestFilter;
  const empty = view();
  assert.equal(empty[1], "");
  assert.match(empty[2], /No matches/);
  requests[3].reject(new Error("late error"));
  await staleFilter;
  assert.deepEqual(view(), empty);
});

test("hidden-only uses the Boolean query parameter and exposes Unhide", async (context) => {
  const select = setupList(context);
  const requests = [];
  context.mock.method(globalThis, "fetch", async path => {
    requests.push(new URL(path, "http://localhost").searchParams.get("hidden"));
    return Response.json({ results: [{ id: "session", title: "Review", source: "cli" }] });
  });
  for (const hidden of [true, false]) {
    state.showHidden = hidden;
    await doSearch(true, { keepView: true });
    assert.equal(select("#results").innerHTML.includes('data-unhide="session"'), hidden);
    assert.equal(select("#activeFilters").innerHTML.includes('data-type="hidden"'), hidden);
  }
  assert.deepEqual(requests, ["true", null]);
});

test("first-run and no-match Ask actions obey the feature flag", async (context) => {
  const select = setupList(context);
  context.mock.method(globalThis, "fetch", async () => Response.json({ results: [] }));
  for (const enabled of [false, true]) {
    state.askEnabled = enabled;
    for (const query of ["", "missing"]) {
      state.q = query;
      await doSearch(true, { keepView: true });
      const html = select("#results").innerHTML;
      assert.match(html, query ? /No matches/ : /Scan my history/);
      assert.equal(html.includes('data-act="ask">'), enabled);
    }
  }
});

test("visible sort matches the requested order while browsing, searching and loading more", async (context) => {
  const select = setupList(context);
  const requests = [];
  context.mock.method(globalThis, "fetch", async path => {
    requests.push(new URL(path, "http://localhost").searchParams.get("sort"));
    return Response.json({ results: [{ id: "release", title: "Deploy", source: "cli" }] });
  });
  const check = async (expected, reset = true) => {
    await doSearch(reset, { keepView: true });
    assert.equal(requests.at(-1), expected);
    assert.equal(select("#sortSelect").value, expected);
    assert.equal(select('#sortSelect option[value="relevance"]').disabled, !state.q);
  };
  await check("recent");
  state.q = "deploy";
  await check("relevance");
  assert.deepEqual(currentRule(), { q: "deploy" });
  state.sort = "recent";
  await check("recent");
  state.limit += 50;
  await check("recent", false);
  state.sort = "oldest";
  state.q = "";
  await check("oldest");
  assert.equal(select("#listTitle").textContent, "Oldest sessions");
});

test("usage distinguishes token measurement, attribution and reported costs", async context => {
  const select = setupList(context);
  const host = select("#usageBody");
  host.addEventListener = () => {};
  context.mock.method(globalThis, "fetch", async () => Response.json({
    totals: { cost: 3, sessions: 4 },
    coverage: {
      llm_sessions: 2, non_llm_records: 2, measured_tokens: 100, estimated_tokens: 37,
      measured_sessions: 1, mixed_sessions: 0, estimated_sessions: 1, unmetered_sessions: 0,
      requested_sessions: 1, requested_cost: 1, unattributed_sessions: 1, unattributed_cost: 2,
      reported_cost: 2, calculated_cost: 1,
    },
    by_model: [{ model: "chosen<name>", requested_only: true, cost: 1, sessions: 1 }],
    unattributed_by_source: [{ source: "cursor", sessions: 1, input_tokens: 75, output_tokens: 25, cost: 2 }],
  }));
  await loadUsage();
  assert.match(host.innerHTML, /2 non-LLM records/);
  assert.match(host.innerHTML, /Measured<\/dt><dd>100/);
  assert.match(host.innerHTML, /Estimated<\/dt><dd>37/);
  assert.match(host.innerHTML, /Source-reported<\/dt><dd>\$2.00/);
  assert.match(host.innerHTML, /chosen&lt;name&gt; \(requested\)/);
  assert.match(host.innerHTML, /Unattributed usage by source[\s\S]*Cursor/);
  assert.match(host.innerHTML, /Avg \/ LLM session[\s\S]*\$1.50/);
});
