const URL_PARAM_LEVELS = "levels";
// The server shows this tag only when --read-only / LIVE_VIEWER_READ_ONLY is active.
const viewerReadOnly = document.querySelector(".read-only-tag")?.hidden === false;
const tradeMode = document.getElementById("trade-mode");
// Present only on loopback launches with an auto-generated per-launch token.
const viewerControlToken = document.querySelector('meta[name="live-viewer-control-token"]')?.content || "";
const restartableStrategies = new Set(
  document.querySelector('meta[name="live-viewer-restart-strategies"]')?.content.split(",") || []);
const URL_PARAM_MARKETS = "markets";
const URL_PARAM_STRATEGIES = "strategies";
const URL_PARAM_LOG = "log";
const URL_PARAM_CHART = "chart";
const URL_PARAM_SORT = "sort";
const URL_PARAM_VIEW = "view";
const URL_PARAM_WINDOW = "window";
const URL_PARAM_EXPANDED = "expanded";
const URL_PARAM_ORDERS = "orders";
const initialLayoutParams = new URLSearchParams(window.location.search);
const MARKET_WINDOWS = { "1m": 60000, "5m": 300000, "15m": 900000, "30m": 1800000 };
const marketChartHistory = new window.MarketChartHistory();
const expandedLadders = new Set(initialListParam(URL_PARAM_EXPANDED));
const selectedMarketStrategy = new Map();
const marketChartHover = new Map();
// Density steps for expanded contiguous-tick ladders (index 0 = normal, higher = denser/more ticks).
const LADDER_DENSITIES = [
  { rowPx: 24, fontPx: 12 },
  { rowPx: 18, fontPx: 11 },
  { rowPx: 14, fontPx: 10 },
  { rowPx: 11, fontPx: 9 },
  { rowPx: 9, fontPx: 8 },
];
const manualLadderDensity = new Map(); // canonicalInstrument -> index in LADDER_DENSITIES
for (const entry of initialLayoutParams.getAll("density")) {
  const [instrument, step] = entry.split(":");
  if (instrument && /^[0-9]$/.test(step) && Number(step) < LADDER_DENSITIES.length) {
    manualLadderDensity.set(canonicalInstrument(instrument), Number(step));
  }
}
const PRICE_CHART_SIZES = ["small", "medium", "large"];
const priceChartSizes = new Map();
for (const value of initialLayoutParams.getAll("price-size")) {
  const [instrument, size] = value.split(":");
  if (instrument && PRICE_CHART_SIZES.includes(size)) priceChartSizes.set(canonicalInstrument(instrument), size);
}
const initialViewParam = new URLSearchParams(window.location.search).get(URL_PARAM_VIEW);
let marketView = (initialViewParam === "grid" || initialViewParam === "both") ? initialViewParam : "ladders";
let marketWindowMs = MARKET_WINDOWS[new URLSearchParams(window.location.search).get(URL_PARAM_WINDOW)] || 300000;
let marketShowOrders = new URLSearchParams(window.location.search).get(URL_PARAM_ORDERS) !== "0";
function initialListParam(name) {
  const raw = new URLSearchParams(window.location.search).get(name) || "";
  return raw.split(",").map(v => String(v || "").trim().toUpperCase()).filter(Boolean);
}
const LOG_LINE_LIMIT = 2000;
// Every venue that reports a transaction hash is on Monad mainnet.
const TX_EXPLORER_URL = "https://monadvision.com/tx/";
const books = new Map();
const fairValueMidpointEmas = new Map();
const FAIR_VALUE_MIDPOINT_HALF_LIFE_MS = 10000;
const feeds = new Map();
const strategies = new Map();
// Unread errors received by this page; opening a log acknowledges them.
const strategyErrorCounts = new Map();
// A cancel or amend refused because the order had already filled is logged
// as an error but not counted: a quoting strategy races its own fills all the
// time. The bot names the reason (`RejectReason::code`); a replace whose
// parent had already left the book is one where the fill won.
const FILL_RACE_KINDS = new Set(["cancel_reject", "amend_reject"]);
const FILL_RACE_REASONS = new Set(["order_already_filled", "replaced_order_gone"]);

const unresolvedUnread = new Map();

function countsAsError(line) {
  if (line.level !== "error") return false;
  return !(FILL_RACE_KINDS.has(line.kind) && FILL_RACE_REASONS.has(line.reject_reason));
}
const strategyControlDrafts = new Map();
const QUOTE_CONTROL_FIELDS = [
  ["order_notional_limit", "Order cap (USDT)", "每笔报价的目标名义金额，以 USDT 计。实际数量按报价和可用仓位向下取整。"],
  ["half_spread_bps", "Half-spread (bps)", "买价和卖价各自偏离参考价的基准幅度。1 bps 等于 0.01%，数值越大，报价越宽。"],
  ["fair_mid_offset_bps", "Fair mid offset (bps)", "报价中心相对参考中间价的偏移。正数将买卖价一起上移，负数一起下移，0 表示跟随原价。1 bps 等于 0.01%。点击 Apply quotes 生效。"],
  ["max_position_notional", "Position cap (USDT)", "允许持有的最大净多仓或净空仓，按未加偏移的实时 fair mid 折算为 USDT。超过上限时撤掉同方向报价，仍可减仓。"],
];
const QUOTE_TUNING_FIELDS = [
  ["tuning.local.full_skew_notional", "Full skew position (USDT)", "按未加偏移的实时 fair mid 计算仓位名义金额，达到此值时偏斜拉满。"],
  ["tuning.local.entry_skew_bps", "Entry skew (bps)", "仓位偏斜拉满时，加仓侧报价额外拉远的基点数。"],
  ["tuning.local.exit_skew_bps", "Exit skew (bps)", "仓位偏斜拉满时，减仓侧报价额外靠近的基点数。"],
  ["tuning.local.extra_entry_widen_bps", "Extra entry widening (bps)", "到达满幅偏斜仓位时，加仓侧立即额外拉远的基点数。"],
  ["tuning.reprice_outward_bps", "Reprice outward (bps)", "旧单比目标报价更靠内时，超过此基点数才向外改价。"],
  ["tuning.reprice_inward_bps", "Reprice inward (bps)", "旧单比目标报价更靠外时，超过此基点数才向内改价。"],
];
const GLOBAL_QUOTE_TUNING_FIELDS = [
  ["tuning.global.skew.full_skew_notional", "Global full skew (USDT)", "全局仓位折算到当前报价品种后，达到此名义金额时全局偏斜拉满。"],
  ["tuning.global.skew.entry_skew_bps", "Global entry skew (bps)", "全局偏斜拉满时，增加全局仓位一侧拉远的基点数。"],
  ["tuning.global.skew.exit_skew_bps", "Global exit skew (bps)", "全局偏斜拉满时，减少全局仓位一侧靠近的基点数。"],
  ["tuning.global.skew.extra_entry_widen_bps", "Extra global entry widening (bps)", "到达全局满幅偏斜仓位时，加仓侧立即额外拉远的基点数。"],
  ["tuning.global.max_position_notional", "Global position cap (USDT)", "全局仓位折算到当前报价品种后，允许的最大名义金额。"],
];
const STRATEGY_MODE_ACTIONS = [
  ["start", "Normal", "Start", "Resume normal quoting"],
  ["safe-stop", "ReducePosition", "Safe stop", "Only reduce positions, then stop when flat"],
  ["force-stop", "Stopped", "Force stop", "Cancel strategy orders immediately and keep existing positions"],
];
const strategyControlFeedback = new Map();
const strategyDetailsOpen = new Set(initialLayoutParams.getAll("details").filter(Boolean));
const ladders = new Set(initialMarkets());
let ladderDrag = null;
let laddersPointerDown = false;
const MIN_LEVELS = 1;
const MAX_LEVELS = 200;
const DEFAULT_LEVELS = 8;
const STRATEGY_STALE_MS = 3000;
const STRATEGY_OFFLINE_MS = 10000;
let latestStatus = { connection: "starting", message: "starting" };
let serverBookDepth = 50;
let maxLevels = initialMaxLevels();
let maxLevelsIsUserSet = urlHasParam(URL_PARAM_LEVELS);
let viewerClockOffsetMs = 0;
let renderedInstrumentKey = "";
let emptyLaddersRendered = false;
let strategyPanelRenderDeferred = false;
let strategyPanelInteractionUntil = 0;
let hoverDetail = null;
let logStrategyId = initialStrategyId(URL_PARAM_LOG);
let logLines = [];
let logRequestToken = 0;
const chartStrategyIds = new Set(initialLayoutParams.getAll(URL_PARAM_CHART).filter(Boolean)
  .map(value => "Strategy:" + strategyDisplayName(value)));
/// The open chart's run: the server's sampled history, then statuses
/// sampled here at the same interval. `null` while it loads.
let chartHistory = null;
const individualHistories = new Map();
const chartFailures = new Set();
let chartRange = null;
/// The newest status since the last sampled point, so the lines reach "now".
let chartLatest = null;
let chartRequest = null;
let nextFullRefresh = 0;
let chartRenderTimer = null;
let chartHover = null;
let strategySort = initialSort(URL_PARAM_SORT);
// Actor tables open and close with their Risk rows, so their order is not kept
// in the URL.
let actorSort = initialSort("actor-sort");

const els = {
  instrumentPicker: document.getElementById("instrument-picker"),
  instrumentMenu: document.getElementById("instrument-menu"),
  instrumentShortcut: document.getElementById("instrument-shortcut"),
  input: document.getElementById("instrument-input"),
  options: document.getElementById("instrument-options"),
  levelsInput: document.getElementById("levels-input"),
  strategyPanel: document.getElementById("strategy-panel"),
  hoverDetail: document.getElementById("hover-detail"),
  strategyGridHead: document.getElementById("strategy-grid-head"),
  strategyCount: document.getElementById("strategy-count"),
  strategiesPanel: document.getElementById("strategies-panel"),
  logViewer: document.getElementById("log-viewer"),
  logTitle: document.getElementById("log-title"),
  logBody: document.getElementById("log-body"),
  logErrorsOnly: document.getElementById("log-errors-only"),
  logFollow: document.getElementById("log-follow"),
  chartViewer: document.getElementById("chart-viewer"),
  chartTitle: document.getElementById("chart-title"),
  chartBody: document.getElementById("chart-body"),
  available: document.getElementById("available"),
  ladders: document.getElementById("ladders"),
  statusText: document.getElementById("status-text"),
  statusDot: document.getElementById("status-dot"),
  themeToggle: document.getElementById("theme-toggle"),
};

const marketFilters = els.available ? new window.MarketFilters(els.available) : null;
const strategyFilters = new window.StrategyFilters(document.getElementById("strategy-filters"),
  () => renderStrategyPanel({ force: true }));

const allControls = document.getElementById("all-strategy-controls");
const allResult = document.getElementById("all-strategy-result");
let allControlsPending = false;
allControls.innerHTML = STRATEGY_MODE_ACTIONS.map(([action, , label, description]) =>
  `<button type="button" data-all-action="${action}" title="${description} · All strategies, including filtered rows" disabled>${label} all</button>`
).join(" ");

function needsModeChange(strategy, target) {
  const current = settableMode(strategy.mode);
  return current !== target && !(target === "ReducePosition" && current === "Stopped");
}

function updateAllControls() {
  for (const [action, target] of STRATEGY_MODE_ACTIONS) {
    allControls.querySelector(`[data-all-action="${action}"]`).disabled = viewerReadOnly || allControlsPending
      || !Array.from(strategies.values()).some(s => needsModeChange(s, target)
        && strategyControlFeedback.get(s.strategy_id)?.state !== "pending");
  }
}

allControls.addEventListener("click", async event => {
  const button = event.target.closest("button[data-all-action]");
  if (!button || button.disabled || viewerReadOnly || allControlsPending) return;
  const [action, target, label] = STRATEGY_MODE_ACTIONS.find(([name]) => name === button.dataset.allAction);
  const targets = Array.from(strategies.values()).filter(strategy => needsModeChange(strategy, target));
  const available = targets.filter(s => strategyControlFeedback.get(s.strategy_id)?.state !== "pending");
  const busy = targets.filter(s => !available.includes(s)).map(s => strategyDisplayName(s.strategy_id));
  allControlsPending = true;
  updateAllControls();
  allResult.textContent = `${label} all · Sending to ${available.length}…`;
  try {
    const results = await Promise.allSettled(available.map(s =>
      sendStrategyControl(s.strategy_id, { action, label }, { command: "set_mode", mode: target })));
    const summary = [];
    let accepted = 0;
    results.forEach((result, index) => {
      if (result.status === "fulfilled" && result.value === "success") accepted++;
      else summary.push(`${strategyDisplayName(available[index].strategy_id)} · ${result.value === "error" ? "Rejected" : "Unconfirmed"}`);
    });
    if (busy.length) summary.push(`Busy (skipped): ${busy.join(", ")}`);
    allResult.textContent = [`${label} all · ${accepted}/${available.length} accepted`, ...summary].join(" · ");
  } finally {
    allControlsPending = false;
    updateAllControls();
  }
});

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  const label = `Switch to ${theme === "dark" ? "light" : "dark"} mode`;
  els.themeToggle.setAttribute("aria-label", label);
  els.themeToggle.title = label;
  try { localStorage.setItem("live-viewer-theme", theme); } catch (_) {}
}

els.themeToggle.addEventListener("click", () => {
  const current = document.documentElement.dataset.theme === "dark" ? "dark" : "light";
  applyTheme(current === "dark" ? "light" : "dark");
});
applyTheme(document.documentElement.dataset.theme === "light" ? "light" : "dark");

window.setInterval(() => {
  renderAccountAssets();
  if (strategies.size > 0 && els.strategiesPanel.open) {
    renderStrategyPanel();
  }
  if ([...strategies.values()].some(strategy => strategy.recently_filled_orders?.length) || hasFadingTrades()) requestLadderPaint();
}, 1000);

els.strategiesPanel.open = new URLSearchParams(window.location.search).get(URL_PARAM_STRATEGIES) !== "collapsed";
function updateStrategiesTooltip() {
  els.strategiesPanel.querySelector("summary").title = els.strategiesPanel.open
    ? "Collapse strategies" : "Expand strategies";
}
updateStrategiesTooltip();
const marketsPanel = document.getElementById("markets-panel");
marketsPanel.open = initialLayoutParams.get("ladders") !== "collapsed";
els.chartViewer.open = initialLayoutParams.get("charts") !== "collapsed";
for (const panel of [els.strategiesPanel, els.chartViewer, marketsPanel]) {
  panel.querySelector("summary").addEventListener("mousedown", event => {
    // Repeated toggles should not select words or paragraphs; dragging still can.
    if (event.button === 0 && event.detail > 1) event.preventDefault();
  });
}
marketsPanel.addEventListener("toggle", () => {
  marketsPanel.querySelector("summary").title = marketsPanel.open
    ? "Collapse ladders" : "Expand ladders";
});
els.strategiesPanel.addEventListener("toggle", () => {
  updateStrategiesTooltip();
  syncUrlParams();
  if (els.strategiesPanel.open) renderStrategyPanel();
});

const strategyDivider = document.getElementById("strategy-divider");
const strategyGridScroll = document.getElementById("strategy-grid-scroll");
let preferredStrategyHeight = Math.max(0, parseInt(initialLayoutParams.get("strategy-height"), 10) || 0);

function strategyHeightLimit() {
  return Math.max(80, window.innerHeight - 180);
}

function setStrategyHeight(height) {
  const bounded = Math.round(Math.max(80, Math.min(strategyHeightLimit(), height)));
  els.strategiesPanel.style.setProperty("--strategy-table-height", `${bounded}px`);
  updateStrategyDivider();
  return bounded;
}

if (preferredStrategyHeight) setStrategyHeight(preferredStrategyHeight);

function updateStrategyDivider() {
  strategyDivider.setAttribute("aria-valuemin", "80");
  strategyDivider.setAttribute("aria-valuemax", String(strategyHeightLimit()));
  strategyDivider.setAttribute("aria-valuenow", String(Math.round(strategyGridScroll.getBoundingClientRect().height)));
}

function bindHeightDivider(divider, getHeight, resize, rows = () => 1) {
  let drag = null;
  divider.addEventListener("pointerdown", event => {
    if (event.button !== 0 || drag) return;
    event.preventDefault();
    divider.focus({ preventScroll: true });
    drag = { pointerId: event.pointerId, y: event.clientY, height: getHeight(), rows: rows() };
    divider.setPointerCapture(event.pointerId);
    divider.classList.add("resizing");
  });
  divider.addEventListener("pointermove", event => {
    if (drag?.pointerId !== event.pointerId) return;
    resize(drag.height + (event.clientY - drag.y) / drag.rows);
  });
  function finish(event) {
    if (drag?.pointerId !== event.pointerId) return;
    drag = null;
    divider.classList.remove("resizing");
    if (divider.hasPointerCapture(event.pointerId)) divider.releasePointerCapture(event.pointerId);
  }
  for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) divider.addEventListener(type, finish);
  divider.addEventListener("dblclick", () => resize(null));
  divider.addEventListener("keydown", event => {
    if (!["ArrowUp", "ArrowDown", "Home", "End"].includes(event.key)) return;
    event.preventDefault();
    resize(event.key === "Home" ? Number(divider.getAttribute("aria-valuemin"))
      : event.key === "End" ? Number(divider.getAttribute("aria-valuemax"))
      : getHeight() + (event.key === "ArrowDown" ? 20 : -20));
  });
}

bindHeightDivider(strategyDivider, () => strategyGridScroll.getBoundingClientRect().height, height => {
  if (height != null) {
    preferredStrategyHeight = setStrategyHeight(height);
    return;
  }
  preferredStrategyHeight = 0;
  els.strategiesPanel.style.removeProperty("--strategy-table-height");
  updateStrategyDivider();
});
new ResizeObserver(updateStrategyDivider).observe(strategyGridScroll);
window.addEventListener("resize", () => {
  if (preferredStrategyHeight) {
    setStrategyHeight(preferredStrategyHeight);
  } else updateStrategyDivider();
});

els.logErrorsOnly.checked = initialLayoutParams.get("log-errors") === "1";
els.logErrorsOnly.addEventListener("change", () => renderLog());
els.logFollow.addEventListener("change", () => {
  if (els.logFollow.checked) scrollLogToEnd();
});

function updatePanelVisibility() {
  document.getElementById("strategy-panels").hidden = !logStrategyId;
  els.logViewer.hidden = !logStrategyId;
}

const bookRefresh = document.getElementById("book-refresh");
const savedRefresh = new URLSearchParams(location.search).get("book-refresh");
if ([...bookRefresh.options].some(option => option.value === savedRefresh)) bookRefresh.value = savedRefresh;
let bookRefreshTimer = null;
let lastLadderPaint = -Infinity;
bookRefresh.addEventListener("change", () => {
  syncUrlParams();
  renderLadders();
});

els.levelsInput.value = String(maxLevels);

els.levelsInput.addEventListener("input", () => {
  maxLevels = parseMaxLevels(els.levelsInput.value) || MIN_LEVELS;
  maxLevelsIsUserSet = true;
  els.levelsInput.value = String(maxLevels);
  syncUrlParams();
  renderLadders();
});

for (const [id, change] of [["levels-decrease", -1], ["levels-increase", 1]]) {
  document.getElementById(id).addEventListener("click", () => {
    els.levelsInput.value = String(Math.min(MAX_LEVELS, Math.max(MIN_LEVELS, maxLevels + change)));
    els.levelsInput.dispatchEvent(new Event("input"));
  });
}

const isMacPlatform = /Mac|iPhone|iPad|iPod/i.test(navigator.platform || navigator.userAgent || "");
if (els.instrumentShortcut) {
  els.instrumentShortcut.textContent = isMacPlatform ? "⌘K" : "Ctrl K";
}

function updateInstrumentShortcutVisibility() {
  if (els.instrumentShortcut) {
    els.instrumentShortcut.hidden = els.input.value.length > 0;
  }
}

function openInstrumentMenu() {
  if (marketFilters) marketFilters.close();
  if (marketChartHover.size > 0) {
    marketChartHover.clear();
    drawVisibleMarketCharts();
  }
  renderInstrumentOptions();
  els.instrumentMenu.hidden = false;
  els.input.setAttribute("aria-expanded", "true");
  positionInstrumentMenu();
}

function closeInstrumentMenu({ blur = false } = {}) {
  els.instrumentMenu.hidden = true;
  els.input.setAttribute("aria-expanded", "false");
  if (blur) els.input.blur();
}

