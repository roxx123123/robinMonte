//! What each venue's order entry supports, in one table.
//!
//! Live config validation, the order manager, the strategy runtime, and the
//! strategy simulation's exchange simulator all read these rules from here,
//! so a strategy that simulates also passes live validation and behaves in
//! simulation as its venue lets it behave live.

use crate::InstrumentId;

/// Two price/quantity transitions on one exchange ID. Only strictly defensive
/// changes with non-increasing size can overlap. Inputs are on the venue grid.
pub fn aster_outward_chain(
    side: crate::Side,
    confirmed: (f64, f64),
    pending: (f64, f64),
    target: (f64, f64),
) -> bool {
    let valid = |(p, q): (f64, f64)| p.is_finite() && q.is_finite() && p > 0.0 && q > 0.0;
    valid(confirmed) && valid(pending) && valid(target)
        && confirmed.1 >= pending.1 && pending.1 >= target.1
        && match side {
            crate::Side::Buy => confirmed.0 > pending.0 && pending.0 > target.0,
            crate::Side::Sell => confirmed.0 < pending.0 && pending.0 < target.0,
        }
}

/// Whether a Quoter can reprice with an amend (`price_change_mode: amend`):
/// one request that cancels the resting order and rests a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmendSupport {
    /// No native amend. Sent as a cancel and a separate submit, an amend of
    /// an order that has just filled would still rest the new order.
    Unsupported,
    /// Only for a post-only order (KURU2: one in-place `replaceBySlotPacked`).
    PostOnlyOnly,
    Supported,
}

/// Whether an amend can be sent while an earlier amend of the same order is
/// still unanswered, naming the order the earlier one creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmendPipelining {
    /// Two outstanding changes on a stable venue ID, confirmed by the private stream.
    Two,
    /// The order manager waits for each amend's answer before sending another.
    None,
    /// The venue applies an amend to whichever order holds the named client
    /// order ID when it arrives, but may apply amends sent together out of
    /// order (Hyperliquid, measured on testnet). With a new client order ID per
    /// order, an amend that overtakes the one it names finds no order and is
    /// refused, rather than leaving an older price resting. The simulator
    /// applies them in the order sent.
    Unordered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VenueCapabilities {
    /// Whether the adapter names each order by an ID it assigns before
    /// sending it (a client order ID: Crystal's cloid, HelloTrade's trader
    /// order ID, Hyperliquid's cloid), and the venue takes cancels and amends
    /// by that ID. Elsewhere orders are named by an ID only the venue's ack
    /// provides. An adapter on a venue marked `true` must set the ID on every
    /// order, since the strategy relies on it:
    ///
    /// - an order can be cancelled before its ack ([`Self::cancels_before_ack`]);
    /// - with [`AmendPipelining`], an amend can name the new order of an
    ///   unanswered amend, which keeps the same ID
    ///   ([`Self::pipelines_amends`]).
    ///
    /// KURU2's `bytes32 clientOrderId` does not count: it is one value per
    /// call, for log correlation, and cancels name the book's order ID.
    pub client_order_ids: bool,
    pub amend: AmendSupport,
    /// When an amend's new order is refused (a post-only order that would
    /// cross), whether the old order stays resting. `false` means the venue
    /// cancels the old order anyway.
    pub rejected_amend_keeps_parent: bool,
    pub amend_pipelining: AmendPipelining,
    /// Whether the venue refuses resting orders that could take liquidity, so
    /// a Quoter must be post-only.
    pub requires_post_only: bool,
    /// Whether each fill reports the fee it paid. Where it does not
    /// (HelloTrade), the adapter charges each fill configured fees, and only
    /// there may a live config set them.
    pub fills_report_fees: bool,
    /// Whether the adapter can cancel every order the account rests on an
    /// instrument with one request the venue applies to whatever rests there
    /// when it arrives (HelloTrade's `cancelAll`). A graceful shutdown then
    /// sends that instead of a cancel per order, so it also catches an order
    /// the strategy does not know of. Each order still ends with its own event.
    ///
    /// Setting this alone changes nothing a venue sends: without the steps
    /// below, `ExecutionVenue::cancel_all` falls back to a cancel per order,
    /// silently. To give a venue a cancel-all:
    ///
    /// - Send it from the adapter. A worker venue handles
    ///   `WorkerCommand::CancelAll` in its session (and its recovery) by
    ///   sending the native request instead of splitting it into cancels;
    ///   any other venue overrides `ExecutionVenue::cancel_all`.
    /// - Mark each order it covers as having a cancel requested in the
    ///   venue's order state (HelloTrade's `cancel_all_of`), so its report
    ///   ends it as `CancelAccepted`, not an unrequested `Expired`. An order
    ///   whose placement is unanswered may need its own cancel, as there.
    /// - End every order with its own event. Where the venue's reply only
    ///   counts what it cancelled, the adapter must produce the per-order
    ///   events itself. Pin the venue's behavior with a live test, as
    ///   HelloTrade's `live_deployment_reports_each_order_a_cancel_all_removes`.
    /// - Make every `ExecutionVenue` wrapper pass `cancel_all` on, as
    ///   `GuardedExecutionVenue` and `KuruLiveSafetyVenue` do; one that does
    ///   not falls back to a cancel per order.
    /// - Scope it to the instrument. A venue whose only cancel-all spans the
    ///   account would also take the account's orders on other instruments.
    pub cancel_all: bool,
    /// Whether a cancellation can be sent again before the order ends.
    pub repeats_pending_cancel: bool,
    /// Whether reduce-only orders are exempt from the minimum notional.
    pub reduce_only_skips_min_notional: bool,
}

