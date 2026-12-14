//! Recording a Binance diff-depth book.
//!
//! Each market's diffs go through [`BookSync`]; what reaches the archive and
//! the live stream is the book as it is in sync, never a diff applied to a
//! book known to be wrong:
//!
//! - a REST snapshot, as a `Snapshot` record, once it bridges the diffs held
//!   for it, followed by those diffs as `L2Update` records. They are stamped
//!   with the time the snapshot was accepted, the moment the book they build
//!   became known, so they replay in one packet after the snapshot. Their own
//!   `E` and `T` are kept. Diffs the snapshot already holds are not archived.
//! - each diff that continues the book, as an `L2Update` record.
//! - after a lost diff, an empty `Snapshot` record: the book is unknown until
//!   the next REST snapshot, and a consumer sees no prices rather than wrong
//!   ones.
//! - every minute while in sync, the recorder's own book as a `Snapshot`
//!   record, so a replay starting mid-stream can seed from the newest one
//!   (`replay::level_archive`). Its `sourceSequence` is the last update id it
//!   holds.

use super::book_sync::{BookSync, DepthDiff, DepthSequencing, DiffOutcome, SnapshotRejection};
use super::depth_snapshot::{self, DepthSnapshot, FIRST_RETRY_DELAY, MAX_RETRY_DELAY};
use crate::local_book::LocalBook;
use super::{
    BinanceCategory, BinanceEvent, BinancePayload, BookStream, CategoryApp, RecorderVenue, VENUE,
    WsDepth, levels_from_ws,
};
use crate::level_events::{Level, LevelChange};
use crate::recorder_common::{next_image_ns, now_timestamp_ns, timestamp_ms_to_ns};
use monte_core::Side;
use anyhow::Result;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Duration, Instant};

/// How often retries and minute images are checked. Its own rather than
/// `recorder_common::IMAGE_TICK` because retries share it.
pub(super) const TICK: Duration = Duration::from_millis(100);

/// One market's diff-depth state.
pub(super) struct DiffBook {
    sync: BookSync<BinanceEvent>,
    book: LocalBook,
    fetch_in_flight: bool,
    /// When to fetch again after a failed or unbridged snapshot.
    retry_at: Option<Instant>,
    retry_delay: Duration,
    /// When the next minute image is due, once the book is in sync.
    next_image_ns: Option<i64>,
    /// Receive time of the last venue book message applied to `book`.
    last_book_received_ns: Option<i64>,
}

impl DiffBook {
    pub(super) fn for_stream(stream: BookStream, category: BinanceCategory) -> Option<Self> {
        let sequencing = match category {
            BinanceCategory::Spot => DepthSequencing::Spot,
            BinanceCategory::Usdm => DepthSequencing::Usdm,
        };
        (stream == BookStream::Diff).then(|| Self {
            sync: BookSync::new(sequencing),
            book: LocalBook::default(),
            fetch_in_flight: false,
            retry_at: None,
            retry_delay: FIRST_RETRY_DELAY,
            next_image_ns: None,
            last_book_received_ns: None,
        })
    }

    fn schedule_retry(&mut self, now: Instant) {
        self.retry_at = Some(now + self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY_DELAY);
    }
}

/// A fetched snapshot, or why it could not be fetched.
pub(super) struct SnapshotResult {
    symbol: String,
    snapshot: Result<DepthSnapshot>,
}

/// Fetches REST snapshots off the websocket loop, sending each back as a
/// [`SnapshotResult`].
pub(super) struct SnapshotFetcher {
    venue: RecorderVenue,
    http: reqwest::Client,
    base_url: String,
    category: BinanceCategory,
    limit: u16,
    results: UnboundedSender<SnapshotResult>,
}

impl SnapshotFetcher {
    pub(super) fn new(
        venue: RecorderVenue,
        http: reqwest::Client,
        base_url: String,
        category: BinanceCategory,
        limit: u16,
        results: UnboundedSender<SnapshotResult>,
    ) -> Self {
        Self {
            venue,
            http,
            base_url,
            category,
            limit,
            results,
        }
    }

    fn spawn(&self, symbol: String) {
        let venue = self.venue;
        let http = self.http.clone();
        let base_url = self.base_url.clone();
        let category = self.category;
        let limit = self.limit;
        let results = self.results.clone();
        tokio::spawn(async move {
            let snapshot =
                depth_snapshot::fetch(venue, &http, &base_url, category, &symbol, limit).await;
            // The loop has stopped if nobody receives it.
            let _ = results.send(SnapshotResult { symbol, snapshot });
        });
    }
}

