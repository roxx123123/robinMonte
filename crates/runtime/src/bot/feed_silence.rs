//! A feed whose recorder has stopped publishing sends nothing, so nothing
//! arrives to be measured as old: without a check on the wall clock, the
//! strategy would keep quoting around a book that stopped moving when the
//! recorder died. This marks such a feed stale, through the same hold a late
//! packet puts on it, once it has gone longer than its limit without an
//! envelope.
//!
//! Any envelope for the instrument counts as hearing from its recorder, with
//! or without a packet: a recorder publishes every envelope it numbers, even
//! one that normalizes to no update. One exception: an off-chain recorder's
//! synthetic minute book image carries the receive time of the last venue book
//! update applied to that book, so an off-chain envelope whose packet
//! timestamp has not advanced past the last one seen in the current publisher
//! session does not reset silence (and is skipped by feed-age checks). What a
//! quiet but healthy feed still sends:
//!
//! - An off-chain venue's recorder publishes each stream message it receives,
//!   and the venue streams a strategy reads keep sending while the market
//!   trades. The limit is the same 30 s that marks arriving data stale.
//! - An on-chain recorder publishes only the blocks that touch the market, so
//!   a quiet market can send nothing for minutes, but it also publishes the
//!   whole book every minute of block time. The limit is that minute plus the
//!   same 30 s of slack.
//!
//! See docs/architecture/feed-validity.md.
use super::*;

/// How long an off-chain venue's feed may go without an envelope.
const OFFCHAIN_FEED_SILENCE_LIMIT_NS: u64 = STALE_FEED_AGE_NS;

/// How long an on-chain feed may go without an envelope: the minute between
/// its recorder's book snapshots, plus `STALE_FEED_AGE_NS`.
const ONCHAIN_FEED_SILENCE_LIMIT_NS: u64 = 60_000_000_000 + STALE_FEED_AGE_NS;

/// When each of the strategy's feeds was last heard from, by this process's
/// clock.
#[derive(Debug, Default)]
pub(super) struct FeedSilence {
    references: BTreeMap<InstrumentId, bbo_guard::Watermark>,
    /// Per-run limits from `max_feed_silence_seconds`, in nanoseconds.
    limits_ns: BTreeMap<InstrumentId, u64>,
    feeds: BTreeMap<InstrumentId, HeardFeed>,
}

#[derive(Debug)]
struct HeardFeed {
    last_heard_ns: u64,
    /// Publisher session of the last envelope seen, so a recorder restart
    /// onto a host with an earlier clock resets `last_packet_ts_ns`.
    session: Option<String>,
    /// Highest `packet.timestamp()` seen on this feed in `session` (off-chain
    /// only), so a synthetic minute book image repeating the last venue book
    /// update's receive time does not reset `last_heard_ns` or clear `silent`.
    last_packet_ts_ns: Option<u64>,
    /// Whether the most recent envelope for this feed carried new data (false
    /// for a repeated/older off-chain timestamp in the same session).
    last_envelope_was_new: bool,
    limit_ns: u64,
    /// Whether the feed has outlasted its limit since it was last heard from,
    /// so it is reported once rather than on every check.
    silent: bool,
}

impl FeedSilence {
    // Consume the auxiliary stream before primary sequence and silence checks.
    // Return whether a stale BBO needs immediate revalidation.
    pub(super) fn reference_depth(
        &mut self,
        envelope: &ParsedEnvelope,
        now: u64,
        market: &mut MarketDataEngine,
    ) -> Option<bool> {
        let meta = &envelope.meta;
        if meta.channel != DEFAULT_CHANNEL {
            return None;
        }
        let w = self.references.get_mut(&meta.instrument)?;
        let top = w.depth.observe(envelope, now);
        let same_session = w.session.is_some() && w.session == meta.publisher_session_id;
        market.signal_graph.set_reference_depth(&meta.instrument, top.filter(|_| same_session));
        Some(w.received.is_some_and(|ts| now.saturating_sub(ts) >= w.limit))
    }

    pub(super) fn accept_bbo(&mut self, envelope: &ParsedEnvelope, now: u64) -> bool {
        let Some(w) = self.references.get_mut(&envelope.meta.instrument) else { return true };
        envelope.packet.as_ref().is_some_and(|packet| w.accept(&envelope.meta, packet.timestamp(), now))
    }

    pub(super) fn from_config(config: &RuntimeConfig) -> Self {
        Self {
            limits_ns: config
                .max_feed_silence_seconds
                .iter()
                .map(|(instrument, seconds)| (instrument.clone(), (seconds * 1e9) as u64))
                .collect(),
            references: config.strategy.signals.iter().filter_map(|signal| {
                if signal.signal_type.as_deref() != Some("GuardedReference") { return None; }
                let key = InstrumentId::from(signal.params.get("reference")?.as_str()?);
                let limit = (signal.params.get("max_reference_age_ms")?.as_f64()? * 1e6) as u64;
                Some((key, bbo_guard::Watermark { limit, ..Default::default() }))
            }).collect(),
            feeds: BTreeMap::new(),
        }
    }