function renderInstrumentOptions() {
  const query = els.input.value.trim().toUpperCase();
  const instruments = Array.from(feeds.keys()).sort().filter(instrument => instrument.includes(query));
  const selected = Array.from(ladders);
  const selectable = instruments.filter(instrument => !ladders.has(instrument));
  const onlyMatch = selectable.length === 1 ? selectable[0] : null;
  const key = JSON.stringify([query, instruments, selected]);
  if (key === renderedInstrumentKey) return;
  renderedInstrumentKey = key;
  els.options.innerHTML = instruments.map(instrument => {
    const isSelected = ladders.has(instrument);
    const isHighlighted = !isSelected && instrument === onlyMatch;
    return `<button type="button" class="instrument-option${isSelected ? " is-selected" : ""}${isHighlighted ? " is-highlighted" : ""}" data-instrument="${escapeHtml(instrument)}"${isSelected ? ' title="Already open"' : ""}><span>${escapeHtml(instrument)}</span>${isSelected ? '<span class="instrument-option-check" aria-hidden="true">✓</span>' : ""}</button>`;
  }).join("") || '<div class="filter-no-matches">No matching instruments</div>';
}

function positionInstrumentMenu() {
  if (els.instrumentMenu.hidden) return;
  els.instrumentMenu.style.left = "0px";
  const rect = els.instrumentMenu.getBoundingClientRect();
  els.instrumentMenu.style.left = `${Math.min(0, window.innerWidth - rect.right - 12)}px`;
  els.instrumentMenu.style.maxHeight = `${Math.max(120, window.innerHeight - rect.top - 12)}px`;
}

els.input.addEventListener("focus", openInstrumentMenu);
els.input.addEventListener("click", openInstrumentMenu);
els.input.addEventListener("input", () => {
  updateInstrumentShortcutVisibility();
  openInstrumentMenu();
});
els.options.addEventListener("click", event => {
  const button = event.target.closest("button[data-instrument]");
  if (!button) return;
  ladders.add(button.dataset.instrument);
  syncUrlParams();
  renderLadders();
  els.input.value = "";
  updateInstrumentShortcutVisibility();
  closeInstrumentMenu({ blur: true });
});
els.instrumentPicker.addEventListener("keydown", event => {
  if (event.key === "Escape") {
    event.preventDefault();
    els.input.value = "";
    updateInstrumentShortcutVisibility();
    closeInstrumentMenu({ blur: true });
  } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    if (els.instrumentMenu.hidden) openInstrumentMenu();
    const options = [...els.options.querySelectorAll("button:not(.is-selected)")];
    const index = options.indexOf(document.activeElement);
    const next = event.key === "ArrowDown" ? index + 1 : index < 0 ? options.length - 1 : index - 1;
    event.preventDefault();
    (options[next] || els.input).focus();
  } else if (event.key === "Enter" && event.target === els.input) {
    event.preventDefault();
    els.options.querySelector("button:not(.is-selected)")?.click();
  }
});
document.addEventListener("keydown", event => {
  const mod = isMacPlatform ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey;
  if (mod && !event.altKey && event.key.toLowerCase() === "k") {
    event.preventDefault();
    if (!marketsPanel.open) marketsPanel.open = true;
    els.input.focus();
    els.input.select();
    openInstrumentMenu();
  }
});
document.addEventListener("click", event => {
  if (!els.instrumentPicker.contains(event.target)) closeInstrumentMenu();
});
els.instrumentPicker.addEventListener("focusout", event => {
  if (!els.instrumentPicker.contains(event.relatedTarget)) closeInstrumentMenu();
});
window.addEventListener("resize", positionInstrumentMenu);

if (els.available) {
  els.available.addEventListener("click", event => {
    const button = event.target.closest("button[data-feed]");
    if (!button) return;
    ladders.add(button.dataset.feed);
    syncUrlParams();
    renderLadders();
  });
}

for (const container of [els.strategyPanel, els.ladders]) {
  container.addEventListener("pointermove", event => {
    hoverDetail = event.target.closest("[data-hover-detail]")
      ? { container, x: event.clientX, y: event.clientY } : null;
    updateHoverDetail();
  });
  container.addEventListener("pointerleave", () => {
    hoverDetail = null;
    updateHoverDetail();
  });
}

els.strategyPanel.addEventListener("input", event => {
  const control = event.target.closest("[data-strategy-control]");
  if (!control) return;
  updateStrategyDraftField(control.dataset.strategyId, control.dataset.strategyControl, event.target.value);
});

els.strategyPanel.addEventListener("pointerdown", event => {
  if (event.target.closest("[data-strategy-control], button, a[href]")) {
    markStrategyPanelInteraction();
  }
});

els.strategyGridHead.addEventListener("click", event => {
  const button = event.target.closest("button[data-strategy-sort]");
  if (!button) return;
  strategySort = nextSort(strategySort, button.dataset.strategySort);
  syncUrlParams();
  renderStrategyPanel({ force: true });
});

els.strategyPanel.addEventListener("click", event => {
  const sortButton = event.target.closest("button[data-actor-sort]");
  if (sortButton) {
    actorSort = nextSort(actorSort, sortButton.dataset.actorSort);
    syncUrlParams();
    renderStrategyPanel({ force: true });
    return;
  }
  const button = event.target.closest("button[data-strategy-action]");
  if (!button) return;
  const strategyId = button.dataset.strategyId;
  const action = button.dataset.strategyAction;
  if (action === "log") {
    selectLogStrategy(strategyId);
    return;
  }
  if (action === "ladder") {
    toggleStrategyLadders(strategyId);
    return;
  }
  if (action === "chart") {
    selectChartStrategy(strategyId);
    return;
  }
  if (action === "details") {
    if (!strategyDetailsOpen.delete(strategyId)) strategyDetailsOpen.add(strategyId);
    syncUrlParams();
    renderStrategyPanel({ force: true });
    return;
  }
  markStrategyPanelInteraction();
  const control = { action, actorId: button.dataset.actorId, label: button.textContent.trim() };
  const modeAction = STRATEGY_MODE_ACTIONS.find(([name]) => name === action);
  if (modeAction) {
    sendStrategyControl(strategyId, control, { command: "set_mode", mode: modeAction[1] });
    return;
  }
  if (action === "restart-process") {
    sendStrategyControl(strategyId, control, { command: "restart_process" });
    return;
  }
  const draft = draftForStrategy(strategyId);
  if (action === "set-drawdown") {
    sendStrategyControl(strategyId, control, {
      command: "set_drawdown_params",
      drawdown_reduce: Number(draft.drawdown_reduce),
      drawdown_shutdown: Number(draft.drawdown_shutdown),
    });
  } else if (action === "reset-hwm") {
    sendStrategyControl(strategyId, control, { command: "reset_high_water_mark" });
  } else if (action === "set-quote-settings") {
    const actor = strategies.get(strategyId)?.actors?.find(actor => actor.actor_id === button.dataset.actorId);
    if (!actor?.quote_controls) return;
    try {
      sendStrategyControl(strategyId, control, quoteControlPayload(actor, draft));
    } catch (error) {
      setStrategyControlFeedback(strategyId, control, "error", error.message);
    }
  }
});

els.strategyPanel.addEventListener("focusout", () => {
  window.setTimeout(() => {
    if (strategyPanelRenderDeferred && !strategyPanelHasActiveControl()) {
      renderStrategyPanel();
    }
  }, 0);
});

els.ladders.addEventListener("pointerdown", event => {
  if (event.button !== 0 || ladderDrag) return;
  laddersPointerDown = true;
  if (event.target.closest("button, select, input")) {
    removeLadderFromEvent(event);
    return;
  }
  const handle = event.target.closest(".ladder-drag-handle");
  if (handle) {
    event.preventDefault();
    ladderDrag = {
      pointerId: event.pointerId,
      x: event.clientX,
      y: event.clientY,
      element: handle.closest(".ladder, .grid-tile"),
      moved: false,
    };
    els.ladders.setPointerCapture(event.pointerId);
    return;
  }
  removeLadderFromEvent(event);
});

els.ladders.addEventListener("pointermove", event => {
  if (ladderDrag?.pointerId !== event.pointerId) return;
  if (!ladderDrag.moved && Math.hypot(event.clientX - ladderDrag.x, event.clientY - ladderDrag.y) < 5) return;
  ladderDrag.moved = true;
  ladderDrag.element.classList.add("ladder-dragging");
  const target = document.elementFromPoint(event.clientX, event.clientY)?.closest(".ladder, .grid-tile");
  if (!target || target === ladderDrag.element || target.parentElement !== els.ladders) return;
  const children = Array.from(els.ladders.children);
  const after = children.indexOf(ladderDrag.element) < children.indexOf(target);
  els.ladders.insertBefore(ladderDrag.element, after ? target.nextSibling : target);
});

function finishLadderDrag(event) {
  if (ladderDrag?.pointerId !== event.pointerId) return;
  const { pointerId, moved } = ladderDrag;
  ladderDrag = null;
  laddersPointerDown = false;
  if (moved && event.type === "pointerup") {
    const ordered = Array.from(els.ladders.children, element => element.dataset.instrument);
    // Preserve any ladders added while live rendering was paused.
    const added = Array.from(ladders).filter(instrument => !ordered.includes(instrument));
    const remaining = ordered.filter(instrument => ladders.has(instrument));
    ladders.clear();
    [...remaining, ...added].forEach(instrument => ladders.add(instrument));
    syncUrlParams();
  }
  if (els.ladders.hasPointerCapture(pointerId)) els.ladders.releasePointerCapture(pointerId);
  renderLadders();
}

els.ladders.addEventListener("pointerup", finishLadderDrag);
els.ladders.addEventListener("pointercancel", finishLadderDrag);
els.ladders.addEventListener("lostpointercapture", finishLadderDrag);

window.addEventListener("pointerup", () => {
  if (!laddersPointerDown) return;
  laddersPointerDown = false;
});
window.addEventListener("pointercancel", () => {
  laddersPointerDown = false;
});

els.ladders.addEventListener("click", event => {
  const sizeButton = event.target.closest("button[data-price-size]");
  if (sizeButton) {
    laddersPointerDown = false;
    const instrument = canonicalInstrument(sizeButton.dataset.instrument);
    priceChartSizes.set(instrument, sizeButton.dataset.priceSize);
    syncUrlParams();
    renderLadders();
    return;
  }
  const zoomBtn = event.target.closest("button[data-ladder-zoom]");
  if (zoomBtn) {
    event.preventDefault();
    event.stopPropagation();
    laddersPointerDown = false;
    const inst = canonicalInstrument(zoomBtn.dataset.instrument);
    const delta = Number(zoomBtn.dataset.ladderZoom);
    const cur = ladderDensityIndex(inst);
    const next = Math.max(0, Math.min(LADDER_DENSITIES.length - 1, cur + delta));
    manualLadderDensity.set(inst, next);
    renderLadders();
    return;
  }
  const expandBtn = event.target.closest("button[data-expand-ladder]");
  if (expandBtn) {
    event.preventDefault();
    event.stopPropagation();
    laddersPointerDown = false;
    const inst = canonicalInstrument(expandBtn.dataset.expandLadder);
    if (marketView === "both") {
      // Switching off one chart from "Both" drops into "Ladders" with all other ladders kept expanded.
      for (const other of ladders) expandedLadders.add(canonicalInstrument(other));
      expandedLadders.delete(inst);
      marketView = "ladders";
    } else if (expandedLadders.has(inst)) {
      expandedLadders.delete(inst);
    } else {
      expandedLadders.add(inst);
    }
    syncMarketToolbarState();
    syncUrlParams();
    renderLadders();
    return;
  }
  laddersPointerDown = false;
  removeLadderFromEvent(event);
});

els.ladders.addEventListener("change", event => {
  const sel = event.target.closest("select.market-strat-select");
  if (!sel) return;
  selectedMarketStrategy.set(sel.dataset.instrument, sel.value);
  sel.blur();
  renderLadders();
});

els.ladders.addEventListener("pointermove", event => {
  const wrap = event.target.closest(".ladder-chart-wrap[data-chart-instrument]");
  if (!wrap) {
    if (marketChartHover.size > 0) {
      marketChartHover.clear();
      drawVisibleMarketCharts();
    }
    return;
  }
  const inst = wrap.dataset.chartInstrument;
  const rect = wrap.getBoundingClientRect();
  const leftPad = Number(wrap.dataset.leftPad || 0);
  const rightPad = Number(wrap.dataset.rightPad || 0);
  const xFrac = Math.min(1, Math.max(0, (event.clientX - rect.left - leftPad) / Math.max(1, rect.width - leftPad - rightPad)));
  marketChartHover.clear();
  marketChartHover.set(inst, { xFrac });
  drawVisibleMarketCharts();
});

els.ladders.addEventListener("pointerleave", () => {
  if (marketChartHover.size === 0) return;
  marketChartHover.clear();
  drawVisibleMarketCharts();
});

document.addEventListener("click", event => {
  const viewBtn = event.target.closest("[data-market-view]");
  if (viewBtn) {
    const v = viewBtn.dataset.marketView;
    marketView = (v === "grid" || v === "both") ? v : "ladders";
    syncMarketToolbarState();
    syncUrlParams();
    renderLadders();
    return;
  }
  const winBtn = event.target.closest("[data-market-window]");
  if (winBtn) {
    const ms = Number(winBtn.dataset.marketWindow);
    if (Number.isFinite(ms) && ms > 0) {
      marketWindowMs = ms;
      syncMarketToolbarState();
      syncUrlParams();
      drawVisibleMarketCharts();
    }
    return;
  }
  const ordersBtn = event.target.closest("[data-market-orders-toggle]");
  if (ordersBtn) {
    marketShowOrders = !marketShowOrders;
    syncMarketToolbarState();
    syncUrlParams();
    drawVisibleMarketCharts();
    return;
  }
  const sortBtn = event.target.closest("[data-market-sort-alpha]");
  if (sortBtn) {
    const sorted = Array.from(ladders).sort((a, b) => a.localeCompare(b));
    ladders.clear();
    sorted.forEach(inst => ladders.add(inst));
    syncUrlParams();
    renderLadders();
    return;
  }
  const sortLiveBtn = event.target.closest("[data-market-sort-live]");
  if (sortLiveBtn) {
    const hasLiveStrategy = inst =>
      strategiesForInstrument(inst).some(s => String(s.mode || "").toLowerCase() !== "stopped");
    const live = [];
    const rest = [];
    for (const inst of ladders) {
      if (hasLiveStrategy(inst)) live.push(inst);
      else rest.push(inst);
    }
    ladders.clear();
    [...live, ...rest].forEach(inst => ladders.add(inst));
    syncUrlParams();
    renderLadders();
  }
});

function syncMarketToolbarState() {
  document.querySelectorAll("[data-market-view]").forEach(btn => {
    const active = btn.dataset.marketView === marketView;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-pressed", String(active));
  });
  document.querySelectorAll("[data-market-window]").forEach(btn => {
    const active = Number(btn.dataset.marketWindow) === marketWindowMs;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-pressed", String(active));
  });
  document.querySelectorAll("[data-market-orders-toggle]").forEach(btn => {
    btn.classList.toggle("active", marketShowOrders);
    btn.setAttribute("aria-pressed", String(marketShowOrders));
  });
}

function canonicalInstrument(value) {
  return String(value || "").trim().toUpperCase();
}

function quoteAsset(instrument) {
  const symbol = canonicalInstrument(instrument).split(".").pop().replace(/P$/, "");
  return ["USDT", "USDC", "AUSD", "USD"].find(asset => symbol.length > asset.length && symbol.endsWith(asset));
}

function usdtRate(asset) {
  if (asset === "USDT") return 1;
  if (!asset) return null;
  for (const book of books.values()) {
    const pair = book.instrument.split(".").pop();
    if (pair !== asset + "USDT" && pair !== "USDT" + asset) continue;
    const age = currentViewerUnixMs() - Number(book.last_update_ns) / 1e6;
    if (!book.valid || !(age >= -1000 && age <= 30000) || !(book.mid > 0)
        || !(book.best_bid?.price > 0 && book.best_ask?.price >= book.best_bid.price)) continue;
    return pair === asset + "USDT" ? book.mid : 1 / book.mid;
  }
  return null;
}

function strategyCurrency(strategy) {
  const assets = new Set(strategyInstruments(strategy || {}).map(quoteAsset));
  return assets.size === 1 ? [...assets][0] : null;
}

function asUsdt(value, currency) {
  const amount = finiteOrNull(value);
  if (amount === 0) return 0;
  const rate = usdtRate(currency);
  return amount == null || rate == null ? null : amount * rate;
}

function money(value, currency, format = formatDisplayAmount) {
  return format(asUsdt(value, currency)) || "—";
}

function marketPrice(instrument, price, format = formatPrice) {
  return money(price, quoteAsset(instrument), format);
}

function actorFairValueUsdt(actor) {
  return actor.fair_value_is_valid
    ? asUsdt(actor.fair_value_number, quoteAsset(actor.instrument)) : null;
}

function positionNotional(strategy, instrument, quantity) {
  if (!quantity) return 0;
  const actor = (strategy.actors || []).find(a => canonicalInstrument(a.instrument) === instrument && a.fair_value_is_valid);
  const mark = finiteOrNull(actor?.fair_value_number);
  return mark > 0 ? asUsdt(quantity * mark, quoteAsset(instrument)) : null;
}

function applySnapshot(snapshot) {
  if (snapshot.now_unix_ms != null && Number.isFinite(Number(snapshot.now_unix_ms))) {
    viewerClockOffsetMs = Date.now() - Number(snapshot.now_unix_ms);
  }
  serverBookDepth = parseMaxLevels(snapshot.book_depth) || serverBookDepth;
  if (!maxLevelsIsUserSet) {
    maxLevels = Math.min(DEFAULT_LEVELS, serverBookDepth);
    els.levelsInput.value = String(maxLevels);
    if (ladders.size > 0 && !urlHasParam(URL_PARAM_LEVELS)) {
      syncUrlParams();
    }
  }
  latestStatus = snapshot.status || latestStatus;
  addAvailableInstruments(snapshot.available_instruments);
  books.clear();
  for (const feed of snapshot.feeds || []) {
    feeds.set(feed.instrument, feed);
  }
  for (const book of snapshot.books || []) {
    books.set(book.instrument, book);
    if (!feeds.has(book.instrument)) {
      feeds.set(book.instrument, { instrument: book.instrument, feed_id: book.instrument, channel: "default" });
    }
  }
  const previousStrategyCount = strategies.size;
  for (const strategy of snapshot.strategies || []) {
    if (shouldApplyStrategyStatus(strategies.get(strategy.strategy_id), strategy)) {
      strategies.set(strategy.strategy_id, strategy);
      rememberQuoteDistances(strategy);
      if (chartStrategyIds.size === 1 && chartStrategyIds.has(strategy.strategy_id)) appendChartStatus(strategy);
      for (const instrument of strategyInstruments(strategy)) {
        if (!feeds.has(instrument)) feeds.set(instrument, { instrument, feed_id: instrument });
      }
      syncStrategyDraft(strategy);
    }
  }
  if (strategies.size !== previousStrategyCount && els.chartViewer.open) {
    loadChartHistory();
  }
  syncLadderSubscriptions();
  updateFairValueMidpointEmas(performance.now());
  marketChartHistory.recordSnapshot(currentViewerUnixMs(), books, strategies, {
    canonicalInstrument,
    strategyTelemetryStatus,
    finiteOrNull,
  });
  render();
}

// Instruments seen live; the server lists them in its first snapshot and
// sends an `instruments` event when the list changes.
function addAvailableInstruments(instruments) {
  for (const instrument of instruments || []) {
    if (!feeds.has(instrument)) feeds.set(instrument, { instrument, feed_id: instrument, channel: "default" });
  }
}

function fairValueMidpointKey(strategy, actor) {
  return JSON.stringify([strategy.strategy_id, strategy.session_id, actor.actor_id,
    canonicalInstrument(actor.instrument), actor.valuation]);
}

