"use strict";

import { api, streamEvents } from "../api.js";
import { $, $$, esc, sessionHash } from "../utils.js";
import { renderReply, showAsk } from "./ask.js";

const base = "/api/ask/copilot/";
let initialized = false;
let handle = "";
let started = false;
let approval = null;
let approved = [];
let preview = null;
let operation = null;
let targetVersion = 0;
let searchTimer;

function post(body, signal) {
  const headers = { "Content-Type": "application/json" };
  if (handle) headers["X-Mark-Copilot"] = handle;
  return { method: "POST", credentials: "omit", headers, body: JSON.stringify(body), signal };
}

function notice(message = "") {
  $("#cpNotice").textContent = message;
  $("#cpNotice").hidden = !message;
}

function controls() {
  const action = operation?.action;
  $("#cpLogin").hidden = !!handle;
  $("#cpConnected").hidden = !handle;
  $("#cpSignIn").hidden = action === "login";
  $("#cpCancel").hidden = action !== "login";
  $("#cpNew").disabled = $("#cpSignOut").disabled = $("#cpRevoke").disabled = action === "reset";
  $("#cpSend").hidden = action === "send";
  $("#cpStop").hidden = action !== "send";
  $("#cpSend").disabled = !!operation || !$("#cpPicker").hidden;
  $("#cpPreview").disabled = !!operation || !$("#cpTarget").value;
  $("#cpPick").hidden = started || !!approval;
  $("#cpPick").setAttribute("aria-expanded", String(!$("#cpPicker").hidden));
  $("#cpPickLabel").textContent = $("#cpPicker").hidden ? "Share history" : "Close picker";
  $("#cpRevoke").hidden = !approval;
  $("#cpAccess").hidden = !!approval;
  $("#cpApproved").hidden = !approval;
}

function stop() {
  if (!operation) return;
  const { action, controller } = operation;
  operation = null;
  controller.abort();
  $("#cpDevice").hidden = true;
  $("#cpCode").textContent = "";
  notice(action === "send" ? "Stopped" : "");
  controls();
}

function clearPreview() {
  preview = null;
  $("#cpPassages").replaceChildren();
  $("#cpApprove").hidden = true;
  if (operation?.action === "preview") stop();
  controls();
}

function clearChat(nextHandle = "") {
  handle = nextHandle;
  started = false;
  approval = null;
  approved = [];
  $("#cpApproved").open = false;
  $("#cpApproved div").replaceChildren();
  $("#cpApproved summary").textContent = "";
  ++targetVersion;
  clearTimeout(searchTimer);
  $("#cpPicker").hidden = true;
  $("#cpPreviewForm").reset();
  $("#cpTarget").replaceChildren();
  $("#cpTranscript").replaceChildren();
  $("#cpInput").value = "";
  if (!handle) $("#cpAccount").textContent = "";
  clearPreview();
}

async function run(action, work) {
  if (operation) return;
  const controller = new AbortController();
  operation = { action, controller };
  notice();
  controls();
  try {
    await work(controller.signal);
  } catch (error) {
    if (controller.signal.aborted) return;
    if (error.status === 401) clearChat();
    notice(error.message || "Copilot request failed.");
  } finally {
    if (operation?.controller === controller) {
      operation = null;
      $("#cpDevice").hidden = true;
      $("#cpCode").textContent = "";
      controls();
    }
  }
}

function signIn() {
  return run("login", async signal => {
    notice("Connecting to GitHub...");
    for await (const event of streamEvents(base + "sign-in", post({}, signal))) {
      if (signal.aborted) return;
      if (event.type === "error") throw new Error(event.error);
      if (event.type === "device") {
        $("#cpCode").textContent = event.user_code;
        $("#cpDevice").hidden = false;
        notice("Waiting for GitHub authorization...");
      } else if (event.type === "connected") {
        handle = event.handle;
        const remaining = event.chat_remaining_percent;
        $("#cpAccount").textContent = `@${event.login} / ${event.plan}` +
          (Number.isFinite(remaining) ? ` / ${Math.round(remaining)}% chat remaining` : "");
        notice();
        controls();
        $("#cpInput").focus();
        return;
      }
    }
    throw new Error("GitHub sign-in was interrupted.");
  });
}

function reset(signOut) {
  stop();
  return run("reset", async signal => {
    const result = await api(base + (signOut ? "sign-out" : "new"), post({}, signal));
    if (signal.aborted) return;
    clearChat(signOut ? "" : result.handle);
    $(signOut ? "#cpSignIn" : "#cpInput").focus();
  });
}