    /// The longest `instrument`'s feed may go without an envelope.
    pub(super) fn limit_ns(&self, instrument: &InstrumentId) -> u64 {
        self.limits_ns.get(instrument).copied().unwrap_or_else(|| {
            if SourceExchange::from_instrument(instrument).is_onchain() {
                ONCHAIN_FEED_SILENCE_LIMIT_NS
            } else {
                OFFCHAIN_FEED_SILENCE_LIMIT_NS
            }
        })
    }

    /// Whether the most recent envelope for `instrument` carried new data
    /// whose age should be checked by `update_feed_age`. Returns `true` before
    /// any envelope has been observed via [`Self::heard_envelope`].
    pub(super) fn last_envelope_was_new(&self, instrument: &InstrumentId) -> bool {
        self.feeds
            .get(instrument)
            .is_none_or(|feed| feed.last_envelope_was_new)
    }

    /// An envelope for `instrument` arrived at `now_ns`. For an off-chain
    /// envelope carrying a packet, silence resets only when the packet's own
    /// timestamp advances past the last one seen in the current publisher
    /// session: a recorder's minute book image of a frozen book carries the
    /// receive time of the last venue book update, so it cannot reset silence
    /// or stretch the initial hold window.
    ///
    /// Watching a feed starts with its first envelope: until then it is
    /// unseeded, which holds the strategy already.
    pub(super) fn heard_envelope(
        &mut self,
        market_data: &MarketDataEngine,
        envelope: &ParsedEnvelope,
        now_ns: u64,
    ) {
        let instrument = &envelope.meta.instrument;
        let session = envelope.meta.publisher_session_id.as_deref();
        let packet_ts_ns = envelope
            .packet
            .as_ref()
            .filter(|_| !SourceExchange::from_instrument(instrument).is_onchain())
            .map(MarketDataPacket::timestamp);
        if let Some(feed) = self.feeds.get_mut(instrument) {
            if feed.session.as_deref() != session {
                feed.session = session.map(str::to_owned);
                feed.last_packet_ts_ns = None;
            }
            if let Some(ts) = packet_ts_ns {
                if feed.last_packet_ts_ns.is_some_and(|prev| ts <= prev) {
                    feed.last_envelope_was_new = false;
                    return;
                }
                feed.last_packet_ts_ns = Some(ts);
            }
            feed.last_envelope_was_new = true;
            feed.last_heard_ns = now_ns;
            feed.silent = false;
            return;
        }
        // An instrument the strategy does not read has no feed to hold.
        if !market_data.feeds.contains_key(instrument) {
            return;
        }
        let limit_ns = self.limit_ns(instrument);
        let initial_heard_ns = packet_ts_ns.map_or(now_ns, |ts| now_ns.min(ts));
        self.feeds.insert(
            instrument.clone(),
            HeardFeed {
                last_heard_ns: initial_heard_ns,
                session: session.map(str::to_owned),
                last_packet_ts_ns: packet_ts_ns,
                last_envelope_was_new: true,
                limit_ns,
                silent: false,
            },
        );
    }

    /// When the next feed outlasts its limit, so the loop wakes to check.
    pub(super) fn next_check_ns(&self) -> Option<u64> {
        self.feeds
            .values()
            .filter(|feed| !feed.silent)
            .map(|feed| {
                feed.last_heard_ns
                    .saturating_add(feed.limit_ns)
                    .saturating_add(1)
            })
            .min()
    }

    /// Mark stale every feed that has gone longer than its limit without an
    /// envelope by `now_ns`. Returns a hold for each one this newly made
    /// stale; a feed already stale from late data is left as it is. Nothing
    /// here releases a feed: like one marked stale by late data, it is fresh
    /// again once data arrives under `FRESH_FEED_AGE_NS` old.
    pub(super) fn hold_silent(
        &mut self,
        market_data: &mut MarketDataEngine,
        now_ns: u64,
    ) -> Vec<FeedHold> {
        let mut holds = Vec::new();
        for (instrument, feed) in &mut self.feeds {
            let silence_ns = now_ns.saturating_sub(feed.last_heard_ns);
            if feed.silent || silence_ns <= feed.limit_ns {
                continue;
            }
            feed.silent = true;
            if !market_data.set_feed_stale(instrument, true) {
                continue;
            }
            holds.push(FeedHold {
                message: format!(
                    "feed {instrument} stale: nothing arrived for {:.1}s (limit {}s); cancelling open orders and holding until it is fresh",
                    silence_ns as f64 / 1e9,
                    feed.limit_ns as f64 / 1e9,
                ),
                holds: true,
                trigger: ActionTriggerType::StaleFeed,
            });
        }
        holds
    }
}
