"use strict";

const { canonicalInstrumentId, storedInstrumentIds } = require("./venue-names");

const PROFILED_KURU_INSTRUMENTS = ["KURU1.CBBTCUSDC", "KURU1.MONUSDC", "KURU1.WETHUSDC", "KURU1.XAUT0USDC"];
const DEFAULT_TABLE_NAME = "hourly_market_stats";
const TABLE_RE = /^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)?$/;
const DAY_MS = 86_400_000;
// The API is public. The page's date grid shows 60 days; a request may span
// a quarter, so a range picked across grid pages still loads.
const MAX_RANGE_DAYS = 92;
// One row per stored instrument name, date, and hour: a full range of a
// market stored under two names is 4,416 rows.
const MAX_ROWS = 10_000;

function hourlyStatsHandler(req, res) {
  return handleHourlyStatsRequest(req, res).catch((error) => {
    // A client sees the message of a request it got wrong. Anything else,
    // such as a database or configuration error, is logged here and
    // reported generically.
    const status = error.statusCode || 500;
    if (status >= 500) console.error("hourly stats request failed:", error);
    sendJson(res, status, {
      error: status < 500 && error.publicMessage ? error.publicMessage : "hourly stats request failed",
    });
  });
}

function badRequest(message) {
  const error = new Error(message);
  error.statusCode = 400;
  error.publicMessage = message;
  return error;
}

async function handleHourlyStatsRequest(req, res) {
  if (req.method === "OPTIONS") {
    res.setHeader("Access-Control-Allow-Origin", "*");
    res.setHeader("Access-Control-Allow-Methods", "GET, OPTIONS");
    res.setHeader("Access-Control-Allow-Headers", "Content-Type");
    res.statusCode = 204;
    res.end();
    return;
  }
  if (req.method !== "GET") {
    const error = new Error("method not allowed");
    error.statusCode = 405;
    error.publicMessage = "method not allowed";
    throw error;
  }

  const requestUrl = new URL(req.url || "/", `https://${req.headers.host || "localhost"}`);
  const config = buildHourlyStatsConfigFromEnv(process.env);
  const query = await createNeonQuery(config.databaseUrl);
  const payload = await loadHourlyStats({
    query,
    tableName: config.tableName,
    requestedInstrument: requestUrl.searchParams.get("instrument") || "",
    requestedDate: requestUrl.searchParams.get("date") || "",
    requestedStart: requestUrl.searchParams.get("start") || "",
    requestedEnd: requestUrl.searchParams.get("end") || "",
  });
  sendJson(res, 200, payload, {
    "Cache-Control": "s-maxage=60, stale-while-revalidate=300",
  });
}

function buildHourlyStatsConfigFromEnv(env) {
  const databaseUrl = pickEnv(env, ["DATABASE_URL"]);
  if (!databaseUrl) {
    const error = new Error("missing Vercel environment variable: DATABASE_URL");
    error.statusCode = 500;
    error.publicMessage = error.message;
    throw error;
  }
  const tableName = pickEnv(env, ["MARKET_STATS_TABLE", "MARKET_STATS_TABLE_NAME"]) || DEFAULT_TABLE_NAME;
  return {
    databaseUrl,
    tableName: quoteTableName(tableName),
    sourceLabel: tableName,
  };
}

async function createNeonQuery(databaseUrl) {
  const { neon } = await import("@neondatabase/serverless");
  const sql = neon(databaseUrl, { fullResults: true });
  return async (queryText, params = []) => {
    const result = await sql.query(queryText, params);
    return result.rows || result;
  };
}

