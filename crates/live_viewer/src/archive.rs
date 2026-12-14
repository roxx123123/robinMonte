//! Bounded chart windows and paginated fills from the live strategy's database.
pub(crate) mod window;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, time::Duration};

const SECOND: i64 = 1_000_000_000;
const HORIZONS: [i64; 6] = [0, 1, 2, 4, 8, 16];

pub(crate) fn read(
    path: &Path,
    strategy: &str,
    session: &str,
    end_ms: Option<i64>,
    hours: i64,
    before: i64,
) -> anyhow::Result<Value> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(2))?;
    let db = db.transaction()?;
    let mut runs = db
        .prepare(
            "SELECT session,started FROM runs WHERE strategy=?1 AND id <= COALESCE(
            (SELECT id FROM runs WHERE strategy=?1 AND session=?2), 9223372036854775807)
            ORDER BY id DESC LIMIT 101",
        )?
        .query_map([strategy, session], |r| {
            Ok(json!({"session":r.get::<_,String>(0)?,"started":r.get::<_,i64>(1)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let older_run = if runs.len() > 100 { runs.pop() } else { None };
    let session = if session.is_empty() {
        runs.first()
            .and_then(|r| r["session"].as_str())
            .unwrap_or("")
    } else {
        session
    };
    let run: Option<(i64, i64, String)> = db
        .query_row(
            "SELECT id,started,instruments FROM runs WHERE strategy=? AND session=?",
            [strategy, session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((run, started, instruments)) = run else {
        return Ok(
            json!({"persisted":true,"runs":runs,"session_id":session,"points":[],"fills":[],"horizons_seconds":HORIZONS}),
        );
    };
    let instruments: Vec<String> = serde_json::from_str(&instruments)?;
    let last: i64 = db.query_row(
        "SELECT max(?2,
        coalesce((SELECT ts FROM pnl WHERE run=?1 ORDER BY minute DESC LIMIT 1),0),
        coalesce((SELECT max(ts) FROM marks WHERE run=?1),0),
        coalesce((SELECT max(applied_ts) FROM fills WHERE run=?1),0))",
        params![run, started],
        |r| r.get(0),
    )?;
    let end = end_ms
        .and_then(|v| v.checked_mul(1_000_000))
        .unwrap_or(last)
        .clamp(started, last);
    let span = hours.clamp(1, 168) * 3600 * SECOND;
    let start = (end - span).max(started);
    let width = ((end - start) / 1000).max(1);
    let mut points = BTreeMap::<i64, Value>::new();
    let mut q=db.prepare("WITH buckets AS (SELECT (ts-?2)/?4 b,max(ts) t,min(low) lo,max(high) hi,max(max_drawdown) dd
        FROM pnl WHERE run=?1 AND minute BETWEEN ?2/60000000000 AND ?3/60000000000 AND ts BETWEEN ?2 AND ?3 GROUP BY b)
        SELECT t,p.close,lo,hi,dd FROM buckets JOIN pnl p ON p.run=?1 AND p.minute=t/60000000000 ORDER BY t")?;
    let mut rows = q.query(params![run, start, end, width])?;
    while let Some(r) = rows.next()? {
        let ts: i64 = r.get(0)?;
        points.insert(
            ts,
            json!({"timestamp_ns":ts,"pnl":r.get::<_,f64>(1)?,"low":r.get::<_,f64>(2)?,
            "high":r.get::<_,f64>(3)?,"drawdown":r.get::<_,f64>(4)?}),
        );
    }
    let mut changes = BTreeMap::<i64, Vec<(usize, f64)>>::new();
    let mut totals = [0.; 6];
    for (index, h) in HORIZONS.iter().enumerate() {
        totals[index] = db
            .query_row(
                "SELECT cumulative FROM marks WHERE run=? AND horizon=? AND ts<?
            ORDER BY ts DESC,seq DESC LIMIT 1",
                params![run, h, start],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0.);
        let dense: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM marks WHERE run=?1 AND horizon=?2
            AND ts BETWEEN ?3 AND ?4 AND mark IS NOT NULL LIMIT 1 OFFSET 1000)",
            params![run, h, start, end],
            |r| r.get(0),
        )?;
        let mut stmt = db.prepare_cached(
            "WITH ranked AS (SELECT ts,cumulative,row_number() OVER
            (PARTITION BY (ts-?3)/?5 ORDER BY ts DESC,seq DESC) n FROM marks
            WHERE run=?1 AND horizon=?2 AND ts BETWEEN ?3 AND ?4 AND mark IS NOT NULL)
            SELECT ts,cumulative FROM ranked WHERE n=1 ORDER BY ts",
        )?;
        let mut rows = stmt.query(params![run, h, start, end, if dense { width } else { 1 }])?;
        while let Some(r) = rows.next()? {
            changes
                .entry(r.get(0)?)
                .or_default()
                .push((index, r.get(1)?));
        }
    }
    for &ts in changes.keys().chain([&start, &end]) {
        points
            .entry(ts)
            .or_insert_with(|| json!({"timestamp_ns":ts}));
    }
    let mut pnl: Option<f64> = db
        .query_row(
            "SELECT close FROM pnl WHERE run=?1 AND minute<=?2/60000000000 AND ts<?2
        ORDER BY minute DESC LIMIT 1",
            params![run, start],
            |r| r.get(0),
        )
        .optional()?;
    for (&ts, point) in &mut points {
        if let Some(items) = changes.get(&ts) {
            for &(i, val) in items {
                totals[i] = val;
            }
        }
        if let Some(close) = point["pnl"].as_f64() {
            pnl = Some(close);
        }
        point["pnl"] = json!(pnl);
        point["markouts"] = json!(totals);
    }
    let mut stmt=db.prepare("SELECT seq,venue_id,order_id,instrument,venue_ts,applied_ts,signed_qty,price,fee
        FROM fills WHERE run=?1 AND applied_ts BETWEEN ?2 AND ?3 AND seq<?4 ORDER BY seq DESC LIMIT 26")?;
    let mut rows = stmt.query(params![run, start, end, before])?;
    let mut fills = Vec::new();
    let mut more = false;
    while let Some(row) = rows.next()? {
        if fills.len() == 25 {
            more = true;
            break;
        }
        let seq: i64 = row.get(0)?;
        let mut stmt = db.prepare_cached(
            "SELECT horizon,ts,mark,net FROM marks WHERE run=? AND seq=? ORDER BY horizon",
        )?;
        let marks=stmt.query_map(params![run,seq],|r|Ok(json!({"horizon":r.get::<_,i64>(0)?,
            "timestamp_ns":r.get::<_,i64>(1)?,"mark":r.get::<_,Option<f64>>(2)?,"net":r.get::<_,Option<f64>>(3)?})))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        fills.push(json!({"seq":seq,"fill_id":row.get::<_,String>(1)?,"order_id":row.get::<_,String>(2)?,
            "instrument":row.get::<_,String>(3)?,"venue_ts":row.get::<_,i64>(4)?,"applied_ts":row.get::<_,i64>(5)?,
            "signed_qty":row.get::<_,f64>(6)?,"price":row.get::<_,f64>(7)?,"fee":row.get::<_,f64>(8)?,"context":fill_context(&db,run,seq)?,"marks":marks}));
    }
    Ok(
        json!({"persisted":true,"session_id":session,"runs":runs,"older_run":older_run,"start":start,"end":end,"instruments":instruments,"earliest":started,"latest":last,
        "points":points.into_values().collect::<Vec<_>>(),"fills":fills,"more_fills":more,"horizons_seconds":HORIZONS}),
    )
}

// History files created before fill diagnostics remain readable without migration.
fn fill_context(db: &Connection, run: i64, seq: i64) -> rusqlite::Result<Value> {
    if !db.table_exists(None, "fill_context")? {
        return Ok(Value::Null);
    }
    db.prepare_cached("SELECT quote_fv,accepted_ns,pre_ns,pre_mark FROM fill_context WHERE run=? AND seq=?")?
        .query_row([run, seq], |row| Ok(json!({
            "quote_fv": row.get::<_, Option<f64>>(0)?,
            "accepted_ns": row.get::<_, Option<i64>>(1)?,
            "pre_ns": row.get::<_, Option<i64>>(2)?,
            "pre_mark": row.get::<_, Option<f64>>(3)?,
        }))).optional().map(Option::unwrap_or_default)
}