impl CategoryApp {
    pub(super) fn handle_depth_diff(
        &mut self,
        symbol: String,
        data: WsDepth<'_>,
        received_timestamp_ns: i64,
    ) -> Result<()> {
        let category = self.category;
        let (Some(market), Some(diff_book)) = (
            self.markets.get_mut(&symbol),
            self.diff_books.get_mut(&symbol),
        ) else {
            return Ok(());
        };
        let (Some(first_update_id), Some(final_update_id)) = (data.update_id, data.final_update_id)
        else {
            anyhow::bail!("{VENUE} {symbol} diff is missing U or u");
        };
        let event_timestamp_ns = data
            .event_time_ms
            .map(|value| timestamp_ms_to_ns(VENUE, value))
            .transpose()?;
        let timestamp_ns = data
            .transaction_time_ms
            .map(|value| timestamp_ms_to_ns(VENUE, value))
            .transpose()?
            .or(event_timestamp_ns)
            .unwrap_or(received_timestamp_ns);
        let changes = level_changes(
            levels_from_ws(data.bids, "diff bid")?,
            levels_from_ws(data.asks, "diff ask")?,
        );
        let event = BinanceEvent {
            timestamp_ns,
            event_timestamp_ns,
            received_timestamp_ns,
            category,
            symbol: symbol.clone(),
            source_sequence: Some(final_update_id),
            first_update_id: Some(first_update_id),
            previous_final_update_id: data.previous_final_update_id,
            st: data.st,
            payload: BinancePayload::L2Update { changes },
        };
        let request_snapshot = match diff_book.sync.handle_diff(DepthDiff {
            first_update_id,
            final_update_id,
            previous_final_update_id: data.previous_final_update_id,
            value: event,
        }) {
            DiffOutcome::Apply(event) => {
                // Publish before the local book catches up: only the minute
                // image reads it, and a large diff takes as long to apply as
                // to publish.
                let sequence_number = market.publish(&event);
                diff_book.last_book_received_ns = Some(event.received_timestamp_ns);
                apply_changes(&mut diff_book.book, &event);
                if let Some(merged) = &mut market.bbo_depth {
                    merged.depth(&diff_book.book, event.source_sequence, event.timestamp_ns, received_timestamp_ns);
                }
                market.archive(event, sequence_number)?;
                false
            }
            DiffOutcome::Skip => false,
            DiffOutcome::Buffered { request_snapshot } => request_snapshot,
            DiffOutcome::Gap { request_snapshot } => {
                eprintln!(
                    "{VENUE} {} {symbol} lost a book diff before U={first_update_id}; \
                     clearing the book until a snapshot bridges it",
                    category.as_str()
                );
                diff_book.book.clear();
                if let Some(merged) = &mut market.bbo_depth {
                    merged.depth(&diff_book.book, None, timestamp_ns, received_timestamp_ns);
                }
                diff_book.next_image_ns = None;
                diff_book.last_book_received_ns = None;
                market.append_event(snapshot_event(
                    category,
                    &symbol,
                    received_timestamp_ns,
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                ))?;
                request_snapshot
            }
        };
        if request_snapshot && !diff_book.fetch_in_flight {
            diff_book.fetch_in_flight = true;
            diff_book.retry_at = None;
            self.fetcher.spawn(symbol);
        }
        Ok(())
    }