function updateFairValueMidpointEmas(nowMs) {
  const active = new Set();
  for (const strategy of strategies.values()) {
    if (strategyTelemetryStatus(strategy).label !== "Online") continue;
    for (const actor of strategy.actors || []) {
      const book = books.get(canonicalInstrument(actor.instrument));
      const mid = finiteOrNull(book?.mid);
      const value = finiteOrNull(actor.fair_value_number);
      if (!actor.fair_value_is_valid || value === null || mid === null || mid <= 0
          || book.valid === false) continue;
      const sample = (value - mid) / mid * 10000;
      if (!Number.isFinite(sample)) continue;
      const key = fairValueMidpointKey(strategy, actor);
      active.add(key);
      const previous = fairValueMidpointEmas.get(key);
      const elapsed = previous ? Math.max(0, nowMs - previous.time) : 0;
      const weight = -Math.expm1(-Math.LN2 * elapsed / FAIR_VALUE_MIDPOINT_HALF_LIFE_MS);
      fairValueMidpointEmas.set(key, {
        value: previous ? previous.value + weight * (sample - previous.value) : sample,
        time: nowMs,
      });
    }
  }
  for (const key of fairValueMidpointEmas.keys()) {
    if (!active.has(key)) fairValueMidpointEmas.delete(key);
  }
}

function renderFairValueMidpointEma(strategy) {
  const labels = new Map();
  for (const actor of strategy.actors || []) {
    const instrument = canonicalInstrument(actor.instrument);
    const ema = fairValueMidpointEmas.get(fairValueMidpointKey(strategy, actor));
    const rounded = ema && strategyTelemetryStatus(strategy).label === "Online"
      ? Number(ema.value.toFixed(2)) : null;
    const label = rounded === null ? "—" : `${rounded > 0 ? "+" : ""}${rounded.toFixed(2)}`;
    const key = JSON.stringify([instrument, label]);
    const group = labels.get(key) || { instrument, label, actors: [] };
    group.actors.push(actor.actor_id);
    labels.set(key, group);
  }
  return Array.from(labels.values(), group =>
    `<div title="${escapeHtml(`${group.instrument}: ${group.actors.join(", ")}`)}">${escapeHtml(group.label)}</div>`
  ).join("") || "—";
}

function shouldApplyStrategyStatus(existing, incoming) {
  if (!existing) return true;
  if (existing.session_id !== incoming.session_id) return true;
  return Number(incoming.sequence ?? 0) >= Number(existing.sequence ?? 0);
}

function render() {
  renderStatus();
  renderAccountAssets();
  els.strategyCount.textContent = strategies.size > 0 ? String(strategies.size) : "";
  if (els.strategiesPanel.open) {
    renderStrategyPanel();
  }
  renderAvailable();
  requestLadderPaint();
}

function renderStrategyPanel({ force = false } = {}) {
  updateAllControls();
  const filterItems = Array.from(strategies.values(), strategy => ({
    strategy,
    telemetry: [strategyTelemetryStatus(strategy).label],
    state: [strategy.mode === "ReducePosition" ? "Reduce" : strategy.mode || "Unknown"],
    instrument: strategyInstruments(strategy),
  }));
  strategyFilters.update(filterItems.map(({ strategy, ...item }) => item));
  if (!force && strategyPanelHasActiveControl()) {
    strategyPanelRenderDeferred = true;
    return;
  }
  strategyPanelRenderDeferred = false;
  const items = sortRows(
    filterItems.filter(item => strategyFilters.matches(item)).map(item => item.strategy)
      .sort((a, b) => a.strategy_id.localeCompare(b.strategy_id)),
    STRATEGY_SORT_VALUES,
    strategySort,
  );
  renderStrategySortHeaders();
  els.strategyPanel.innerHTML = items.length > 0
    ? items.map(renderStrategyRow).join("")
    : `<tr class="empty-row"><td colspan="${STRATEGY_GRID_COLUMNS}">${strategies.size ? "No strategies match these filters" : "No strategy has published status yet"}</td></tr>`;
  if (hoverDetail?.container === els.strategyPanel) updateHoverDetail();
}

function strategyPanelHasActiveControl() {
  const active = document.activeElement;
  // Keep links in the DOM through pointer clicks and keyboard activation.
  return Boolean(active && els.strategyPanel.contains(active) && active.closest("[data-strategy-control], a[href]"))
    || Boolean(els.strategyPanel.querySelector(".strategy-control [title]:hover"))
    || Date.now() < strategyPanelInteractionUntil;
}

function markStrategyPanelInteraction() {
  strategyPanelInteractionUntil = Date.now() + 1000;
}

const MARKOUT_HORIZONS_SECONDS = [0, 1, 2, 4, 8, 16];

const STRATEGY_GRID_COLUMNS = 20 + MARKOUT_HORIZONS_SECONDS.length;

const TELEMETRY_SORT_ORDER = { Online: 0, Stale: 1, Offline: 2, Unknown: 3 };

// What each sortable column orders by. A value of null (an invalid mark, no
// PnL yet) sorts last in either direction.
const STRATEGY_SORT_VALUES = {
  strategy: strategy => strategy.strategy_id,
  state: strategy => strategy.mode,
  instruments: strategy => strategyInstruments(strategy).join(","),
  telemetry: strategy => TELEMETRY_SORT_ORDER[strategyTelemetryStatus(strategy).label],
  pnl: strategy => asUsdt(strategy.pnl, strategyCurrency(strategy)),
  // Positions are in different units, so they compare instrument by
  // instrument in the order the column lists them, never summed.
  positions: strategy => {
    const positions = new Map((strategy.positions || [])
      .map(position => [canonicalInstrument(position.instrument), position.position]));
    return strategyInstruments(strategy).map(instrument => positionNotional(strategy, instrument, positions.get(instrument) ?? 0));
  },
  fair_value: strategy => (strategy.actors || []).map(actorFairValueUsdt),
  open_orders: strategy => (strategy.active_orders || []).length,
  submits: strategy => finiteOrNull(strategy.submit_actions_sent ?? 0),
  cancels: strategy => finiteOrNull(strategy.cancel_actions_sent ?? 0),
  fills: strategy => finiteOrNull(strategy.fills ?? 0),
  rejects: strategy => finiteOrNull(strategy.rejects),
  cancel_rejects: strategy => finiteOrNull(strategy.cancel_rejects),
  volume: strategy => asUsdt(strategy.fill_volume_quote ?? 0, strategyCurrency(strategy)),
  gas: strategy => asUsdt(strategy.gas_spent_mon, "MON"),
  ...Object.fromEntries(MARKOUT_HORIZONS_SECONDS
    .map(seconds => [`markout_${seconds}s`, strategy => strategyMarkout(strategy, seconds)])),
  errors: strategy => strategyErrorCounts.get(strategy.strategy_id) || 0,
};

const ACTOR_SORT_VALUES = {
  actor: actor => actor.actor_id,
  instrument: actor => actor.instrument,
  valuation: actor => actor.valuation,
  fair_value: actor => actor.fair_value_is_valid ? finiteOrNull(actor.fair_value_number) : null,
};

function initialSort(name) {
  const value = initialLayoutParams.get(name) || "";
  const descending = value.startsWith("-");
  return { key: descending ? value.slice(1) : value, descending };
}

/// A first click sorts a column ascending; clicking it again reverses it.
function nextSort(sort, key) {
  return sort.key === key ? { key, descending: !sort.descending } : { key, descending: false };
}

/// Rows keep their incoming order when the sort is unset, unknown, or tied.
function sortRows(rows, sortValues, sort) {
  if (!Object.hasOwn(sortValues, sort.key)) return rows;
  const value = sortValues[sort.key];
  const keyed = rows.map(row => ({ row, value: value(row) }));
  keyed.sort((a, b) => {
    if (a.value == null || b.value == null) {
      return (a.value == null) - (b.value == null);
    }
    const order = compareSortValues(a.value, b.value);
    return sort.descending ? -order : order;
  });
  return keyed.map(entry => entry.row);
}

function compareSortValues(a, b) {
  if (Array.isArray(a)) {
    for (let index = 0; index < Math.max(a.length, b.length); index += 1) {
      if (a[index] == null || b[index] == null) {
        if (a[index] !== b[index]) return (a[index] == null) - (b[index] == null);
        continue;
      }
      const order = compareSortValues(a[index], b[index]);
      if (order !== 0) return order;
    }
    return 0;
  }
  if (typeof a === "number") return a - b;
  return String(a).localeCompare(String(b), undefined, { numeric: true });
}

function finiteOrNull(value) {
  const number = Number(value);
  return value == null || !Number.isFinite(number) ? null : number;
}

function sortAttributes(sort, key) {
  return sort.key === key ? ` aria-sort="${sort.descending ? "descending" : "ascending"}"` : "";
}

/// The strategy grid's head is static, so its sort marks are set in place.
function renderStrategySortHeaders() {
  for (const button of els.strategyGridHead.querySelectorAll("button[data-strategy-sort]")) {
    const th = button.closest("th");
    if (button.dataset.strategySort === strategySort.key) {
      th.setAttribute("aria-sort", strategySort.descending ? "descending" : "ascending");
    } else {
      th.removeAttribute("aria-sort");
    }
  }
}

// Snapshots replace both table rows and ladder cards. Keep their tooltip
// outside the refreshed markup and read the current value under the pointer.
function updateHoverDetail() {
  const tooltip = els.hoverDetail;
  const { container, x, y } = hoverDetail || {};
  const target = container && document.elementFromPoint(x, y)?.closest("[data-hover-detail]");
  if (!target || !container.contains(target)) {
    tooltip.hidden = true;
    return;
  }
  const detail = target.dataset.hoverDetail;
  if (tooltip.textContent !== detail) tooltip.textContent = detail;
  tooltip.hidden = false;
  const { offsetWidth: width, offsetHeight: height } = tooltip;
  tooltip.style.left = `${Math.max(8, Math.min(x + 12, window.innerWidth - width - 8))}px`;
  tooltip.style.top = `${y + height + 16 <= window.innerHeight ? y + 12 : Math.max(8, y - height - 8)}px`;
}

const quoteDistanceStorageKey = "quote-distances-last:" + (tradeMode?.dataset.account || "");
const recentQuoteDistances = new Map();
try {
  for (const [key, value] of JSON.parse(localStorage.getItem(quoteDistanceStorageKey) || "[]")) {
    if (value?.quote_breakdown?.midpoint > 0 && value.price > 0) recentQuoteDistances.set(key, value);
  }
} catch (_) {}
let quoteDistanceSaveTimer = null;
function saveQuoteDistances() {
  if (quoteDistanceSaveTimer === null) return;
  clearTimeout(quoteDistanceSaveTimer);
  quoteDistanceSaveTimer = null;
  try { localStorage.setItem(quoteDistanceStorageKey, JSON.stringify([...recentQuoteDistances])); } catch (_) {}
}
window.addEventListener("pagehide", saveQuoteDistances);

function quoteDistanceKey(strategy, instrument, side) {
  return JSON.stringify([strategy.strategy_id, instrument, side]);
}

function innermostQuotes(strategy) {
  const orders = new Map();
  for (const order of strategy.active_orders || []) {
    if (order.time_in_force !== "gtc" || !["resting", "pending_submit"].includes(order.status)
        || !(order.price > 0)) continue;
    const key = quoteDistanceKey(strategy, canonicalInstrument(order.instrument), order.side);
    const inner = orders.get(key);
    if (!inner || (order.side === "sell" ? order.price < inner.price : order.price > inner.price)
        || (order.price === inner.price && order.created_timestamp > inner.created_timestamp)) {
      orders.set(key, order);
    }
  }
  return orders;
}

function rememberQuoteDistances(strategy) {
  for (const [key, order] of innermostQuotes(strategy)) {
    if (!(order.quote_breakdown?.midpoint > 0)) continue;
    const { instrument, actor_id, side, price, quote_breakdown } = order;
    const value = { instrument, actor_id, side, price, quote_breakdown };
    if (JSON.stringify(recentQuoteDistances.get(key)) === JSON.stringify(value)) continue;
    recentQuoteDistances.set(key, value);
    if (quoteDistanceSaveTimer === null) quoteDistanceSaveTimer = setTimeout(saveQuoteDistances, 1000);
  }
}

function renderQuoteDistances(strategy, instruments, side) {
  const orders = innermostQuotes(strategy);
  return instruments.map(instrument => {
    const key = quoteDistanceKey(strategy, instrument, side);
    const order = orders.get(key);
    if (order?.quote_breakdown?.midpoint > 0) return renderQuoteDistance(order);
    const previous = recentQuoteDistances.get(key);
    return previous ? renderQuoteDistance(previous, true) : renderQuoteDistance(order);
  }).join("") || "—";
}

function renderQuoteDistance(order, held = false) {
  if (!order) return "<div>—</div>";
  const quote = order.quote_breakdown;
  if (!(quote?.midpoint > 0)) {
    return '<div title="Submission-time breakdown unavailable for this order">—</div>';
  }
  const distance = (order.price - quote.midpoint) / quote.midpoint * 10000;
  const signedBps = (value, decimals) => {
    const label = formatNumber(value, decimals);
    return label === "-0" ? "0" : (Number(label) > 0 ? "+" : "") + label;
  };
  const skewLabel = value => (order.side === "sell" ? value : -value) < 0 ? "Exit skew" : "Entry skew";
  const parts = [
    ["FV vs Mid", quote.fair_value_bps],
    ["Fair mid offset", quote.fair_mid_offset_bps],
    ["Half spread", quote.half_spread_bps],
    [skewLabel(quote.local_skew_bps), quote.local_skew_bps],
    ["Extra entry widen", quote.local_widen_bps],
    ["Global " + skewLabel(quote.global_skew_bps).toLowerCase(), quote.global_skew_bps],
    ["Global extra entry widen", quote.global_widen_bps],
    ["Price grid", quote.price_grid_bps],
    ["Post-only bound", quote.post_only_bps],
    ["Ladder placement", quote.ladder_bps],
  ];
  const detail = [
    ...(held ? ["Last observed quote"] : []),
    `${order.instrument} · ${order.actor_id}`,
    `At submission · Mid ${quote.midpoint} · FV ${quote.fair_value} · Order ${order.price}`,
    ...parts.filter(([, value]) => Number.isFinite(value) && signedBps(value, 6) !== "0")
      .map(([label, value]) => `${label}  ${signedBps(value, 6)} bps`),
    `Total  ${signedBps(distance, 6)} bps`,
  ];
  return `<div class="quote-distance" data-hover-detail="${escapeHtml(detail.join("\n"))}">${signedBps(distance, 2)}</div>`;
}

function renderStrategyRow(strategy) {
  const id = escapeHtml(strategy.strategy_id);
  const draft = draftForStrategy(strategy.strategy_id);
  const telemetry = strategyTelemetryStatus(strategy);
  const feedback = strategyControlFeedback.get(strategy.strategy_id);
  const controlsDisabled = viewerReadOnly || feedback?.state === "pending";
  const detailsOpen = strategyDetailsOpen.has(strategy.strategy_id);
  const logSelected = strategy.strategy_id === logStrategyId;
  const instruments = strategyInstruments(strategy);
  const laddersVisible = strategyLaddersVisible(instruments);
  const pnl = Number(strategy.pnl);
  const pnlClass = !Number.isFinite(pnl) || pnl === 0 ? "" : pnl > 0 ? " pnl-positive" : " pnl-negative";
  const fairValue = (strategy.actors || []).map(actor => {
    const value = actorFairValueUsdt(actor);
    const title = escapeHtml(`${actor.instrument} · ${actor.valuation}`);
    return `<div title="${title}">${value === null ? "—" : escapeHtml(formatPrice(value))}</div>`;
  }).join("") || "—";
  // A strategy holds every Actor while any of its feeds is invalid: not yet
  // seeded, stale (its data arriving too old), crossed (best bid above best
  // ask), or gapped (messages lost on the way here). Name the feeds holding it.
  const crossedFeeds = (strategy.feeds || []).filter(feed => feed.crossed === true).map(feed => feed.instrument);
  const staleFeeds = (strategy.feeds || []).filter(feed => feed.stale === true).map(feed => feed.instrument);
  const gappedFeeds = (strategy.feeds || []).filter(feed => feed.gapped === true).map(feed => feed.instrument);
  const unseededFeeds = (strategy.feeds || [])
    .filter(feed => feed.valid === false && feed.stale !== true && feed.crossed !== true && feed.gapped !== true)
    .map(feed => feed.instrument);
  const feedsBadge = strategy.feeds_valid === false
    ? crossedFeeds.length > 0
      ? `<span class="mode-badge warn" title="Best bid above best ask on ${escapeHtml(crossedFeeds.join(", "))}; orders cancelled until it uncrosses">crossed</span>`
      : staleFeeds.length > 0
      ? `<span class="mode-badge warn" title="Data arriving too old on ${escapeHtml(staleFeeds.join(", "))}; orders cancelled until it is fresh">stale</span>`
      : gappedFeeds.length > 0
      ? `<span class="mode-badge warn" title="Messages lost on the way from the recorder on ${escapeHtml(gappedFeeds.join(", "))}; orders cancelled until the hold runs out">gapped</span>`
      : `<span class="mode-badge warn" title="Waiting for a snapshot on ${escapeHtml(unseededFeeds.join(", ") || "a feed")}">unseeded</span>`
    : "";
  const row = `<tr class="strategy-row${logSelected ? " selected-log" : ""}">
    <td class="col-strategy">
      <div class="strategy-identity">
        <span class="strategy-title" title="${id}">${escapeHtml(strategyDisplayName(strategy.strategy_id))}</span>
      </div>
    </td>
    <td><span class="telemetry-badge ${telemetry.className}" title="${escapeHtml(telemetry.title)}">${escapeHtml(telemetry.label)}</span></td>
    <td class="col-state">
      <div class="strategy-identity">
        <span class="mode-badge${strategy.mode === "Stopped" ? " stopped" : ""}">${escapeHtml(strategy.mode === "ReducePosition" ? "Reduce" : strategy.mode)}</span>
        ${feedsBadge}
      </div>
    </td>
    <td class="col-controls">
      <div class="strategy-row-controls">
        ${STRATEGY_MODE_ACTIONS.map(([action, mode, label, description]) =>
          `<button type="button" data-strategy-id="${id}" data-strategy-action="${action}" title="${description}"${controlsDisabled || settableMode(strategy.mode) === mode ? " disabled" : ""}${strategyControlPending(feedback, action)}>${label}</button>`
        ).join("")}
        ${restartableStrategies.has(strategy.strategy_id)
          ? `<button type="button" data-strategy-id="${id}" data-strategy-action="restart-process" title="Restart the strategy process and reload the venue position"${controlsDisabled ? " disabled" : ""}${strategyControlPending(feedback, "restart-process")}>Restart</button>` : ""}
        <button type="button" class="${detailsOpen ? "active" : ""}" data-strategy-id="${id}" data-strategy-action="details" aria-label="Details" title="Details" aria-expanded="${detailsOpen}"><svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 11v6"/><circle cx="12" cy="7" r="1" fill="currentColor" stroke="none"/></svg></button>
        <button type="button" class="${laddersVisible ? "active" : ""}" aria-label="Ladder" aria-pressed="${laddersVisible}" data-strategy-id="${id}" data-strategy-action="ladder" title="Ladder"${instruments.length > 0 ? "" : " disabled"}><svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24"><path fill="var(--ask)" d="M13 2h9v2h-9zM13 6h7v2h-7zM13 10h5v2h-5z"/><path fill="var(--bid)" d="M6 13h5v2H6zM4 17h7v2H4zM2 21h9v2H2z"/></svg></button>
        <button type="button" class="${chartStrategyIds.has(strategy.strategy_id) ? "active" : ""}" aria-label="Chart" aria-pressed="${chartStrategyIds.has(strategy.strategy_id)}" data-strategy-id="${id}" data-strategy-action="chart" title="Chart"><svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M3 3v18h18M6 16l5-6 4 3 6-8"/></svg></button>
      </div>
      ${!detailsOpen || feedback?.action === "restart-process" || STRATEGY_MODE_ACTIONS.some(([action]) => action === feedback?.action)
        ? renderStrategyControlFeedback(feedback) : ""}
    </td>
    <td class="col-log">
      <button type="button" class="${logSelected ? "active" : ""}" aria-label="Log" aria-pressed="${logSelected}" title="Log" data-strategy-id="${id}" data-strategy-action="log"><svg aria-hidden="true" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M6 3h9l4 4v14H6zM14 3v5h5M9 12h7M9 16h7"/></svg></button>
    </td>
    <td class="col-instruments">${instruments.map(instrument => `<div>${escapeHtml(instrument)}</div>`).join("")}</td>
    <td class="num${pnlClass}">${escapeHtml(money(strategy.pnl, strategyCurrency(strategy)))}</td>
    <td class="num">${renderStrategyPositions(strategy, instruments)}</td>
    <td class="num">${fairValue}</td>
    <td class="num">${renderFairValueMidpointEma(strategy)}</td>
    <td class="num">${renderQuoteDistances(strategy, instruments, "sell")}</td>
    <td class="num">${renderQuoteDistances(strategy, instruments, "buy")}</td>
    <td class="num">${(strategy.active_orders || []).length}</td>
    <td class="num">${escapeHtml(formatInteger(strategy.submit_actions_sent ?? 0))}/${escapeHtml(formatInteger(strategy.cancel_actions_sent ?? 0))}</td>
    <td class="num">${escapeHtml(formatInteger(strategy.fills ?? 0))}</td>
    <td class="num">${escapeHtml(formatInteger(strategy.rejects))}</td>
    <td class="num">${escapeHtml(formatInteger(strategy.cancel_rejects))}</td>
    <td class="num">${escapeHtml(money(strategy.fill_volume_quote ?? 0, strategyCurrency(strategy)))}</td>
    <td class="num col-errors${strategyErrorCounts.get(strategy.strategy_id) > 0 ? " has-errors" : ""}">${strategyErrorCounts.get(strategy.strategy_id) || 0}</td>
    <td class="num">${escapeHtml(money(strategy.gas_spent_mon, "MON"))}</td>
    ${MARKOUT_HORIZONS_SECONDS.map(seconds => renderMarkoutCell(strategy, seconds)).join("")}
  </tr>`;
  return detailsOpen ? row + renderStrategyDetailRow(strategy, draft, telemetry, controlsDisabled ? " disabled" : "") : row;
}