impl VenueCapabilities {
    /// Whether a Quoter with this `post_only` may use `price_change_mode: amend`.
    pub fn allows_amend(&self, post_only: bool) -> bool {
        match self.amend {
            AmendSupport::Unsupported => false,
            AmendSupport::PostOnlyOnly => post_only,
            AmendSupport::Supported => true,
        }
    }

    /// Whether an order the venue has not acknowledged can be cancelled.
    pub fn cancels_before_ack(&self) -> bool {
        self.client_order_ids
    }

    /// Whether an order whose own amend is unanswered can be amended again:
    /// the venue takes amends, names orders by client order ID, and applies
    /// an amend to whichever order holds that ID.
    pub fn pipelines_amends(&self) -> bool {
        self.client_order_ids
            && self.amend != AmendSupport::Unsupported
            && self.amend_pipelining != AmendPipelining::None
    }
}

/// Venues without an order adapter: no live rule to follow, so the simulator
/// keeps its general behavior.
const NO_ADAPTER: VenueCapabilities = VenueCapabilities {
    client_order_ids: true,
    amend: AmendSupport::Supported,
    rejected_amend_keeps_parent: true,
    amend_pipelining: AmendPipelining::None,
    requires_post_only: false,
    fills_report_fees: true,
    cancel_all: false,
    repeats_pending_cancel: false,
    reduce_only_skips_min_notional: false,
};

