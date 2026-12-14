//! Filter native reference packets before book mutation and silence accounting.
use super::*;
#[derive(Debug, Default)]
pub(super) struct Watermark {
    pub(super) depth: Depth,
    pub(super) limit: u64,
    pub(super) received: Option<u64>,
    pub(super) source: Option<u64>,
    pub(super) session: Option<String>,
    pub(super) sequence: Option<u64>,
}
impl Watermark {
    pub(super) fn accept(&mut self, meta: &EnvelopeMeta, received: u64, now: u64) -> bool {
        let (Some(source), Some(seq), Some(session)) = (
            meta.event_ts_ns,
            meta.publisher_sequence,
            meta.publisher_session_id.as_ref(),
        ) else {
            return false;
        };
        if meta.channel != "bbo"
            || meta.received_ts_ns != Some(received)
            || source.abs_diff(now) >= self.limit
            || received > now
            || now - received >= self.limit
            || self.received.is_some_and(|r| received <= r)
            || self.source.is_some_and(|s| source < s)
            || (self.session.as_ref() == Some(session) && self.sequence.is_some_and(|n| seq <= n))
        {
            return false;
        }
        self.received = Some(received);
        self.source = Some(source);
        if self.session.as_ref() != Some(session) {
            self.session = Some(session.clone());
        }
        self.sequence = Some(seq);
        true
    }
}

/// Separate sequence and book. A trade can advance sequence but cannot verify the top.
#[derive(Debug, Default)]
pub(super) struct Depth {
    session: Option<String>,
    sequence: Option<u64>,
    book: Option<monte_feed::Feed>,
    received: Option<u64>,
    source: Option<u64>,
}