/// The bot rounds markouts to cents. A strategy built before markouts sends
/// none, which shows blank and sorts last.
function strategyMarkout(strategy, seconds) {
  return asUsdt(markoutNetOfFees((strategy.markouts || []).find(entry => entry.horizon_seconds === seconds)), strategyCurrency(strategy));
}

/// A horizon's markout net of the fees of the fills in it, as the server's
/// chart history keeps it (`ViewerStrategyMarkout::net_quote`). A bot from
/// before fees were counted sends none, so its markout shows before fees.
function markoutNetOfFees(entry) {
  const markout = finiteOrNull(entry?.markout_quote);
  if (markout == null) return null;
  return Math.round((markout - (finiteOrNull(entry.fee_quote) ?? 0)) * 100) / 100;
}

function renderMarkoutCell(strategy, seconds) {
  const markout = strategyMarkout(strategy, seconds);
  const sign = markout == null || markout === 0 ? "" : markout > 0 ? " pnl-positive" : " pnl-negative";
  return `<td class="num${sign}">${escapeHtml(formatDisplayAmount(markout) || "—")}</td>`;
}

/// Every strategy ID starts with `Strategy:`, so the grid leaves it off.
function strategyDisplayName(strategyId) {
  return String(strategyId).replace(/^Strategy:/, "");
}

function initialStrategyId(param) {
  const value = new URLSearchParams(window.location.search).get(param) || "";
  return value ? `Strategy:${strategyDisplayName(value)}` : "";
}

// Instruments trade in different units, so each position is shown on its own
// rather than summed, one line per instrument so it reads across from the
// Instruments column.
function renderStrategyPositions(strategy, instruments) {
  const positions = new Map((strategy.positions || [])
    .map(position => [canonicalInstrument(position.instrument), position.position]));
  return instruments
    .map(instrument => `<div>${escapeHtml(formatDisplayAmount(positionNotional(strategy, instrument, positions.get(instrument) ?? 0)) || "—")}</div>`)
    .join("");
}

function renderAccountAssets() {
  const accounts = new Map();
  for (const strategy of strategies.values()) {
    for (const wallet of strategy.wallets?.length ? strategy.wallets : [strategy.wallet]) {
      if (!wallet?.address) continue;
      const instrument = wallet.instrument || strategy.actors?.[0]?.instrument || "";
      const venue = instrument.split(".")[0];
      const collateral = wallet.balances?.find(balance => balance.kind === "deposited collateral");
      const key = JSON.stringify([collateral ? venue : instrument, wallet.address, collateral?.asset]);
      const previous = accounts.get(key);
      if (!previous || (wallet.updated_unix_ms || 0) >= (previous.wallet.updated_unix_ms || 0)) {
        accounts.set(key, { wallet, collateral, label: collateral ? venue : instrument });
      }
    }
  }
  const rows = Array.from(accounts.values(), ({ wallet, collateral, label }) => {
    const sampled = Number(wallet.updated_unix_ms);
    const fresh = sampled > 0 && currentViewerUnixMs() - sampled <= 90000 && !wallet.error;
    const value = fresh ? money(collateral?.amount ?? wallet.deposit_value?.amount,
      collateral?.asset ?? wallet.deposit_value?.currency) : "—";
    const equity = wallet.balances?.find(balance => balance.kind === "account equity");
    const unrealized = wallet.balances?.find(balance => balance.kind === "unrealized PnL");
    const isAster = label === "ASTER";
    const accountValue = balance => fresh && balance ? money(balance.amount, balance.asset) : "—";
    const address = wallet.address.length > 16 ? wallet.address.slice(0, 6) + "…" + wallet.address.slice(-4) : wallet.address;
    const updated = sampled ? projectTimestamp(sampled) + " UTC+8" : "";
    return `<div class="account-asset-row"><span title="${escapeHtml(wallet.address)}">${escapeHtml(label)} · ${escapeHtml(address)}</span>
      ${isAster ? `<span>Perp account equity <strong>${escapeHtml(accountValue(equity))} USDT</strong></span>
      <span>Wallet balance ${escapeHtml(value)} USDT</span>
      <span>Unrealized PnL ${escapeHtml(accountValue(unrealized))} USDT</span>`
      : `<span>${collateral ? "Wallet balance" : "Deposit value"} <strong>${escapeHtml(value)} USDT</strong></span>`}
      <span class="muted">${fresh ? "Updated" : "Unavailable"} ${escapeHtml(updated)}</span></div>`;
  }).join("");
  const panel = document.getElementById("account-balances");
  const html = rows || "Waiting for account data…";
  if (panel.innerHTML !== html) panel.innerHTML = html;
}

// One block per venue's wallet; strategies built before multi-venue send
// only `wallet`.
function renderWalletRisk(strategy) {
  const wallets = strategy.wallets && strategy.wallets.length ? strategy.wallets : [strategy.wallet];
  return wallets.map(renderWallet).join("");
}

function renderWallet(wallet) {
  if (!wallet || !/^0x[0-9a-fA-F]{40}$/.test(wallet.address || "")) {
    return '<div class="wallet-risk muted">Wallet information unavailable</div>';
  }
  const sampled = Number(wallet.updated_unix_ms);
  const stale = !sampled || currentViewerUnixMs() - sampled > 90000;
  const unavailable = Boolean(wallet.error) || stale;
  const balances = (wallet.balances || []).map(balance => `<div class="metric">
    <span class="metric-label">${escapeHtml(balance.asset)} · ${escapeHtml(balance.kind)} (USDT)</span>
    <span class="metric-value">${unavailable ? "unavailable" : escapeHtml(money(balance.amount, balance.asset))}</span>
  </div>`).join("");
  return `<div class="wallet-risk">
    <div class="metric"><span class="metric-label">Wallet${wallet.instrument ? " · " + escapeHtml(wallet.instrument) : ""}</span>
      <a class="wallet-address" href="https://monadscan.com/address/${wallet.address}" target="_blank" rel="noopener noreferrer">${wallet.address}</a>
    </div>
    ${balances}
    ${wallet.deposit_value ? `<div class="metric">
      <span class="metric-label">Deposit value (USDT)</span>
      <span class="metric-value">${unavailable || !Number.isFinite(wallet.deposit_value.amount) ? "unavailable" : escapeHtml(money(wallet.deposit_value.amount, wallet.deposit_value.currency))}</span>
    </div>` : ""}
    ${wallet.native_balance != null ? `<div class="metric">
      <span class="metric-label">Gas balance (USDT)</span>
      <span class="metric-value">${unavailable ? "unavailable" : escapeHtml(money(wallet.native_balance, "MON"))}</span>
    </div>` : ""}
    <span class="muted wallet-update">${unavailable ? (sampled ? "Balances unavailable · last update " + projectTimestamp(Number(sampled)) + " UTC+8" : wallet.error ? "Balances unavailable" : "Waiting for balances")
      : "Updated " + projectTimestamp(Number(sampled)).slice(11, 19) + " UTC+8"}</span>
  </div>`;
}

function renderStrategyDetailRow(strategy, draft, telemetry, disabled) {
  const id = escapeHtml(strategy.strategy_id);
  if (strategyCurrency(strategy) !== "USDT") disabled = " disabled";
  const feedback = strategyControlFeedback.get(strategy.strategy_id);
  const drawdownFeedback = feedback?.action === "set-drawdown" || feedback?.action === "reset-hwm" ? feedback : null;
  const sortedActors = sortRows(strategy.actors || [], ACTOR_SORT_VALUES, actorSort);
  const actors = sortedActors.map(actor => `<tr>
    <td>${escapeHtml(actor.actor_id)}</td>
    <td>${escapeHtml(actor.instrument)}</td>
    <td>${escapeHtml(actor.valuation)}</td>
    <td>${actor.fair_value_is_valid ? marketPrice(actor.instrument, actor.fair_value_number) : "invalid"}</td>
  </tr>`).join("");
  return `<tr class="strategy-detail-row">
    <td colspan="${STRATEGY_GRID_COLUMNS}">
      <div class="strategy-details">
        <div class="detail-settings">
          ${sortedActors.filter(actor => actor.quote_controls).map(actor =>
            renderQuoteControlCard(id, actor, draft, disabled, feedback)).join("")}
          <section class="detail-card">
            <div class="detail-heading"><h3>Drawdown controls</h3></div>
            <div class="detail-fields">
              <div class="strategy-control">
                <label for="reduce-${id}" title="从策略盈亏高点回撤达到此金额时进入只减仓模式。单位为 USDT，点击 Apply limits 生效。">Drawdown Reduce (USDT)</label>
                <input type="number" step="any" inputmode="decimal" id="reduce-${id}" value="${escapeHtml(draft.drawdown_reduce)}" data-strategy-id="${id}" data-strategy-control="drawdown_reduce"${disabled}>
              </div>
              <div class="strategy-control">
                <label for="shutdown-${id}" title="从策略盈亏高点回撤达到此金额时停止策略并撤销挂单，保留已有仓位。单位为 USDT，点击 Apply limits 生效。">Drawdown Shutdown (USDT)</label>
                <input type="number" step="any" inputmode="decimal" id="shutdown-${id}" value="${escapeHtml(draft.drawdown_shutdown)}" data-strategy-id="${id}" data-strategy-control="drawdown_shutdown"${disabled}>
              </div>
            </div>
            <div class="detail-actions">
              <button type="button" data-strategy-id="${id}" data-strategy-action="set-drawdown"${disabled}${strategyControlPending(drawdownFeedback, "set-drawdown")}>Apply limits</button>
              <button type="button" data-strategy-id="${id}" data-strategy-action="reset-hwm" title="将当前策略盈亏设为新的高水位，后续回撤从这里计算。"${disabled}${strategyControlPending(drawdownFeedback, "reset-hwm")}>Reset HWM</button>
              ${renderStrategyControlFeedback(drawdownFeedback)}
            </div>
          </section>
        </div>
        <div class="detail-status">
          ${metric("High water mark (USDT)", money(strategy.high_water_mark, strategyCurrency(strategy)))}
          ${metric("Current drawdown (USDT)", money(strategy.drawdown, strategyCurrency(strategy)))}
          ${metric("Last seen", telemetry.ageLabel)}
          ${metric("Sequence", formatInteger(strategy.sequence))}
        </div>
        <div class="detail-reference">
          ${actors ? `<section><h3>Valuation</h3><div class="detail-table-scroll">
            <table class="actor-table">
              <thead><tr>${[["actor", "Actor"], ["instrument", "Instrument"], ["valuation", "Valuation"], ["fair_value", "Fair Value (USDT)"]]
                .map(([key, label]) => `<th${sortAttributes(actorSort, key)}><button type="button" class="sort-button" data-actor-sort="${key}">${label}</button></th>`)
                .join("")}</tr></thead>
              <tbody>${actors}</tbody>
            </table></div></section>` : ""}
          <section><h3>Account</h3>${renderWalletRisk(strategy)}</section>
        </div>
      </div>
    </td>
  </tr>`;
}

/// The instruments a strategy trades are the ones its Actors quote, plus
/// any it holds a position in, so no position goes unlisted.
function strategyInstruments(strategy) {
  const instruments = [
    ...(strategy.actors || []).map(actor => actor.instrument),
    ...(strategy.positions || []).map(position => position.instrument),
  ];
  return Array.from(new Set(instruments.map(canonicalInstrument).filter(Boolean))).sort();
}

function strategyLaddersVisible(instruments) {
  return instruments.length > 0 && instruments.every(instrument => ladders.has(instrument));
}

function syncStrategyLadderButtons() {
  for (const button of els.strategyPanel.querySelectorAll('[data-strategy-action="ladder"]')) {
    const strategy = strategies.get(button.dataset.strategyId);
    const instruments = strategy ? strategyInstruments(strategy) : [];
    const visible = strategyLaddersVisible(instruments);
    button.classList.toggle("active", visible);
    button.setAttribute("aria-pressed", String(visible));
    button.title = "Ladder";
  }
}

/// Close all visible strategy ladders, or show any that are missing.
function toggleStrategyLadders(strategyId) {
  const strategy = strategies.get(strategyId);
  if (!strategy) return;
  const instruments = strategyInstruments(strategy);
  const visible = strategyLaddersVisible(instruments);
  for (const instrument of instruments) {
    if (visible) ladders.delete(instrument);
    else ladders.add(instrument);
  }
  syncUrlParams();
  renderLadders();
}

/// Pressing Log on the strategy already showing collapses the viewer.
async function selectLogStrategy(strategyId) {
  logStrategyId = strategyId === logStrategyId ? "" : strategyId;
  if (logStrategyId) {
    strategyErrorCounts.delete(logStrategyId);
    unresolvedUnread.delete(logStrategyId);
  }
  logLines = [];
  // A stale request must not repopulate a viewer the user just closed.
  logRequestToken += 1;
  syncUrlParams();
  renderStrategyPanel({ force: true });
  renderLog();
  await loadLogHistory();
}

async function loadLogHistory() {
  if (!logStrategyId) return;
  const strategyId = logStrategyId;
  const token = ++logRequestToken;
  try {
    const response = await fetch(`/strategy-log?strategy_id=${encodeURIComponent(strategyId)}`);
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const body = await response.json();
    if (token !== logRequestToken || strategyId !== logStrategyId) return;
    logLines = mergeLogLines(body.lines || [], logLines);
    renderLog();
  } catch (error) {
    if (token !== logRequestToken) return;
    els.logBody.innerHTML = `<div class="log-empty">Failed to load log: ${escapeHtml(String(error))}</div>`;
  }
}

let archiveEnd = null;
const newerChartPages = [];
const historyEl = id => document.getElementById(id);
const chartWindow = () => historyEl("history-hours").value;
const windowHours = { "6h": 6, "24h": 24, "3d": 72, "7d": 168, "30d": 720 };
if ([...historyEl("history-hours").options].some(o => o.value === initialLayoutParams.get("chart-window"))) {
  historyEl("history-hours").value = initialLayoutParams.get("chart-window");
}

function updateChartTitle() {
  els.chartTitle.title = [...chartStrategyIds].map(strategyDisplayName).join(", ");
  els.chartTitle.textContent = chartStrategyIds.size === 1
    ? strategyDisplayName([...chartStrategyIds][0]) : chartStrategyIds.size ? `${chartStrategyIds.size} selected` : "";
}

function selectChartStrategy(strategyId) {
  if (!chartStrategyIds.delete(strategyId)) chartStrategyIds.add(strategyId);
  chartHover = null;
  updateChartTitle();
  renderStrategyPanel({ force: true });
  els.chartViewer.open = true;
  syncUrlParams();
  refreshSelectedChart();
  renderChartPanel();
  loadChartHistory();
}

function cancelChartLoad() {
  chartRequest?.abort();
  chartRequest = null;
}

function resetChart() {
  individualHistories.clear();
  chartFailures.clear();
  chartRange = null;
  cancelChartLoad();
  chartHistory = chartLatest = chartHover = null;
  historyEl("chart-notice").hidden = true;

  historyEl("history-older").disabled = historyEl("history-newer").disabled = true;
  historyEl("history-dates").textContent = "";
  syncUrlParams();
  renderChartPanel();
  loadChartHistory();
}

els.chartViewer.addEventListener("toggle", () => {
  els.chartViewer.querySelector("summary").title = els.chartViewer.open ? "Collapse charts" : "Expand charts";
  syncUrlParams();
  if (els.chartViewer.open) {
    renderChartPanel();
    loadChartHistory();
  } else cancelChartLoad();
});
historyEl("history-hours").onchange = () => {
  newerChartPages.length = 0;
  archiveEnd = null;
  resetChart();
};
historyEl("history-older").onclick = () => {
  newerChartPages.push(archiveEnd);
  archiveEnd = Math.ceil(chartRange.start / 1e6);
  resetChart();
};
historyEl("history-newer").onclick = () => {
  archiveEnd = newerChartPages.pop() ?? null;
  resetChart();
};

function renderArchiveControls(data) {
  historyEl("history-controls").hidden = false;
  const timed = Object.hasOwn(windowHours, data.window);
  historyEl("history-older").disabled = !timed || !data.start || data.start <= data.earliest;
  historyEl("history-newer").disabled = !timed || !newerChartPages.length;
  historyEl("history-dates").textContent = data.start
    ? projectTimestamp(data.start / 1e6) + " – " + projectTimestamp(data.end / 1e6) + " UTC+8" : "";
}

window.setInterval(() => {
  if (!document.hidden && (archiveEnd == null || chartFailures.size)) loadChartHistory();
}, 5000);

function refreshSelectedChart() {
  const ids = [...chartStrategyIds];
  const histories = ids.map(id => individualHistories.get(id));
  chartLatest = null;
  chartHistory = null;
  if (!ids.length || histories.some(h => !h)) return;
  if (ids.length === 1) {
    chartHistory = histories[0];
    const strategy = strategies.get(ids[0]);
    if (strategy && strategy.session_id === chartHistory.session_id) appendChartStatus(strategy);
  } else {
    chartHistory = combineChartHistories(histories.map((h, i) => ({
      ...h, points: chartPointsUsdt(h, ids[i], h.points),
    })));
  }
}

function chartRequestIds(allIds, now) {
  // Keep the selected series current even when their individual rows are offscreen.
  if (now >= nextFullRefresh) return allIds;
  const visible = new Set(chartStrategyIds);
  for (const pair of els.chartBody.querySelectorAll(".chart-pair")) {
    const box = pair.getBoundingClientRect();
    if (box.bottom >= 0 && box.top <= window.innerHeight) visible.add(pair.dataset.pair);
  }
  return allIds.filter(id => visible.has(id) || !individualHistories.has(id) || chartFailures.has(id));
}

async function loadChartHistory() {
  if (!els.chartViewer.open || chartRequest) return;
  const allIds = [...new Set([...chartStrategyIds, ...strategies.keys()])];
  const ids = chartRequestIds(allIds, performance.now());
  if (!ids.length) return;
  const controller = new AbortController();
  chartRequest = controller;
  const timeout = window.setTimeout(() => controller.abort(), 15000);
  const period = chartWindow();
  const end = archiveEnd ?? (windowHours[period] ? Math.floor(currentViewerUnixMs()) : null);
  try {
    const results = await Promise.allSettled(ids.map(async strategy_id => {
      const params = new URLSearchParams({strategy_id, window: period});
      if (end != null) params.set("end_ms", String(end));
      const response = await fetch("/strategy-history?" + params, { signal: controller.signal });
      if (!response.ok) throw new Error("HTTP " + response.status);
      const h = await response.json();
      // The archive clamps pages before the first run to that run.
      if (end != null && h.start > end * 1e6) return { ...h, start: null, points: [] };
      return h;
    }));
    if (controller !== chartRequest) return;
    if (ids.length === allIds.length) nextFullRefresh = performance.now() + 60000;
    chartFailures.clear();
    results.forEach((result, i) => {
      if (result.status === "fulfilled") individualHistories.set(ids[i], result.value);
      else chartFailures.add(ids[i]);
    });
    const notice = historyEl("chart-notice");
    notice.hidden = !chartFailures.size;
    notice.textContent = chartFailures.size
      ? "History refresh failed, retrying: " + [...chartFailures].map(strategyDisplayName).join(", ") : "";
    const dated = allIds.map(id => individualHistories.get(id)).filter(h => h?.persisted && h.start != null);
    if (dated.length) {
      chartRange = {
        window: period,
        start: Math.min(...dated.map(h => h.start)), end: Math.max(...dated.map(h => h.end)),
        earliest: Math.min(...dated.map(h => h.earliest)),
      };
      if (windowHours[period]) {
        chartRange.start = Math.max(chartRange.earliest, chartRange.end - windowHours[period] * 3600e9);
      }
      renderArchiveControls(chartRange);
    }
    refreshSelectedChart();
    renderChartPanel();
  } finally {
    window.clearTimeout(timeout);
    if (controller === chartRequest) {
      chartRequest = null;
      // A first snapshot can arrive while saved selections are loading.
      if ([...strategies.keys()].some(id => !allIds.includes(id))) loadChartHistory();
    }
  }
}