    pub(super) fn handle_depth_snapshot(&mut self, result: SnapshotResult) -> Result<()> {
        let category = self.category;
        let SnapshotResult { symbol, snapshot } = result;
        let (Some(market), Some(diff_book)) = (
            self.markets.get_mut(&symbol),
            self.diff_books.get_mut(&symbol),
        ) else {
            return Ok(());
        };
        diff_book.fetch_in_flight = false;
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                eprintln!("{error:#}; retrying");
                diff_book.schedule_retry(Instant::now());
                return Ok(());
            }
        };
        let replay = match diff_book.sync.accept_snapshot(snapshot.last_update_id) {
            Ok(replay) => replay,
            Err(SnapshotRejection::NotAwaited) => return Ok(()),
            Err(SnapshotRejection::DoesNotBridge {
                last_update_id,
                diff,
            }) => {
                eprintln!(
                    "{VENUE} {} {symbol} snapshot lastUpdateId={last_update_id} does not \
                     bridge buffered diff {diff}; fetching another",
                    category.as_str()
                );
                diff_book.schedule_retry(Instant::now());
                return Ok(());
            }
        };
        diff_book.retry_delay = FIRST_RETRY_DELAY;
        diff_book.retry_at = None;
        let accepted_ns = now_timestamp_ns()?;
        diff_book.book.reset(&snapshot.bids, &snapshot.asks);
        let event_timestamp_ns = snapshot
            .event_time_ms
            .map(|value| timestamp_ms_to_ns(VENUE, value))
            .transpose()?;
        let timestamp_ns = snapshot
            .transaction_time_ms
            .map(|value| timestamp_ms_to_ns(VENUE, value))
            .transpose()?
            .or(event_timestamp_ns);
        let mut event = snapshot_event(
            category,
            &symbol,
            accepted_ns,
            Some(snapshot.last_update_id),
            timestamp_ns,
            snapshot.bids,
            snapshot.asks,
        );
        event.event_timestamp_ns = event_timestamp_ns;
        market.append_event(event)?;
        let replayed = replay.len();
        for mut event in replay {
            event.received_timestamp_ns = accepted_ns;
            let sequence_number = market.publish(&event);
            apply_changes(&mut diff_book.book, &event);
            market.archive(event, sequence_number)?;
        }
        if let Some(merged) = &mut market.bbo_depth {
            merged.depth(&diff_book.book, diff_book.sync.last_update_id(), accepted_ns, accepted_ns);
        }
        diff_book.last_book_received_ns = Some(accepted_ns);
        diff_book.next_image_ns = Some(next_image_ns(accepted_ns));
        eprintln!(
            "{VENUE} {} {symbol} book in sync at lastUpdateId={} ({replayed} buffered diffs \
             replayed)",
            category.as_str(),
            snapshot.last_update_id
        );
        Ok(())
    }

    /// Retry depth-snapshot fetches whose backoff has elapsed.
    pub(super) fn retry_due_snapshots(&mut self, now: Instant) {
        for (symbol, diff_book) in &mut self.diff_books {
            if !self.markets.contains_key(symbol) {
                continue;
            }
            if diff_book.sync.awaiting_snapshot()
                && !diff_book.fetch_in_flight
                && diff_book.retry_at.is_some_and(|at| at <= now)
            {
                diff_book.fetch_in_flight = true;
                diff_book.retry_at = None;
                self.fetcher.spawn(symbol.clone());
            }
        }
    }

    /// Write the book image of each diff-depth market whose minute image is due.
    pub(super) fn write_due_images(&mut self, now_ns: i64) -> Result<()> {
        let category = self.category;
        for (symbol, diff_book) in &mut self.diff_books {
            let Some(market) = self.markets.get_mut(symbol) else {
                continue;
            };
            let (Some(due_ns), Some(last_update_id), Some(last_received_ns)) = (
                diff_book.next_image_ns,
                diff_book.sync.last_update_id(),
                diff_book.last_book_received_ns,
            ) else {
                continue;
            };
            if now_ns < due_ns {
                continue;
            }
            let (bids, asks) = diff_book.book.image();
            diff_book.next_image_ns = Some(next_image_ns(now_ns));
            market.append_minute_image(
                snapshot_event(
                    category,
                    symbol,
                    now_ns,
                    Some(last_update_id),
                    None,
                    bids,
                    asks,
                ),
                last_received_ns,
            )?;
        }
        Ok(())
    }
}

/// A `Snapshot` record received at `received_timestamp_ns`.
fn snapshot_event(
    category: BinanceCategory,
    symbol: &str,
    received_timestamp_ns: i64,
    last_update_id: Option<i64>,
    timestamp_ns: Option<i64>,
    bids: Vec<Level>,
    asks: Vec<Level>,
) -> BinanceEvent {
    BinanceEvent {
        timestamp_ns: timestamp_ns.unwrap_or(received_timestamp_ns),
        event_timestamp_ns: None,
        received_timestamp_ns,
        category,
        symbol: symbol.to_string(),
        source_sequence: last_update_id,
        first_update_id: None,
        previous_final_update_id: None,
        st: None,
        payload: BinancePayload::Snapshot { bids, asks },
    }
}

pub(super) fn level_changes(bids: Vec<Level>, asks: Vec<Level>) -> Vec<LevelChange> {
    let change = |side| {
        move |level: Level| LevelChange {
            side,
            price: level.price,
            size: level.size,
        }
    };
    bids.into_iter()
        .map(change(Side::Buy))
        .chain(asks.into_iter().map(change(Side::Sell)))
        .collect()
}

fn apply_changes(book: &mut LocalBook, event: &BinanceEvent) {
    if let BinancePayload::L2Update { changes } = &event.payload {
        book.apply(changes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_levels_become_bid_then_ask_changes() {
        let changes = level_changes(
            vec![Level {
                price: 99.0,
                size: 0.0,
            }],
            vec![Level {
                price: 101.0,
                size: 2.0,
            }],
        );
        assert_eq!(
            changes,
            vec![
                LevelChange {
                    side: Side::Buy,
                    price: 99.0,
                    size: 0.0
                },
                LevelChange {
                    side: Side::Sell,
                    price: 101.0,
                    size: 2.0
                },
            ]
        );
    }

    #[test]
    fn only_the_diff_stream_keeps_a_book() {
        assert!(DiffBook::for_stream(BookStream::Diff, BinanceCategory::Spot).is_some());
        assert!(DiffBook::for_stream(BookStream::Partial, BinanceCategory::Usdm).is_none());
    }

    #[test]
    fn retries_back_off_to_a_ceiling() {
        let mut book = DiffBook::for_stream(BookStream::Diff, BinanceCategory::Usdm).unwrap();
        let now = Instant::now();
        book.schedule_retry(now);
        assert_eq!(book.retry_at, Some(now + FIRST_RETRY_DELAY));
        for _ in 0..20 {
            book.schedule_retry(now);
        }
        assert_eq!(book.retry_at, Some(now + MAX_RETRY_DELAY));
    }
}