impl Depth {
    pub(super) fn observe(
        &mut self,
        envelope: &ParsedEnvelope,
        now: u64,
    ) -> Option<(u64, f64, f64)> {
        let m = &envelope.meta;
        let (Some(session), Some(seq)) = (&m.publisher_session_id, m.publisher_sequence) else {
            *self = Self::default();
            return None;
        };
        if self.session.as_ref() != Some(session)
            || self.sequence.and_then(|n| n.checked_add(1)) != Some(seq)
        {
            *self = Self {
                session: Some(session.clone()),
                ..Self::default()
            };
        }
        self.sequence = Some(seq);
        if let Some(packet) = &envelope.packet {
            let mut changed = false;
            for update in packet.updates() {
                if let Some(snapshot) = update.as_book_snapshot() {
                    self.book =
                        (!snapshot.bids.is_empty() || !snapshot.asks.is_empty()).then(|| {
                            monte_feed::Feed::from_levels(
                                m.instrument.clone(),
                                snapshot.bids.clone(),
                                snapshot.asks.clone(),
                            )
                        });
                } else if let Some(level) = update.as_book_update() {
                    self.book.as_mut()?.apply_book_update(level);
                } else if let Some(levels) = update.as_multi_level_book_update() {
                    self.book.as_mut()?.apply_multi_level_book_update(levels);
                } else {
                    continue;
                }
                changed = true;
            }
            if changed {
                let received = packet.timestamp();
                let Some(source) = m.event_ts_ns.filter(|&source| {
                    m.received_ts_ns == Some(received)
                        && received <= now
                        && source <= now
                        && self.received.is_none_or(|prev| received >= prev)
                        && self.source.is_none_or(|prev| source >= prev)
                }) else {
                    self.book = None;
                    return None;
                };
                // A minute image repeats the last receive time. Preserve the
                // original exchange time too, even if the image reports a later one.
                if self.received != Some(received) {
                    self.received = Some(received);
                    self.source = Some(source);
                }
            }
        }
        let book = self.book.as_ref()?;
        let bid = book.buy_book().best()?;
        let ask = book.sell_book().best()?;
        let ts = self.received?.min(self.source?);
        (bid.price > 0.
            && bid.price < ask.price
            && ask.price.is_finite()
            && bid.quantity() > 0.
            && ask.quantity() > 0.)
            .then_some((ts, bid.price, ask.price))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auxiliary_depth_needs_contiguous_updates_and_a_seed() {
        use monte_core::Side;
        use monte_engine::BookSnapshot;
        use monte_feed::{BookUpdate, FeedBookLevel};
        let mut depth = Depth::default();
        let mut e = ParsedEnvelope {
            meta: EnvelopeMeta {
                feed_id: String::new(),
                exchange: "BINANCE".into(),
                instrument: "BINANCE.EX".into(),
                channel: DEFAULT_CHANNEL.into(),
                publisher_session_id: Some("a".into()),
                publisher_sequence: Some(1),
                event_ts_ns: Some(98),
                received_ts_ns: Some(100),
                normalized_ts_ns: None,
                published_ts_ns: None,
            },
            packet: None,
        };
        let snapshot = || {
            MarketDataPacket::book_snapshot(BookSnapshot::new(
                100,
                "BINANCE.EX",
                vec![FeedBookLevel::aggregate(99., 1.)],
                vec![FeedBookLevel::aggregate(101., 2.)],
            ))
        };
        let delta = || {
            MarketDataPacket::book_update(
                "BINANCE.EX",
                BookUpdate::new(101, Side::Buy, 100., 0., 3.),
            )
        };
        e.packet = Some(delta());
        assert_eq!(depth.observe(&e, 101), None);
        e.packet = Some(snapshot());
        e.meta.publisher_sequence = Some(2);
        assert_eq!(depth.observe(&e, 101), Some((98, 99., 101.)));
        e.meta.publisher_sequence = Some(3);
        e.meta.event_ts_ns = Some(100);
        assert_eq!(depth.observe(&e, 101), Some((98, 99., 101.)));
        e.meta.publisher_sequence = Some(4);
        e.packet = None;
        e.meta.event_ts_ns = Some(101);
        e.meta.received_ts_ns = Some(101);
        assert_eq!(depth.observe(&e, 102), Some((98, 99., 101.)));
        e.meta.publisher_sequence = Some(5);
        e.packet = Some(delta());
        assert_eq!(depth.observe(&e, 102), Some((101, 100., 101.)));
        e.meta.publisher_sequence = Some(7);
        assert_eq!(depth.observe(&e, 102), None);
        e.meta.publisher_sequence = Some(8);
        e.meta.event_ts_ns = Some(100);
        e.meta.received_ts_ns = Some(100);
        e.packet = Some(snapshot());
        assert_eq!(depth.observe(&e, 102), Some((100, 99., 101.)));
        e.meta.publisher_sequence = Some(9);
        e.meta.publisher_session_id = Some("b".into());
        e.packet = Some(delta());
        assert_eq!(depth.observe(&e, 102), None);
    }

    #[test]
    fn rejects_regressions_before_refreshing_book() {
        let mut w = Watermark {
            limit: 100,
            ..Default::default()
        };
        let mut m = EnvelopeMeta {
            feed_id: String::new(),
            exchange: "BINANCE".into(),
            instrument: "BINANCE.EX".into(),
            channel: "bbo".into(),
            publisher_session_id: Some("a".into()),
            publisher_sequence: Some(5),
            event_ts_ns: Some(1000),
            received_ts_ns: Some(1010),
            normalized_ts_ns: None,
            published_ts_ns: None,
        };
        assert!(w.accept(&m, 1010, 1020));
        m.received_ts_ns = Some(1011);
        assert!(!w.accept(&m, 1011, 1020));
        m.publisher_sequence = Some(6);
        m.received_ts_ns = Some(1010);
        assert!(!w.accept(&m, 1010, 1020));
        m.received_ts_ns = Some(1012);
        m.event_ts_ns = Some(999);
        assert!(!w.accept(&m, 1012, 1020));
        m.event_ts_ns = Some(1000);
        assert!(!w.accept(&m, 1012, 1100));
        assert!(w.accept(&m, 1012, 1020));
        m.publisher_session_id = Some("b".into());
        m.publisher_sequence = Some(1);
        m.received_ts_ns = Some(1013);
        assert!(w.accept(&m, 1013, 1020));
        m.received_ts_ns = Some(1014);
        m.event_ts_ns = None;
        assert!(!w.accept(&m, 1014, 1020));
    }
}