function chartPointFromStatus(strategy, horizons) {
  const markouts = strategy.markouts || [];
  return {
    timestamp_ns: Number(strategy.timestamp_ns),
    pnl: finiteOrNull(strategy.pnl),
    drawdown: finiteOrNull(strategy.drawdown),
    markouts: horizons.map(seconds =>
      markoutNetOfFees(markouts.find(entry => entry.horizon_seconds === seconds))),
  };
}

/// Sample a live status into the open chart the way the server does: one
/// point per interval, coarsening past the capacity. A new session starts
/// the chart over from the server, which has already started that run's
/// history at its finest interval.
function appendChartStatus(strategy) {
  if (!chartHistory) return;
  if (chartHistory.persisted) {
    if (archiveEnd != null || chartHistory.window !== "run" || strategy.session_id !== chartHistory.session_id) return;
    const last = chartHistory.points.at(-1);
    if (last && strategy.timestamp_ns > last.timestamp_ns) {
      chartLatest = {timestamp_ns: strategy.timestamp_ns, pnl: finiteOrNull(strategy.pnl), markouts: last.markouts};
      scheduleChartRender();
    }
    return;
  }
  if (strategy.session_id !== chartHistory.session_id) {
    chartHistory = null;
    chartLatest = null;
    scheduleChartRender();
    loadChartHistory();
    return;
  }
  const point = chartPointFromStatus(strategy, chartHistory.horizons_seconds);
  const last = chartHistory.points[chartHistory.points.length - 1];
  const intervalNs = Number(chartHistory.sample_interval_ms || 5000) * 1e6;
  if (!last || point.timestamp_ns >= Number(last.timestamp_ns) + intervalNs) {
    chartHistory.points.push(point);
    // Coarsen as the server does, so a tab left open holds no more than a
    // reload would: every other point from the first, at twice the interval.
    if (chartHistory.points.length > Number(chartHistory.capacity)) {
      chartHistory.points = chartHistory.points.filter((_, index) => index % 2 === 0);
      chartHistory.sample_interval_ms = Number(chartHistory.sample_interval_ms || 5000) * 2;
    }
    chartLatest = null;
  } else if (point.timestamp_ns > Number(last.timestamp_ns)) {
    chartLatest = point;
  }
  scheduleChartRender();
}

/// A horizon keeps its colour whichever horizons a bot build reports, so
/// the 1s line does not change colour when a build adds the at-fill one.
function markoutSeriesClass(seconds) {
  const index = MARKOUT_HORIZONS_SECONDS.indexOf(Number(seconds));
  return `chart-series-${index >= 0 ? index + 1 : MARKOUT_HORIZONS_SECONDS.length}`;
}

function chartPoints() {
  if (!chartHistory) return [];
  const points = chartLatest ? chartHistory.points.concat([chartLatest]) : chartHistory.points;
  if (chartStrategyIds.size > 1) return points;
  return chartPointsUsdt(chartHistory, [...chartStrategyIds][0], points);
}

function chartPointsUsdt(history, id, points) {
  const assets = new Set((history.instruments || []).map(quoteAsset));
  const currency = history.persisted ? (assets.size === 1 ? [...assets][0] : null)
    : strategyCurrency(strategies.get(id));
  if (currency === "USDT") return points;
  return points.map(point => ({ ...point, pnl: asUsdt(point.pnl, currency),
    low: asUsdt(point.low,currency), high: asUsdt(point.high,currency), drawdown: asUsdt(point.drawdown,currency),
    markouts: point.markouts.map(value => asUsdt(value, currency)) }));
}

/// Statuses arrive several times a second; redraw at most once a second.
function scheduleChartRender() {
  if (chartRenderTimer != null) return;
  chartRenderTimer = window.setTimeout(() => {
    chartRenderTimer = null;
    renderSelectedChart();
  }, 1000);
}

const chartDivider = document.getElementById("chart-divider");
const chartsSideBySide = window.matchMedia("(min-width: 800px)");
let preferredChartHeight = Math.max(0, parseInt(initialLayoutParams.get("chart-height"), 10) || 0);
let chartResizeFrame = null;

const chartHeightLimit = () => Math.max(CHART_HEIGHT, window.innerHeight - 180);

function chartHeight(value = preferredChartHeight || CHART_HEIGHT) {
  return Math.round(Math.max(120, Math.min(chartHeightLimit(), value)));
}

function updateChartDivider(height) {
  chartDivider.setAttribute("aria-valuemin", "120");
  chartDivider.setAttribute("aria-valuemax", String(chartHeightLimit()));
  chartDivider.setAttribute("aria-valuenow", String(height));
}

bindHeightDivider(chartDivider, chartHeight, height => {
  preferredChartHeight = height == null ? 0 : chartHeight(height);
  if (chartResizeFrame != null) return;
  chartResizeFrame = requestAnimationFrame(() => {
    chartResizeFrame = null;
    renderChartPanel();
  });
}, () => chartsSideBySide.matches ? 1 : 2);

function renderSelectedChart() {
  if (!els.chartViewer.open) return;
  const names = [...chartStrategyIds].map(strategyDisplayName);
  const missing = [...chartStrategyIds].filter(id => individualHistories.get(id)?.points.length === 0);
  const label = "Selected · " + names.join(" + ") +
    (missing.length ? " · No samples: " + missing.map(strategyDisplayName).join(", ") : "");
  historyEl("selected-chart").innerHTML = names.length
    ? chartPair(label, "", chartHistory, chartPoints())
    : '<div class="chart-empty">Use the chart buttons in Strategies to select one or more strategies.</div>';
  if (chartHover?.pair === "") renderChartHoverLayer();
}

function renderChartPanel() {
  if (!els.chartViewer.open) return;
  const individual = [...strategies.keys()].sort().map(id => {
    const h = individualHistories.get(id);
    const points = h ? chartPointsUsdt(h, id, h.points) : [];
    return chartPair(strategyDisplayName(id), id, h, points);
  });
  historyEl("individual-charts").innerHTML = individual.join("");
  renderSelectedChart();
  if (chartHover?.pair) renderChartHoverLayer();
}

function chartPair(label, id, history, points) {
  const heading = `<h3 class="chart-pair-title">${escapeHtml(label)}</h3>`;
  const open = `<section class="chart-pair" data-pair="${escapeHtml(id)}">${heading}`;
  if (points.length < 2) {
    const failed = id ? chartFailures.has(id) : [...chartStrategyIds].some(key => chartFailures.has(key));
    const message = failed ? "History unavailable" : !history ? "Loading history…" : "Waiting for recorded samples…";
    return open + `<div class="chart-empty">${message}</div></section>`;
  }
  const available = els.chartBody.clientWidth - 24;
  const height = chartHeight();
  updateChartDivider(height);
  const width = Math.max(240, chartsSideBySide.matches ? Math.floor((available - 12) / 2) : available);
  const xDomain = [Number(points[0].timestamp_ns) / 1e6, Number(points[points.length - 1].timestamp_ns) / 1e6];
  const horizons = history.horizons_seconds || [];
  const latest = points[points.length - 1];
  const since = formatLogTime(points[0].timestamp_ns).slice(0, 8);
  const pnlSvg = renderLineChartSvg({
    width, height,
    xDomain,
    chart: "pnl",
    series: [{ className: "chart-pnl", values: chartValues(points, point => point.pnl) }],
    ariaLabel: "PnL in selected window",
  });
  const markoutSvg = horizons.length > 0
    ? renderLineChartSvg({
      width, height,
      xDomain,
      chart: "markout",
      series: horizons.map((_, index) => ({
        className: markoutSeriesClass(horizons[index]),
        values: chartValues(points, point => point.markouts[index]),
      })),
      ariaLabel: "Cumulative markout net of fees by horizon in selected window",
    })
    : `<div class="chart-empty">This strategy reports no markouts.</div>`;
  const legend = horizons.map((seconds, index) => `<span class="chart-legend-item">
      <span class="chart-swatch ${markoutSeriesClass(seconds)}"></span>${escapeHtml(markoutHorizonLabel(seconds))}
      <span class="chart-legend-value">${escapeHtml(formatDisplayAmount(latest.markouts[index]))}</span>
    </span>`).join("");
  return open + `
    <div class="chart-block">
      <div class="chart-heading"><span>PnL (USDT)</span><span class="chart-legend-value">${escapeHtml(formatDisplayAmount(latest.pnl))}</span><span class="muted">since ${escapeHtml(since)}</span></div>
      ${pnlSvg}
    </div>
    <div class="chart-block">
      <div class="chart-heading"><span>Cumulative markout, net of fees (USDT)</span><div class="chart-legend">${legend}</div></div>
      ${markoutSvg}
    </div>
    <div class="chart-tooltip" hidden></div></section>`;
}

function renderChartHoverLayer() {
  const body = [...els.chartBody.querySelectorAll(".chart-pair")].find(el => el.dataset.pair === chartHover.pair);
  if (!body) return;
  const tooltip = body.querySelector(".chart-tooltip");
  const id = chartHover.pair;
  const history = id ? individualHistories.get(id) : chartHistory;
  if (!history || !tooltip) return;
  const points = id ? chartPointsUsdt(history, id, history.points) : chartPoints();
  const index = nearestPointIndex(points, chartHover.t);
  if (index < 0) return;
  const point = points[index];
  const t = Number(point.timestamp_ns) / 1e6;
  const horizons = history.horizons_seconds || [];
  for (const svg of body.querySelectorAll(".chart-svg")) {
    const values = svg.dataset.chart === "pnl"
      ? [{ className: "chart-pnl", v: point.pnl }]
      : horizons.map((_, i) => ({ className: markoutSeriesClass(horizons[i]), v: point.markouts[i] }));
    svg.querySelector(".chart-hover").innerHTML = renderChartHover(svg, t, values);
  }
  if (!tooltip) return;
  tooltip.innerHTML = `<div class="chart-tooltip-time">${escapeHtml(formatLogTime(point.timestamp_ns).slice(0, 8))}</div>
    <div class="chart-tooltip-row"><span>PnL (USDT)</span><span>${escapeHtml(formatChartValue(point.pnl))}</span></div>
    ${point.high == null ? "" : `<div>Low ${formatChartValue(point.low)} · High ${formatChartValue(point.high)} · Run drawdown ${formatChartValue(point.drawdown)} USDT</div>`}
    ${horizons.map((seconds, i) => `<div class="chart-tooltip-row"><span><span class="chart-swatch ${markoutSeriesClass(seconds)}"></span>MO ${escapeHtml(markoutHorizonLabel(seconds))}</span><span>${escapeHtml(formatChartValue(point.markouts[i]))}</span></div>`).join("")}`;
  tooltip.hidden = false;
  const box = body.getBoundingClientRect();
  const x = chartHover.clientX - box.left;
  const flip = x > box.width - 200;
  tooltip.style.left = `${flip ? x - tooltip.offsetWidth - 12 : x + 12}px`;
  const y = chartHover.clientY - box.top;
  const above = y + tooltip.offsetHeight + 12 > box.height;
  tooltip.style.top = `${above ? y - tooltip.offsetHeight - 12 : y + 12}px`;
}

function clearChartHover() {
  chartHover = null;
  for (const group of els.chartBody.querySelectorAll(".chart-hover:not(:empty)")) group.innerHTML = "";
  for (const tip of els.chartBody.querySelectorAll(".chart-tooltip:not([hidden])")) tip.hidden = true;
}

els.chartBody.addEventListener("pointermove", event => {
  const svg = event.target.closest(".chart-svg");
  const pair = svg?.closest(".chart-pair").dataset.pair;
  if (chartHover && chartHover.pair !== pair) clearChartHover();
  if (!svg) return;
  const rect = svg.getBoundingClientRect();
  const left = Number(svg.dataset.left);
  const right = Number(svg.dataset.right);
  const t0 = Number(svg.dataset.t0);
  const t1 = Number(svg.dataset.t1);
  const x = Math.min(right, Math.max(left, event.clientX - rect.left));
  chartHover = {
    pair,
    t: t0 + ((x - left) / Math.max(1, right - left)) * (t1 - t0),
    clientX: event.clientX,
    clientY: event.clientY,
  };
  renderChartHoverLayer();
});
els.chartBody.addEventListener("pointerleave", clearChartHover);
window.addEventListener("resize", () => {
  renderChartPanel();
});

function mergeLogLines(history, updates) {
  const rows = new Map(history.map(line => [line.id, line]));
  for (const line of updates) {
    if ((line.revision || 0) >= (rows.get(line.id)?.revision || 0)) rows.set(line.id, line);
  }
  return [...rows.values()].sort((a, b) => a.id - b.id).slice(-LOG_LINE_LIMIT);
}

function applyStrategyLog(update) {
  const lines = update.lines || [];
  if (update.strategy_id !== logStrategyId) {
    let errors = 0;
    for (const line of lines) {
      if (line.kind === "cancel_reject" && line.revision > 0 && line.level === "error") {
        if (!unresolvedUnread.has(update.strategy_id)) unresolvedUnread.set(update.strategy_id, new Set());
        const ids = unresolvedUnread.get(update.strategy_id);
        if (!ids.has(line.id)) errors++;
        ids.add(line.id);
        if (ids.size > LOG_LINE_LIMIT) ids.delete(ids.values().next().value);
      } else if (line.kind === "cancel_reject" && line.level === "info" && line.revision > 0 &&
                 unresolvedUnread.get(update.strategy_id)?.delete(line.id)) {
        errors--;
      } else if (countsAsError(line)) {
        errors++;
      }
    }
    if (errors !== 0) {
      strategyErrorCounts.set(update.strategy_id,
        (strategyErrorCounts.get(update.strategy_id) || 0) + errors);
      if (els.strategiesPanel.open) renderStrategyPanel();
    }
    return;
  }
  if (lines.some(line => line.revision > 0)) {
    logLines = mergeLogLines(logLines, lines);
    renderLog();
    return;
  }
  logLines = logLines.concat(lines).slice(-LOG_LINE_LIMIT);
  const shown = lines.filter(logLineVisible);
  if (shown.length === 0) return;
  els.logBody.querySelector(".log-empty")?.remove();
  els.logBody.insertAdjacentHTML("beforeend", shown.map(renderLogLine).join(""));
  while (els.logBody.childElementCount > LOG_LINE_LIMIT) {
    els.logBody.firstElementChild.remove();
  }
  if (els.logFollow.checked) scrollLogToEnd();
}

function renderLog() {
  updatePanelVisibility();
  if (!logStrategyId) {
    els.logTitle.textContent = "Log";
    els.logBody.innerHTML = "";
    return;
  }
  els.logTitle.textContent = `Log · ${logStrategyId}`;
  const shown = logLines.filter(logLineVisible);
  els.logBody.innerHTML = shown.length > 0
    ? shown.map(renderLogLine).join("")
    : `<div class="log-empty">No ${els.logErrorsOnly.checked ? "errors" : "log lines"} yet for ${escapeHtml(logStrategyId)}</div>`;
  if (els.logFollow.checked) scrollLogToEnd();
}

function logLineVisible(line) {
  return !els.logErrorsOnly.checked || line.level === "error" || line.level === "warn";
}

// Order actions take the book's own side colours, so a bid reads the same in
// the log as in the ladder. Fills keep their own colour; everything else falls
// back to its level.
const LOG_SIDE_CLASS = {
  "ack:buy": "log-bid",
  "ack:sell": "log-ask",
  "cancel_ack:buy": "log-bid",
  "cancel_ack:sell": "log-ask",
  "amend_ack:buy": "log-bid",
  "amend_ack:sell": "log-ask",
  "submit:buy": "log-bid",
  "submit:sell": "log-ask",
  "cancel:buy": "log-bid",
  "cancel:sell": "log-ask",
  "amend:buy": "log-bid",
  "amend:sell": "log-ask",
  "fill:buy": "log-fill",
  "fill:sell": "log-fill",
};

function renderLogLine(line) {
  const kindClass = LOG_SIDE_CLASS[`${line.kind}:${line.side}`];
  const text = (line.text || "").replace(/[+-]?\d+\.\d{3,}(?=\s+(?:USDT|bps)\b)/g, (value, offset, lineText) => {
    if (/@\s*$/.test(lineText.slice(0, offset))) return value;
    const shown = formatDisplayAmount(value);
    return value.startsWith("+") && Number(shown) > 0 ? "+" + shown : shown;
  });
  const title = [
    line.internal_order_id ? `order ${line.internal_order_id}` : "",
    line.transaction_hash ? `tx ${line.transaction_hash}` : "",
    text !== line.text ? line.text : "",
  ].filter(Boolean).join("\n");
  const classes = `log-line log-${escapeHtml(line.level)}${kindClass ? ` ${kindClass}` : ""}`;
  return `<div class="${classes}"${title ? ` title="${escapeHtml(title)}"` : ""}>
    <span class="log-time">${escapeHtml(formatLogTime(line.timestamp_ns))}</span><span class="log-text">${line.resolution ? escapeHtml(line.resolution) + " · " : ""}${escapeHtml(text)}</span>${renderLogTx(line.transaction_hash)}
  </div>`;
}

function renderLogTx(hash) {
  if (!/^0x[0-9a-fA-F]{64}$/.test(hash ?? "")) return `<span class="log-tx"></span>`;
  return `<a class="log-tx" href="${TX_EXPLORER_URL}${hash}" target="_blank" rel="noopener noreferrer">${hash.slice(0, 10)}…</a>`;
}

function formatLogTime(timestampNs) {
  const ms = Number(timestampNs) / 1e6;
  if (!Number.isFinite(ms) || ms <= 0) return "";
  return projectTimestamp(ms).slice(11);
}

function scrollLogToEnd() {
  els.logBody.scrollTop = els.logBody.scrollHeight;
}

function metric(label, value) {
  return `<div class="metric"><div class="metric-label">${escapeHtml(label)}</div><div class="metric-value">${escapeHtml(value)}</div></div>`;
}

function strategyTelemetryStatus(strategy) {
  const received = Number(strategy.received_unix_ms ?? 0);
  if (!Number.isFinite(received) || received <= 0) {
    return {
      label: "Unknown",
      className: "telemetry-unknown",
      ageLabel: "unknown",
      title: "No strategy telemetry receive time",
    };
  }
  const ageMs = Math.max(0, currentViewerUnixMs() - received);
  const ageLabel = ageMs < 1000 ? "just now" : `${formatDuration(ageMs)} ago`;
  if (ageMs <= STRATEGY_STALE_MS) {
    return {
      label: "Online",
      className: "telemetry-online",
      ageLabel,
      title: `Strategy telemetry received ${ageLabel}`,
    };
  }
  if (ageMs <= STRATEGY_OFFLINE_MS) {
    return {
      label: "Stale",
      className: "telemetry-stale",
      ageLabel,
      title: `Strategy telemetry received ${ageLabel}`,
    };
  }
  return {
    label: "Offline",
    className: "telemetry-offline",
    ageLabel,
    title: `Strategy telemetry received ${ageLabel}`,
  };
}

function currentViewerUnixMs() {
  return Date.now() - viewerClockOffsetMs;
}

function updateStrategyDraftField(strategyId, field, value) {
  const draft = draftForStrategy(strategyId);
  draft[field] = value;
  draft.dirty = { ...(draft.dirty || {}), [field]: true };
  strategyControlDrafts.set(strategyId, draft);
}

function syncStrategyDraft(strategy) {
  const fresh = draftFromStrategyStatus(strategy);
  const existing = strategyControlDrafts.get(strategy.strategy_id);
  for (const field of Object.keys(existing?.dirty || {})) {
    if (Object.hasOwn(fresh, field)) {
      fresh[field] = existing[field];
      fresh.dirty[field] = true;
    }
  }
  strategyControlDrafts.set(strategy.strategy_id, fresh);
}