/// The rules of `venue`, a venue ID as instrument IDs spell it (`KURU2`,
/// `HYPERLIQUID`). A renamed venue's old name reads as its new one.
pub fn venue_capabilities(venue: &str) -> VenueCapabilities {
    let venue = crate::RENAMED_VENUES
        .iter()
        .find(|(old, _)| *old == venue)
        .map_or(venue, |(_, new)| new);
    match venue {
        // Kuru's first protocol (retired) cancelled by the book's order ID,
        // and its adapter had no amend.
        "KURU1" => VenueCapabilities {
            client_order_ids: false,
            amend: AmendSupport::Unsupported,
            ..NO_ADAPTER
        },
        // KURU2 cancels by the book's order ID, which only the ack provides. A
        // post-only reprice is one in-place `replaceBySlotPacked` op; when its
        // new order would cross, the op still deletes the old order and rests
        // nothing (pinned by the adapter's
        // `an_in_place_post_only_that_would_cross_still_cancels_the_old_order`).
        // Relay's `wallet.execute_cancel_all` is opt-in per deployment and
        // answers only `BROADCAST`, so no cancel-all: cancels go as packed ops.
        "KURU2" => VenueCapabilities {
            client_order_ids: false,
            amend: AmendSupport::PostOnlyOnly,
            rejected_amend_keeps_parent: false,
            ..NO_ADAPTER
        },
        // `replaceOrder` keeps the parent's cloid, assigned before sending. No
        // cancel-all: `batchOrders` takes a cancel action per order.
        "CRYSTAL" => VenueCapabilities {
            requires_post_only: true,
            ..NO_ADAPTER
        },
        // `Change` names the exchange's order ID, which only the ack provides.
        // No cancel-all: `execOrders` takes a `Cancel` per order.
        "PERPL" => VenueCapabilities {
            client_order_ids: false,
            requires_post_only: true,
            ..NO_ADAPTER
        },
        // The trader order ID is assigned before sending; no amend. A signed
        // `cancelAll` with `targetScope` `Instrument` cancels the instrument,
        // and each order it removes gets its own `Cancelled` report (measured
        // on mainnet by `live_deployment_reports_each_order_a_cancel_all_removes`).
        // Execution reports carry no fee.
        "HELLOTRADE" => VenueCapabilities {
            amend: AmendSupport::Unsupported,
            fills_report_fees: false,
            cancel_all: true,
            ..NO_ADAPTER
        },
        // Orders are named by client order ID (cloid), assigned before
        // sending, and cancelled by it. An amend names the old order by cloid
        // and gives the new one its own, so it finds the order an earlier
        // unanswered amend created; one that overtakes the amend it names is
        // refused rather than misapplied. A post-only replacement that would
        // cross cancels the old order and rests nothing (measured on testnet).
        // No cancel-all: `cancel` and `cancelByCloid` name each order, and
        // `scheduleCancel` is a dead man's switch, not an immediate cancel.
        "HYPERLIQUID" => VenueCapabilities {
            rejected_amend_keeps_parent: false,
            amend_pipelining: AmendPipelining::Unordered,
            ..NO_ADAPTER
        },
        // Orders are named by client order index, assigned before sending;
        // cancels take it (docs.lighter.xyz, Signing Transactions: "Cancel
        // and amend accept either your client_order_index or the
        // exchange-assigned order_index"), and the API key's transactions run
        // in nonce order, so a cancel can follow its order before the ack.
        // The adapter sends no amend: `AmendOrder` keeps the order's index
        // rather than giving the new order its own, and on a Standard account
        // it waits out the same 300 ms as a cancel. Resting orders need not be
        // post-only. Each trade carries its maker or taker fee rate (in
        // millionths), which the adapter charges. `CancelAllOrders` scoped to
        // the market cancels whatever rests there, and Lighter reports each
        // order it removes as `canceled` (pinned on mainnet by
        // `live_venue_reports_each_order_a_cancel_all_removes`).
        "LIGHTER" => VenueCapabilities {
            amend: AmendSupport::Unsupported,
            cancel_all: true,
            ..NO_ADAPTER
        },
        // Orders are named by `cl_ord_id` (32-char hex Short UUID), assigned
        // before sending, and cancelled by it on WS v2 `cancel_order` and REST
        // `CancelOrder` (docs.kraken.com, Spot WebSocket v2). The adapter sends
        // no amend: `amend_order` edits in place under the same order ID and
        // total quantity, while `edit_order` cancels and creates a new order by
        // Kraken's `order_id` only. Resting orders need not be post-only. Each
        // trade on the `executions` channel reports its fee in quote currency
        // (every order sets `fee_preference` to `quote`). No cancel-all:
        // Kraken's `cancel_all` spans the entire account rather than one pair.
        "KRAKEN" => VenueCapabilities {
            amend: AmendSupport::Unsupported,
            ..NO_ADAPTER
        },
        // Orders are named by client order ID (`clOrdId`, up to 32
        // alphanumeric characters), assigned before sending, and cancelled or
        // amended by it. `batch-amend-orders` with `cxlOnFail: false` amends
        // an order in place (keeping its `ordId` and `clOrdId`) and leaves it
        // resting when the amend is refused (OKX v5 API docs). Because
        // `clOrdId` stays the same, amends are not pipelined. Resting orders
        // need not be post-only. Each fill reports its fee (`fillFee` /
        // `fee`). No cancel-all for spot or swap: `mass-cancel` is options-only
        // and `cancel-all-after` is a dead man's switch, so cancels go as
        // `batch-cancel-orders` in chunks of 20.
        "OKX" => VenueCapabilities {
            client_order_ids: true,
            amend: AmendSupport::Supported,
            rejected_amend_keeps_parent: true,
            amend_pipelining: AmendPipelining::None,
            requires_post_only: false,
            fills_report_fees: true,
            cancel_all: false,
            repeats_pending_cancel: false,
            reduce_only_skips_min_notional: false,
        },
        // Established from Binance Spot and USD-M Futures API documentation;
        // `rejected_amend_keeps_parent: false` was measured on USD-M testnet,
        // where a crossing `GTX` amend cancels the order (Spot's is from the
        // docs: `STOP_ON_FAILURE` cancels before placing). Orders carry a client
        // order ID (`newClientOrderId`) assigned before sending, and cancels and
        // amends name it (`origClientOrderId`). Spot amends via
        // `order.cancelReplace` (`STOP_ON_FAILURE`) and USD-M perps via
        // `order.modify`; on both, a post-only replacement that would cross
        // (`LIMIT_MAKER` / `GTX`) cancels the old order and rests nothing.
        // Resting orders need not be post-only. Every fill reports its
        // commission and commission asset. Both Spot (`openOrders.cancelAll`)
        // and USD-M perps (`DELETE /fapi/v1/allOpenOrders`) cancel every open
        // order on one symbol and emit a cancel report for each.
        "BINANCE" => VenueCapabilities {
            rejected_amend_keeps_parent: false,
            cancel_all: true,
            ..NO_ADAPTER
        },
        // Futures V3 uses newClientOrderId and origClientOrderId. The adapter
        // sends only maker GTX orders and reads their fees from the private stream.
        "ASTER" => VenueCapabilities {
            amend_pipelining: AmendPipelining::Two,
            repeats_pending_cancel: true,
            amend: AmendSupport::PostOnlyOnly,
            requires_post_only: true,
            // Futures V3 MIN_NOTIONAL explicitly exempts reduce-only orders.
            reduce_only_skips_min_notional: true,
            ..NO_ADAPTER
        },
        // Orders are named by `orderLinkId`, assigned before sending, and
        // cancels take it (bybit-exchange.github.io/docs/v5/order/cancel-order).
        // The adapter sends no amend: `order.amend` mutates the order in
        // place without assigning a new client order ID and answers
        // asynchronously. Resting orders need not be post-only. UTA fills
        // report `execFee` and `feeCurrency`. `POST /v5/order/cancel-all`
        // scoped by `category` and `symbol` cancels everything resting on the
        // market, and the private `order` stream reports each removed order.
        "BYBIT" => VenueCapabilities {
            amend: AmendSupport::Unsupported,
            cancel_all: true,
            ..NO_ADAPTER
        },
        // Established from Coinbase Advanced Trade API docs
        // (docs.cdp.coinbase.com): `POST /api/v3/brokerage/orders/batch_cancel`
        // takes exchange `order_ids`, not `client_order_id`; `orders/edit`
        // mutates in place under the same `order_id` with total-including-filled
        // size so the adapter sends no amend; `limit_limit_gtc` takes
        // `post_only: false` and `sor_limit_ioc` crosses, so resting orders need
        // not be post-only; `user` WebSocket `orders[]` and REST order records
        // report `total_fees` in quote currency; and there is no scoped
        // cancel-all endpoint (`batch_cancel` names each order ID).
        "COINBASE" => VenueCapabilities {
            client_order_ids: false,
            amend: AmendSupport::Unsupported,
            ..NO_ADAPTER
        },
        // Uniswap v3 and v4 on Monad trade through the owner-only
        // `MonteClmmExecutor` contract: each order is assigned a `u64` cloid
        // before sending, resting limit orders are single-sided concentrated-
        // liquidity positions that must sit outside the current tick
        // (`requires_post_only: true`), `replaceLimit` atomically burns and
        // mints (reverting and keeping the parent if the new range crosses),
        // swaps and burns report exact fees/rebates, and `cancelAll` cancels
        // every active position on the pool in one transaction.
        "UNIV3" | "UNIV4" => VenueCapabilities {
            requires_post_only: true,
            cancel_all: true,
            ..NO_ADAPTER
        },
        _ => NO_ADAPTER,
    }
}

