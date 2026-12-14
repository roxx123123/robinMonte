//! Cross-venue quote valuation. A missing value withdraws both quote sides.
use super::*;
use crate::{GUARD_INTERVAL_NS, required_f64_param};
const SECOND: u64 = 1_000_000_000;

struct Guard {
    id: SignalId,
    instruments: [InstrumentId; 2],
    ages: [u64; 2],
    last: [Option<u64>; 2],
    prices: [Option<f64>; 2],
    reference_top: Option<(f64, f64)>,
    verified: u64,
    paused: bool,
    bids: Vec<Level>,
    asks: Vec<Level>,
    alpha: f64,
    decay: f64,
    abs_limit: f64,
    innovation_limit: f64,
    fv_limit: f64,
    warmup: u64,
    samples: u64,
    last_second: Option<u64>,
    basis: Option<f64>,
    value: SignalValue,
    valid: bool,
}

pub(crate) fn build(config: &SignalConfig) -> Result<Box<dyn Signal>, BuildError> {
    let bad = |key: &str| BuildError::InvalidField {
        signal: config.id.clone(),
        field: key.into(),
        message: "invalid guarded reference parameter".into(),
    };
    let number = |key: &str, min: f64, max: f64, integer: bool| {
        let v = required_f64_param(config, key)?;
        if !(min..=max).contains(&v) || (integer && v.fract() != 0.) {
            return Err(bad(key));
        }
        Ok(v)
    };
    let instrument: InstrumentId = required_string_param(config, "instrument")?.into();
    let reference: InstrumentId = required_string_param(config, "reference")?.into();
    if instrument == reference
        || instrument.as_str().trim().is_empty()
        || reference.as_str().trim().is_empty()
    {
        return Err(bad("reference"));
    }
    Ok(Box::new(Guard {
        id: required_id(config)?,
        instruments: [instrument, reference],
        ages: [
            number("max_local_age_ms", 100., 60000., true)? as u64 * 1_000_000,
            number("max_reference_age_ms", 100., 60000., true)? as u64 * 1_000_000,
        ],
        alpha: number("alpha", 0., 1., false)?,
        decay: 2. / (number("span", 2., 86400., false)? + 1.),
        abs_limit: number("max_abs_basis_bps", f64::MIN_POSITIVE, 10000., false)?,
        innovation_limit: number("max_basis_deviation_bps", f64::MIN_POSITIVE, 10000., false)?,
        fv_limit: number("max_fv_deviation_bps", f64::MIN_POSITIVE, 10000., false)?,
        warmup: number("basis_warmup_seconds", 1., 86400., true)? as u64,
        bids: vec![],
        asks: vec![],
        last: [None; 2],
        prices: [None; 2],
        reference_top: None,
        verified: 0,
        paused: false,
        samples: 0,
        last_second: None,
        basis: None,
        value: SignalValue::default(),
        valid: false,
    }))
}

impl Guard {
    fn external(&mut self, ctx: &SignalContext) {
        let own = ctx.own_resting_orders(&self.instruments[0]);
        self.prices[0] = price(
            best_without_own(&self.bids, Side::Buy, own),
            best_without_own(&self.asks, Side::Sell, own),
            0.,
        );
    }
    fn reset(&mut self) -> SignalUpdate {
        self.samples = 0;
        self.basis = None;
        self.paused = false;
        self.set_number_and_validity(None)
    }