async function loadTargets() {
  const version = ++targetVersion;
  clearTimeout(searchTimer);
  const kind = $("#cpKind").value;
  const target = $("#cpTarget");
  target.replaceChildren(new Option("Loading...", ""));
  $("#cpFilterLabel").hidden = kind !== "session";
  clearPreview();
  try {
    let options;
    if (kind === "collection") {
      options = (await api("/api/collections")).map(item => [item.name, item.id]);
    } else if (kind === "repository") {
      options = (await api("/api/facets")).repositories.map(item => [item.name, item.name]);
    } else {
      const query = new URLSearchParams({ q: $("#cpFilter").value.trim(), mode: "keyword", limit: 60 });
      options = (await api(`/api/search?${query}`)).results.map(item =>
        [[item.title || "Untitled", item.repository, item.source].filter(Boolean).join(" / "), item.id]);
    }
    if (version !== targetVersion) return;
    target.replaceChildren(new Option(options.length ? `Choose ${kind}` : "No matches", ""),
      ...options.map(([title, id]) => new Option(title, id)));
  } catch (error) {
    if (version === targetVersion) notice(error.message);
  }
}

function turnLink(passage, label) {
  const href = sessionHash(passage.id, { turnIndex: passage.turn_index });
  return `<a href="${esc(href)}">${esc(label)} / Turn ${passage.turn_index + 1}</a>`;
}

function previewHistory() {
  const scope = { kind: $("#cpKind").value, id: $("#cpTarget").value };
  const query = $("#cpQuery").value.trim();
  if (!scope.id || !query || started || approval) return;
  clearPreview();
  return run("preview", async signal => {
    const result = await api(base + "preview", post({ scope, query }, signal));
    if (signal.aborted) return;
    if (!result.passages.length) { notice("No matching turns in this scope."); return; }
    if (scope.kind === "session" && result.passages.some(item => item.id !== scope.id)) {
      throw new Error("The preview does not match the selected session. Review the scope again.");
    }
    preview = result;
    $("#cpPassages").innerHTML = result.passages.map((passage, index) =>
      `<div class="cp-excerpt"><label><input type="checkbox" value="${index}"> ${esc(passage.title)}</label>
        ${turnLink(passage, "Source")}<p>${esc(passage.text)}</p></div>`).join("");
    $("#cpApprove").hidden = false;
    $("#cpApprove").disabled = true;
  });
}

function approve() {
  const selected = $$("#cpPassages input:checked").map(input => Number(input.value));
  if (!preview || !selected.length) return;
  approval = { preview: preview.preview, selected };
  approved = selected.map(index => preview.passages[index]);
  $("#cpApproved summary").textContent = `${approved.length} approved excerpt${approved.length === 1 ? "" : "s"} for this chat`;
  $("#cpApproved div").innerHTML = approved.map((passage, index) =>
    `<div class="cp-excerpt">${turnLink(passage, `[${index + 1}] ${passage.title}`)}<p>${esc(passage.text)}</p></div>`).join("");
  $("#cpPicker").hidden = true;
  clearPreview();
  $("#cpInput").focus();
}

function appendTurn(who) {
  const turn = document.createElement("article");
  turn.className = "cp-turn";
  turn.innerHTML = `<strong>${esc(who)}</strong><div class="cp-text"></div>`;
  $("#cpTranscript").append(turn);
  $("#cpTranscript").scrollTop = $("#cpTranscript").scrollHeight;
  return turn.lastElementChild;
}

function cite(reply, passages) {
  reply.querySelectorAll("a").forEach(link => link.replaceWith(...link.childNodes));
  if (!passages.length) return;
  const walker = document.createTreeWalker(reply, NodeFilter.SHOW_TEXT);
  const nodes = [];
  while (walker.nextNode()) {
    if (!walker.currentNode.parentElement.closest("pre, code")) nodes.push(walker.currentNode);
  }
  for (const node of nodes) {
    const parts = node.data.split(/(\[\d+\])/);
    if (parts.length < 2) continue;
    node.replaceWith(...parts.map((part, index) => {
      if (index % 2 === 0) return part;
      const passage = passages[Number(part.slice(1, -1)) - 1];
      if (!passage) return part;
      const anchor = document.createElement("a");
      anchor.textContent = part;
      anchor.title = `${passage.title} / Turn ${passage.turn_index + 1}`;
      anchor.href = sessionHash(passage.id, { turnIndex: passage.turn_index });
      return anchor;
    }));
  }
  reply.insertAdjacentHTML("afterend", passages.map((passage, index) =>
    `<details class="cp-citation"><summary>${turnLink(passage, `[${index + 1}] ${passage.title}`)}</summary><p>${esc(passage.text)}</p></details>`).join(""));
}