function quoteControlKey(actorId, field) {
  return JSON.stringify([actorId, field]);
}

function quoteSettingFields(settings) {
  if (!settings.tuning) return QUOTE_CONTROL_FIELDS;
  const fields = [...QUOTE_CONTROL_FIELDS, ...QUOTE_TUNING_FIELDS];
  if (settings.tuning.global) fields.push(...GLOBAL_QUOTE_TUNING_FIELDS);
  const guard = settings.tuning.aster_guard;
  if (guard) {
    fields.push(
      ["tuning.aster_guard.adverse_imbalance", "逆向失衡阈值", "取值大于 0 小于 1。0.6 表示对侧一档量至少为同侧的 4 倍。"],
      ["tuning.aster_guard.extra_ticks", "向外加档 (tick)", "强逆向时额外向外移动 0 或 1 档。0 关闭。"],
      ["tuning.aster_guard.inward_hold_ms", "外移后保护 (ms)", "强逆向外移后等待 0–200 毫秒。0 关闭。"]
    );
    if (guard.min_inward_ticks != null) fields.push(
      ["tuning.aster_guard.min_inward_ticks", "向内最小档数", "1 或 2 档。向内改价还需满足原有 bps 阈值。"],
      ["tuning.aster_guard.inward_stable_ms", "向内稳定时间 (ms)", "目标价连续稳定 0–1000 毫秒才向内改价。0 关闭。"],
      ["tuning.aster_guard.single_tick_wait_ms", "单档恢复时间 (ms)", "最小 2 档时，单档目标稳定多久后放行。0 表示严格禁止单档，非零时至少等于稳定时间，最多 2000 毫秒。"]
    );
  }
  return fields;
}

function quoteSettingValues(actor) {
  const controls = actor.quote_controls;
  const settings = {
    order_notional_limit: controls.order_notional_limit,
    half_spread_bps: controls.half_spread_bps,
    fair_mid_offset_bps: controls.fair_mid_offset_bps,
    max_position_notional: controls.max_position_notional,
  };
  if (!controls.supports_notional_settings) return settings;
  if (controls.notional_tuning) return { ...settings, tuning: controls.notional_tuning };
  const legacy = controls.tuning;
  if (!legacy) return settings;

  const mark = actor.fair_value_is_valid && actor.fair_value_number > 0 ? actor.fair_value_number : null;
  const notional = iterations => mark != null && Number.isFinite(iterations)
    ? legacy.quantity * iterations * mark
    : null;
  const bps = proportion => Number((controls.half_spread_bps * proportion).toPrecision(15));
  settings.order_notional_limit ??= notional(1);
  settings.max_position_notional ??= notional(legacy.iterations_max);
  settings.tuning = {
    reprice_outward_bps: bps(legacy.prop_maintain),
    reprice_inward_bps: bps(legacy.prop_improve),
    local: {
      full_skew_notional: notional(legacy.iterations_widen),
      entry_skew_bps: bps(legacy.prop_skew_entry),
      exit_skew_bps: bps(legacy.prop_skew_exit),
      extra_entry_widen_bps: bps(legacy.prop_skew_entry_widen),
    },
  };
  if (legacy.global) {
    const global = legacy.global;
    settings.tuning.global = {
      max_position_notional: notional(global.global_iterations_max),
      skew: {
        full_skew_notional: notional(global.global_iterations_widen),
        entry_skew_bps: bps(global.prop_skew_global_entry),
        exit_skew_bps: bps(global.prop_skew_global_exit),
        extra_entry_widen_bps: bps(global.prop_skew_global_entry_widen),
      },
    };
  }
  return settings;
}

function quoteControlPayload(actor, draft) {
  const actor_id = actor.actor_id;
  const values = {};
  for (const [field, label] of quoteSettingFields(quoteSettingValues(actor))) {
    const value = draft[quoteControlKey(actor_id, field)]?.trim();
    if (!value || !Number.isFinite(Number(value))) throw new Error(`Enter a number for ${label}`);
    const parts = field.split(".");
    const name = parts.pop();
    const target = parts.reduce((parent, part) => parent[part] ??= {}, values);
    target[name] = Number(value);
  }
  const g = values.tuning?.aster_guard;
  if (g) {
    const valid = (x, lo, hi) => Number.isInteger(x) && x >= lo && x <= hi;
    if (!(g.adverse_imbalance > 0 && g.adverse_imbalance < 1)) throw new Error("逆向失衡阈值必须大于 0 且小于 1");
    if (!valid(g.extra_ticks, 0, 1) || !valid(g.inward_hold_ms, 0, 200)) throw new Error("向外加档仅限 0 或 1，外移后保护为 0–200 整数毫秒");
    if (g.min_inward_ticks != null) {
      if (!valid(g.min_inward_ticks, 1, 2) || !valid(g.inward_stable_ms, 0, 1000)) throw new Error("最小档数仅限 1 或 2，稳定时间为 0–1000 整数毫秒");
      const wait = g.single_tick_wait_ms;
      if (!valid(wait, 0, 2000) || (wait > 0 && (g.min_inward_ticks !== 2 || wait < g.inward_stable_ms))) throw new Error("单档恢复设 0 关闭。启用时最小档数须为 2，恢复时间须在稳定时间至 2000 毫秒之间");
    }
  }
  return actor.quote_controls.supports_notional_settings
    ? { command: "set_quoter_settings", actor_id, settings: values }
    : { command: "set_quoter_controls", actor_id, ...values };
}

function renderQuoteControlCard(id, actor, draft, disabled, feedback) {
  const fields = quoteSettingFields(quoteSettingValues(actor));
  if (quoteAsset(actor.instrument) !== "USDT") disabled = " disabled";
  const quoteFeedback = feedback?.action === "set-quote-settings" && feedback.actorId === actor.actor_id ? feedback : null;
  return `<section class="detail-card quote-tuning">
    <div class="detail-heading"><h3>Quote settings</h3><span>${escapeHtml(actor.actor_id)} · ${escapeHtml(actor.instrument)}</span></div>
    <div class="detail-fields">
    ${fields.map(([field, label, help]) => {
      const key = quoteControlKey(actor.actor_id, field);
      return `<label class="strategy-control">
        <span class="metric-label" title="${help}">${label}</span>
        <input title="${help}" type="number" step="any" inputmode="decimal" value="${escapeHtml(draft[key])}" data-strategy-id="${id}" data-strategy-control="${escapeHtml(key)}"${disabled}>
      </label>`;
    }).join("")}
    </div>
    <div class="detail-actions">
      <button type="button" data-strategy-id="${id}" data-actor-id="${escapeHtml(actor.actor_id)}" data-strategy-action="set-quote-settings"${disabled}${strategyControlPending(quoteFeedback, "set-quote-settings")}>Apply quotes</button>
      ${renderStrategyControlFeedback(quoteFeedback)}
    </div>
  </section>`;
}

function draftFromStrategyStatus(strategy) {
  const draft = {
    drawdown_reduce: strategyCurrency(strategy) === "USDT" ? String(strategy.drawdown_reduce ?? "") : money(strategy.drawdown_reduce, strategyCurrency(strategy), formatMaybeNumber),
    drawdown_shutdown: strategyCurrency(strategy) === "USDT" ? String(strategy.drawdown_shutdown ?? "") : money(strategy.drawdown_shutdown, strategyCurrency(strategy), formatMaybeNumber),
    dirty: {},
  };
  for (const actor of strategy.actors || []) {
    if (!actor.quote_controls) continue;
    const settings = quoteSettingValues(actor);
    const currency = quoteAsset(actor.instrument);
    for (const [field] of quoteSettingFields(settings)) {
      const value = field.split(".").reduce((parent, part) => parent?.[part], settings);
      draft[quoteControlKey(actor.actor_id, field)] = field.endsWith("_bps") || currency === "USDT"
        ? String(value ?? "") : money(value, currency, formatMaybeNumber);
    }
  }
  return draft;
}

function draftForStrategy(strategyId) {
  const strategy = strategies.get(strategyId) || {};
  if (!strategyControlDrafts.has(strategyId)) {
    syncStrategyDraft(strategy);
  }
  return strategyControlDrafts.get(strategyId) || draftFromStrategyStatus(strategy);
}

function settableMode(mode) {
  if (mode === "ReducePosition" || mode === "ReducePositionPaused" || mode === "ReducePositionOutsideTradingHours") {
    return "ReducePosition";
  }
  if (mode === "Stopped") return "Stopped";
  return "Normal";
}

function strategyControlPending(feedback, action) {
  return feedback?.state === "pending" && feedback.action === action ? ' aria-busy="true"' : "";
}

function renderStrategyControlFeedback(feedback) {
  if (!feedback) return "";
  return `<span class="control-feedback ${feedback.state}" data-strategy-id="${escapeHtml(feedback.strategyId)}">${escapeHtml(feedback.label)} · ${escapeHtml(feedback.message)}</span>`;
}

function setStrategyControlFeedback(strategyId, control, state, message) {
  const feedback = { ...control, strategyId, state, message };
  strategyControlFeedback.set(strategyId, feedback);
  document.getElementById("strategy-control-announcement").textContent =
    `${strategyDisplayName(strategyId)} · ${control.label} · ${message}`;
  renderStrategyPanel({ force: true });
  if (state === "success") {
    setTimeout(() => {
      if (strategyControlFeedback.get(strategyId) !== feedback) return;
      strategyControlFeedback.delete(strategyId);
      els.strategyPanel.querySelector(`.control-feedback.success[data-strategy-id="${CSS.escape(strategyId)}"]`)?.remove();
    }, 4000);
  }
}

async function sendStrategyControl(strategyId, control, payload) {
  if (viewerReadOnly || strategyControlFeedback.get(strategyId)?.state === "pending") return;
  const previousSession = strategies.get(strategyId)?.session_id;
  setStrategyControlFeedback(strategyId, control, "pending", "Sending…");
  let state;
  let message;
  try {
    const headers = { "Content-Type": "application/json" };
    if (tradeMode?.dataset.account) headers["X-Live-Viewer-Trade-Intent"] = "1";
    if (viewerControlToken) {
      headers["X-Control-Token"] = viewerControlToken;
    }
    const response = await fetch("/strategy-control", {
      method: "POST",
      headers,
      body: JSON.stringify({ strategy_id: strategyId, ...payload }),
    });
    const body = await parseControlResponse(response);
    if (body.status && shouldApplyStrategyStatus(strategies.get(strategyId), body.status)) {
      body.status.received_unix_ms = currentViewerUnixMs();
      strategies.set(body.status.strategy_id, body.status);
      rememberQuoteDistances(body.status);
      syncStrategyDraft(body.status);
    }
    if (response.ok && body.accepted === true && payload.command === "restart_process") {
      setStrategyControlFeedback(strategyId, control, "pending", "Waiting for the new process…");
      const current = await waitForStrategyRestart(strategyId, previousSession);
      state = current ? "success" : "unconfirmed";
      message = current
        ? `Restarted · State ${current.mode}`
        : "Restart queued, but no new strategy status was received.";
    } else if (response.ok && body.accepted === true) {
      clearStrategyDraftDirtyFields(strategyId, strategyControlFieldsForPayload(payload));
      const current = strategies.get(strategyId);
      if (current) {
        syncStrategyDraft(current);
      }
      state = "success";
      message = payload.command === "set_mode" && current?.mode
        ? `Accepted · State ${current.mode}`
        : "Applied";
    } else if (body.accepted === false && response.status < 500 && !/timed out/i.test(body.message || "")) {
      state = "error";
      message = body.message || "Rejected";
    } else {
      state = "unconfirmed";
      message = "No confirmation received. Check the strategy state before retrying.";
    }
  } catch (_) {
    state = "unconfirmed";
    message = "No confirmation received. Check the strategy state before retrying.";
  }
  setStrategyControlFeedback(strategyId, control, state, message);
  render();
  return state;
}

async function waitForStrategyRestart(strategyId, previousSession) {
  const deadline = performance.now() + 90000;
  while (performance.now() < deadline) {
    const status = strategies.get(strategyId);
    if (status?.session_id && status.session_id !== previousSession) return status;
    await new Promise(resolve => setTimeout(resolve, 250));
  }
  return null;
}

async function parseControlResponse(response) {
  try {
    const body = await response.json();
    if (body && typeof body.accepted === "boolean") return body;
  } catch (_) {}
  return {
    accepted: response.status >= 400 && response.status < 500 ? false : undefined,
    message: response.statusText || `HTTP ${response.status}`,
  };
}

function strategyControlFieldsForPayload(payload) {
  if (payload.command === "set_drawdown_params") return ["drawdown_reduce", "drawdown_shutdown"];
  if (payload.command === "set_quoter_controls") {
    return QUOTE_CONTROL_FIELDS.map(([field]) => quoteControlKey(payload.actor_id, field));
  }
  if (payload.command === "set_quoter_settings") {
    return quoteSettingFields(payload.settings).map(([field]) => quoteControlKey(payload.actor_id, field));
  }
  return [];
}

if (tradeMode?.dataset.account) {
  const dialog = document.getElementById("trade-password-dialog");
  const password = document.getElementById("trade-password");
  const error = document.getElementById("trade-password-error");
  const submit = dialog.querySelector('[type="submit"]');
  tradeMode.textContent = viewerReadOnly ? "Enter trading mode" : "Switch to read-only";
  tradeMode.addEventListener("click", async () => {
    if (viewerReadOnly) {
      error.hidden = true;
      dialog.showModal();
      return;
    }
    const status = document.getElementById("header-action-status");
    status.textContent = "";
    tradeMode.disabled = true;
    tradeMode.textContent = "Switching…";
    try {
      const response = await fetch("/trade-mode/lock", {
        method: "POST", headers: { "X-Live-Viewer-Trade-Intent": "1" }, redirect: "error",
      });
      if (!response.ok) throw new Error("Could not switch to read-only");
      window.location.reload();
    } catch (error) {
      status.textContent = error.message;
      tradeMode.disabled = false;
      tradeMode.textContent = "Switch to read-only";
    }
  });
  document.getElementById("trade-password-cancel").addEventListener("click", () => dialog.close());
  dialog.addEventListener("close", () => { password.value = ""; });
  document.getElementById("trade-password-form").addEventListener("submit", async event => {
    event.preventDefault();
    const credentials = new TextEncoder().encode(`${tradeMode.dataset.account}:${password.value}`);
    password.value = "";
    submit.disabled = true;
    submit.textContent = "Unlocking…";
    error.hidden = true;
    try {
      const response = await fetch("/trade-mode/unlock", {
        method: "POST",
        headers: {
          "X-Live-Viewer-Trade-Intent": "1",
          "X-Live-Viewer-Reauth": `Basic ${btoa(String.fromCharCode(...credentials))}`,
        },
        redirect: "error",
      });
      if (!response.ok) throw new Error("Password verification failed");
      window.location.reload();
    } catch (failure) {
      error.textContent = failure.message;
      error.hidden = false;
      submit.disabled = false;
      submit.textContent = "Unlock";
    }
  });
}

function clearStrategyDraftDirtyFields(strategyId, fields) {
  const draft = strategyControlDrafts.get(strategyId);
  if (!draft || fields.length === 0) return;
  const dirty = { ...(draft.dirty || {}) };
  for (const field of fields) {
    delete dirty[field];
  }
  draft.dirty = dirty;
  strategyControlDrafts.set(strategyId, draft);
}

function renderStatus() {
  const label = latestStatus.connection || "unknown";
  els.statusText.textContent = `${label}: ${latestStatus.message || ""}`;
  els.statusDot.classList.toggle("connected", label === "connected");
}

function renderAvailable() {
  const instruments = Array.from(feeds.keys()).sort();
  renderInstrumentOptions();

  if (marketFilters) marketFilters.update(instruments);
}

const ladderMotion = new window.LadderMotion();
let ladderMotionTimer;

function strategiesForInstrument(instrument) {
  const canonical = canonicalInstrument(instrument);
  const matching = Array.from(strategies.values()).filter(strategy =>
    strategyTelemetryStatus(strategy).label === "Online" && strategyInstruments(strategy).includes(canonical));
  matching.sort((a, b) => {
    const aRun = String(a.mode || "").toLowerCase() !== "stopped" ? 0 : 1;
    const bRun = String(b.mode || "").toLowerCase() !== "stopped" ? 0 : 1;
    if (aRun !== bRun) return aRun - bRun;
    return strategyDisplayName(a.strategy_id).localeCompare(strategyDisplayName(b.strategy_id));
  });
  return matching;
}

function chosenStrategyIdForInstrument(instrument) {
  const matching = strategiesForInstrument(instrument);
  if (matching.length === 0) return null;
  const saved = selectedMarketStrategy.get(instrument);
  if (saved && matching.some(s => s.strategy_id === saved)) return saved;
  return matching[0].strategy_id;
}

function renderStrategySelector(instrument) {
  const matching = strategiesForInstrument(instrument);
  if (matching.length <= 1) return "";
  const chosen = chosenStrategyIdForInstrument(instrument);
  const opts = matching.map(s =>
    `<option value="${escapeHtml(s.strategy_id)}"${s.strategy_id === chosen ? " selected" : ""}>${escapeHtml(strategyDisplayName(s.strategy_id))}</option>`
  ).join("");
  return `<select class="market-strat-select" data-instrument="${escapeHtml(instrument)}" title="Select strategy for fair value &amp; orders">${opts}</select>`;
}

function requestLadderPaint() {
  const delay = lastLadderPaint + Number(bookRefresh.value) - performance.now();
  if (marketView === "grid" || delay <= 0) {
    renderLadders();
  } else if (bookRefreshTimer === null) {
    bookRefreshTimer = window.setTimeout(renderLadders, delay);
  }
}

function renderLadders() {
  window.clearTimeout(bookRefreshTimer);
  bookRefreshTimer = null;
  lastLadderPaint = performance.now();
  window.clearTimeout(ladderMotionTimer);
  // Update in place so adding/removing a ladder does not replace focused controls.
  syncStrategyLadderButtons();
  syncMarketToolbarState();
  // Keep the pressed handle, clicked buttons, open strategy dropdown, and ladder nodes stable during live updates.
  if (ladderDrag || laddersPointerDown) return;
  if (document.activeElement?.matches?.("select.market-strat-select")) {
    drawVisibleMarketCharts();
    return;
  }
  const instruments = Array.from(ladders);
  els.ladders.classList.toggle("ladders-grid", marketView === "grid" && instruments.length > 0);
  if (instruments.length === 0) {
    if (!emptyLaddersRendered) {
      els.ladders.innerHTML = `<div class="empty">0 ladders</div>`;
      if (hoverDetail?.container === els.ladders) updateHoverDetail();
      emptyLaddersRendered = true;
      ladderMotion.states.clear();
      ladderMotion.tradeStates.clear();
    }
    return;
  }
  emptyLaddersRendered = false;
  if (marketView === "grid") {
    els.ladders.innerHTML = instruments.map(renderGridTile).join("");
    if (hoverDetail?.container === els.ladders) updateHoverDetail();
    drawVisibleMarketCharts();
    return;
  }
  els.ladders.innerHTML = instruments.map(renderLadder).join("");
  if (hoverDetail?.container === els.ladders) updateHoverDetail();
  ladderMotion.apply(els.ladders, books, (instrument, price) => marketPrice(instrument, price),
    performance.now(), currentViewerUnixMs());
  drawVisibleMarketCharts();
  const delay = ladderMotion.nextDelay();
  if (delay !== null) ladderMotionTimer = window.setTimeout(requestLadderPaint, delay);
}