    fn check_inputs(&mut self, ctx: &SignalContext) -> Option<SignalUpdate> {
        let now = ctx.now_ns();
        let [Some(local), Some(reference)] = self.last else {
            return Some(self.reset());
        };
        if now < local
            || now - local >= self.ages[0]
            || now < reference
            || self.prices.contains(&None)
        {
            return Some(self.reset());
        }
        let mut verified = reference;
        if let Some(&(ts, bid, ask)) = ctx.reference_depth.get(&self.instruments[1])
            && ts > reference
            && ts <= now
            && now - ts < SECOND.min(self.ages[1])
            && self.reference_top == Some((bid, ask))
        {
            verified = ts;
        } else if now - reference >= self.ages[1] {
            // Only a fully warmed basis may survive a reference-only interruption.
            if self.samples < self.warmup || now.saturating_sub(self.verified) >= 30 * SECOND {
                return Some(self.reset());
            }
            self.paused = true;
            return Some(self.set_number_and_validity(None));
        }
        if self.paused {
            let gap = now.saturating_sub(self.verified);
            self.paused = false;
            if self.last_second != Some(now / SECOND) {
                self.last_second = None;
            }
            if gap >= 30 * SECOND {
                self.reset();
            } else if gap >= 5 * SECOND {
                self.samples = self.warmup.saturating_sub(5);
            }
        }
        self.verified = self.verified.max(verified);
        None
    }

