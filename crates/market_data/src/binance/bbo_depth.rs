//! Live Aster book for Microprice. Keep the native archives and their
//! publisher sequences independent of this derived stream.
use super::{BinanceEvent, BinancePayload};
use crate::level_events::{ArchivedTradeSide, Level};
use crate::live_publish::{LiveBatcher, LiveMarketDataUpdate};
use crate::local_book::LocalBook;

const LEVELS: usize = 16;
const MAX_BACKUP_AGE_NS: i64 = 500_000_000;

#[derive(Default)]
struct Book {
    depth_ns: Option<i64>,
    sequence: Option<i64>,
    bids: Vec<Level>,
    asks: Vec<Level>,
}

impl Book {
    fn depth(&mut self, book: &LocalBook, seq: Option<i64>, received: i64) -> bool {
        let Some(seq) = seq else {
            *self = Self::default();
            return true;
        };
        if self.sequence.is_some_and(|latest| seq < latest) {
            return false;
        }
        (self.bids, self.asks) = book.top_levels(LEVELS);
        self.sequence = Some(seq);
        self.depth_ns = Some(received);
        true
    }

    fn ticker(&mut self, seq: i64, received: i64, bid: &Level, ask: &Level) -> bool {
        let Some(depth_ns) = self.depth_ns else {
            return false;
        };
        if self.sequence.is_some_and(|latest| seq <= latest) || received < depth_ns {
            return false;
        }
        self.sequence = Some(seq);
        if ![bid.price, bid.size, ask.price, ask.size]
            .into_iter()
            .all(|v| v.is_finite() && v > 0.0)
            || bid.price >= ask.price
        {
            self.bids.clear();
            self.asks.clear();
            self.depth_ns = None;
            return true;
        }
        // A retreat disproves every better level. Never resurrect one from
        // the previous depth image on a subsequent improvement.
        if received - depth_ns > MAX_BACKUP_AGE_NS {
            self.bids.clear();
            self.asks.clear();
        }
        self.bids.retain(|level| level.price < bid.price);
        self.asks.retain(|level| level.price > ask.price);
        self.bids.insert(0, bid.clone());
        self.asks.insert(0, ask.clone());
        self.bids.truncate(LEVELS);
        self.asks.truncate(LEVELS);
        true
    }
}

pub(super) struct BboDepth {
    pub(super) live: LiveBatcher,
    book: Book,
}

impl BboDepth {
    pub(super) fn new(live: LiveBatcher) -> Self {
        Self {
            live,
            book: Book::default(),
        }
    }

    pub(super) fn depth(&mut self, book: &LocalBook, seq: Option<i64>, ts: i64, received: i64) {
        if self.book.depth(book, seq, received) {
            self.snapshot(ts, received);
        }
    }

    pub(super) fn ticker(&mut self, event: &BinanceEvent) {
        let BinancePayload::Snapshot { bids, asks } = &event.payload else {
            return;
        };
        if let (Some(seq), [bid], [ask]) = (event.source_sequence, bids.as_slice(), asks.as_slice())
            && self.book.ticker(seq, event.received_timestamp_ns, bid, ask)
        {
            self.snapshot(event.timestamp_ns, event.received_timestamp_ns);
        }
    }

    fn snapshot(&mut self, ts: i64, received: i64) {
        let levels = |side: &[Level]| {
            side.iter()
                .map(|l| crate::live_publish::LiveBookLevel::new(l.price, l.size))
                .collect()
        };
        self.live.add(
            ts,
            received,
            self.book.sequence,
            vec![LiveMarketDataUpdate::BookSnapshot {
                bids: levels(&self.book.bids),
                asks: levels(&self.book.asks),
            }],
        );
    }