/// [`venue_capabilities`] for the venue of `instrument`.
pub fn venue_capabilities_for_instrument(instrument: &InstrumentId) -> VenueCapabilities {
    let venue = instrument
        .as_str()
        .split_once('.')
        .map_or(instrument.as_str(), |(venue, _)| venue);
    venue_capabilities(venue)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins every venue with an order adapter.
    #[test]
    fn each_venue_has_its_rules() {
        let table = [
            (
                "KURU1",
                false,
                AmendSupport::Unsupported,
                true,
                AmendPipelining::None,
                false,
                true,
                false,
            ),
            (
                "KURU2",
                false,
                AmendSupport::PostOnlyOnly,
                false,
                AmendPipelining::None,
                false,
                true,
                false,
            ),
            (
                "CRYSTAL",
                true,
                AmendSupport::Supported,
                true,
                AmendPipelining::None,
                true,
                true,
                false,
            ),
            (
                "PERPL",
                false,
                AmendSupport::Supported,
                true,
                AmendPipelining::None,
                true,
                true,
                false,
            ),
            (
                "HELLOTRADE",
                true,
                AmendSupport::Unsupported,
                true,
                AmendPipelining::None,
                false,
                false,
                true,
            ),
            (
                "HYPERLIQUID",
                true,
                AmendSupport::Supported,
                false,
                AmendPipelining::Unordered,
                false,
                true,
                false,
            ),
            (
                "LIGHTER",
                true,
                AmendSupport::Unsupported,
                true,
                AmendPipelining::None,
                false,
                true,
                true,
            ),
            (
                "KRAKEN",
                true,
                AmendSupport::Unsupported,
                true,
                AmendPipelining::None,
                false,
                true,
                false,
            ),
            (
                "OKX",
                true,
                AmendSupport::Supported,
                true,
                AmendPipelining::None,
                false,
                true,
                false,
            ),
            (
                "BYBIT",
                true,
                AmendSupport::Unsupported,
                true,
                AmendPipelining::None,
                false,
                true,
                true,
            ),
            (
                "COINBASE",
                false,
                AmendSupport::Unsupported,
                true,
                AmendPipelining::None,
                false,
                true,
                false,
            ),
            (
                "BINANCE",
                true,
                AmendSupport::Supported,
                false,
                AmendPipelining::None,
                false,
                true,
                true,
            ),
            (
                "ASTER",
                true,
                AmendSupport::PostOnlyOnly,
                true,
                AmendPipelining::Two,
                true,
                true,
                false,
            ),
            (
                "UNIV3",
                true,
                AmendSupport::Supported,
                true,
                AmendPipelining::None,
                true,
                true,
                true,
            ),
            (
                "UNIV4",
                true,
                AmendSupport::Supported,
                true,
                AmendPipelining::None,
                true,
                true,
                true,
            ),
        ];
        for (
            venue,
            client_order_ids,
            amend,
            keeps_parent,
            pipelining,
            post_only,
            reports_fees,
            cancel_all,
        ) in table
        {
            assert_eq!(
                venue_capabilities(venue),
                VenueCapabilities {
                    client_order_ids,
                    amend,
                    rejected_amend_keeps_parent: keeps_parent,
                    amend_pipelining: pipelining,
                    requires_post_only: post_only,
                    fills_report_fees: reports_fees,
                    cancel_all,
                    repeats_pending_cancel: venue == "ASTER",
                    reduce_only_skips_min_notional: venue == "ASTER",
                },
                "{venue}"
            );
        }
    }

    #[test]
    fn reads_an_instrument_and_a_renamed_venue() {
        assert_eq!(
            venue_capabilities_for_instrument(&InstrumentId::from("KURU.MONUSDC")),
            venue_capabilities("KURU1")
        );
        assert_eq!(
            venue_capabilities_for_instrument(&InstrumentId::from("HYPERLIQUID.XYZ.TSLAUSDCP")),
            venue_capabilities("HYPERLIQUID")
        );
    }

    #[test]
    fn amend_and_pipelining_follow_the_venue() {
        assert!(!venue_capabilities("KURU2").allows_amend(false));
        assert!(venue_capabilities("KURU2").allows_amend(true));
        assert!(!venue_capabilities("HELLOTRADE").allows_amend(true));
        assert!(!venue_capabilities("LIGHTER").allows_amend(true));
        assert!(venue_capabilities("LIGHTER").cancels_before_ack());
        assert!(!venue_capabilities("KRAKEN").allows_amend(true));
        assert!(venue_capabilities("KRAKEN").cancels_before_ack());
        assert!(venue_capabilities("HYPERLIQUID").allows_amend(true));
        assert!(venue_capabilities("HYPERLIQUID").pipelines_amends());
        // Pipelining needs amends.
        assert!(
            !VenueCapabilities {
                amend: AmendSupport::Unsupported,
                ..venue_capabilities("HYPERLIQUID")
            }
            .pipelines_amends()
        );
        assert!(!venue_capabilities("CRYSTAL").pipelines_amends());
    }
}
