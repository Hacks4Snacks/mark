"use strict";

// Thin fetch wrapper used by every view. Throws an Error carrying the server's
// `detail` message so callers can `toast(e.message)`.
async function request(path, opts) {
  const res = await fetch(path, opts);
  if (!res.ok) {
    let detail = res.statusText;
    try { detail = (await res.json()).detail || detail; } catch (_) {}
    if (Array.isArray(detail)) detail = detail.map((item) => item.msg || String(item)).join("; ");
    throw Object.assign(new Error(detail), { status: res.status });
  }
  return res;
}

export async function api(path, opts) {
  const res = await request(path, opts);
  return res.status === 204 ? null : res.json();
}

export async function* streamEvents(path, opts) {
  const res = await request(path, opts);
  if (!res.body) throw new Error("Missing response stream");
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  try {
    for (;;) {
      const { value, done } = await reader.read();
      buffer += decoder.decode(value, { stream: !done });
      const blocks = buffer.split(/\r?\n\r?\n/);
      buffer = blocks.pop();
      for (const block of blocks) {
        const data = block.split(/\r?\n/).filter(line => line.startsWith("data:"))
          .map(line => line.slice(5).trimStart()).join("\n");
        if (data) yield JSON.parse(data);
      }
      if (done) break;
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}
