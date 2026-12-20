import assert from "node:assert/strict";
import { test } from "node:test";
import { state } from "../web/js/state.js";
import { doSearch, run } from "../web/js/views/list.js";

test("only the newest search may change results, counts or errors", async (context) => {
  const nodes = new Map();
  const select = selector => {
    if (selector === "#loadMore") return null;
    if (!nodes.has(selector)) nodes.set(selector, { classList: { toggle() {} } });
    return nodes.get(selector);
  };
  globalThis.document = { querySelector: select, querySelectorAll: () => [] };
  context.after(() => { delete globalThis.document; });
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
