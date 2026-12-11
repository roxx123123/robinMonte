use monte_core::{InstrumentId, Side, Timestamp};
use monte_feed::{
    BookCurves, BookUpdate, CrossingEvidence, FeedBookLevel, MultiLevelBookUpdate, OrderBookUpdate,
    TradeUpdate,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BookSnapshot {
    pub timestamp: Timestamp,
    pub instrument: InstrumentId,
    pub bids: Vec<FeedBookLevel>,
    pub asks: Vec<FeedBookLevel>,
    /// The curve range each level covers, for a book drawn from an AMM pool;
    /// `None` for every other venue's, and in envelopes from before it
    /// existed. See `monte_feed::CurveRange`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curves: Option<Box<BookCurves>>,
}

impl BookSnapshot {
    pub fn new<Bids, Asks, BidLevel, AskLevel>(
        timestamp: Timestamp,
        instrument: impl Into<InstrumentId>,
        bids: Bids,
        asks: Asks,
    ) -> Self
    where
        Bids: IntoIterator<Item = BidLevel>,
        BidLevel: Into<FeedBookLevel>,
        Asks: IntoIterator<Item = AskLevel>,
        AskLevel: Into<FeedBookLevel>,
    {
        Self {
            timestamp,
            instrument: instrument.into(),
            bids: bids.into_iter().map(Into::into).collect(),
            asks: asks.into_iter().map(Into::into).collect(),
            curves: None,
        }
    }

    /// The snapshot, with the curve range each level drawn from an AMM pool
    /// covers.
    pub fn with_curves(mut self, curves: BookCurves) -> Self {
        self.curves = Some(Box::new(curves));
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceExchange {
    Binance,
    Aster,
    Bitget,
    Bybit,
    Cdc,
    Coinbase,
    Gate,
    Hyperliquid,
    Kraken,
    Kucoin,
    Kuru,
    /// Kuru's second-generation spot protocol (AccountCore custody, packed
    /// book and trade events). Separate from [`Self::Kuru`]: different
    /// contracts, events, and archive.
    Kuru2,
    Lighter,
    Okx,
    Perpl,
    Crystal,
    HelloTrade,
    /// Uniswap v3 pools, drawn as a book of one-tick levels.
    Univ3,
    /// Uniswap v4 pools, drawn as a book of one-tick levels.
    Univ4,
    Upbit,
    /// Databento order-by-order subscriptions (`XNAS.DBMBO.*`, `ARCX.DBMBO.*`,
    /// `BATS.DBMBO.*`, `XNYS.DBMBO.*`, `EDGX.DBMBO.*`), carrying the exchange
    /// venue prefix.
    DatabentoMbo(String),
    Other(String),
}

fn is_databento_mbo_instrument(venue: &str, rest: &str) -> bool {
    matches!(venue, "XNAS" | "ARCX" | "BATS" | "XNYS" | "EDGX")
        && rest
            .split_once('.')
            .is_some_and(|(ns, sym)| ns == "DBMBO" && !sym.is_empty())
}

impl SourceExchange {
    /// Whether `instrument` names an order-by-order venue, read off its venue
    /// prefix without allocating; the same answer as
    /// `SourceExchange::from_instrument(instrument).is_order_by_order()`.
    pub fn instrument_is_order_by_order(instrument: &InstrumentId) -> bool {
        match instrument.as_str().split_once('.') {
            Some(("KURU1" | "KURU2" | "PERPL" | "CRYSTAL", _)) => true,
            Some((venue, rest)) if is_databento_mbo_instrument(venue, rest) => true,
            _ => false,
        }
    }

    pub fn from_instrument(instrument: &InstrumentId) -> Self {
        match instrument.as_str().split_once('.') {
            Some(("BINANCE", _)) => Self::Binance,
            Some(("ASTER", _)) => Self::Aster,
            Some(("BITGET", _)) => Self::Bitget,
            Some(("BYBIT", _)) => Self::Bybit,
            Some(("CDC", _)) => Self::Cdc,
            Some(("COINBASE", _)) => Self::Coinbase,
            Some(("GATE", _)) => Self::Gate,
            Some(("HYPERLIQUID", _)) => Self::Hyperliquid,
            Some(("KRAKEN", _)) => Self::Kraken,
            Some(("KUCOIN", _)) => Self::Kucoin,
            Some(("KURU1", _)) => Self::Kuru,
            Some(("KURU2", _)) => Self::Kuru2,
            Some(("LIGHTER", _)) => Self::Lighter,
            Some(("OKX", _)) => Self::Okx,
            Some(("PERPL", _)) => Self::Perpl,
            Some(("CRYSTAL", _)) => Self::Crystal,
            Some(("HELLOTRADE", _)) => Self::HelloTrade,
            Some(("UNIV3", _)) => Self::Univ3,
            Some(("UNIV4", _)) => Self::Univ4,
            Some(("UPBIT", _)) => Self::Upbit,
            Some((venue, rest)) if is_databento_mbo_instrument(venue, rest) => {
                Self::DatabentoMbo(venue.to_owned())
            }
            Some((other, _)) => Self::Other(other.to_owned()),
            None => Self::Other(String::new()),
        }
    }

    /// Whether this venue's events are chain events. Those are timestamped by
    /// the block that contains them; everywhere else the honest clock is when
    /// the feed was received, which is what a live strategy actually had.
    pub fn is_onchain(&self) -> bool {
        match self {
            Self::Kuru | Self::Kuru2 | Self::Perpl | Self::Crystal | Self::Univ3 | Self::Univ4 => {
                true
            }
            Self::Binance
            | Self::Aster
            | Self::Bitget
            | Self::Bybit
            | Self::Cdc
            | Self::Coinbase
            | Self::Gate
            | Self::Hyperliquid
            | Self::Kraken
            | Self::Kucoin
            | Self::Lighter
            | Self::Okx
            | Self::HelloTrade
            | Self::Upbit
            | Self::DatabentoMbo(_)
            | Self::Other(_) => false,
        }
    }

    /// Whether this venue's book is keyed by order. Only such a book can say
    /// which orders a trade or a newly resting order proves stale; see
    /// `Feed::remove_stale_orders`, and only such a book has the ids the
    /// simulator queues an order of ours behind.
    pub fn is_order_by_order(&self) -> bool {
        match self {
            Self::Kuru
            | Self::Kuru2
            | Self::Perpl
            | Self::Crystal
            | Self::DatabentoMbo(_) => true,
            Self::Binance
            | Self::Aster
            | Self::Bitget
            | Self::Bybit
            | Self::Cdc
            | Self::Coinbase
            | Self::Gate
            | Self::Hyperliquid
            | Self::Kraken
            | Self::Kucoin
            | Self::Lighter
            | Self::Okx
            | Self::HelloTrade
            | Self::Univ3
            | Self::Univ4
            | Self::Upbit
            | Self::Other(_) => false,
        }
    }

    /// Whether this venue streams absolute level quantities for a book deep
    /// enough that a feed of it is worth capping, rather than the shallow
    /// image Hyperliquid sends on every message. A Coinbase ETH-USD book runs
    /// to about 19,500 levels, and a Binance BTCUSDT perp book from the
    /// diff-depth recorder to thousands, and a UNIV3 or UNIV4 pool's drawn
    /// book to 501 levels a side. See `max_book_depth_bps` in
    /// `docs/concepts/strategies/README.md`.
    ///
    /// A Binance recording from the 20-level partial stream takes the cap too,
    /// but `MIN_RETAINED_LEVELS` never cuts it, so it does nothing there.
    pub fn caps_book_depth(&self) -> bool {
        match self {
            Self::Binance
            | Self::Aster
            | Self::Bitget
            | Self::Bybit
            | Self::Cdc
            | Self::Coinbase
            | Self::Gate
            | Self::Kraken
            | Self::Kucoin
            | Self::Lighter
            | Self::Okx
            | Self::Univ3
            | Self::Univ4 => true,
            Self::Hyperliquid
            | Self::Kuru
            | Self::Kuru2
            | Self::Perpl
            | Self::Crystal
            | Self::HelloTrade
            | Self::Upbit
            | Self::DatabentoMbo(_)
            | Self::Other(_) => false,
        }
    }

    /// Whether a feed of this venue has a whole book coming without asking,
    /// so it waits for that rather than seeding from `LEVEL_UPDATES_TO_SEED`
    /// level updates, which would price against only the levels that moved
    /// since the consumer connected. A venue that snapshots on subscribe
    /// alone (Coinbase, Lighter, OKX) has nothing to wait for, so its level
    /// updates still seed. So do Bybit's: its recorder has archived and
    /// published an image of its merged book every minute since 2026-10-29,
    /// but a replay of an older recording would wait for one that never
    /// comes.
    ///
    /// This asks what the feed can count on arriving, not who sends it or how
    /// it is tagged: Hyperliquid, HelloTrade, and Upbit send a whole book as
    /// every book message, Binance's diff-depth recorder, Bitget's recorder,
    /// CDC's book recorder, Gate's OBU recorder, KuCoin's OBU recorder, and the
    /// Kraken recorder archive an image of their own book every minute and
    /// publish it as a venue snapshot (Bitget's, CDC's, Gate's, KuCoin's, and
    /// Kraken's from their first recording), and the order-keyed recorders and
    /// the UNIV3 and UNIV4 recorders publish one a minute as a recorder
    /// snapshot (`MarketDataUpdate::is_recorder_book_snapshot`). All three
    /// wait. See `Feed::is_valid` and `docs/architecture/feed-validity.md`.
    ///
    /// Only Binance, Bitget, CDC, Gate, KuCoin, and Kraken are held back by this. Every other venue answering true
    /// publishes no level update for the seeding count to reach: the three
    /// above send whole books alone, and an order-keyed venue's updates go
    /// through `Feed::apply_order_book_update`, which never counted. Non-MBO
    /// Databento subscriptions send a whole book as every message, so `Other`
    /// leaves them where they already were; Databento MBO (`XNAS.DBMBO.*`,
    /// `ARCX.DBMBO.*`, `BATS.DBMBO.*`, `XNYS.DBMBO.*`, `EDGX.DBMBO.*`) maps
    /// to `DatabentoMbo` and waits for a snapshot like every other order-keyed
    /// venue.
    pub fn feed_waits_for_a_snapshot(&self) -> bool {
        match self {
            Self::Binance
            | Self::Aster
            | Self::Bitget
            | Self::Cdc
            | Self::Gate
            | Self::Hyperliquid
            | Self::HelloTrade
            | Self::Kraken
            | Self::Kucoin
            | Self::Kuru
            | Self::Kuru2
            | Self::Perpl
            | Self::Crystal
            | Self::Univ3
            | Self::Univ4
            | Self::Upbit
            | Self::DatabentoMbo(_) => true,
            // An unknown venue keeps the seeding it had before it was named.
            Self::Bybit | Self::Coinbase | Self::Lighter | Self::Okx | Self::Other(_) => false,
        }
    }

    /// Whether this venue's public trades lead the book update that takes the
    /// liquidity they traded, so a feed applies the trade to its own book
    /// rather than waiting. Measured per venue over recorded data, not a
    /// venue guarantee: see `docs/analysis/leading-trades.md`.
    /// An order-by-order venue needs none of it, since its order events
    /// already carry the book change.
    pub fn trades_lead_the_book(&self) -> bool {
        match self {
            Self::Binance
            | Self::Bitget
            | Self::Bybit
            | Self::Cdc
            | Self::HelloTrade
            | Self::Kraken
            | Self::Lighter
            | Self::Okx => true,
            Self::Aster
            | Self::Coinbase
            | Self::Gate
            | Self::Hyperliquid
            | Self::Kucoin
            | Self::Kuru
            | Self::Kuru2
            | Self::Perpl
            | Self::Crystal
            | Self::Univ3
            | Self::Univ4
            | Self::Upbit
            | Self::DatabentoMbo(_)
            | Self::Other(_) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GenericSourceEventType {
    /// A venue snapshot: a full book image the venue sent.
    BookSnapshot,
    /// A recorder's book snapshot, as live consumers receive it. Replay keeps
    /// the venue's own `OrderBookSnapshot` type instead.
    RecorderBookSnapshot,
    LevelUpdate,
    PublicTrade,
    OrderAdded,
    OrderChanged,
    OrderCanceled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KuruSourceEventType {
    OrderBookSnapshot,
    OrderCreated,
    FlipOrderCreated,
    FlippedOrderCreated,
    OrderCanceled,
    Trade,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kuru2SourceEventType {
    OrderBookSnapshot,
    /// A live `BookUpdatesPacked` record: an order now rests on the book.
    OrderPlaced,
    /// A non-live `BookUpdatesPacked` record: an order's remaining size left
    /// the book without trading (cancel, replace, self-match cleanup, protocol
    /// cancel).
    OrderRemoved,
    /// An active `TradesPacked` record: a resting order was filled.
    Trade,
    /// A passive band's inventory changed, so its displayed depth did.
    PassiveBandUpdated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PerplSourceEventType {
    OrderBookSnapshot,
    OrderPlaced,
    OrderChanged,
    OrderCancelled,
    OrderCancelledByAuthority,
    ClearingOrder,
    /// Depth removed because the order reached its expiry block, not because of
    /// an explicit cancellation.
    OrderExpired,
    MakerOrderFilled,
    TakerOrderFilled,
    OrderRequest,
    OrderPostFailed,
    UnableToCancelOrder,
    MakerOrderSettlementFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrystalSourceEventType {
    OrderBookSnapshot,
    /// A resting limit order was placed (`OrdersUpdated` add entry).
    OrderPlaced,
    /// A resting order was fully removed (`OrdersUpdated` cancel entry).
    OrderCanceled,
    /// A resting order's size was reduced (`OrdersUpdated` decrease entry).
    OrderDecreased,
    /// A resting maker order was consumed by a taker (`Fill` event). Carries
    /// both the book reduction and the public trade print.
    Fill,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceEventType {
    Generic(GenericSourceEventType),
    Kuru(KuruSourceEventType),
    Kuru2(Kuru2SourceEventType),
    Perpl(PerplSourceEventType),
    Crystal(CrystalSourceEventType),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketUpdateHeader {
    pub timestamp_ns: Timestamp,
    pub instrument: InstrumentId,
    pub source_exchange: SourceExchange,
    pub source_event_type: SourceEventType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_received_timestamp_ns: Option<Timestamp>,
    /// The venue's own time for the event, where it has one: set by replay
    /// from an off-chain venue's archive, and by the Hyperliquid recorder on
    /// the whole updates it publishes live. Only a simulator on venue time
    /// reads it. `None` on chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue_timestamp_ns: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
}

impl MarketUpdateHeader {
    pub fn new(
        timestamp_ns: Timestamp,
        instrument: impl Into<InstrumentId>,
        source_event_type: SourceEventType,
    ) -> Self {
        let instrument = instrument.into();
        Self {
            timestamp_ns,
            source_exchange: SourceExchange::from_instrument(&instrument),
            instrument,
            source_event_type,
            source_received_timestamp_ns: None,
            venue_timestamp_ns: None,
            writer_sequence: None,
            source_sequence: None,
            source_message_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MarketDataUpdatePayload {
    Snapshot(SnapshotUpdate),
    Level(LevelUpdate),
    Order(OrderUpdate),
    TradeOrder(TradeOrderUpdate),
    PublicTrade(PublicTradeUpdate),
    AccountTrade(AccountTradeUpdate),
    OrderLifecycle(OrderLifecycleUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SnapshotUpdate {
    BookSnapshot(BookSnapshot),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum LevelUpdate {
    BookUpdate(BookUpdate),
    MultiLevelBookUpdate(MultiLevelBookUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OrderUpdate {
    Add(AddOrderUpdate),
    Change(ChangeOrderUpdate),
    Cancel(CancelOrderUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AddOrderUpdate {
    Kuru(KuruAddOrderUpdate),
    BookUpdate(OrderBookUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ChangeOrderUpdate {
    BookUpdate(OrderBookUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CancelOrderUpdate {
    Kuru(KuruCancelOrderUpdate),
    BookUpdate(OrderBookUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TradeOrderUpdate {
    Kuru(KuruTradeOrderUpdate),
    Kuru2(Kuru2TradeOrderUpdate),
    Perpl(PerplMakerOrderFilledUpdate),
    Crystal(CrystalTradeOrderUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PublicTradeUpdate {
    TradeUpdate(TradeUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AccountTradeUpdate {
    TradeUpdate(TradeUpdate),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OrderLifecycleUpdate {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KuruAddOrderUpdate {
    pub order_book_update: OrderBookUpdate,
    pub order_id: i64,
    pub owner: String,
    pub side: Side,
    pub price_raw: i64,
    pub price: f64,
    pub size_raw: String,
    pub size: f64,
    pub flipped_id: i64,
    pub flipped_price_raw: i64,
    pub flipped_price: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KuruCancelOrderUpdate {
    pub order_book_update: OrderBookUpdate,
    pub order_id: i64,
    pub owner: String,
    pub side: Side,
    pub price_raw: i64,
    pub price: f64,
    pub size_raw: String,
    pub size: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KuruTradeOrderUpdate {
    pub order_book_update: OrderBookUpdate,
    pub trade_update: TradeUpdate,
    pub order_id: i64,
    pub maker: String,
    pub taker: String,
    pub maker_side: Side,
    pub taker_side: Side,
    pub price_raw: String,
    pub price: f64,
    pub filled_size_raw: String,
    pub filled_size: f64,
    pub remaining_size_raw: String,
    pub remaining_size: f64,
    pub notional: f64,
}

/// One active `TradesPacked` record: a resting KURU2 order filled by a taker.
///
/// Carries the maker order's book reduction and the public trade print, so one
/// record mutates the book and prints a trade atomically. A taker that sweeps
/// several resting orders produces one of these per maker order. Passive-band
/// fills are not maker orders and print as plain trades instead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Kuru2TradeOrderUpdate {
    pub order_book_update: OrderBookUpdate,
    pub trade_update: TradeUpdate,
    /// Market-local fill id, monotonic and unique within the market.
    pub trade_id: u64,
    /// Maker order id, unique within the market.
    pub order_id: u64,
    pub maker_account_id: u64,
    /// The account the taker action ran for.
    pub taker_account_id: u64,
    pub maker_side: Side,
    pub taker_side: Side,
    pub price_raw: u64,
    pub price: f64,
    #[serde(with = "crate::decimal_string")]
    pub filled_size_raw: u128,
    pub filled_size: f64,
    /// Maker order size remaining after the fill. Zero when the order left the
    /// book, including a dust remainder it could not execute.
    #[serde(with = "crate::decimal_string")]
    pub remaining_size_raw: u128,
    pub remaining_size: f64,
    pub notional: f64,
    /// The maker's fee rate snapshotted on the order, in units of 1e-7.
    pub maker_fee_pps: u32,
    /// The maker fee for this fill in quote units, as the contract floors it.
    pub maker_fee_quote: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerplMakerOrderFilledUpdate {
    pub order_book_update: OrderBookUpdate,
    pub trade_update: TradeUpdate,
    pub order_id: u64,
    pub account_id: u64,
    pub maker_side: Side,
    pub taker_side: Side,
    pub price_raw: String,
    pub price: f64,
    pub filled_lot_raw: String,
    pub filled_lot: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_lot: Option<f64>,
}

/// A resting Crystal maker order consumed by a taker (a `Fill` chain event).
///
/// Carries both the book reduction of the maker order and the public trade
/// print, so a single source event mutates the book and prints a trade
/// atomically. Crystal exposes per-maker fills, so a taker that sweeps several
/// resting orders produces one of these updates per consumed maker order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrystalTradeOrderUpdate {
    pub order_book_update: OrderBookUpdate,
    pub trade_update: TradeUpdate,
    /// Maker order id, unique within its `(side, price)` level.
    pub order_id: u64,
    pub maker: String,
    pub maker_side: Side,
    pub taker_side: Side,
    #[serde(with = "crate::decimal_string")]
    pub price_raw: u128,
    pub price: f64,
    #[serde(with = "crate::decimal_string")]
    pub filled_size_raw: u128,
    pub filled_size: f64,
    /// Maker order size remaining after the fill. Zero when the maker order was
    /// fully consumed and removed.
    #[serde(with = "crate::decimal_string")]
    pub remaining_size_raw: u128,
    pub remaining_size: f64,
    pub notional: f64,
    /// What the maker received, in the opposite denomination to
    /// `filled_size_raw`. `None` for data recorded before Crystal stored it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::decimal_string::option"
    )]
    pub received_size_raw: Option<u128>,
    /// The maker fee in quote units: what the maker gave up less what it got
    /// back, valued at the fill price. Negative is a rebate. `None` when
    /// `received_size_raw` is, so a consumer never reads a missing fee as zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_quote: Option<f64>,
}

/// A single normalized market-data update.
///
/// Multiple updates that share a timestamp are grouped into a [`MarketDataPacket`] by the parsing
/// layer; downstream code applies them in order before flushing end-of-packet signal updates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarketDataUpdate {
    pub header: MarketUpdateHeader,
    pub payload: MarketDataUpdatePayload,
}

impl MarketDataUpdate {
    pub fn new(header: MarketUpdateHeader, payload: MarketDataUpdatePayload) -> Self {
        Self { header, payload }
    }

    pub fn book_snapshot(snapshot: BookSnapshot) -> Self {
        let header = MarketUpdateHeader::new(
            snapshot.timestamp,
            snapshot.instrument.clone(),
            SourceEventType::Generic(GenericSourceEventType::BookSnapshot),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)),
        )
    }

    /// A recorder's book snapshot from a live stream, where the venue's own
    /// snapshot type is not carried.
    pub fn recorder_book_snapshot(snapshot: BookSnapshot) -> Self {
        let header = MarketUpdateHeader::new(
            snapshot.timestamp,
            snapshot.instrument.clone(),
            SourceEventType::Generic(GenericSourceEventType::RecorderBookSnapshot),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)),
        )
    }

    pub fn book_update(instrument: impl Into<InstrumentId>, update: BookUpdate) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.timestamp,
            instrument,
            SourceEventType::Generic(GenericSourceEventType::LevelUpdate),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Level(LevelUpdate::BookUpdate(update)),
        )
    }

    pub fn multi_level_book_update(
        instrument: impl Into<InstrumentId>,
        update: MultiLevelBookUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.timestamp,
            instrument,
            SourceEventType::Generic(GenericSourceEventType::LevelUpdate),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Level(LevelUpdate::MultiLevelBookUpdate(update)),
        )
    }

    pub fn trade_update(instrument: impl Into<InstrumentId>, update: TradeUpdate) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.timestamp,
            instrument,
            SourceEventType::Generic(GenericSourceEventType::PublicTrade),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::PublicTrade(PublicTradeUpdate::TradeUpdate(update)),
        )
    }

    pub fn order_added(instrument: impl Into<InstrumentId>, update: OrderBookUpdate) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.book_update.timestamp,
            instrument,
            SourceEventType::Generic(GenericSourceEventType::OrderAdded),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::BookUpdate(update))),
        )
    }

    pub fn order_changed(instrument: impl Into<InstrumentId>, update: OrderBookUpdate) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.book_update.timestamp,
            instrument,
            SourceEventType::Generic(GenericSourceEventType::OrderChanged),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Order(OrderUpdate::Change(ChangeOrderUpdate::BookUpdate(
                update,
            ))),
        )
    }

    pub fn order_canceled(instrument: impl Into<InstrumentId>, update: OrderBookUpdate) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.book_update.timestamp,
            instrument,
            SourceEventType::Generic(GenericSourceEventType::OrderCanceled),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Order(OrderUpdate::Cancel(CancelOrderUpdate::BookUpdate(
                update,
            ))),
        )
    }

    pub fn kuru_order_book_snapshot(snapshot: BookSnapshot) -> Self {
        let header = MarketUpdateHeader::new(
            snapshot.timestamp,
            snapshot.instrument.clone(),
            SourceEventType::Kuru(KuruSourceEventType::OrderBookSnapshot),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)),
        )
    }

    pub fn perpl_order_book_snapshot(snapshot: BookSnapshot) -> Self {
        let header = MarketUpdateHeader::new(
            snapshot.timestamp,
            snapshot.instrument.clone(),
            SourceEventType::Perpl(PerplSourceEventType::OrderBookSnapshot),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)),
        )
    }

    pub fn kuru_add_order(
        instrument: impl Into<InstrumentId>,
        source_event_type: KuruSourceEventType,
        update: KuruAddOrderUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.order_book_update.book_update.timestamp,
            instrument,
            SourceEventType::Kuru(source_event_type),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::Kuru(update))),
        )
    }

    pub fn kuru_cancel_order(
        instrument: impl Into<InstrumentId>,
        update: KuruCancelOrderUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.order_book_update.book_update.timestamp,
            instrument,
            SourceEventType::Kuru(KuruSourceEventType::OrderCanceled),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Order(OrderUpdate::Cancel(CancelOrderUpdate::Kuru(update))),
        )
    }

    pub fn kuru_trade_order(
        instrument: impl Into<InstrumentId>,
        update: KuruTradeOrderUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.order_book_update.book_update.timestamp,
            instrument,
            SourceEventType::Kuru(KuruSourceEventType::Trade),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru(update)),
        )
    }

    pub fn perpl_maker_order_filled(
        instrument: impl Into<InstrumentId>,
        update: PerplMakerOrderFilledUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.order_book_update.book_update.timestamp,
            instrument,
            SourceEventType::Perpl(PerplSourceEventType::MakerOrderFilled),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Perpl(update)),
        )
    }

    pub fn perpl_order_update(
        instrument: impl Into<InstrumentId>,
        source_event_type: PerplSourceEventType,
        update: OrderBookUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.book_update.timestamp,
            instrument,
            SourceEventType::Perpl(source_event_type),
        );
        let payload = match source_event_type {
            PerplSourceEventType::OrderPlaced => {
                MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::BookUpdate(update)))
            }
            PerplSourceEventType::OrderCancelled
            | PerplSourceEventType::OrderCancelledByAuthority
            | PerplSourceEventType::ClearingOrder
            | PerplSourceEventType::OrderExpired => MarketDataUpdatePayload::Order(
                OrderUpdate::Cancel(CancelOrderUpdate::BookUpdate(update)),
            ),
            _ => MarketDataUpdatePayload::Order(OrderUpdate::Change(
                ChangeOrderUpdate::BookUpdate(update),
            )),
        };
        Self::new(header, payload)
    }

    pub fn kuru2_order_book_snapshot(snapshot: BookSnapshot) -> Self {
        let header = MarketUpdateHeader::new(
            snapshot.timestamp,
            snapshot.instrument.clone(),
            SourceEventType::Kuru2(Kuru2SourceEventType::OrderBookSnapshot),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)),
        )
    }

    /// Build an order add/remove/change from a KURU2 book record or passive
    /// band update. Reuses the generic `BookUpdate` order variants; the source
    /// event type records what produced it. An update that leaves the order
    /// with nothing is a removal, whatever produced it.
    pub fn kuru2_order_update(
        instrument: impl Into<InstrumentId>,
        source_event_type: Kuru2SourceEventType,
        update: OrderBookUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.book_update.timestamp,
            instrument,
            SourceEventType::Kuru2(source_event_type),
        );
        let payload = match source_event_type {
            Kuru2SourceEventType::OrderPlaced => {
                MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::BookUpdate(update)))
            }
            _ if update.order_qty_after <= 0.0 => MarketDataUpdatePayload::Order(
                OrderUpdate::Cancel(CancelOrderUpdate::BookUpdate(update)),
            ),
            _ => MarketDataUpdatePayload::Order(OrderUpdate::Change(
                ChangeOrderUpdate::BookUpdate(update),
            )),
        };
        Self::new(header, payload)
    }

    pub fn kuru2_trade_order(
        instrument: impl Into<InstrumentId>,
        update: Kuru2TradeOrderUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.order_book_update.book_update.timestamp,
            instrument,
            SourceEventType::Kuru2(Kuru2SourceEventType::Trade),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru2(update)),
        )
    }

    pub fn crystal_order_book_snapshot(snapshot: BookSnapshot) -> Self {
        let header = MarketUpdateHeader::new(
            snapshot.timestamp,
            snapshot.instrument.clone(),
            SourceEventType::Crystal(CrystalSourceEventType::OrderBookSnapshot),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)),
        )
    }

    /// Build an order add/cancel/decrease update from a Crystal `OrdersUpdated`
    /// entry. Reuses the generic `BookUpdate` order variants; the source event
    /// type records which lifecycle action produced it.
    pub fn crystal_order_update(
        instrument: impl Into<InstrumentId>,
        source_event_type: CrystalSourceEventType,
        update: OrderBookUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.book_update.timestamp,
            instrument,
            SourceEventType::Crystal(source_event_type),
        );
        let payload = match source_event_type {
            CrystalSourceEventType::OrderPlaced => {
                MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::BookUpdate(update)))
            }
            CrystalSourceEventType::OrderCanceled => MarketDataUpdatePayload::Order(
                OrderUpdate::Cancel(CancelOrderUpdate::BookUpdate(update)),
            ),
            _ => MarketDataUpdatePayload::Order(OrderUpdate::Change(
                ChangeOrderUpdate::BookUpdate(update),
            )),
        };
        Self::new(header, payload)
    }

    pub fn crystal_maker_order_filled(
        instrument: impl Into<InstrumentId>,
        update: CrystalTradeOrderUpdate,
    ) -> Self {
        let instrument = instrument.into();
        let header = MarketUpdateHeader::new(
            update.order_book_update.book_update.timestamp,
            instrument,
            SourceEventType::Crystal(CrystalSourceEventType::Fill),
        );
        Self::new(
            header,
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Crystal(update)),
        )
    }

    pub fn timestamp(&self) -> Timestamp {
        self.header.timestamp_ns
    }

    /// Restamp the update, header and every timestamp its payload carries, as
    /// if it had been built at `timestamp_ns`. Used to move an on-chain update
    /// from its block time to the time the recorder received the block.
    pub fn set_timestamp(&mut self, timestamp_ns: Timestamp) {
        self.header.timestamp_ns = timestamp_ns;
        let order = |update: &mut OrderBookUpdate| update.book_update.timestamp = timestamp_ns;
        match &mut self.payload {
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)) => {
                snapshot.timestamp = timestamp_ns;
            }
            MarketDataUpdatePayload::Level(LevelUpdate::BookUpdate(update)) => {
                update.timestamp = timestamp_ns;
            }
            MarketDataUpdatePayload::Level(LevelUpdate::MultiLevelBookUpdate(update)) => {
                update.timestamp = timestamp_ns;
                for level in &mut update.updates {
                    level.timestamp = timestamp_ns;
                }
            }
            MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::Kuru(update))) => {
                order(&mut update.order_book_update);
            }
            MarketDataUpdatePayload::Order(OrderUpdate::Cancel(CancelOrderUpdate::Kuru(
                update,
            ))) => {
                order(&mut update.order_book_update);
            }
            MarketDataUpdatePayload::Order(
                OrderUpdate::Add(AddOrderUpdate::BookUpdate(update))
                | OrderUpdate::Change(ChangeOrderUpdate::BookUpdate(update))
                | OrderUpdate::Cancel(CancelOrderUpdate::BookUpdate(update)),
            ) => order(update),
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru(update)) => {
                order(&mut update.order_book_update);
                update.trade_update.timestamp = timestamp_ns;
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru2(update)) => {
                order(&mut update.order_book_update);
                update.trade_update.timestamp = timestamp_ns;
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Perpl(update)) => {
                order(&mut update.order_book_update);
                update.trade_update.timestamp = timestamp_ns;
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Crystal(update)) => {
                order(&mut update.order_book_update);
                update.trade_update.timestamp = timestamp_ns;
            }
            MarketDataUpdatePayload::PublicTrade(PublicTradeUpdate::TradeUpdate(update))
            | MarketDataUpdatePayload::AccountTrade(AccountTradeUpdate::TradeUpdate(update)) => {
                update.timestamp = timestamp_ns;
            }
            MarketDataUpdatePayload::OrderLifecycle(update) => match *update {},
        }
    }

    pub fn instrument(&self) -> &InstrumentId {
        &self.header.instrument
    }

    /// Whether applying this update dispatches a book update to the signal graph.
    pub fn updates_book(&self) -> bool {
        matches!(
            self.payload,
            MarketDataUpdatePayload::Snapshot(_)
                | MarketDataUpdatePayload::Level(_)
                | MarketDataUpdatePayload::Order(_)
                | MarketDataUpdatePayload::TradeOrder(_)
        )
    }

    pub fn as_book_snapshot(&self) -> Option<&BookSnapshot> {
        match &self.payload {
            MarketDataUpdatePayload::Snapshot(SnapshotUpdate::BookSnapshot(snapshot)) => {
                Some(snapshot)
            }
            _ => None,
        }
    }

    /// Whether this is a recorder's book snapshot (the periodic image an
    /// order-by-order recorder writes) rather than a venue snapshot.
    pub fn is_recorder_book_snapshot(&self) -> bool {
        matches!(
            self.header.source_event_type,
            SourceEventType::Generic(GenericSourceEventType::RecorderBookSnapshot)
                | SourceEventType::Kuru(KuruSourceEventType::OrderBookSnapshot)
                | SourceEventType::Kuru2(Kuru2SourceEventType::OrderBookSnapshot)
                | SourceEventType::Perpl(PerplSourceEventType::OrderBookSnapshot)
                | SourceEventType::Crystal(CrystalSourceEventType::OrderBookSnapshot)
        )
    }

    pub fn as_book_update(&self) -> Option<&BookUpdate> {
        match &self.payload {
            MarketDataUpdatePayload::Level(LevelUpdate::BookUpdate(update)) => Some(update),
            MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::Kuru(update))) => {
                Some(&update.order_book_update.book_update)
            }
            MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::BookUpdate(
                update,
            ))) => Some(&update.book_update),
            MarketDataUpdatePayload::Order(OrderUpdate::Change(ChangeOrderUpdate::BookUpdate(
                update,
            ))) => Some(&update.book_update),
            MarketDataUpdatePayload::Order(OrderUpdate::Cancel(CancelOrderUpdate::Kuru(
                update,
            ))) => Some(&update.order_book_update.book_update),
            MarketDataUpdatePayload::Order(OrderUpdate::Cancel(CancelOrderUpdate::BookUpdate(
                update,
            ))) => Some(&update.book_update),
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru(update)) => {
                Some(&update.order_book_update.book_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru2(update)) => {
                Some(&update.order_book_update.book_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Perpl(update)) => {
                Some(&update.order_book_update.book_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Crystal(update)) => {
                Some(&update.order_book_update.book_update)
            }
            _ => None,
        }
    }

    pub fn as_multi_level_book_update(&self) -> Option<&MultiLevelBookUpdate> {
        match &self.payload {
            MarketDataUpdatePayload::Level(LevelUpdate::MultiLevelBookUpdate(update)) => {
                Some(update)
            }
            _ => None,
        }
    }

    pub fn as_order_book_update(&self) -> Option<&OrderBookUpdate> {
        match &self.payload {
            MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::Kuru(update))) => {
                Some(&update.order_book_update)
            }
            MarketDataUpdatePayload::Order(OrderUpdate::Add(AddOrderUpdate::BookUpdate(
                update,
            ))) => Some(update),
            MarketDataUpdatePayload::Order(OrderUpdate::Change(ChangeOrderUpdate::BookUpdate(
                update,
            ))) => Some(update),
            MarketDataUpdatePayload::Order(OrderUpdate::Cancel(CancelOrderUpdate::Kuru(
                update,
            ))) => Some(&update.order_book_update),
            MarketDataUpdatePayload::Order(OrderUpdate::Cancel(CancelOrderUpdate::BookUpdate(
                update,
            ))) => Some(update),
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru(update)) => {
                Some(&update.order_book_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru2(update)) => {
                Some(&update.order_book_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Perpl(update)) => {
                Some(&update.order_book_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Crystal(update)) => {
                Some(&update.order_book_update)
            }
            _ => None,
        }
    }

    /// What this update proves about the rest of an order-by-order book: the
    /// price it traded at, then the order it leaves resting. Every feed and
    /// every order-by-order recorder removes the orders these cross, so a
    /// recorder's snapshot agrees with its consumers' books. See
    /// `Feed::remove_stale_orders`.
    ///
    /// A fill that carries its maker's book change traded at the maker's
    /// resting price, which is what proves the book; its print can differ (a
    /// Perpl fill can print below the bid it fills), and would then remove the
    /// maker's own order. A bare trade has only its print.
    pub fn crossing_evidence(&self) -> [Option<CrossingEvidence>; 2] {
        let order = self.as_order_book_update();
        let traded_at = match &self.payload {
            MarketDataUpdatePayload::TradeOrder(_) => order.map(|order| order.book_update.price),
            _ => self.as_trade_update().map(|trade| trade.price),
        };
        [
            traded_at.map(|price| CrossingEvidence::Trade { price }),
            order.and_then(CrossingEvidence::of_order_update),
        ]
    }

    pub fn as_trade_update(&self) -> Option<&TradeUpdate> {
        match &self.payload {
            MarketDataUpdatePayload::PublicTrade(PublicTradeUpdate::TradeUpdate(update)) => {
                Some(update)
            }
            MarketDataUpdatePayload::AccountTrade(AccountTradeUpdate::TradeUpdate(update)) => {
                Some(update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru(update)) => {
                Some(&update.trade_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Kuru2(update)) => {
                Some(&update.trade_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Perpl(update)) => {
                Some(&update.trade_update)
            }
            MarketDataUpdatePayload::TradeOrder(TradeOrderUpdate::Crystal(update)) => {
                Some(&update.trade_update)
            }
            _ => None,
        }
    }
}

/// A collection of [`MarketDataUpdate`]s that share a single timestamp.
///
/// Historical parsers look ahead in the Avro stream and bundle all rows with the same timestamp
/// into one packet. Consumers apply every update in order, then trigger end-of-packet signal
/// processing exactly once per packet.
#[derive(Clone, Debug, PartialEq)]
pub struct MarketDataPacket {
    updates: Vec<MarketDataUpdate>,
}

impl MarketDataPacket {
    /// Build a packet from a non-empty list of updates that share a timestamp.
    pub fn new(updates: Vec<MarketDataUpdate>) -> Self {
        assert!(
            !updates.is_empty(),
            "MarketDataPacket requires at least one update"
        );
        let timestamp = updates[0].timestamp();
        assert!(
            updates.iter().all(|update| update.timestamp() == timestamp),
            "MarketDataPacket updates must share a timestamp"
        );
        Self { updates }
    }

    pub fn single(update: MarketDataUpdate) -> Self {
        Self {
            updates: vec![update],
        }
    }

    pub fn book_snapshot(snapshot: BookSnapshot) -> Self {
        Self::single(MarketDataUpdate::book_snapshot(snapshot))
    }

    pub fn book_update(instrument: impl Into<InstrumentId>, update: BookUpdate) -> Self {
        Self::single(MarketDataUpdate::book_update(instrument, update))
    }

    pub fn multi_level_book_update(
        instrument: impl Into<InstrumentId>,
        update: MultiLevelBookUpdate,
    ) -> Self {
        Self::single(MarketDataUpdate::multi_level_book_update(
            instrument, update,
        ))
    }

    pub fn trade_update(instrument: impl Into<InstrumentId>, update: TradeUpdate) -> Self {
        Self::single(MarketDataUpdate::trade_update(instrument, update))
    }

    pub fn timestamp(&self) -> Timestamp {
        self.updates[0].timestamp()
    }

    pub fn instrument(&self) -> &InstrumentId {
        self.updates[0].instrument()
    }

    pub fn updates(&self) -> &[MarketDataUpdate] {
        &self.updates
    }

    pub fn into_updates(self) -> Vec<MarketDataUpdate> {
        self.updates
    }

    pub fn len(&self) -> usize {
        self.updates.len()
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    /// Whether any update in this packet updates `instrument`'s book.
    pub fn updates_book_for(&self, instrument: &InstrumentId) -> bool {
        self.updates
            .iter()
            .any(|update| update.instrument() == instrument && update.updates_book())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instrument_is_order_by_order_matches_every_venue() {
        for venue in [
            "BINANCE",
            "BITGET",
            "BYBIT",
            "CDC",
            "COINBASE",
            "GATE",
            "HYPERLIQUID",
            "KRAKEN",
            "KUCOIN",
            "KURU1",
            "KURU2",
            "LIGHTER",
            "OKX",
            "PERPL",
            "CRYSTAL",
            "HELLOTRADE",
            "UPBIT",
            "DB",
            "OTHER",
        ] {
            let instrument = InstrumentId::from(format!("{venue}.TEST").as_str());
            assert_eq!(
                SourceExchange::instrument_is_order_by_order(&instrument),
                SourceExchange::from_instrument(&instrument).is_order_by_order(),
                "{venue}"
            );
        }
        for full in [
            "DB.EQUSM.SPY",
            "XNAS.DBCMBP1.SPY",
            "XNAS.DBMBP10.SPY",
            "XNAS.DBMBO.SPY",
            "ARCX.DBMBP10.SPY",
            "ARCX.DBMBO.SPY",
            "BATS.DBMBP10.SPY",
            "BATS.DBMBO.SPY",
            "XNYS.DBMBP10.SPY",
            "XNYS.DBMBO.SPY",
            "IEXG.DBMBP1.SPY",
            "EDGX.DBMBP10.SPY",
            "EDGX.DBMBO.SPY",
        ] {
            let instrument = InstrumentId::from(full);
            assert_eq!(
                SourceExchange::instrument_is_order_by_order(&instrument),
                SourceExchange::from_instrument(&instrument).is_order_by_order(),
                "{full}"
            );
        }
    }

    #[test]
    fn databento_mbo_is_order_by_order_and_waits_for_a_snapshot() {
        for (mbo_instrument, expected_venue) in [
            ("XNAS.DBMBO.SPY", "XNAS"),
            ("ARCX.DBMBO.SPY", "ARCX"),
            ("BATS.DBMBO.SPY", "BATS"),
            ("XNYS.DBMBO.SPY", "XNYS"),
            ("EDGX.DBMBO.SPY", "EDGX"),
        ] {
            let mbo = exchange(mbo_instrument);
            assert_eq!(
                mbo,
                SourceExchange::DatabentoMbo(expected_venue.to_owned()),
                "{mbo_instrument}"
            );
            assert!(!mbo.is_onchain());
            assert!(mbo.is_order_by_order());
            assert!(!mbo.caps_book_depth());
            assert!(mbo.feed_waits_for_a_snapshot());
            assert!(!mbo.trades_lead_the_book());
        }

        for (level_instrument, expected_venue) in [
            ("DB.EQUSM.SPY", "DB"),
            ("XNAS.DBCMBP1.SPY", "XNAS"),
            ("XNAS.DBMBP10.SPY", "XNAS"),
            ("XNAS.DBMBO.", "XNAS"),
            ("ARCX.DBMBP10.SPY", "ARCX"),
            ("BATS.DBMBP10.SPY", "BATS"),
            ("XNYS.DBMBP10.SPY", "XNYS"),
            ("IEXG.DBMBP1.SPY", "IEXG"),
            ("EDGX.DBMBP10.SPY", "EDGX"),
        ] {
            let mbp = exchange(level_instrument);
            assert_eq!(
                mbp,
                SourceExchange::Other(expected_venue.to_owned()),
                "{level_instrument}"
            );
            assert!(!mbp.is_order_by_order());
            assert!(!mbp.feed_waits_for_a_snapshot());
        }
    }

    fn exchange(instrument: &str) -> SourceExchange {
        SourceExchange::from_instrument(&InstrumentId::from(instrument))
    }

    /// Every venue question is a `match` over the enum, so a venue added to
    /// it has to answer all of them. These pin the answers that are easy to
    /// get wrong from the venue's name alone.
    #[test]
    fn hyperliquid_sends_levels_but_is_not_capped() {
        let hyperliquid = exchange("HYPERLIQUID.MONUSDCP");
        assert!(!hyperliquid.is_order_by_order());
        assert!(!hyperliquid.caps_book_depth());
        assert!(!hyperliquid.trades_lead_the_book());
    }

    /// Coinbase and Binance are both capped but split on leading trades, so
    /// neither question follows from the other.
    #[test]
    fn coinbase_and_binance_are_capped_but_split_on_leading_trades() {
        let coinbase = exchange("COINBASE.ETHUSD");
        let binance = exchange("BINANCE.MONUSDTP");
        assert!(coinbase.caps_book_depth());
        assert!(binance.caps_book_depth());
        assert!(!coinbase.trades_lead_the_book());
        assert!(binance.trades_lead_the_book());
    }

    /// A venue this build has no variant for answers no to everything: it
    /// gets the handling that assumes least about what it sends.
    #[test]
    fn an_unknown_venue_answers_no_to_every_question() {
        let unknown = exchange("NEWVENUE.MONUSD");
        assert_eq!(unknown, SourceExchange::Other("NEWVENUE".to_owned()));
        assert!(!unknown.is_onchain());
        assert!(!unknown.is_order_by_order());
        assert!(!unknown.caps_book_depth());
        assert!(!unknown.trades_lead_the_book());
    }

    /// HelloTrade sends a shallow book image of aggregate levels, so it is
    /// not capped, but its trades lead the next image.
    #[test]
    fn hellotrade_sends_levels_and_is_not_capped_but_trades_lead() {
        let hellotrade = exchange("HELLOTRADE.BTCUSDCP");
        assert_eq!(hellotrade, SourceExchange::HelloTrade);
        assert!(!hellotrade.is_onchain());
        assert!(!hellotrade.is_order_by_order());
        assert!(!hellotrade.caps_book_depth());
        assert!(hellotrade.trades_lead_the_book());
    }

    #[test]
    fn an_onchain_venue_is_order_by_order() {
        for instrument in ["KURU1.MONUSDC", "KURU2.WETHUSDC", "PERPL.MONAUSDP"] {
            let exchange = exchange(instrument);
            assert!(exchange.is_onchain(), "{instrument}");
            assert!(exchange.is_order_by_order(), "{instrument}");
            assert!(!exchange.caps_book_depth(), "{instrument}");
        }
    }

    #[test]
    fn gate_is_capped_waits_for_snapshot_and_does_not_clean_book_on_trades() {
        for instrument in ["GATE.BTCUSDT", "GATE.BTCUSDTP"] {
            let gate = exchange(instrument);
            assert_eq!(gate, SourceExchange::Gate);
            assert!(!gate.is_onchain());
            assert!(!gate.is_order_by_order());
            assert!(gate.caps_book_depth());
            assert!(gate.feed_waits_for_a_snapshot());
            assert!(!gate.trades_lead_the_book());
        }
    }

    #[test]
    fn bitget_is_capped_waits_for_snapshot_and_cleans_book_on_trades() {
        for instrument in ["BITGET.BTCUSDT", "BITGET.BTCUSDTP"] {
            let bitget = exchange(instrument);
            assert_eq!(bitget, SourceExchange::Bitget);
            assert!(!bitget.is_onchain());
            assert!(!bitget.is_order_by_order());
            assert!(bitget.caps_book_depth());
            assert!(bitget.feed_waits_for_a_snapshot());
            assert!(bitget.trades_lead_the_book());
        }
    }

    #[test]
    fn kucoin_is_capped_waits_for_snapshot_and_does_not_clean_book_on_trades() {
        for instrument in ["KUCOIN.BTCUSDT", "KUCOIN.BTCUSDTP"] {
            let kucoin = exchange(instrument);
            assert_eq!(kucoin, SourceExchange::Kucoin);
            assert!(!kucoin.is_onchain());
            assert!(!kucoin.is_order_by_order());
            assert!(kucoin.caps_book_depth());
            assert!(kucoin.feed_waits_for_a_snapshot());
            assert!(!kucoin.trades_lead_the_book());
        }
    }

    #[test]
    fn cdc_is_capped_waits_for_snapshot_and_cleans_book_on_trades() {
        for instrument in ["CDC.BTCUSD", "CDC.BTCUSDP"] {
            let cdc = exchange(instrument);
            assert_eq!(cdc, SourceExchange::Cdc);
            assert!(!cdc.is_onchain());
            assert!(!cdc.is_order_by_order());
            assert!(cdc.caps_book_depth());
            assert!(cdc.feed_waits_for_a_snapshot());
            assert!(cdc.trades_lead_the_book());
        }
    }
}
