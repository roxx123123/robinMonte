//! Persist research observations off the trading thread.
use monte_strategy::StrategyMetrics;
use rusqlite::{Connection, params};
use std::path::Path;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

const MINUTE: u64 = 60_000_000_000;

#[derive(Clone, Copy, Debug)]
struct Minute {
    ts: u64,
    close: f64,
    low: f64,
    high: f64,
    max_drawdown: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FillContext {
    pub quote_fv: Option<f64>,
    pub accepted_ns: Option<u64>,
    pub pre_fill: Option<(u64, f64)>,
}

#[derive(Debug)]
enum Event {
    Pnl(Minute),
    Fill {
        seq: u64,
        venue_id: String,
        order_id: String,
        instrument: String,
        venue_ts: u64,
        applied_ts: u64,
        signed_qty: f64,
        price: f64,
        fee: f64,
        context: FillContext,
    },
    Mark {
        seq: u64,
        horizon: u64,
        ts: u64,
        mark: Option<f64>,
    },
    Finish,
}

#[derive(Clone, Debug)]
pub(crate) struct Sender(mpsc::Sender<Event>);

impl Sender {
    pub(crate) fn fill(
        &self,
        seq: u64,
        venue_id: &str,
        order_id: &str,
        instrument: &str,
        venue_ts: u64,
        applied_ts: u64,
        signed_qty: f64,
        price: f64,
        fee: f64,
        context: FillContext,
    ) {
        self.send(Event::Fill {
            seq,
            venue_id: venue_id.into(),
            order_id: order_id.into(),
            instrument: instrument.into(),
            venue_ts,
            applied_ts,
            signed_qty,
            price,
            fee,
            context,
        });
    }

    pub(crate) fn mark(&self, seq: u64, horizon: u64, ts: u64, mark: Option<f64>) {
        self.send(Event::Mark {
            seq,
            horizon,
            ts,
            mark,
        });
    }

