import assert from "node:assert/strict";
import { test } from "node:test";
import { state } from "../web/js/state.js";
import { doSearch, run } from "../web/js/views/list.js";
import { currentRule } from "../web/js/views/collections.js";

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
