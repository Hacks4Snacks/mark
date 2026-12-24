"use strict";

// App shell: status polling, the add note/file dialog, all DOM event wiring,
// and bootstrapping. Views live in ./views/*; this module just connects them.

import { api } from "./api.js";
import { state } from "./state.js";
import {
  loadFacets, loadStats, syncFilterUI, setupSourceHealth, showSources,
  observeSourceHealth, sourceHealthUnavailable,
} from "./sidebar.js";
import { $, $$, srcMeta, toast } from "./utils.js";
import { icon } from "./icons.js";
import { routeFromHash } from "./router.js";
import {
  clearAllFilters, doSearch, handleListKey, run, showList,
} from "./views/list.js";
import { openSession } from "./views/detail.js";
import {
  hideCollMenu, openCollectionDialog, saveCollection, saveCollectionFromFilters, showCollections,
} from "./views/collections.js";
import { setupLibrary, showLibrary } from "./views/library.js";
import { loadUsage, showUsage } from "./views/usage.js";
import { showAsk, submitAsk } from "./views/ask.js";
import { setCopilotEnabled } from "./views/copilot.js";
import { closePalette, isPaletteOpen, openPalette, setupPalette } from "./palette.js";

// ---------- status, reindex & live auto-sync ----------
// A single self-scheduling loop polls /api/status: fast while an import runs,
// then a gentle heartbeat while idle so background auto-syncs (a session ending)
// show up on their own. `last_ingest` advancing means the index changed.
const HEARTBEAT_MS = 10000;
let statusTimer;
let statusRequest = 0;
let lastSeenIngest;        // undefined until first observation
let lastSessionCount;      // visible-session count at last refresh
let lastSeenFinishedAt;    // undefined until the first status observation
let manualSyncPending = false;
let shownIndexError = null;
let shownMonitorError = null;
let statusReady = false;
let reindexInFlight = null;

function applyAskVisibility() {
  $$('#askBtn, #results [data-act="ask"]').forEach(btn => { btn.hidden = !state.askEnabled; });
}

async function observeStatus(st) {
  const running = !!(st.running || st.queued);
  observeSourceHealth(st);
  if (st.resume_cmd) state.resumeCmd = st.resume_cmd;
  state.askEnabled = !!st.ask_enabled;
  setCopilotEnabled(state.askEnabled && !!st.copilot_enabled);
  applyAskVisibility();
  statusReady = true;
  $("#reindexBtn").disabled = false;
  $("#reindexBtn").classList.toggle("spin", running);

  const first = lastSeenFinishedAt === undefined;
  const completed = !running && st.finished_at && st.finished_at !== lastSeenFinishedAt;
  if (first) lastSeenFinishedAt = st.finished_at || null;

  if (st.sync_error) {
    if (shownMonitorError !== st.sync_error) {
      toast(`Sync monitor failed: ${st.sync_error}`, true);
    }
    shownMonitorError = st.sync_error;
  } else if (shownMonitorError) {
    toast("Sync monitor recovered");
    shownMonitorError = null;
  }

  if ((first && !running && st.last_error) || completed) {
    if (completed) lastSeenFinishedAt = st.finished_at;
    if (st.last_error) {
      if (shownIndexError !== st.last_error || manualSyncPending) {
        toast(`Indexing failed: ${st.last_error}`, true);
      }
      shownIndexError = st.last_error;
    } else if (manualSyncPending) {
      toast(st.message || "Re-scan complete");
      shownIndexError = null;
    } else if (shownIndexError) {
      toast("Indexing recovered");
      shownIndexError = null;
    }
    manualSyncPending = false;
  }

  // The index changed (manual reindex or background auto-sync completed).
  if (st.last_ingest !== lastSeenIngest) {
    const firstIngest = lastSeenIngest === undefined;
    lastSeenIngest = st.last_ingest;
    if (!firstIngest) await refreshAll(true);
  }
  return running;
}

function scheduleStatusPoll(running) {
  clearTimeout(statusTimer);
  statusTimer = setTimeout(() => pollStatus(), running ? 1100 : HEARTBEAT_MS);
}

