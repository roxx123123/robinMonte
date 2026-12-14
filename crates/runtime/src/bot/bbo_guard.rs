//! Filter native reference packets before book mutation and silence accounting.
use super::*;
#[derive(Debug, Default)]
pub(super) struct Watermark {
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

#[cfg(test)]
mod tests {
    use super::*;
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
