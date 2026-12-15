use monte_core::{Side, strategy_telemetry::QuoteBreakdown};

use super::Quoter;
use crate::ActorContext;

impl Quoter {
    pub(super) fn explain_quote(
        &self,
        ctx: &ActorContext,
        side: Side,
        price: f64,
    ) -> Option<QuoteBreakdown> {
        let bid = ctx.book.best_bid()?.price;
        let ask = ctx.book.best_ask()?.price;
        if !(0.0 < bid && bid <= ask && ask.is_finite()) {
            return None;
        }
        let midpoint = bid + (ask - bid) * 0.5;
        let fair_value = ctx.side_fair_value_number(side)?;
        let shifted_fair_value = self.shifted_fair_value(fair_value);
        let edges = self.quote_edges(ctx)?;
        let (direction, edge_bps) = match side {
            Side::Buy => (-1.0, edges.edges.buy_edge_bps),
            Side::Sell => (1.0, edges.edges.sell_edge_bps),
        };
        let raw_price = Self::raw_quote_price(side, shifted_fair_value, edge_bps);
        let grid = self.price_grid(ctx);
        let rounded_price = Self::rounded_quote_price(side, raw_price, grid);
        let (post_only_price, ladder_price) = if self.num_levels == 1 {
            let final_price = self
                .exit_price_bound(ctx, side, grid, rounded_price)
                .unwrap_or(rounded_price);
            // A single-level submit must match the price calculated for it.
            if self.guarded_price(ctx, side, final_price) != price {
                return None;
            }
            (final_price, final_price)
        } else {
            (rounded_price, price)
        };
        let bps = |price_delta: f64| (price_delta / midpoint) * 10_000.0;
        let edge_contribution = |edge| direction * (shifted_fair_value / midpoint) * edge;
        let [
            local_skew_bps,
            local_widen_bps,
            global_skew_bps,
            global_widen_bps,
        ] = edges.adjustments(side).map(edge_contribution);
        Some(QuoteBreakdown {
            midpoint,
            fair_value,
            fair_value_bps: bps(fair_value - midpoint),
            fair_mid_offset_bps: bps(shifted_fair_value - fair_value),
            half_spread_bps: edge_contribution(self.params.baseline_edge_bps),
            local_skew_bps,
            local_widen_bps,
            global_skew_bps,
            global_widen_bps,
            price_grid_bps: bps(rounded_price - raw_price),
            post_only_bps: bps(post_only_price - rounded_price),
            ladder_bps: bps(ladder_price - post_only_price),
            aster_guard_bps: bps(price - ladder_price),
        })
    }
}