async function pollStatus() {
  const request = ++statusRequest;
  try {
    const st = await api("/api/status");
    if (request !== statusRequest) return;
    const running = await observeStatus(st);
    if (request === statusRequest) scheduleStatusPoll(running);
  } catch (error) {
    if (request === statusRequest) {
      sourceHealthUnavailable(error.message);
      scheduleStatusPoll(false);
    }
  }
}

// All manual actions share admission and status-request ordering. In particular,
// a pre-retry GET cannot repaint idle after a health-page POST admitted work.
async function requestReindex(repairSemantic = false) {
  if (reindexInFlight) {
    await reindexInFlight;
    // A semantic repair request must not be swallowed by an in-flight normal scan.
    return requestReindex(repairSemantic);
  }
  if (!statusReady) throw new Error("Wait for Mark's first status response before retrying.");
  clearTimeout(statusTimer);
  const request = ++statusRequest;
  manualSyncPending = true;
  reindexInFlight = (async () => {
    try {
      const st = await api("/api/reindex" + (repairSemantic ? "?repair_semantic=true" : ""), { method: "POST" });
      if (request !== statusRequest) return st;
      if (st.admission === "accepted") toast("Re-scan queued");
      else if (st.admission === "covered") toast(st.running || st.queued ? "Re-scan already in progress" : "Re-scan already completed");
      else {
        manualSyncPending = false;
        toast("Re-scan unavailable while Mark is stopping", true);
      }
      const running = await observeStatus(st);
      if (request === statusRequest) scheduleStatusPoll(running);
      return st;
    } catch (error) {
      if (request === statusRequest) {
        manualSyncPending = false;
        scheduleStatusPoll(false);
      }
      throw error;
    } finally { reindexInFlight = null; }
  })();
  return reindexInFlight;
}

// gentle: only re-run the result list when the user is idle at the top of the
// list view, so an auto-sync never yanks the page while they're reading.
async function refreshAll(gentle = false) {
  const [s] = await Promise.all([loadStats(), loadFacets()]);
  const count = s ? s.sessions ?? 0 : undefined;
  const changed = count != null && lastSessionCount != null && count !== lastSessionCount;
  if (count != null) lastSessionCount = count;
  if (state.view === "list") {
    const idle =
      document.activeElement !== $("#search") && window.scrollY < 40;
    // Auto-sync (gentle) only redraws when the visible set actually changed and
    // the user is idle at the top of the list; an explicit refresh always does.
    if (!gentle || (changed && idle)) doSearch(true, { keepView: true });
  }
}

// ---------- add dialog ----------
function setupDialog() {
  const dlg = $("#addDialog");
  let addMode = "note";
  let pickedFile = null;

  $("#addBtn").addEventListener("click", () => { pickedFile = null; $("#fileName").textContent = ""; dlg.showModal(); });
  $("#addClose").addEventListener("click", () => dlg.close());
  $("#addCancel").addEventListener("click", () => dlg.close());

  $$("#addModeToggle button").forEach((b) =>
    b.addEventListener("click", () => {
      addMode = b.dataset.add;
      $$("#addModeToggle button").forEach((x) => x.classList.toggle("active", x === b));
      $("#notePane").hidden = addMode !== "note";
      $("#filePane").hidden = addMode !== "file";
    })
  );

  const fileInput = $("#fileInput");
  const dz = $("#dropzone");
  fileInput.addEventListener("change", () => { pickedFile = fileInput.files[0]; $("#fileName").textContent = pickedFile ? pickedFile.name : ""; });
  ["dragover", "dragenter"].forEach((ev) => dz.addEventListener(ev, (e) => { e.preventDefault(); dz.classList.add("drag"); }));
  ["dragleave", "drop"].forEach((ev) => dz.addEventListener(ev, () => dz.classList.remove("drag")));
  dz.addEventListener("drop", (e) => { e.preventDefault(); pickedFile = e.dataTransfer.files[0]; $("#fileName").textContent = pickedFile ? pickedFile.name : ""; });

  $("#addSave").addEventListener("click", async () => {
    try {
      let newId;
      if (addMode === "note") {
        const title = $("#noteTitle").value.trim();
        const text = $("#noteText").value.trim();
        if (!title && !text) return toast("Add a title or some text", true);
        newId = (await api("/api/notes", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ title: title || "Untitled note", text }),
        })).id;
      } else {
        if (!pickedFile) return toast("Choose a file first", true);
        const fd = new FormData();
        fd.append("file", pickedFile);
        const res = await api("/api/uploads", { method: "POST", body: fd });
        if (res.matched) {
          dlg.close();
          const lbl = srcMeta(res.matched).label;
          const n = res.imported;
          toast(`Imported ${n} ${lbl} conversation${n === 1 ? "" : "s"}` +
            (res.skipped ? ` · ${res.skipped} unchanged` : ""));
          await refreshAll();
          return;
        }
        newId = res.id;
      }
      dlg.close();
      $("#noteTitle").value = ""; $("#noteText").value = "";
      toast("Saved to Mark");
      await refreshAll();
      if (newId) openSession(newId);
    } catch (e) {
      toast(e.message, true);
    }
  });
}