function renderGridTile(instrument) {
  const book = books.get(instrument);
  const spr = book?.spread_bps != null ? `${formatNumber(book.spread_bps, 1)} bps` : "";
  const stratId = chosenStrategyIdForInstrument(instrument);
  const strat = stratId ? strategies.get(stratId) : null;
  const actor = strat ? (strat.actors || []).find(a => canonicalInstrument(a.instrument) === canonicalInstrument(instrument)) : null;
  const fv = actor && actor.fair_value_is_valid ? finiteOrNull(actor.fair_value_number) : null;
  const mid = finiteOrNull(book?.mid);
  let dMidHtml = "";
  if (fv !== null && mid !== null && mid > 0) {
    const bps = ((fv - mid) / mid) * 10000;
    dMidHtml = `<span class="grid-tile-meta ${bps >= 0 ? "pos" : "neg"}">Δ ${bps >= 0 ? "+" : ""}${bps.toFixed(1)} bps</span>`;
  }
  const size = priceChartSizes.get(canonicalInstrument(instrument)) || "medium";
  const index = PRICE_CHART_SIZES.indexOf(size);
  const sizeButton = (next, label, glyph) => `<button type="button" class="ladder-zoom-btn" data-price-size="${next || ""}" data-instrument="${escapeHtml(instrument)}" title="${label}" aria-label="${label}"${next ? "" : " disabled"}>${glyph}</button>`;
  return `<section class="grid-tile" data-size="${size}" data-instrument="${escapeHtml(instrument)}">
    <div class="grid-tile-header ladder-drag-handle" title="Drag to reorder">
      <div class="grid-tile-title">
        <span class="instrument">${escapeHtml(instrument)}</span>
        ${spr ? `<span class="grid-tile-meta">${escapeHtml(spr)}</span>` : ""}
        ${dMidHtml}
      </div>
      <div class="ladder-header-actions">
        ${renderStrategySelector(instrument)}
        <div class="ladder-zoom-group" role="group" aria-label="Price chart size">
          ${sizeButton(PRICE_CHART_SIZES[index - 1], "Shrink price chart", "−")}
          ${sizeButton(PRICE_CHART_SIZES[index + 1], "Enlarge price chart", "+")}
        </div>
        <button class="remove" type="button" data-instrument="${escapeHtml(instrument)}" title="Remove" aria-label="Remove">×</button>
      </div>
    </div>
    <div class="ladder-chart-wrap" data-chart-instrument="${escapeHtml(instrument)}" data-aligned="0">
      <canvas class="market-price-canvas" data-market-canvas="${escapeHtml(instrument)}"></canvas>
      <div class="market-chart-tooltip" data-market-tip="${escapeHtml(instrument)}" hidden></div>
    </div>
  </section>`;
}

function drawVisibleMarketCharts() {
  const nowMs = currentViewerUnixMs();
  const compact = marketView === "grid";
  els.ladders.querySelectorAll("canvas[data-market-canvas]").forEach(canvas => {
    const inst = canvas.dataset.marketCanvas;
    const canonical = canonicalInstrument(inst);
    const entry = marketChartHistory.byInstrument.get(canonical);
    const wrap = canvas.closest(".ladder-chart-wrap");
    const tip = wrap?.querySelector(`[data-market-tip]`);
    const stratId = chosenStrategyIdForInstrument(inst);
    let domMapper = null;
    if (!compact) {
      const card = canvas.closest("section.ladder");
      const bookTable = card?.querySelector("table.book-table");
      domMapper = window.buildLadderRowMapper(bookTable, wrap);
    }
    window.drawMarketCanvas(canvas, tip, {
      entry,
      stratId,
      windowMs: marketWindowMs,
      nowMs,
      compact,
      hover: marketChartHover.get(inst) || null,
      formatPrice: value => marketPrice(inst, value),
      formatTick: value => marketPrice(inst, value),
      domMapper,
      showOrders: marketShowOrders,
    });
  });
}

function removeLadderFromEvent(event) {
  const button = event.target.closest("button.remove[data-instrument]");
  if (!button) return;
  event.preventDefault();
  event.stopPropagation();
  ladders.delete(button.dataset.instrument);
  syncUrlParams();
  renderLadders();
}

function ladderDensityIndex(instrument) {
  return manualLadderDensity.get(canonicalInstrument(instrument)) ?? 0;
}

function renderLadder(instrument) {
  const book = books.get(instrument);
  const feed = feeds.get(instrument) || {};
  const channel = (feed.channel || "").trim();
  const expanded = marketView === "both" || expandedLadders.has(canonicalInstrument(instrument));
  const meta = escapeHtml([
    channel && channel.toLowerCase() !== "default" ? channel : null,
    book?.publisher_sequence != null ? `seq ${book.publisher_sequence}` : null,
    !expanded && book?.mid != null ? `mid ${marketPrice(book.instrument, book.mid)} USDT` : null,
    book?.spread_bps != null ? `${formatNumber(book.spread_bps, 2)} bps` : null,
  ].filter(Boolean).join(" · ") || feed.feed_id || "");
  // Until a snapshot arrives the ladder holds only what was published since
  // this viewer connected, so it reads as a thin book rather than the market.
  const unseeded = book != null && book.valid === false;
  const orderLevels = orderLevelsForInstrument(instrument);
  const fairValues = ladderFairValues(instrument);
  const densityIdx = expanded ? ladderDensityIndex(instrument) : 0;
  const density = LADDER_DENSITIES[densityIdx];
  const body = book || expanded
    ? renderBookRows(book || { instrument }, orderLevels, instrument, { contiguousTicks: expanded, rowPx: density.rowPx })
    : `<div class="waiting">waiting for data</div>`;
  const innerBody = expanded
    ? `<div class="ladder-body-split" style="--book-body-height:${((maxLevels || serverBookDepth) * 2 + 1) * 24 + 48}px;--level-height:${density.rowPx}px;--ladder-font-size:${density.fontPx}px">
        <div class="ladder-chart-pane">
          <div class="ladder-chart-wrap" data-chart-instrument="${escapeHtml(instrument)}" data-aligned="1">
            <canvas class="market-price-canvas" data-market-canvas="${escapeHtml(instrument)}"></canvas>
            <div class="market-chart-tooltip" data-market-tip="${escapeHtml(instrument)}" hidden></div>
          </div>
        </div>
        ${body}
      </div>`
    : body;
  const zoomControls = expanded
    ? `<div class="ladder-zoom-group" role="group" aria-label="Ladder row density">
        <button class="ladder-zoom-btn" type="button" data-ladder-zoom="1" data-instrument="${escapeHtml(instrument)}"${densityIdx >= LADDER_DENSITIES.length - 1 ? " disabled" : ""} title="Shrink rows to show more ticks">−</button>
        <button class="ladder-zoom-btn" type="button" data-ladder-zoom="-1" data-instrument="${escapeHtml(instrument)}"${densityIdx <= 0 ? " disabled" : ""} title="Enlarge rows to show fewer ticks">+</button>
      </div>`
    : "";
  return `<section class="ladder${unseeded ? " unseeded" : ""}${expanded ? " expanded" : ""}" data-instrument="${escapeHtml(instrument)}">
    <div class="ladder-header">
      <div class="instrument ladder-drag-handle" data-hover-detail="${escapeHtml(instrument)} · Drag to reorder ladders">${escapeHtml(instrument)}</div>
      <div class="ladder-header-actions">
        ${expanded ? renderStrategySelector(instrument) : ""}
        ${zoomControls}
        <button class="ladder-expand-btn${expanded ? " active" : ""}" type="button" data-expand-ladder="${escapeHtml(instrument)}" aria-pressed="${expanded}" title="${expanded ? "Hide chart" : "Show live price &amp; order-lifetime chart"}">Chart</button>
        <button class="remove" type="button" data-instrument="${escapeHtml(instrument)}" title="Remove ladder" aria-label="Remove ladder">×</button>
      </div>
      <div class="ladder-meta"${meta ? ` data-hover-detail="${meta}"` : ""}>${meta}</div>
      ${renderOrderTotals(orderLevels, fairValues)}
    </div>
    ${unseeded ? `<div class="unseeded-note">not seeded &middot; waiting for a snapshot</div>` : ""}
    ${innerBody}
  </section>`;
}

function ladderFairValues(instrument) {
  const canonical = canonicalInstrument(instrument);
  const matching = Array.from(strategies.values()).filter(strategy =>
    strategyInstruments(strategy).includes(canonical));
  if (matching.length !== 1) return [];
  const actorsByLabel = new Map();
  for (const actor of matching[0].actors || []) {
    if (canonicalInstrument(actor.instrument) !== canonical) continue;
    const value = finiteOrNull(actor.fair_value_number);
    const valid = actor.fair_value_is_valid && value !== null;
    const label = valid ? marketPrice(instrument, value) + " USDT" : "invalid";
    const actors = actorsByLabel.get(label) || [];
    actors.push(actor.actor_id);
    actorsByLabel.set(label, actors);
  }
  return Array.from(actorsByLabel, ([label, actors]) => ({ label, actors }));
}

function renderOrderTotals(orderLevels, fairValues = []) {
  const totals = { buy: { count: 0, quantity: 0 }, sell: { count: 0, quantity: 0 } };
  for (const [key, level] of orderLevels) {
    const total = totals[key.split("|")[0]];
    if (!total) continue;
    total.count += level.count;
    total.quantity += level.quantity;
  }
  const bid = `${totals.buy.count} ord ${formatQuantity(totals.buy.quantity)} qty`;
  const offer = `${totals.sell.count} ord ${formatQuantity(totals.sell.quantity)} qty`;
  const detail = [
    `Bids · ${bid}`,
    `Offers · ${offer}`,
    ...fairValues.map(({ label, actors }) => `${actors.join(", ")} fair value · ${label}`),
    "Remaining quantities across all price levels, including submitted orders and pending cancels.",
  ].join("\n");
  const prices = fairValues.map(({ label }) =>
    `<span class="ladder-fair-value">${escapeHtml(label)}</span>`
  ).join("");
  return `<div class="ladder-order-totals" data-hover-detail="${escapeHtml(detail)}">`
    + `<span class="bid-order-total" aria-label="Bids">${escapeHtml(bid)}</span>`
    + `<span class="ask-order-total" aria-label="Offers">${escapeHtml(offer)}</span>`
    + prices + "</div>";
}

function renderBookRows(book, orderLevels, instrument = null, { contiguousTicks = false, rowPx = 24 } = {}) {
  const baseDepth = maxLevels || serverBookDepth;
  // Keep the same number of rows above and below the mid for every snapshot.
  const depth = contiguousTicks ? Math.max(1, Math.floor(((2 * baseDepth + 1) * 24 / rowPx - 1) / 2)) : baseDepth;
  const asks = (book.asks || []).slice(0, depth).map(level => ({...level, cls: "ask-row"}));
  const bids = (book.bids || []).slice(0, depth).map(level => ({...level, cls: "bid-row"}));
  const tradeLevels = tradeLevelsForBook(book);
  const insideSpread = insideSpreadTest(asks, bids);
  const fills = Array.from(orderLevels.values()).filter(level => level.fills.length);
  const bestAsk = Number(book.asks?.[0]?.price);
  const bestBid = Number(book.bids?.[0]?.price);
  const tickSize = contiguousTicks && instrument
    ? marketChartHistory.byInstrument.get(canonicalInstrument(instrument))?.tickSize
    : null;

  let upper;
  let lower;
  let rangeNote = () => "";

  if (contiguousTicks && tickSize && Number.isFinite(bestAsk) && Number.isFinite(bestBid) && bestAsk > bestBid) {
    const tickKey = p => Math.round(Number(p) / tickSize);
    const askByTick = new Map((book.asks || []).map(l => [tickKey(l.price), l]));
    const bidByTick = new Map((book.bids || []).map(l => [tickKey(l.price), l]));
    const bestAskTick = tickKey(bestAsk);
    const bestBidTick = tickKey(bestBid);
    upper = [];
    for (let i = depth - 1; i >= 0; i--) {
      const k = bestAskTick + i;
      const px = Number((k * tickSize).toPrecision(10));
      const found = askByTick.get(k);
      upper.push(found ? { ...found, price: px, cls: "ask-row" } : { price: px, quantity: 0, cls: "emptied-row" });
    }
    lower = [];
    for (let i = 0; i < depth; i++) {
      const k = bestBidTick - i;
      const px = Number((k * tickSize).toPrecision(10));
      const found = bidByTick.get(k);
      lower.push(found ? { ...found, price: px, cls: "bid-row" } : { price: px, quantity: 0, cls: "emptied-row" });
    }
  } else {
    const normalRows = ladderRows(asks, bids, depth, [
      ...fills.map(level => level.price),
      ...Array.from(tradeLevels.values(), level => level.price),
    ].filter(price => !insideSpread(Number(price))));
    const traded = new Set(Array.from(tradeLevels.values(), level => Number(level.price)));
    const animated = instrument && !contiguousTicks
      ? ladderMotion.layout(instrument, book, normalRows, depth, performance.now(), traded)
      : normalRows;
    // A held animation can still be split at the previous spread.
    // Use the current snapshot whenever the transition would cross the new spread.
    const crossed = animated.upper.some(row => row.cls === "bid-row" || row.price < bestAsk)
      || animated.lower.some(row => row.cls === "ask-row" || row.price > bestBid);
    const layout = crossed ? normalRows : animated;
    upper = layout.upper;
    lower = layout.lower;
    rangeNote = format => layout.outsideAsk != null
      ? ` · ask ${marketPrice(instrument, layout.outsideAsk, format)} ↑`
      : layout.outsideBid != null ? ` · bid ${marketPrice(instrument, layout.outsideBid, format)} ↓` : "";
  }

  const shownPrices = new Set([...upper, ...lower].map(level => formatPrice(level.price)));
  const spreadTrades = spreadTradesForBook(book);
  const spreadFills = fills.filter(level => insideSpread(Number(level.price)) && !shownPrices.has(formatPrice(level.price)));
  const levels = [...upper, ...lower];
  const hasOrders = contiguousTicks || orderLevels.size > 0;
  const qtyFractionDigits = maxFractionDigits(levels, level => formatQuantity(level.quantity));
  const priceFractionDigits = maxFractionDigits(levels, level => marketPrice(instrument, level.price));
  const priceCharacters = Math.max(1, ...levels.map(level => marketPrice(instrument, level.price).split(".")[0].length))
    + (priceFractionDigits ? priceFractionDigits + 1 : 0);
  const orderFractionDigits = maxFractionDigits(orderLevelQuantities(orderLevels), value => formatQuantity(value));
  const maxQty = Math.max(1, ...levels.map(l => l.quantity || 0));
  const row = level => {
    const isEmpty = level.cls.startsWith("emptied-row");
    const priceSide = !isEmpty ? ""
      : Number(level.price) > bestAsk ? "ghost-ask"
      : Number(level.price) < bestBid ? "ghost-bid" : "";
    return renderLevel({...level, priceSide}, maxQty, qtyFractionDigits, priceFractionDigits,
      orderFractionDigits, orderLevels, hasOrders, tradeLevels, instrument);
  };
  // Share one center row so trades in the spread do not increase ladder height.
  // Span the mid label across unused trailing columns so the mid price is not
  // clipped to the price/qty columns when there are no spread trades or fills.
  const hasSpreadFills = hasOrders && spreadFills.length > 0;
  const totalCols = hasOrders ? 5 : 4;
  const midLabelColspan = spreadTrades ? 2 : hasSpreadFills ? 3 : totalCols;
  const centerLabel = format => contiguousTicks
    ? `mid ${book.valid !== false && bestAsk >= bestBid && bestBid > 0 ? marketPrice(instrument, (bestAsk + bestBid) / 2, format) + " USDT" : "—"}`
    : midLabel(book, format) + rangeNote(format);
  const spreadRow = `<tr class="spread-row mid-row" title="Trades and fills inside the spread">
    <td colspan="${midLabelColspan}" class="mid-label" title="${escapeHtml(centerLabel())}"><span class="mid-label-text">${escapeHtml(centerLabel())}</span></td>
    ${spreadTrades ? `<td class="trades">${renderTradeLevel(spreadTrades)}</td>` : ""}
    ${hasOrders && (spreadTrades || hasSpreadFills) ? `<td class="orders">${spreadFills.map(level => renderOrderLevel(level, orderFractionDigits)).join("")}</td>` : ""}
    ${spreadTrades || hasSpreadFills ? `<td class="depth"></td>` : ""}
  </tr>`;
  const spacerRow = `<tr class="spacer-row" aria-hidden="true"><td colspan="${totalCols}">&nbsp;</td></tr>`;
  const upperSpacers = spacerRow.repeat(Math.max(0, depth - upper.length));
  const lowerSpacers = spacerRow.repeat(Math.max(0, depth - lower.length));
  return `<div class="book-scroll"><table class="book-table${hasOrders ? " has-orders" : ""}" style="--price-stack-width:${priceCharacters}ch">
    <thead><tr><th class="price" title="Price in USDT">USDT</th><th class="qty">Qty</th><th class="trades" title="Market trades at each price in the last ${TRADE_FADE_MS / 1000} seconds, buys in blue and sells in orange; each trade adds to its side's total and restarts its fade, and a trade on the other side replaces it. Trades inside the spread share the midpoint row.">Trades</th>${hasOrders ? `<th class="orders">Orders</th>` : ""}<th class="depth">Depth</th></tr></thead>
    <tbody>
      ${upperSpacers}${upper.map(row).join("")}
      ${spreadRow}
      ${lower.map(row).join("")}${lowerSpacers}
    </tbody>
  </table></div>`;
}

/// Whether a price is strictly between the best bid and ask, where the
/// server totals trades on one row. Needs both sides.
function insideSpreadTest(asks, bids) {
  if (!asks.length || !bids.length) return () => false;
  const bestAsk = Math.min(...asks.map(level => Number(level.price)));
  const bestBid = Math.max(...bids.map(level => Number(level.price)));
  return price => price > bestBid && price < bestAsk;
}

/// The shown asks and bids, split at the mid row, plus an empty row for each
/// fading price (a trade or one of our full fills) whose level has left the
/// book, from among the shown levels; prices inside the spread go to the
/// spread row instead. An empty row is on neither side. A price past the
/// worst level shown gets no row, so its trade does not display. Empty rows
/// count toward the `depth` rows each half shows, so they push the worst
/// levels out rather than growing the ladder.
function ladderRows(asks, bids, depth, fadingPrices) {
  const shown = [...asks, ...bids];
  const prices = shown.map(level => Number(level.price));
  const low = Math.min(...prices);
  const high = Math.max(...prices);
  // With no asks, everything shown is a bid.
  const bestAsk = Math.min(...asks.map(level => Number(level.price)));
  const upper = [...asks];
  const lower = [...bids];
  const onLadder = new Set(shown.map(level => formatPrice(level.price)));
  for (const value of fadingPrices) {
    const price = Number(value);
    const key = formatPrice(price);
    if (onLadder.has(key) || !(price >= low && price <= high)) continue;
    onLadder.add(key);
    (price >= bestAsk ? upper : lower).push({price, quantity: 0, cls: "emptied-row"});
  }
  upper.sort((a, b) => b.price - a.price);
  lower.sort((a, b) => b.price - a.price);
  return {upper: upper.slice(-depth), lower: lower.slice(0, depth)};
}

function renderLevel(level, maxQty, qtyFractionDigits, priceFractionDigits, orderFractionDigits, orderLevels, hasOrders, tradeLevels, instrument) {
  const width = level.quantity > 0 ? Math.max(2, Math.min(100, (Number(level.quantity) / maxQty) * 100)) : 0;
  // Trades and orders show at their price whichever side holds it now.
  const orders = ["buy", "sell"].map(side => orderLevels.get(orderKey(side, level.price))).filter(Boolean);
  const trade = tradeLevels.get(formatPrice(level.price));
  const price = asUsdt(level.price, quoteAsset(instrument));
  return `<tr class="${level.cls}" data-price="${escapeHtml(String(level.price))}">
    <td class="price${level.priceSide ? ` ${level.priceSide}` : ""}"${price == null ? "" : ` title="${escapeHtml(formatPrice(price))} USDT"`}><span class="price-stack"><span class="price-stack-value">${renderAlignedNumber(formatPrice(price) || "—", priceFractionDigits)}</span></span></td>
    <td class="qty${level.stale ? " remembered-qty" : ""}"${level.stale ? ' title="Last known quantity; outside the current update range"' : ""}>${level.cls.startsWith("emptied-row") ? "" : renderAlignedNumber(formatQuantity(level.quantity), qtyFractionDigits)}</td>
    <td class="trades">${trade ? renderTradeLevel(trade) : ""}</td>
    ${hasOrders ? `<td class="orders">${orders.map(order => renderOrderLevel(order, orderFractionDigits)).join("")}</td>` : ""}
    <td class="depth"><span class="bar" style="width:${width}%"></span></td>
  </tr>`;
}

// Matches the server's TRADE_FADE: a level shows this long after its last
// trade, and its total starts again from zero after that.
const TRADE_FADE_MS = 3000;