    fn send(&self, event: Event) {
        let _ = self.0.send(event); // The worker reports persistent disk failures.
    }
}

pub(super) struct Archive {
    pub(super) sender: Sender,
    worker: Option<JoinHandle<()>>,
    minute: Option<Minute>,
    last_flush: u64,
}

impl Archive {
    pub(super) fn open(
        path: &Path,
        strategy: &str,
        session: &str,
        instruments: &[&str],
        ts: u64,
    ) -> anyhow::Result<Self> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS runs(id INTEGER PRIMARY KEY, strategy TEXT NOT NULL,
              session TEXT NOT NULL, instruments TEXT NOT NULL, started INTEGER NOT NULL, UNIQUE(strategy,session));
            CREATE TABLE IF NOT EXISTS pnl(run INTEGER, minute INTEGER, ts INTEGER, close REAL,
              low REAL, high REAL, max_drawdown REAL, PRIMARY KEY(run,minute));
            CREATE TABLE IF NOT EXISTS fills(run INTEGER, seq INTEGER, venue_id TEXT,
              order_id TEXT, instrument TEXT, venue_ts INTEGER, applied_ts INTEGER,
              signed_qty REAL, price REAL, fee REAL, PRIMARY KEY(run,seq));
            CREATE TABLE IF NOT EXISTS fill_context(run INTEGER, seq INTEGER, quote_fv REAL,
              accepted_ns INTEGER, pre_ns INTEGER, pre_mark REAL, PRIMARY KEY(run,seq));
            CREATE TABLE IF NOT EXISTS marks(run INTEGER, seq INTEGER, horizon INTEGER,
              ts INTEGER, mark REAL, net REAL, cumulative REAL, PRIMARY KEY(run,seq,horizon));
            CREATE INDEX IF NOT EXISTS marks_time ON marks(run,horizon,ts,seq);
            CREATE INDEX IF NOT EXISTS marks_latest ON marks(run,ts);
            CREATE INDEX IF NOT EXISTS fills_time ON fills(run,applied_ts,seq);",
        )?;
        db.execute(
            "INSERT INTO runs(strategy,session,instruments,started) VALUES (?1,?2,?3,?4)",
            params![strategy, session, serde_json::to_string(instruments)?, ts],
        )?;
        let run = db.last_insert_rowid();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::Builder::new().name("strategy-history".into()).spawn(move || {
            while let Ok(first) = rx.recv() {
                let batch: Vec<_> = std::iter::once(first).chain(rx.try_iter().take(127)).collect();
                let mut delay = 1;
                loop {
                    match write_batch(&mut db, run, &batch) {
                        Ok(()) => break,
                        Err(error) => {
                            if delay >= 32 {
                                eprintln!("strategy history recording stopped after repeated write failures: {error}");
                                return;
                            }
                            eprintln!("strategy history write failed; retrying: {error}");
                            std::thread::sleep(Duration::from_secs(delay));
                            delay *= 2;
                        }
                    }
                }
                if batch.iter().any(|e| matches!(e, Event::Finish)) { break; }
            }
        })?;
        Ok(Self {
            sender: Sender(tx),
            worker: Some(worker),
            minute: None,
            last_flush: 0,
        })
    }

    pub(super) fn observe(&mut self, ts: u64, m: StrategyMetrics) {
        if !m.pnl.is_finite() || !m.drawdown.is_finite() {
            return;
        }
        if let Some(previous) = self.minute.filter(|p| p.ts / MINUTE != ts / MINUTE) {
            self.sender.send(Event::Pnl(previous));
            self.minute = None;
        }
        let p = self.minute.get_or_insert(Minute {
            ts,
            close: m.pnl,
            low: m.pnl,
            high: m.pnl,
            max_drawdown: m.drawdown,
        });
        p.ts = ts;
        p.close = m.pnl;
        p.low = p.low.min(m.pnl);
        p.high = p.high.max(m.pnl);
        p.max_drawdown = p.max_drawdown.max(m.drawdown);
        if ts.saturating_sub(self.last_flush) >= 1_000_000_000 {
            self.sender.send(Event::Pnl(*p));
            self.last_flush = ts;
        }
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        if let Some(p) = self.minute {
            self.sender.send(Event::Pnl(p));
        }
        self.sender.send(Event::Finish);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn write_batch(db: &mut Connection, run: i64, batch: &[Event]) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    for e in batch {
        match e {
            Event::Pnl(p) => {
                tx.execute(
                    "INSERT OR REPLACE INTO pnl VALUES (?,?,?,?,?,?,?)",
                    params![
                        run,
                        p.ts / MINUTE,
                        p.ts,
                        p.close,
                        p.low,
                        p.high,
                        p.max_drawdown
                    ],
                )?;
            }
            Event::Fill {
                seq,
                venue_id,
                order_id,
                instrument,
                venue_ts,
                applied_ts,
                signed_qty,
                price,
                fee,
                context,
            } => {
                tx.execute(
                    "INSERT INTO fill_context VALUES (?,?,?,?,?,?)",
                    params![run, seq, context.quote_fv, context.accepted_ns,
                        context.pre_fill.map(|p| p.0), context.pre_fill.map(|p| p.1)],
                )?;
                tx.execute(
                    "INSERT INTO fills VALUES (?,?,?,?,?,?,?,?,?,?)",
                    params![
                        run, seq, venue_id, order_id, instrument, venue_ts, applied_ts, signed_qty,
                        price, fee
                    ],
                )?;
            }
            Event::Mark {
                seq,
                horizon,
                ts,
                mark,
            } => {
                tx.execute(
                    "INSERT INTO marks
                    SELECT ?1,?2,?3,?4,?5,signed_qty*(?5-price)-fee,
                      COALESCE((SELECT cumulative FROM marks WHERE run=?1 AND horizon=?3
                        ORDER BY ts DESC,seq DESC LIMIT 1),0)+COALESCE(signed_qty*(?5-price)-fee,0)
                    FROM fills WHERE run=?1 AND seq=?2",
                    params![run, seq, horizon, ts, mark],
                )?;
            }
            Event::Finish => {}
        }
    }
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use monte_actors::StrategyMode;

    #[test]
    fn minute_extrema_and_full_precision_outcomes_survive_reopen() {
        let path = std::env::temp_dir().join(format!(
            "monte-history-{}-{}.sqlite",
            std::process::id(),
            super::super::now_timestamp_ns()
        ));
        {
            let mut a = Archive::open(&path, "test", "s1", &["VENUE.LTCUSDT"], 1).unwrap();
            for (ts, pnl, dd) in [
                (1, 0., 0.),
                (2, -1.25, 1.25),
                (3, 0.1, 0.),
                (MINUTE + 1, 2., 0.),
            ] {
                a.observe(
                    ts,
                    StrategyMetrics {
                        fair_value: 1.,
                        pnl,
                        drawdown: dd,
                        high_water_mark: 2.,
                        mode: StrategyMode::Normal,
                    },
                );
            }
            a.sender.fill(
                1,
                "venue-fill",
                "order",
                "VENUE.LTCUSDT",
                5,
                6,
                -0.2,
                37.,
                -0.0002,
                FillContext { quote_fv: Some(36.98), accepted_ns: Some(2), pre_fill: Some((4, 36.97)) },
            );
            a.sender.mark(1, 0, 6, Some(36.99));
            a.sender.mark(1, 1, 1_000_000_006, None);
        }
        drop(Archive::open(&path, "test", "s2", &["VENUE.LTCUSDT"], MINUTE + 2).unwrap());
        let db = Connection::open(&path).unwrap();
        let values: (f64, f64, f64, f64) = db
            .query_row(
                "SELECT close,low,high,max_drawdown FROM pnl WHERE minute=0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(values, (0.1, -1.25, 0.1, 1.25));
        let context: (f64, u64, u64, f64) = db.query_row(
            "SELECT quote_fv, accepted_ns, pre_ns, pre_mark FROM fill_context WHERE seq=1", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(context, (36.98, 2, 4, 36.97));
        let net: f64 = db
            .query_row("SELECT net FROM marks WHERE horizon=0", [], |r| r.get(0))
            .unwrap();
        assert!((net - 0.0022).abs() < 1e-12);
        let missing: Option<f64> = db
            .query_row("SELECT net FROM marks WHERE horizon=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(missing, None);
        assert_eq!(
            db.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}