// ---------- wire up ----------
function setup() {
  // theme
  const saved = localStorage.getItem("mark-theme");
  if (saved) document.documentElement.dataset.theme = saved;
  $("#themeBtn").addEventListener("click", () => {
    const next = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
    document.documentElement.dataset.theme = next;
    localStorage.setItem("mark-theme", next);
  });

  $("#search").addEventListener("input", (e) => { state.q = e.target.value.trim(); run(); });

  $$("#modeToggle button").forEach((button) =>
    button.addEventListener("click", () => {
      state.mode = button.dataset.mode;
      $$("#modeToggle button").forEach((option) => {
        option.classList.toggle("active", option === button);
        option.setAttribute("aria-pressed", String(option === button));
      });
      run();
    })
  );

  const filterToggle = $("#filterToggle");
  filterToggle.addEventListener("click", () => {
    filterToggle.setAttribute("aria-expanded", String(filterToggle.getAttribute("aria-expanded") !== "true"));
  });
  $(".sidebar").addEventListener("keydown", (event) => {
    if (event.key === "Escape" && filterToggle.offsetWidth && filterToggle.getAttribute("aria-expanded") === "true") {
      filterToggle.setAttribute("aria-expanded", "false");
      filterToggle.focus();
    }
  });

  $("#sortSelect").addEventListener("change", (e) => { state.sort = e.target.value; run(); });

  $("#sourceFilters").addEventListener("click", (e) => {
    const chip = e.target.closest(".chip"); if (!chip) return;
    state.source = state.source === chip.dataset.source ? null : chip.dataset.source;
    syncFilterUI(); run();
  });
  $("#repoFilters").addEventListener("click", (e) => {
    const f = e.target.closest(".facet"); if (!f) return;
    state.repo = state.repo === f.dataset.repo ? null : f.dataset.repo;
    syncFilterUI(); run();
  });
  $("#tagFilters").addEventListener("click", (e) => {
    const chip = e.target.closest(".chip"); if (!chip) return;
    const t = chip.dataset.tag;
    state.tags.has(t) ? state.tags.delete(t) : state.tags.add(t);
    syncFilterUI(); run();
  });

  $("#clearFilters").addEventListener("click", clearAllFilters);

  $("#showHidden")?.addEventListener("change", (e) => {
    state.showHidden = e.target.checked;
    run();
  });

  $("#activeFilters").addEventListener("click", (e) => {
    if (e.target.closest("#afClear")) { clearAllFilters(); return; }
    const chip = e.target.closest(".af-chip"); if (!chip) return;
    const { type, val } = chip.dataset;
    if (type === "source") state.source = null;
    else if (type === "repo") state.repo = null;
    else if (type === "hidden") state.showHidden = false;
    else if (type === "tag") state.tags.delete(val);
    else if (type === "date") { state.dateFrom = ""; state.dateTo = ""; $("#dateFrom").value = ""; $("#dateTo").value = ""; }
    syncFilterUI(); run();
  });

  $("#dateFrom").addEventListener("change", (e) => { state.dateFrom = e.target.value; run(); });
  $("#dateTo").addEventListener("change", (e) => { state.dateTo = e.target.value; run(); });

  $("#brandHome").addEventListener("click", () => {
    state.q = ""; $("#search").value = "";
    state.source = null; state.repo = null; state.tags.clear();
    state.showHidden = false;
    syncFilterUI(); showList(); run();
  });

  $("#reindexBtn").addEventListener("click", async () => {
    try { await requestReindex(); }
    catch (error) { toast(error.message, true); }
  });

  $("#collectionsBtn").addEventListener("click", () => showCollections());
  $("#newCollectionBtn").addEventListener("click", () => openCollectionDialog({ mode: "create" }));
  $("#saveCollectionBtn").addEventListener("click", saveCollectionFromFilters);
  $("#collClose").addEventListener("click", () => $("#collectionDialog").close());
  $("#collCancel").addEventListener("click", () => $("#collectionDialog").close());
  $("#collSave").addEventListener("click", saveCollection);
  $("#collName").addEventListener("keydown", (e) => {
    if (e.key === "Enter") { e.preventDefault(); saveCollection(); }
  });
  document.addEventListener("click", (e) => {
    const menu = $("#collMenu");
    if (menu && !menu.hidden && !menu.contains(e.target) && !e.target.closest("#addToColl")) {
      hideCollMenu();
    }
  });

  $("#libraryBtn").addEventListener("click", () => showLibrary());
  setupLibrary();

  $("#usageBtn").addEventListener("click", () => showUsage());
  $("#sourcesBtn").addEventListener("click", () => showSources());
  setupSourceHealth(requestReindex);

  $("#askBtn").addEventListener("click", () => showAsk());
  $("#askForm").addEventListener("submit", (e) => { e.preventDefault(); submitAsk(); });
  $("#askInput").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); submitAsk(); }
  });

  document.addEventListener("keydown", (e) => {
    const tag = document.activeElement?.tagName;
    const typing = tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT";
    if (document.querySelector("dialog[open]")) return; // native dialog owns Escape/focus
    // Cmd/Ctrl-K opens the command palette from anywhere.
    if ((e.metaKey || e.ctrlKey) && (e.key === "k" || e.key === "K")) {
      e.preventDefault();
      isPaletteOpen() ? closePalette() : openPalette();
      return;
    }
    if (isPaletteOpen()) return; // palette handles its own keys
    // "/" focuses the inline search when not already typing.
    if (e.key === "/" && !typing) { e.preventDefault(); $("#search").focus(); return; }
    if (e.key === "Escape") {
      const menu = $("#collMenu");
      if (menu && !menu.hidden) { hideCollMenu(); return; }
      if (state.view === "detail") { showList(); return; }
    }

    // arrow-key navigation through results (works even while typing a query)
    if (state.view === "list") handleListKey(e);
  });

  $("#cmdkHint")?.addEventListener("click", () => openPalette());

  setupDialog();
  setupPalette();
}

// Paint inline SVGs into any static `data-icon` placeholders (topbar, dialogs).
// Dynamically-rendered views call `icon()` directly, so this runs once on boot.
function paintIcons(root = document) {
  $$("[data-icon]", root).forEach((el) => {
    const size = el.dataset.iconSize ? Number(el.dataset.iconSize) : 16;
    el.innerHTML = icon(el.dataset.icon, { size });
    delete el.dataset.icon;
  });
}

async function init() {
  paintIcons();
  setup();
  $("#reindexBtn").disabled = true;
  await refreshAll();
  // Resolve status (incl. the Ask feature flag) before routing so a deep link to
  // a disabled view is gated correctly rather than briefly rendering.
  await pollStatus();
  routeFromHash();
}

init();