function send() {
  const input = $("#cpInput");
  const question = input.value.trim();
  if (!handle || !question || operation || !$("#cpPicker").hidden) return;
  started = true;
  input.value = "";
  appendTurn("You").textContent = question;
  const reply = appendTurn("GitHub Copilot");
  reply.classList.add("streaming");
  return run("send", async signal => {
    let text = "";
    let evidence = [];
    try {
      for await (const event of streamEvents(base + "chat", post({ question, approval }, signal))) {
        if (signal.aborted) return;
        if (event.type === "error") throw new Error(event.error);
        if (event.type === "token") {
          const log = $("#cpTranscript");
          const atEnd = log.scrollHeight - log.scrollTop - log.clientHeight < 40;
          text += event.text;
          reply.textContent = text;
          if (atEnd) log.scrollTop = log.scrollHeight;
        }
        if (event.type === "evidence") {
          if (event.passages.length !== approved.length || event.passages.some((item, index) =>
            item.id !== approved[index].id || item.turn_index !== approved[index].turn_index || item.text !== approved[index].text)) {
            throw new Error("Returned evidence differs from the approved excerpts. Start a new chat.");
          }
          evidence = approved;
        }
        if (event.type !== "done") continue;
        try {
          await renderReply(text, reply, signal);
          reply.classList.add("md");
        } catch (_) {}
        if (signal.aborted) return;
        cite(reply, evidence);
        return;
      }
      throw new Error("The Copilot reply was interrupted.");
    } finally {
      reply.classList.remove("streaming");
      if (!text) reply.parentElement?.remove();
    }
  });
}

function selectCopilot(active) {
  if (!active && operation?.action !== "reset") stop();
  $("#askLocal").hidden = active;
  $("#copilotView").hidden = !active;
  for (const button of $$("#askProviders button")) {
    const selected = active === (button.id === "askCopilotProvider");
    button.classList.toggle("active", selected);
    button.setAttribute("aria-pressed", String(selected));
  }
  if (active) $(handle ? "#cpInput" : "#cpSignIn").focus();
  else showAsk({ fromHash: true });
}

export function setCopilotEnabled(enabled) {
  const providers = $("#askProviders");
  if (enabled === !providers.hidden) return;
  providers.hidden = !enabled;
  if (!enabled) {
    stop();
    clearChat();
    $("#askLocal").hidden = false;
    $("#copilotView").hidden = true;
    return;
  }
  if (initialized) return;
  initialized = true;
  $("#askLocalProvider").onclick = () => selectCopilot(false);
  $("#askCopilotProvider").onclick = () => selectCopilot(true);
  $("#cpSignIn").onclick = signIn;
  $("#cpCancel").onclick = $("#cpStop").onclick = stop;
  $("#cpNew").onclick = $("#cpRevoke").onclick = () => reset(false);
  $("#cpSignOut").onclick = () => reset(true);
  $("#cpPick").onclick = () => {
    const picker = $("#cpPicker");
    picker.hidden = !picker.hidden;
    notice();
    if (picker.hidden) clearPreview();
    else loadTargets();
  };
  $("#cpKind").onchange = loadTargets;
  $("#cpFilter").oninput = () => {
    ++targetVersion;
    clearTimeout(searchTimer);
    $("#cpTarget").replaceChildren();
    clearPreview();
    searchTimer = setTimeout(loadTargets, 220);
  };
  $("#cpTarget").onchange = $("#cpQuery").oninput = clearPreview;
  $("#cpPreviewForm").onsubmit = event => { event.preventDefault(); previewHistory(); };
  $("#cpPassages").onchange = () => { $("#cpApprove").disabled = !$("#cpPassages input:checked"); };
  $("#cpApprove").onclick = approve;
  $("#cpForm").onsubmit = event => { event.preventDefault(); send(); };
  $("#cpInput").onkeydown = event => {
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing) { event.preventDefault(); send(); }
  };
  window.addEventListener("pagehide", () => {
    stop();
    if (handle) fetch(base + "sign-out", { ...post({}), keepalive: true }).catch(() => {});
    clearChat();
  });
}