    fn evaluate(&mut self, ctx: &SignalContext, tick: bool) -> SignalUpdate {
        if let Some(update) = self.check_inputs(ctx) {
            return update;
        }
        let now = ctx.now_ns();
        let [Some(local), Some(reference)] = self.prices else {
            return self.reset();
        };
        let gap = local - reference;
        let bps = 10000. / local;
        if gap.abs() * bps > self.abs_limit {
            return self.reset();
        }
        if let Some(prev) = self.basis {
            // Gate before sampling. Never teach the EMA an outlier.
            if (gap - prev).abs() * bps > self.innovation_limit
                || (reference + prev - local).abs() * bps > self.fv_limit
            {
                // An isolated first sample must never pin a cold start indefinitely.
                if self.samples > 0 && self.samples < self.warmup {
                    return self.reset();
                }
                self.samples = 0;
                return self.set_number_and_validity(None);
            }
        }
        let sec = now / SECOND;
        // Preserve the original one-second sampling grid.
        if tick && self.last_second != Some(sec) {
            if self.last_second.is_some_and(|s| sec > s + 1) {
                self.reset();
            }
            self.last_second = Some(sec);
            self.basis = Some(
                self.basis
                    .map_or(gap, |prev| self.decay * gap + (1. - self.decay) * prev),
            );
            self.samples += 1;
        }
        let fv = self.basis.map(|b| reference + b).filter(|v| {
            self.samples >= self.warmup
                && v.is_finite()
                && *v > 0.
                && (*v - local).abs() * bps <= self.fv_limit
        });
        self.set_number_and_validity(fv)
    }
}
fn price(bid: Option<Level>, ask: Option<Level>, alpha: f64) -> Option<f64> {
    let (b, a) = (bid?, ask?);
    if b.price >= a.price {
        return None;
    }
    let mid = (b.price + a.price) * 0.5;
    let p = mid + alpha * (microprice(bid, ask)? - mid);
    (p.is_finite() && p > 0.).then_some(p)
}
impl MutableSignalState for Guard {
    fn value_mut(&mut self) -> &mut SignalValue {
        &mut self.value
    }
    fn valid_mut(&mut self) -> &mut bool {
        &mut self.valid
    }
}
impl Signal for Guard {
    fn id(&self) -> &SignalId {
        &self.id
    }
    fn dependencies(&self) -> &[SignalId] {
        &[]
    }
    fn value(&self) -> SignalValue {
        self.value.clone()
    }
    fn is_valid(&self) -> bool {
        self.valid
    }
    fn book_update_subscriptions(&self) -> &[InstrumentId] {
        &self.instruments
    }
    fn own_resting_order_subscriptions(&self) -> &[InstrumentId] {
        &self.instruments[..1]
    }
    fn time_clock_interval_ns(&self) -> Option<u64> {
        Some(GUARD_INTERVAL_NS)
    }
    fn on_time_clock(&mut self, ctx: &SignalContext) -> SignalUpdate {
        self.evaluate(ctx, true)
    }
    fn now_subscribed(&self) -> bool {
        true
    }
    fn on_now_changed(&mut self, ctx: &SignalContext) -> SignalUpdate {
        if self.basis.is_some()
            && let Some(update) = self.check_inputs(ctx)
        {
            return update;
        }
        SignalUpdate::none()
    }
    fn on_own_resting_orders_update(
        &mut self,
        ctx: &SignalContext,
        _: &InstrumentId,
    ) -> SignalUpdate {
        self.external(ctx);
        self.evaluate(ctx, false)
    }
    fn on_book_update(&mut self, ctx: &SignalContext, event: &FeedBookUpdate) -> SignalUpdate {
        let feed = event.feed;
        let i = usize::from(feed.instrument() == &self.instruments[1]);
        if event.is_synthetic || self.last[i].is_some_and(|t| event.timestamp < t) {
            return self.evaluate(ctx, false);
        }
        self.last[i] = Some(event.timestamp);
        if i == 0 {
            keep_levels(&mut self.bids, feed.buy_book().levels());
            keep_levels(&mut self.asks, feed.sell_book().levels());
            self.external(ctx);
        } else {
            let bid = feed.buy_book().best().map(Level::from);
            let ask = feed.sell_book().best().map(Level::from);
            self.reference_top = bid.zip(ask).map(|(b, a)| (b.price, a.price));
            self.prices[1] = price(bid, ask, self.alpha);
        }
        self.evaluate(ctx, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SignalGraph, SignalRegistry, test_support::signal_config};
    use monte_feed::BookUpdate;
    use serde_json::json;
    const ID: &str = "GuardedReference:x";
    fn config() -> SignalConfig {
        signal_config(
            ID,
            "GuardedReference",
            vec![
                ("instrument", json!("A.X")),
                ("reference", json!("B.X")),
                ("alpha", json!(0)),
                ("span", json!(3)),
                ("basis_warmup_seconds", json!(2)),
                ("max_local_age_ms", json!(1500)),
                ("max_reference_age_ms", json!(2000)),
                ("max_abs_basis_bps", json!(35)),
                ("max_basis_deviation_bps", json!(20)),
                ("max_fv_deviation_bps", json!(15)),
            ],
        )
    }
    fn graph() -> SignalGraph {
        SignalGraph::from_configs(&[config()], &SignalRegistry::with_builtins()).unwrap()
    }
    fn book(g: &mut SignalGraph, name: &str, p: f64, ts: u64) {
        let mut feed = Feed::from_levels(
            name,
            vec![FeedBookLevel::aggregate(p - 0.01, 3.)],
            vec![FeedBookLevel::aggregate(p + 0.01, 1.)],
        );
        g.apply_feed_subscriptions(&mut feed);
        g.set_now_ns(ts);
        g.on_book_update(&FeedBookUpdate::new(
            &feed,
            BookUpdate::new(ts, Side::Buy, 0., 0., 0.),
        ));
    }
    fn sample(g: &mut SignalGraph, t: u64) {
        book(g, "A.X", 100., t * SECOND);
        book(g, "B.X", 100., t * SECOND);
        g.on_time_clock(t * SECOND, &[GUARD_INTERVAL_NS]);
    }
    fn valid(g: &SignalGraph) -> bool {
        g.is_valid(&SignalId::from(ID))
    }
    #[test]
    fn continuous_samples_and_silent_expiry() {
        let mut g = graph();
        sample(&mut g, 1);
        g.on_time_clock(SECOND + GUARD_INTERVAL_NS, &[GUARD_INTERVAL_NS]);
        assert!(!valid(&g));
        sample(&mut g, 2);
        assert!(valid(&g));
        let updates = g.on_time_clock(3_500_000_000, &[GUARD_INTERVAL_NS]);
        assert!(!valid(&g));
        assert!(!updates.is_empty());
        sample(&mut g, 4);
        assert!(!valid(&g));
        sample(&mut g, 5);
        assert!(valid(&g));
        book(&mut g, "A.X", 100., 6 * SECOND);
        g.on_time_clock(7 * SECOND, &[GUARD_INTERVAL_NS]);
        assert!(!valid(&g));
    }
    #[test]
    fn spike_and_missing_book_gate_then_recover() {
        for p in [100.16, 100.25, 100.4, 0.] {
            let mut g = graph();
            sample(&mut g, 1);
            sample(&mut g, 2);
            book(&mut g, "B.X", p, 2 * SECOND + 1);
            assert!(!valid(&g));
            sample(&mut g, 3);
            assert!(!valid(&g));
            sample(&mut g, 4);
            assert!(valid(&g));
            assert_eq!(g.signal_value(&ID.into()), Some(SignalValue::Number(100.)));
        }
    }
    #[test]
    fn depth_confirms_both_prices_only_after_a_native_quote() {
        let mut g = graph();
        let id = InstrumentId::from("B.X");
        let top = |t| Some((t, 100. - 0.01, 100. + 0.01));
        for t in 1..=3 {
            g.set_reference_depth(&id, top(t * SECOND));
            book(&mut g, "A.X", 100., t * SECOND);
            g.on_time_clock(t * SECOND, &[GUARD_INTERVAL_NS]);
            assert!(!valid(&g));
        }
        sample(&mut g, 4);
        sample(&mut g, 5);
        g.set_reference_depth(&id, Some((6 * SECOND, 98., 102.)));
        book(&mut g, "A.X", 100., 6 * SECOND);
        g.on_time_clock(6 * SECOND, &[GUARD_INTERVAL_NS]);
        assert!(valid(&g)); // fresh BBO wins
        for t in 7..=12 {
            g.set_reference_depth(&id, top(t * SECOND));
            book(&mut g, "A.X", 100., t * SECOND);
            g.on_time_clock(t * SECOND, &[GUARD_INTERVAL_NS]);
            assert!(valid(&g));
        }
        for evidence in [
            None,
            top(11 * SECOND),
            Some((12 * SECOND, 99.98, 100.01)),
            Some((12 * SECOND, 99.99, 100.02)),
            Some((12 * SECOND, 99.98, 100.02)),
        ] {
            g.set_reference_depth(&id, evidence);
            let now = g.now_ns() + 1;
            g.on_time_clock(now, &[]);
            assert!(!valid(&g));
            g.set_reference_depth(&id, top(now));
            g.on_time_clock(now + 1, &[GUARD_INTERVAL_NS]);
            assert!(valid(&g));
        }
    }

    #[test]
    fn reference_recovery_uses_last_verified_time_and_rechecks_risk() {
        for (gap, required) in [(4, 1), (5, 5), (29, 5), (30, 30)] {
            let mut c = config();
            c.params.insert("basis_warmup_seconds".into(), json!(30));
            let mut g = SignalGraph::from_configs(&[c], &SignalRegistry::with_builtins()).unwrap();
            for t in 1..=30 {
                sample(&mut g, t);
            }
            assert!(valid(&g));
            for t in 31..30 + gap {
                book(&mut g, "A.X", 100., t * SECOND);
                g.on_time_clock(t * SECOND, &[GUARD_INTERVAL_NS]);
                assert_eq!(valid(&g), t == 31);
            }
            for n in 1..=required {
                sample(&mut g, 30 + gap + n - 1);
                assert_eq!(valid(&g), n == required, "gap={gap} n={n}");
            }
        }
        let mut g = graph();
        sample(&mut g, 1);
        sample(&mut g, 2);
        for t in 3..=5 {
            book(&mut g, "A.X", 100., t * SECOND);
            g.on_time_clock(t * SECOND, &[GUARD_INTERVAL_NS]);
        }
        book(&mut g, "B.X", 100.16, 5 * SECOND + 1);
        assert!(!valid(&g));
    }

    #[test]
    fn reject_bad_limits() {
        for (key, v) in [
            ("reference", json!("A.X")),
            ("span", json!(1)),
            ("alpha", json!(1.2)),
            ("basis_warmup_seconds", json!(0)),
            ("max_local_age_ms", json!(-1)),
        ] {
            let mut c = config();
            c.params.insert(key.into(), v);
            assert!(build(&c).is_err());
        }
    }
}