    pub(super) fn trade(&mut self, event: &BinanceEvent) {
        self.live.add(
            event.timestamp_ns,
            event.received_timestamp_ns,
            event.source_sequence,
            event.payload.live_updates(ArchivedTradeSide::Aggressor),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn level(price: f64, size: f64) -> Level {
        Level { price, size }
    }
    fn depth() -> LocalBook {
        let mut depth = LocalBook::default();
        depth.reset(
            &[level(100., 5.), level(99., 8.)],
            &[level(104., 3.), level(105., 6.)],
        );
        depth
    }

    #[test]
    fn microprice_uses_external_quantity_on_each_side_or_becomes_invalid() {
        use monte_core::{InstrumentId, Side, SignalId};
        use monte_feed::{Feed, FeedBookLevel, FeedMultiLevelBookUpdate};
        use monte_signals::{OwnRestingOrders, SignalGraph, SignalRegistry, SignalValue};
        let instrument = InstrumentId::from("ASTER.TESTUSDTP");
        let id = SignalId::from("Microprice:test");
        let config = serde_json::from_value(serde_json::json!({
            "id": id.as_str(), "type":"Microprice", "instrument":instrument.as_str(),
            "exclude_own_orders":true
        }))
        .unwrap();
        let mut graph =
            SignalGraph::from_configs(&[config], &SignalRegistry::with_builtins()).unwrap();
        graph.set_own_resting_orders(
            &instrument,
            OwnRestingOrders::from_orders([(Side::Buy, 101., 1.), (Side::Sell, 103., 2.)]),
        );
        let mut book = Book::default();
        book.depth(&depth(), Some(10), 1);
        let levels = |side: &[Level]| {
            side.iter()
                .map(|l| FeedBookLevel::aggregate(l.price, l.size))
                .collect::<Vec<_>>()
        };
        for (seq, ts, b, a, expected) in [
            (11, 2, 1., 2., Some((100. * 3. + 104. * 5.) / 8.)),
            (12, 3, 4., 2., Some((101. * 3. + 104. * 3.) / 6.)),
            (13, 4, 1., 7., Some((100. * 5. + 103. * 5.) / 10.)),
            (14, MAX_BACKUP_AGE_NS + 5, 1., 2., None),
        ] {
            assert!(book.ticker(seq, ts, &level(101., b), &level(103., a)));
            let mut feed =
                Feed::from_levels(instrument.clone(), levels(&book.bids), levels(&book.asks));
            graph.apply_feed_subscriptions(&mut feed);
            graph.on_multi_level_book_update(&FeedMultiLevelBookUpdate::snapshot(&feed, ts as u64));
            assert_eq!(graph.is_valid(&id), expected.is_some());
            if let Some(value) = expected {
                assert_eq!(graph.signal_value(&id), Some(SignalValue::Number(value)));
            }
        }
    }

    #[test]
    fn both_sides_can_skip_a_wholly_owned_best_and_share_a_price() {
        let mut book = Book::default();
        assert!(book.depth(&depth(), Some(10), 1));
        assert!(book.ticker(11, 2, &level(101., 1.), &level(103., 2.)));
        assert_eq!(book.bids[1], level(100., 5.));
        assert_eq!(book.asks[1], level(104., 3.));
        assert!(book.ticker(12, 3, &level(101., 4.), &level(103., 7.)));
        assert_eq!(
            book.bids,
            vec![level(101., 4.), level(100., 5.), level(99., 8.)]
        );
        assert_eq!(
            book.asks,
            vec![level(103., 7.), level(104., 3.), level(105., 6.)]
        );
    }

    #[test]
    fn a_retreat_discards_displaced_levels_and_old_messages_cannot_restore_them() {
        let mut book = Book::default();
        book.depth(&depth(), Some(10), 1);
        assert!(book.ticker(15, 2, &level(99., 1.), &level(105., 2.)));
        assert!(!book.depth(&depth(), Some(14), 3));
        assert!(!book.ticker(15, 4, &level(101., 9.), &level(103., 7.)));
        assert!(book.ticker(16, 5, &level(101., 2.), &level(103., 7.)));
        assert_eq!(book.bids[1], level(99., 1.));
        assert_eq!(book.asks[1], level(105., 2.));
        assert!(book.depth(&depth(), Some(16), 6));
        assert_eq!(book.bids[0], level(100., 5.));
        assert!(!book.ticker(15, 7, &level(101., 9.), &level(103., 7.)));
    }

    #[test]
    fn no_backup_from_an_old_or_gapped_book() {
        let mut book = Book::default();
        let bid = level(101., 1.);
        let ask = level(103., 1.);
        assert!(!book.ticker(1, 1, &bid, &ask));
        book.depth(&depth(), Some(10), 2);
        assert!(book.ticker(11, MAX_BACKUP_AGE_NS + 3, &bid, &ask));
        assert_eq!((book.bids.len(), book.asks.len()), (1, 1));
        book.depth(&depth(), None, MAX_BACKUP_AGE_NS + 4);
        assert!(book.bids.is_empty() && book.asks.is_empty());
        assert!(!book.ticker(12, MAX_BACKUP_AGE_NS + 5, &bid, &ask));
        assert!(book.depth(&depth(), Some(13), MAX_BACKUP_AGE_NS + 6));
        assert!(book.ticker(14, MAX_BACKUP_AGE_NS + 7, &ask, &bid));
        assert!(book.bids.is_empty() && book.asks.is_empty());
    }
}