async function loadHourlyStats({
  query,
  maxRows = MAX_ROWS,
  tableName = quoteTableName(DEFAULT_TABLE_NAME),
  requestedInstrument = "",
  requestedDate = "",
  requestedStart = "",
  requestedEnd = "",
  now = new Date(),
}) {
  // A saved link may name a renamed venue by its old name.
  requestedInstrument = requestedInstrument ? canonicalInstrumentId(requestedInstrument) : "";
  const localClockMs = now.getTime() + DAY_MS / 3;
  const yesterday = new Date(localClockMs - DAY_MS).toISOString().slice(0, 10);
  let start = requestedStart || requestedDate || yesterday;
  let end = requestedEnd || requestedDate || start;
  const validDate = value => /^\d{4}-\d{2}-\d{2}$/.test(value) && Number.isFinite(Date.parse(value)) && new Date(value).toISOString().slice(0, 10) === value;
  if (!validDate(start) || !validDate(end) || start > end || end > new Date(localClockMs).toISOString().slice(0, 10)) {
    throw badRequest("Enter a valid UTC+8 date range ending on or before today.");
  }
  if ((Date.parse(end) - Date.parse(start)) / DAY_MS + 1 > MAX_RANGE_DAYS) {
    throw badRequest(`Select at most ${MAX_RANGE_DAYS} days.`);
  }
  let instruments;
  try {
    instruments = (
      await query(`SELECT DISTINCT instrument FROM ${tableName} ORDER BY instrument`)
    ).map((row) => canonicalInstrumentId(String(row.instrument)));
  } catch (error) {
    if (!isMissingTableError(error)) {
      throw error;
    }
    return emptyHourlyStatsPayload({
      tableName, start, end, requestedInstrument,
      warning: `${tableName.replace(/"/g, "")} does not exist yet`,
    });
  }
  instruments = [...new Set([...instruments, ...PROFILED_KURU_INSTRUMENTS])].sort();
  // No default: until an instrument is chosen, nothing is selected.
  const selectedInstrument = instruments.includes(requestedInstrument) ? requestedInstrument : "";

  const dates = selectedInstrument
    ? (
        await query(
          `SELECT DISTINCT to_char(date, 'YYYY-MM-DD') AS date
           FROM ${tableName}
           WHERE instrument = ANY($1::text[])
           ORDER BY date DESC`,
          [storedInstrumentIds(selectedInstrument)],
        )
      ).map((row) => String(row.date))
    : [];
  // Keep a populated range. For an empty range, use the latest earlier day.
  let fallbackDate = "";
  if (!dates.some(date => date >= start && date <= end)) {
    fallbackDate = dates.find(date => date <= end) || "";
    if (fallbackDate) start = end = fallbackDate;
  }
  const selectedDate = start;

  const rows =
    selectedInstrument && selectedDate
      ? (
          await query(
            `SELECT
                instrument,
                to_char(date, 'YYYY-MM-DD') AS date,
                hour,
                trade_count,
                base_volume,
                notional,
                buy_notional,
                sell_notional,
                avg_bbo_spread_bps,
                spread_bps_100,
                spread_bps_1000,
                spread_bps_10000,
                spread_bps_25000,
                spread_bps_50000,
                spread_bps_100000,
                start_price,
                min_trade_price,
                max_trade_price,
                packet_count,
                update_count
             FROM ${tableName}
             WHERE instrument = ANY($1::text[]) AND date >= $2::date AND date <= $3::date
             ORDER BY date, hour
             LIMIT ${maxRows + 1}`,
            [storedInstrumentIds(selectedInstrument), start, end],
          )
        ).map(normalizeStatsRow)
      : [];
  // Refused rather than returned without its latest days.
  if (rows.length > maxRows) {
    throw badRequest("This range has too many rows to load. Select fewer days.");
  }

  return {
    generated_at: new Date().toISOString().replace(".000Z", "Z"),
    table: tableName.replace(/"/g, ""),
    instruments,
    dates,
    selected_instrument: selectedInstrument,
    selected_date: selectedDate,
    fallback_date: fallbackDate,
    selected_start: start,
    selected_end: end,
    row_count: rows.length,
    rows,
  };
}

function emptyHourlyStatsPayload({ tableName, start, end, requestedInstrument, warning }) {
  return {
    generated_at: new Date().toISOString().replace(".000Z", "Z"),
    table: tableName.replace(/"/g, ""),
    instruments: [...PROFILED_KURU_INSTRUMENTS],
    dates: [],
    selected_instrument: PROFILED_KURU_INSTRUMENTS.includes(requestedInstrument) ? requestedInstrument : "",
    selected_date: start,
    selected_start: start,
    selected_end: end,
    row_count: 0,
    rows: [],
    warnings: warning ? [warning] : [],
  };
}

function isMissingTableError(error) {
  return error && (error.code === "42P01" || /relation .* does not exist/i.test(error.message || ""));
}

function normalizeStatsRow(row) {
  return {
    instrument: canonicalInstrumentId(String(row.instrument)),
    date: dateText(row.date),
    hour: toInteger(row.hour),
    trade_count: toInteger(row.trade_count),
    base_volume: toNumber(row.base_volume),
    notional: toNumber(row.notional),
    buy_notional: toNumber(row.buy_notional),
    sell_notional: toNumber(row.sell_notional),
    avg_bbo_spread_bps: toNullableNumber(row.avg_bbo_spread_bps),
    spread_bps_100: toNullableNumber(row.spread_bps_100),
    spread_bps_1000: toNullableNumber(row.spread_bps_1000),
    spread_bps_10000: toNullableNumber(row.spread_bps_10000),
    spread_bps_25000: toNullableNumber(row.spread_bps_25000),
    spread_bps_50000: toNullableNumber(row.spread_bps_50000),
    spread_bps_100000: toNullableNumber(row.spread_bps_100000),
    start_price: toNullableNumber(row.start_price),
    min_trade_price: toNullableNumber(row.min_trade_price),
    max_trade_price: toNullableNumber(row.max_trade_price),
    packet_count: toInteger(row.packet_count),
    update_count: toInteger(row.update_count),
  };
}

function dateText(value) {
  if (value instanceof Date) return value.toISOString().slice(0, 10);
  return String(value || "").slice(0, 10);
}

function toInteger(value) {
  const parsed = Number.parseInt(String(value ?? "0"), 10);
  return Number.isFinite(parsed) ? parsed : 0;
}

function toNumber(value) {
  const parsed = Number(value);
  return Number.isFinite(parsed) ? parsed : 0;
}

function toNullableNumber(value) {
  if (value === null || value === undefined || value === "") return null;
  const parsed = Number(value);
  return Number.isFinite(parsed) ? parsed : null;
}

function quoteTableName(tableName) {
  if (!TABLE_RE.test(tableName)) {
    throw new Error("MARKET_STATS_TABLE must be TABLE or SCHEMA.TABLE");
  }
  return tableName
    .split(".")
    .map((part) => `"${part}"`)
    .join(".");
}

function pickEnv(env, names) {
  for (const name of names) {
    if (typeof env[name] === "string" && env[name].trim() !== "") {
      return env[name].trim();
    }
  }
  return "";
}

function sendJson(res, status, payload, headers = {}) {
  res.statusCode = status;
  res.setHeader("Content-Type", "application/json; charset=utf-8");
  res.setHeader("Access-Control-Allow-Origin", "*");
  for (const [name, value] of Object.entries(headers)) {
    res.setHeader(name, value);
  }
  res.end(JSON.stringify(payload));
}

module.exports = {
  MAX_RANGE_DAYS,
  buildHourlyStatsConfigFromEnv,
  handleHourlyStatsRequest,
  hourlyStatsHandler,
  loadHourlyStats,
  normalizeStatsRow,
  quoteTableName,
};