/// The book's trades still fading, keyed by price, with the buys and sells at
/// each. A trade's side is its aggressor's. The server keeps the totals, so
/// every tab shows the same ones; the age is measured on the server's clock.
function tradeLevelsForBook(book) {
  const levels = new Map();
  const now = currentViewerUnixMs();
  for (const trade of book.trades || []) {
    const age = Math.max(0, now - Number(trade.last_trade_unix_ms));
    const quantity = Number(trade.quantity);
    const price = Number(trade.price);
    const side = String(trade.side || "").toLowerCase();
    if (!Number.isFinite(age) || age >= TRADE_FADE_MS || !Number.isFinite(quantity) || quantity <= 0) continue;
    if (!Number.isFinite(price) || (side !== "buy" && side !== "sell")) continue;
    const key = formatPrice(price);
    const current = levels.get(key);
    const count = Number(trade.count) || 0;
    if (!current || (current.side !== side && age < current.age)) {
      // The server keeps one side per price; should two arrive, the latest
      // wins, as it would there.
      levels.set(key, {price, side, quantity, count, age});
    } else if (current.side === side) {
      levels.set(key, {...current, quantity: current.quantity + quantity, count: current.count + count, age: Math.min(current.age, age)});
    }
  }
  return levels;
}

/// The server's total of the trades inside the spread, while it fades.
function spreadTradesForBook(book) {
  const trade = book.spread_trades;
  if (!trade) return null;
  const age = Math.max(0, currentViewerUnixMs() - Number(trade.last_trade_unix_ms));
  const quantity = Number(trade.quantity);
  const side = String(trade.side || "").toLowerCase();
  if (!Number.isFinite(age) || age >= TRADE_FADE_MS || !Number.isFinite(quantity) || quantity <= 0) return null;
  if (side !== "buy" && side !== "sell") return null;
  return {side, quantity, count: Number(trade.count) || 0, age};
}

function hasFadingTrades() {
  for (const book of books.values()) {
    if (tradeLevelsForBook(book).size > 0 || spreadTradesForBook(book)) return true;
  }
  return false;
}

function renderTradeLevel(trade) {
  // A negative delay starts the fade where it is, so re-rendering a snapshot
  // does not restart it. Totals sit flush right rather than aligned on the
  // decimal point: a few at a time, they read better without the gaps.
  const count = `${trade.count} ${trade.side}${trade.count === 1 ? "" : "s"}`;
  return `<span class="trade-qty trade-${trade.side}" style="animation-delay:-${Math.round(trade.age)}ms" title="${escapeHtml(count)}">${escapeHtml(formatQuantity(trade.quantity))}</span>`;
}

const ORDER_STATE_ORDER = ["submitted", "resting", "pending_cancel"];

function orderLevelsForInstrument(instrument) {
  const levels = new Map();
  for (const strategy of strategies.values()) {
    for (const order of strategy.active_orders || []) {
      if (canonicalInstrument(order.instrument) !== canonicalInstrument(instrument)) continue;
      const remaining = Number(order.remaining_quantity ?? order.quantity ?? 0);
      if (!Number.isFinite(remaining) || remaining <= 0) continue;
      const side = String(order.side || "").toLowerCase();
      const key = orderKey(side, order.price);
      const current = levels.get(key) || emptyOrderLevel();
      const state = orderDisplayState(order.status);
      current.quantity += remaining;
      current.count += 1;
      current.states[state].quantity += remaining;
      const filled = Number(order.filled_quantity ?? 0);
      if (Number.isFinite(filled) && filled > 0) current.states[state].filledQuantity += filled;
      current.states[state].count += 1;
      levels.set(key, current);
    }
    for (const order of strategy.recently_filled_orders || []) {
      if (canonicalInstrument(order.instrument) !== canonicalInstrument(instrument)) continue;
      const age = Math.max(0, (Number(strategy.timestamp_ns) - Number(order.updated_timestamp)) / 1e6
        + currentViewerUnixMs() - Number(strategy.received_unix_ms));
      const filled = Number(order.filled_quantity);
      if (!Number.isFinite(age) || age >= 3000 || !Number.isFinite(filled) || filled <= 0) continue;
      const side = String(order.side || "").toLowerCase();
      const key = orderKey(side, order.price);
      const current = levels.get(key) || emptyOrderLevel();
      current.side = side;
      current.price = order.price;
      current.fills.push({quantity: filled, age});
      levels.set(key, current);
    }
  }
  return levels;
}

function emptyOrderLevel() {
  return {
    fills: [],
    quantity: 0,
    count: 0,
    states: {
      submitted: { quantity: 0, filledQuantity: 0, count: 0 },
      resting: { quantity: 0, filledQuantity: 0, count: 0 },
      pending_cancel: { quantity: 0, filledQuantity: 0, count: 0 },
    },
  };
}

function orderDisplayState(status) {
  const normalized = String(status || "").toLowerCase();
  if (normalized === "pending_submit" || normalized === "submitted") return "submitted";
  // An order waiting for the fill its cancel was refused for is leaving the
  // book too.
  if (normalized === "pending_cancel" || normalized === "pending-cancel" || normalized === "pending_fill") {
    return "pending_cancel";
  }
  // Strategies built before the rename report "live"; it falls through here too.
  return "resting";
}

function orderLevelQuantities(orderLevels) {
  const quantities = [];
  for (const level of orderLevels.values()) {
    quantities.push(...level.fills.map(fill => fill.quantity));
    for (const state of ORDER_STATE_ORDER) {
      const quantity = level.states[state].quantity;
      if (quantity > 0) quantities.push(quantity);
      const filled = level.states[state].filledQuantity;
      if (filled > 0) quantities.push(filled);
    }
  }
  return quantities;
}

function renderOrderLevel(order, fractionDigits) {
  const entries = ORDER_STATE_ORDER
    .map(state => renderOrderState(state, order.states[state], fractionDigits))
    .filter(Boolean)
    .join("");
  const fills = order.fills.map(fill => `<span class="order-full-fill" style="animation-delay:-${fill.age}ms">${renderOrderState("filled", {quantity: 0, filledQuantity: fill.quantity}, fractionDigits)}</span>`).join("");
  return entries || fills ? `<span class="order-stack">${entries}${fills}</span>` : "";
}

function renderOrderState(state, bucket, fractionDigits) {
  if (!bucket || (bucket.quantity <= 0 && !(bucket.filledQuantity > 0))) return "";
  const quantity = renderAlignedNumber(formatQuantity(bucket.quantity), fractionDigits);
  const label = orderStateLabel(state);
  const filled = bucket.filledQuantity > 0
    ? `<span class="order-fill-separator" aria-hidden="true">/</span><span class="order-filled-qty" title="Filled quantity">${renderAlignedNumber(formatQuantity(bucket.filledQuantity), fractionDigits)}</span>`
    : "";
  const cancelMark = state === "pending_cancel"
    ? `<span class="order-cancel-box" aria-label="Pending cancel">C</span>`
    : "";
  return `<span class="order-entry order-${state.replace("_", "-")}" title="${escapeHtml(label)}">${cancelMark}<span class="order-qty" title="Remaining quantity">${quantity}</span>${filled}</span>`;
}

function orderStateLabel(state) {
  if (state === "filled") return "Fully filled";
  if (state === "submitted") return "Submitted, waiting for acknowledgement";
  if (state === "pending_cancel") return "Pending cancel acknowledgement";
  return "Submit acknowledged";
}

function orderKey(side, price) {
  return `${side}|${formatPrice(price)}`;
}

function midLabel(book, format = formatPrice) {
  const parts = [];
  if (book.mid != null) parts.push(`mid ${marketPrice(book.instrument, book.mid, format)} USDT`);
  if (book.spread_bps != null) parts.push(`${formatNumber(book.spread_bps, 2)} bps`);
  return parts.join(" · ") || "spread";
}

const marketPriceFormatter = new Intl.NumberFormat("en-US", {useGrouping: false, maximumSignificantDigits: 15});

function formatPrice(value) {
  return value == null || !Number.isFinite(Number(value)) ? "" : marketPriceFormatter.format(Number(value));
}

function formatQuantity(value) {
  return formatNumber(value, quantityDecimals(value));
}

function formatMaybeNumber(value) {
  if (value == null || !Number.isFinite(Number(value))) return "";
  return formatNumber(value, quantityDecimals(value));
}

function formatDisplayAmount(value) {
  if (value == null) return "";
  const label = formatNumber(value, 2);
  return label === "-0" ? "0" : label;
}

function formatInteger(value) {
  if (value == null || !Number.isFinite(Number(value))) return "";
  return String(Math.trunc(Number(value)));
}

function formatDuration(ms) {
  const seconds = Math.max(0, Math.floor(Number(ms) / 1000));
  if (seconds <= 0) return "now";
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h`;
}

function formatNumber(value, decimals) {
  if (!Number.isFinite(Number(value))) return "";
  return Number(value).toFixed(decimals).replace(/[.]?0+$/, "");
}

function maxFractionDigits(values, formatter) {
  return values.reduce((max, value) => {
    const formatted = formatter(value);
    const decimalIndex = formatted.indexOf(".");
    return Math.max(max, decimalIndex === -1 ? 0 : formatted.length - decimalIndex - 1);
  }, 0);
}

function renderAlignedNumber(formatted, fractionDigits) {
  if (!formatted) return "";
  const [integer, fraction = ""] = formatted.split(".");
  if (fractionDigits <= 0) {
    return `<span class="number"><span class="number-int">${escapeHtml(integer)}</span></span>`;
  }
  const dotClass = fraction ? "number-dot" : "number-dot number-placeholder";
  return `<span class="number number-decimal" style="--fraction-ch:${fractionDigits}ch"><span class="number-int">${escapeHtml(integer)}</span><span class="${dotClass}">.</span><span class="number-frac">${escapeHtml(fraction)}</span></span>`;
}

function quantityDecimals(value) {
  const abs = Math.abs(Number(value));
  if (abs >= 1000) return 1;
  if (abs >= 1) return 4;
  return 6;
}

function initialMaxLevels() {
  return parseMaxLevels(new URLSearchParams(window.location.search).get(URL_PARAM_LEVELS)) || DEFAULT_LEVELS;
}

function initialMarkets() {
  const params = new URLSearchParams(window.location.search);
  const rawMarkets = [
    params.get(URL_PARAM_MARKETS) || "",
    ...params.getAll("market"),
  ];
  return rawMarkets
    .flatMap(value => String(value).split(","))
    .map(canonicalInstrument)
    .filter(Boolean);
}

function parseMaxLevels(value) {
  const parsed = Number.parseInt(String(value ?? ""), 10);
  if (!Number.isFinite(parsed)) return null;
  return Math.max(MIN_LEVELS, Math.min(MAX_LEVELS, parsed));
}

function syncUrlParams() {
  syncLadderSubscriptions();
  const url = new URL(window.location.href);
  const levels = maxLevels || serverBookDepth;
  if (levels) {
    url.searchParams.set(URL_PARAM_LEVELS, String(levels));
  }
  if (bookRefresh.value === "0") url.searchParams.delete("book-refresh");
  else url.searchParams.set("book-refresh", bookRefresh.value);
  url.searchParams.delete("tab");
  url.searchParams.delete("details");
  for (const id of strategyDetailsOpen) url.searchParams.append("details", id);
  if (actorSort.key) url.searchParams.set("actor-sort", `${actorSort.descending ? "-" : ""}${actorSort.key}`);
  else url.searchParams.delete("actor-sort");
  if (els.strategiesPanel.open) url.searchParams.delete(URL_PARAM_STRATEGIES);
  else url.searchParams.set(URL_PARAM_STRATEGIES, "collapsed");
  if (logStrategyId) {
    url.searchParams.set(URL_PARAM_LOG, strategyDisplayName(logStrategyId));
  } else {
    url.searchParams.delete(URL_PARAM_LOG);
  }
  url.searchParams.delete(URL_PARAM_CHART);
  for (const id of chartStrategyIds) url.searchParams.append(URL_PARAM_CHART, strategyDisplayName(id));
  if (els.chartViewer.open) url.searchParams.delete("charts");
  else url.searchParams.set("charts", "collapsed");
  const period = document.getElementById("history-hours").value;
  if (period === "24h") url.searchParams.delete("chart-window");
  else url.searchParams.set("chart-window", period);
  if (Object.hasOwn(STRATEGY_SORT_VALUES, strategySort.key)) {
    url.searchParams.set(URL_PARAM_SORT, `${strategySort.descending ? "-" : ""}${strategySort.key}`);
  } else {
    url.searchParams.delete(URL_PARAM_SORT);
  }
  const markets = Array.from(ladders);
  if (markets.length > 0) {
    url.searchParams.set(URL_PARAM_MARKETS, markets.join(","));
  } else {
    url.searchParams.delete(URL_PARAM_MARKETS);
  }
  if (marketView === "grid" || marketView === "both") url.searchParams.set(URL_PARAM_VIEW, marketView);
  else url.searchParams.delete(URL_PARAM_VIEW);
  url.searchParams.delete("price-size");
  for (const [instrument, size] of priceChartSizes) {
    if (size !== "medium" && ladders.has(instrument)) url.searchParams.append("price-size", instrument + ":" + size);
  }
  const winKey = Object.entries(MARKET_WINDOWS).find(([, ms]) => ms === marketWindowMs)?.[0];
  if (winKey && winKey !== "5m") url.searchParams.set(URL_PARAM_WINDOW, winKey);
  else url.searchParams.delete(URL_PARAM_WINDOW);
  if (marketShowOrders) url.searchParams.delete(URL_PARAM_ORDERS);
  else url.searchParams.set(URL_PARAM_ORDERS, "0");
  const expList = Array.from(expandedLadders).filter(inst => ladders.has(inst));
  if (expList.length > 0) url.searchParams.set(URL_PARAM_EXPANDED, expList.join(","));
  else url.searchParams.delete(URL_PARAM_EXPANDED);
  url.searchParams.delete("market");
  if (url.href !== window.location.href) {
    window.history.replaceState(null, "", url);
  }
}

const saveLayoutButton = document.getElementById("save-layout");
saveLayoutButton.addEventListener("click", async () => {
  syncUrlParams();
  const current = new URLSearchParams(window.location.search);
  const layout = new URLSearchParams();
  for (const name of ["book-refresh", URL_PARAM_LEVELS, URL_PARAM_MARKETS, URL_PARAM_STRATEGIES,
    URL_PARAM_LOG, URL_PARAM_CHART, "charts", "chart-window", URL_PARAM_SORT, URL_PARAM_VIEW,
    URL_PARAM_WINDOW, URL_PARAM_EXPANDED, URL_PARAM_ORDERS, "price-size", "strats", "details", "actor-sort",
    ...window.StrategyFilters.keys]) {
    for (const value of current.getAll(name)) layout.append(name, value);
  }
  layout.set("theme", document.documentElement.dataset.theme);
  if (!marketsPanel.open) layout.set("ladders", "collapsed");
  if (preferredChartHeight) layout.set("chart-height", String(preferredChartHeight));
  if (preferredStrategyHeight) layout.set("strategy-height", String(Math.round(preferredStrategyHeight)));
  for (const [instrument, step] of manualLadderDensity) {
    if (ladders.has(instrument)) layout.append("density", `${instrument}:${step}`);
  }
  if (els.logErrorsOnly.checked) layout.set("log-errors", "1");
  const status = document.getElementById("header-action-status");
  status.textContent = "Saving layout…";
  saveLayoutButton.disabled = true;
  try {
    const response = await fetch("/layout", {
      method: "POST",
      headers: { "X-Live-Viewer-Layout-Write": "1" },
      body: layout.toString(),
    });
    if (response.status === 204) {
      window.history.replaceState(null, "", "?" + layout.toString());
      status.textContent = "Layout saved to account";
    } else status.textContent = `Could not save layout (HTTP ${response.status})`;
  } catch (_) {
    status.textContent = "Could not save layout";
  } finally {
    saveLayoutButton.disabled = false;
  }
});

function urlHasParam(name) {
  return new URLSearchParams(window.location.search).has(name);
}

function escapeHtml(value) {
  return String(value ?? "").replace(/[&<>"']/g, ch => ({
    "&": "&amp;",
    "<": "&lt;",
    ">": "&gt;",
    "\"": "&quot;",
    "'": "&#39;",
  }[ch]));
}

let events;
let subscribedLadders;
function syncLadderSubscriptions() {
  const requested = new Set(ladders);
  for (const instrument of feeds.keys()) {
    if (/^[^.]+\.(USDTUSD|USDCUSDT|AUSDUSDT|MONUSDT)$/.test(instrument)) requested.add(instrument);
  }
  const selection = Array.from(requested).sort().join(",");
  if (selection === subscribedLadders) return;
  subscribedLadders = selection;
  if (events) events.close();
  for (const instrument of books.keys()) {
    if (!requested.has(instrument)) books.delete(instrument);
  }
  const path = `/events?instruments=${encodeURIComponent(selection)}`;
  events = new EventSource(path);
  events.addEventListener("snapshot", event => applySnapshot(JSON.parse(event.data)));
  events.addEventListener("books", event => applySnapshot(JSON.parse(event.data)));
  events.addEventListener("status", event => applySnapshot(JSON.parse(event.data)));
  events.addEventListener("strategies", event => applySnapshot(JSON.parse(event.data)));
  events.addEventListener("strategy_log", event => applyStrategyLog(JSON.parse(event.data)));
  events.addEventListener("instruments", event => {
    addAvailableInstruments(JSON.parse(event.data).available_instruments);
    render();
  });
  events.addEventListener("open", () => {
    loadLogHistory();
    loadChartHistory();
  });

  events.onerror = () => {
    latestStatus = { connection: "disconnected", message: "event stream reconnecting" };
    renderStatus();
  };
}
syncLadderSubscriptions();
updateChartTitle();
updatePanelVisibility();
render();
renderLog();
renderChartPanel();

function initExecutionLatency() {
  const panel = document.getElementById("execution-latency");
  if (!panel) return;
  const windowSelect = document.getElementById("latency-window");
  const rows = document.getElementById("latency-rows");
  const age = document.getElementById("latency-age");
  const stages = [
    ["decision to ack", "Decision → confirmation", "决策至收到可匹配的订单确认，排除重复撤单等归属不明的记录"],
    ["cancel to venue", "Cancel → venue", "撤单决策到交易所回报中的撤单时间，受两端时钟误差影响"],
    ["quote to venue", "Quote → venue", "下单或 amend 决策到交易所确认时间，受两端时钟误差影响"],
    ["recorder", "Feed → publish", "行情到达录制器至发出行情包"],
    ["delivery", "Publish → strategy", "行情包传输至策略"],
    ["decision", "Strategy → decision", "接收行情包到完成报价决策"],
    ["enqueue", "Decision → queue", "决策到请求入队"],
    ["queue", "Queue → send", "排队、签名与请求准备"],
    ["REST", "REST round trip", "实际发送请求至收到完整响应，含交易所拒绝"],
    ["submit", "Submit", "新订单 REST 耗时"],
    ["amend", "Amend", "原生改单 REST 耗时"],
    ["cancel", "Cancel", "撤单 REST 耗时"],
    ["reply after REST", "Confirmation − REST", "负值表示订单确认先于 REST 返回"],
    ["poll", "REST → poll", "仅含存在轮询时间戳的记录"],
    ["poll to reply", "Poll → confirmation", "仅含轮询确认记录"],
    ["apply", "Confirmation → apply", "收到事件到策略应用事件"],
  ];
  let pending = false;
  async function update() {
    if (!panel.open || pending || document.hidden) return;
    pending = true;
    try {
      const response = await fetch("/execution-latency", { cache: "no-store", signal: AbortSignal.timeout(8000) });
      if (!response.ok) throw new Error();
      const data = await response.json();
      const group = data?.[windowSelect.value];
      if (!group || !Number.isFinite(data.updated)) throw new Error();
      const time = new Date(data.updated).toLocaleTimeString("en-GB", { timeZone: "Asia/Singapore" });
      age.textContent = (Date.now() - data.updated > 90000 ? "Stale · " : "Updated · ") + time;
      const fragment = document.createDocumentFragment();
      for (const [key, name, description] of stages) {
        const values = group[key];
        if (!values) continue;
        const tr = document.createElement("tr");
        if (key === "decision to ack") tr.dataset.total = "";
        tr.insertCell().textContent = name;
        tr.title = description;
        for (const [i, value] of values.entries()) {
          tr.insertCell().textContent = i === 0 ? value.toLocaleString("en-US") : value.toFixed(3);
        }
        fragment.appendChild(tr);
      }
      rows.replaceChildren(fragment);
      if (!rows.children.length) age.textContent = "No samples · " + time;
    } catch {
      age.textContent = "Unavailable";
      rows.replaceChildren();
    } finally { pending = false; }
  }
  panel.addEventListener("toggle", update);
  windowSelect.addEventListener("change", update);
  window.setInterval(update, 30000);
}
initExecutionLatency();
