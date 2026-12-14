//! Window-relative PnL and net markouts across recorded runs of one strategy.
use super::{HORIZONS, SECOND};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

pub(crate) fn read(
    path: &Path,
    strategy: &str,
    window: &str,
    now: i64,
    end_ms: Option<i64>,
    cursor: Option<(i64, i64)>,
) -> anyhow::Result<Value> {
    let hours = match window {
        "run" | "all" => None,
        "6h" => Some(6),
        "24h" => Some(24),
        "3d" => Some(72),
        "7d" => Some(168),
        "30d" => Some(720),
        _ => anyhow::bail!("invalid chart window"),
    };
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(2))?;
    let db = db.transaction()?;
    let latest_run: Option<(i64, String, i64)> = db.query_row(
        "SELECT id,session,started FROM runs WHERE strategy=? ORDER BY started DESC,id DESC LIMIT 1",
        [strategy], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    let Some((latest_id, session, started)) = latest_run else {
        return Ok(
            json!({"persisted":true,"window":window,"points":[],"fills":[],"horizons_seconds":HORIZONS}),
        );
    };
    let first = if window == "run" {
        started
    } else {
        db.query_row(
            "SELECT min(started) FROM runs WHERE strategy=?",
            [strategy],
            |r| r.get(0),
        )?
    };
    let only_run = (window == "run").then_some(latest_id);
    let latest = if hours.is_some() {
        now.max(first)
    } else {
        db.query_row(
            "SELECT max(max(r.started,
            coalesce((SELECT ts FROM pnl WHERE run=r.id ORDER BY minute DESC LIMIT 1),0),
            coalesce((SELECT max(ts) FROM marks WHERE run=r.id),0),
            coalesce((SELECT max(applied_ts) FROM fills WHERE run=r.id),0)))
            FROM runs r WHERE r.strategy=?1 AND (?2 IS NULL OR r.id=?2)",
            params![strategy, only_run],
            |r| r.get(0),
        )?
    };
    let end = end_ms
        .and_then(|v| v.checked_mul(1_000_000))
        .unwrap_or(latest)
        .clamp(first, latest);
    let start = hours.map_or(first, |h| (end - h * 3600 * SECOND).max(first));
    let width = ((end - start) / 1000 + 1).max(1);
    let scope = "r.strategy=?1 AND (?2 IS NULL OR r.id=?2) AND r.started<=?4";
    let mut instruments = BTreeSet::<String>::new();
    let mut previous = BTreeMap::<i64, f64>::new();
    let mut q = db.prepare(&format!("SELECT r.id,r.instruments,
        coalesce((SELECT close FROM pnl WHERE run=r.id AND minute<=?3/60000000000 AND ts<?3 ORDER BY minute DESC LIMIT 1),0)
        FROM runs r WHERE {scope}"))?;
    let mut rows = q.query(params![strategy, only_run, start, end])?;
    while let Some(row) = rows.next()? {
        previous.insert(row.get(0)?, row.get(2)?);
        instruments.extend(serde_json::from_str::<Vec<String>>(
            &row.get::<_, String>(1)?,
        )?);
    }

    // Each close is cumulative within its run. Add only its change since the last
    // observation, seeding from before the window when it cuts through a run.
    let mut pnl = 0.0;
    let mut buckets = BTreeMap::new();
    let mut q=db.prepare(&format!("SELECT p.run,p.ts,p.close,p.low,p.high,p.max_drawdown
        FROM runs r JOIN pnl p ON p.run=r.id WHERE {scope} AND p.minute BETWEEN ?3/60000000000 AND ?4/60000000000
        AND p.ts BETWEEN ?3 AND ?4 ORDER BY p.ts,r.id"))?;
    let mut rows = q.query(params![strategy, only_run, start, end])?;
    while let Some(row) = rows.next()? {
        let (run, ts, close): (i64, i64, f64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        let offset = pnl - previous.insert(run, close).unwrap_or_default();
        pnl = offset + close;
        let low = offset + row.get::<_, f64>(3)?;
        let high = offset + row.get::<_, f64>(4)?;
        let dd = row.get::<_, f64>(5)?;
        let b = buckets
            .entry((ts - start) / width)
            .or_insert((ts, pnl, low, high, dd));
        *b = (ts, pnl, b.2.min(low), b.3.max(high), b.4.max(dd));
    }
    let mut points = BTreeMap::new();
    for (ts, close, low, high, dd) in buckets.into_values() {
        points.insert(ts, json!({"pnl":close,"low":low,"high":high,"drawdown":dd}));
    }
    let mut changes = BTreeMap::<i64, [f64; 6]>::new();
    let mut q=db.prepare(&format!("SELECT m.horizon,max(m.ts),sum(m.net) FROM runs r JOIN marks m ON m.run=r.id
        WHERE {scope} AND m.ts BETWEEN ?3 AND ?4 AND m.net IS NOT NULL GROUP BY m.horizon,(m.ts-?3)/?5"))?;
    let mut rows = q.query(params![strategy, only_run, start, end, width])?;
    while let Some(row) = rows.next()? {
        if let Some(i) = HORIZONS.iter().position(|h| Some(*h) == row.get(0).ok()) {
            let ts = row.get(1)?;
            changes.entry(ts).or_default()[i] = row.get(2)?;
            points.entry(ts).or_insert_with(|| json!({}));
        }
    }
    if !points.is_empty() {
        for ts in [start, end] {
            points.entry(ts).or_insert_with(|| json!({}));
        }
    }
    let mut close = 0.;
    let mut marks = [0.; 6];
    for (&ts, p) in &mut points {
        close = p["pnl"].as_f64().unwrap_or(close);
        if let Some(delta) = changes.get(&ts) {
            for (m, d) in marks.iter_mut().zip(delta) {
                *m += d;
            }
        }
        p["timestamp_ns"] = json!(ts);
        p["pnl"] = json!(close);
        p["markouts"] = json!(marks);
    }

    let (run, seq) = cursor.unwrap_or((i64::MAX, i64::MAX));
    let mut q=db.prepare(&format!("SELECT f.run,f.seq,r.session,f.venue_id,f.order_id,f.instrument,f.venue_ts,f.applied_ts,f.signed_qty,f.price,f.fee
        FROM runs r JOIN fills f ON f.run=r.id WHERE {scope} AND f.applied_ts BETWEEN ?3 AND ?4
        AND (f.run,f.seq)<(?5,?6) ORDER BY f.run DESC,f.seq DESC LIMIT 26"))?;
    let mut rows = q.query(params![strategy, only_run, start, end, run, seq])?;
    let mut fills = Vec::new();
    let mut more = false;
    while let Some(r) = rows.next()? {
        if fills.len() == 25 {
            more = true;
            break;
        }
        let (run, seq): (i64, i64) = (r.get(0)?, r.get(1)?);
        let mut mq = db.prepare_cached(
            "SELECT horizon,ts,mark,net FROM marks WHERE run=? AND seq=? ORDER BY horizon",
        )?;
        let marks=mq.query_map(params![run,seq],|m|Ok(json!({"horizon":m.get::<_,i64>(0)?,
            "timestamp_ns":m.get::<_,i64>(1)?,"mark":m.get::<_,Option<f64>>(2)?,"net":m.get::<_,Option<f64>>(3)?})))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        fills.push(json!({"key":format!("{run}:{seq}"),"seq":seq,"session":r.get::<_,String>(2)?,
            "fill_id":r.get::<_,String>(3)?,"order_id":r.get::<_,String>(4)?,"instrument":r.get::<_,String>(5)?,
            "venue_ts":r.get::<_,i64>(6)?,"applied_ts":r.get::<_,i64>(7)?,"signed_qty":r.get::<_,f64>(8)?,
            "price":r.get::<_,f64>(9)?,"fee":r.get::<_,f64>(10)?,"context":super::fill_context(&db,run,seq)?,"marks":marks}));
    }
    Ok(
        json!({"persisted":true,"window":window,"session_id":session,"start":start,"end":end,
        "earliest":first,"latest":latest,"instruments":instruments,"horizons_seconds":HORIZONS,
        "points":points.into_values().collect::<Vec<_>>(),"fills":fills,"more_fills":more}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_adds_run_changes_and_preserves_fill_identity() {
        let path = std::env::temp_dir().join(format!("monte-window-{}.sqlite", std::process::id()));
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE runs(id,strategy,session,started,instruments);
        CREATE TABLE pnl(run,minute,ts,close,low,high,max_drawdown);
        CREATE TABLE fills(run,seq,venue_id,order_id,instrument,venue_ts,applied_ts,signed_qty,price,fee);
        CREATE TABLE marks(run,seq,horizon,ts,mark,net,cumulative);
        INSERT INTO runs VALUES (1,'s','one',0,'[\"TEST.AUSDT\"]'),(2,'s','two',86400000000000,'[\"TEST.AUSDT\"]'),(3,'other','x',0,'[]');
        INSERT INTO pnl VALUES (1,0,1,10,10,10,0),(1,1300,78000000000000,13,13,13,0),(2,1441,86460000000000,5,5,5,0),(3,1441,86460000000000,99,99,99,0);
        INSERT INTO fills VALUES (1,1,'a','x','TEST.AUSDT',1,1,1.,1.,0.),(2,1,'b','y','TEST.AUSDT',86460000000000,86460000000000,1.,1.,0.);
        INSERT INTO marks VALUES (1,1,0,1,1.,2.,2.),(2,1,0,86460000000000,1.,3.,3.);").unwrap();
        let now = 25 * 3600 * SECOND;
        for (w, pnl, mark, qty) in [
            ("run", 5., 3., 1),
            ("6h", 8., 3., 1),
            ("24h", 8., 3., 1),
            ("3d", 18., 5., 2),
            ("7d", 18., 5., 2),
            ("30d", 18., 5., 2),
            ("all", 18., 5., 2),
        ] {
            let data = read(&path, "s", w, now, None, None).unwrap();
            let last = data["points"].as_array().unwrap().last().unwrap();
            assert_eq!(last["pnl"], pnl, "{w}");
            assert_eq!(last["markouts"][0], mark, "{w}");
            assert_eq!(data["fills"].as_array().unwrap().len(), qty, "{w}");
        }
        let page = read(&path, "s", "all", now, None, Some((2, 1))).unwrap();
        assert_eq!(page["fills"][0]["key"], "1:1");
        assert!(page["fills"][0]["context"].is_null());
        db.execute_batch("CREATE TABLE fill_context(run,seq,quote_fv,accepted_ns,pre_ns,pre_mark);
            INSERT INTO fill_context VALUES (2,1,1.1,10,11,1.2);").unwrap();
        let data = read(&path, "s", "all", now, None, None).unwrap();
        assert_eq!(data["fills"][0]["context"]["pre_mark"], 1.2);
        assert!(data["fills"][1]["context"].is_null());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}
