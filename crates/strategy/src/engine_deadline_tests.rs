use super::*;
use crate::{DrawdownParams, RuntimeBuildOptions, StrategyState};
use monte_core::{Side, VenueOrderId};
use monte_engine::BookSnapshot;
use monte_execution::OrderRequest;
use monte_feed::{BookUpdate, FeedBookLevel};
use monte_signals::SignalRegistry;

const RESUME_DELAY_NS: Timestamp = 5_000_000_000;

/// A quoter on KURU valued off REF's midpoint, which is also its PnL mark,
/// with a 5 s resume delay.
fn engine() -> StrategyEngine {
    engine_with_trading_hours(None)
}

/// [`engine`], with `trading_hours` set to this JSON when given.
fn engine_with_trading_hours(trading_hours: Option<&str>) -> StrategyEngine {
    let mut config_json: serde_json::Value = serde_json::from_str(
        r#"
        {
          "actors": [
            {
              "id": "Quoter:test",
              "type": "Quoter",
              "valuation": "Midpoint:fair",
              "instrument": "KURU1.MONUSDC",
              "quantity": 1000,
              "iterations_widen": 50,
              "iterations_max": 100,
              "baseline_edge_bps": 2,
              "prop_skew_entry": 0.5,
              "prop_skew_exit": 0.25,
              "prop_maintain": 0.3
            }
          ],
          "signals": [
            {"id": "Midpoint:fair", "type": "Midpoint", "instrument": "REF.MONUSDC"}
          ],
          "feeds": [{"instrument": "KURU1.MONUSDC"}, {"instrument": "REF.MONUSDC"}],
          "pnl_monitor_params": {
            "drawdown_reduce": 500,
            "drawdown_shutdown": 1500,
            "pnl_mark_resume_delay_seconds": 5
          }
        }
        "#,
    )
    .unwrap();
    if let Some(trading_hours) = trading_hours {
        config_json["trading_hours"] = serde_json::from_str(trading_hours).unwrap();
    }
    let config = StrategyConfig::from_json(&config_json.to_string()).unwrap();
    let mut engine = StrategyEngine::from_config(
        &config,
        &RuntimeBuildOptions::new(0.01),
        &SignalRegistry::with_builtins(),
    )
    .unwrap();
    // Seeded empty, as a recorder's first snapshot can be, then built up.
    for instrument in ["KURU1.MONUSDC", "REF.MONUSDC"] {
        engine.market_data.on_book_snapshot(BookSnapshot::new(
            0,
            instrument,
            vec![FeedBookLevel::aggregate(1.0, 1.0)],
            vec![FeedBookLevel::aggregate(2.0, 1.0)],
        ));
        for (side, price) in [(Side::Buy, 1.0), (Side::Sell, 2.0)] {
            engine
                .market_data
                .on_book_update(instrument, BookUpdate::new(0, side, price, 1.0, 0.0));
        }
    }
    for (instrument, side, price) in [
        ("REF.MONUSDC", Side::Buy, 99.0),
        ("REF.MONUSDC", Side::Sell, 101.0),
        ("KURU1.MONUSDC", Side::Buy, 99.0),
        ("KURU1.MONUSDC", Side::Sell, 101.0),
    ] {
        engine
            .on_market_data_packet(MarketDataPacket::book_update(
                instrument,
                BookUpdate::new(1, side, price, 0.0, 10_000.0),
            ))
            .unwrap();
    }
    engine
}

fn ref_ask(
    engine: &mut StrategyEngine,
    timestamp: Timestamp,
    quantity: f64,
) -> StrategyEngineCycle {
    engine
        .on_market_data_packet(MarketDataPacket::book_update(
            "REF.MONUSDC",
            BookUpdate::new(timestamp, Side::Sell, 101.0, quantity, 10_000.0),
        ))
        .unwrap()
}

fn submits(cycle: &StrategyEngineCycle) -> usize {
    cycle
        .order_requests
        .iter()
        .filter(|request| matches!(request, OrderRequest::Submit(_)))
        .count()
}

/// Paused from the start, while REF's book was one-sided, and valid since its
/// ask arrived at 1 ns; a packet at 3 s that moves nothing leaves it paused.
fn paused_with_marks_valid_since_1ns() -> StrategyEngine {
    let mut engine = engine();
    assert_eq!(engine.strategy.state.mode, StrategyMode::NormalPaused);
    assert_eq!(engine.strategy.state.pnl_marks_valid_since, Some(1));

    let cycle = ref_ask(&mut engine, 3_000_000_000, 10_000.0);
    assert_eq!(submits(&cycle), 0);
    assert_eq!(engine.strategy.state.mode, StrategyMode::NormalPaused);
    engine
}

#[test]
fn a_deadline_cycle_resumes_a_paused_strategy_at_its_deadline() {
    let mut engine = paused_with_marks_valid_since_1ns();
    let deadline_ns = 1 + RESUME_DELAY_NS;
    assert_eq!(engine.next_deadline_ns(), Some(deadline_ns));

    let cycle = engine
        .on_deadline(deadline_ns, ActionTriggerType::PnlMarkResume)
        .unwrap();

    assert_eq!(engine.strategy.state.mode, StrategyMode::Normal);
    assert!(submits(&cycle) > 0, "the resumed strategy quotes");
    assert!(cycle.action_records.iter().all(|record| record.trigger_type
        == ActionTriggerType::PnlMarkResume
        && record.timestamp == deadline_ns));
    assert_eq!(engine.market_data.now_ns(), deadline_ns);
    assert_eq!(engine.next_deadline_ns(), None);
}

/// A deadline cycle before the resume deadline, such as a live feed hold
/// released, neither resumes nor uses up the deadline still to come.
#[test]
fn an_earlier_deadline_cycle_leaves_the_resume_pending() {
    let mut engine = paused_with_marks_valid_since_1ns();

    engine
        .on_deadline(4_000_000_000, ActionTriggerType::FeedHoldReleased)
        .unwrap();

    assert_eq!(engine.strategy.state.mode, StrategyMode::NormalPaused);
    assert_eq!(engine.next_deadline_ns(), Some(1 + RESUME_DELAY_NS));
}

/// Once a deadline cycle has run for a deadline it is not reported again, even
/// while the state still holds it, so a cycle that could not clear it is never
/// run for it over and over.
#[test]
fn a_deadline_is_not_reported_once_a_cycle_ran_for_it() {
    let mut engine = paused_with_marks_valid_since_1ns();
    let deadline_ns = 1 + RESUME_DELAY_NS;

    engine.serve_deadline(deadline_ns);

    assert_eq!(
        engine.strategy.state.pnl_mark_resume_deadline_ns(),
        Some(deadline_ns)
    );
    assert_eq!(engine.next_deadline_ns(), None);
}

const SECOND_NS: Timestamp = 1_000_000_000;

/// Trading hours from 10 s to 20 s past midnight UTC: the engine's packets,
/// at a few nanoseconds past the Unix epoch, start outside them.
const TEN_TO_TWENTY_SECONDS: &str =
    r#"{"time_zone": "UTC", "start": "00:00:10", "end": "00:00:20"}"#;

fn cancels(cycle: &StrategyEngineCycle) -> usize {
    cycle
        .order_requests
        .iter()
        .filter(|request| matches!(request, OrderRequest::Cancel(_)))
        .count()
}

#[test]
fn trading_hours_hold_orders_until_they_open_and_cancel_when_they_close() {
    let mut engine = engine_with_trading_hours(Some(TEN_TO_TWENTY_SECONDS));
    assert_eq!(
        engine.strategy.state.mode,
        StrategyMode::NormalOutsideTradingHours
    );
    // The marks have been valid since 1 ns, so the resume delay has run out by
    // 6 s; outside trading hours that changes nothing.
    let cycle = ref_ask(&mut engine, 6 * SECOND_NS, 10_000.0);
    assert_eq!(submits(&cycle), 0);
    assert_eq!(
        engine.strategy.state.mode,
        StrategyMode::NormalOutsideTradingHours
    );
    assert_eq!(
        engine.next_deadline(),
        Some((10 * SECOND_NS, ActionTriggerType::TradingHours))
    );

    let open = 10 * SECOND_NS;
    let trigger = engine.deadline_trigger_at(open);
    let cycle = engine.on_deadline(open, trigger).unwrap();
    assert_eq!(engine.strategy.state.mode, StrategyMode::Normal);
    assert!(submits(&cycle) > 0, "the strategy quotes once they open");
    assert!(
        cycle
            .action_records
            .iter()
            .all(|record| record.trigger_type == ActionTriggerType::TradingHours)
    );
    assert_eq!(
        engine.next_deadline(),
        Some((20 * SECOND_NS, ActionTriggerType::TradingHours))
    );
    // The venue acknowledges the orders, so they can be cancelled.
    for request in cycle.order_requests.clone() {
        let OrderRequest::Submit(submit) = request else {
            continue;
        };
        engine
            .on_order_event(OrderEvent::Accepted {
                timestamp: 11 * SECOND_NS,
                internal_order_id: submit.internal_order_id.clone(),
                venue_order_id: VenueOrderId::from(submit.internal_order_id.as_str()),
                transaction_hash: None,
            })
            .unwrap();
    }

    let close = 20 * SECOND_NS;
    let cycle = engine
        .on_deadline(close, engine.deadline_trigger_at(close))
        .unwrap();
    assert_eq!(
        engine.strategy.state.mode,
        StrategyMode::NormalOutsideTradingHours
    );
    assert_eq!(submits(&cycle), 0);
    assert!(cancels(&cycle) > 0, "closing cancels the resting orders");
    assert_eq!(
        engine
            .strategy
            .state
            .take_mode_changes()
            .iter()
            .map(|change| (change.to, change.reason.as_str()))
            .collect::<Vec<_>>(),
        vec![
            // Paused while REF's book was one-sided, before the first cycle
            // looked at the trading hours.
            (StrategyMode::NormalPaused, "PnL marks invalid"),
            (
                StrategyMode::NormalOutsideTradingHours,
                "outside trading hours"
            ),
            (StrategyMode::Normal, "inside trading hours"),
            (
                StrategyMode::NormalOutsideTradingHours,
                "outside trading hours"
            ),
        ]
    );
    // The next day's window.
    assert_eq!(
        engine.next_deadline_ns(),
        Some(86_400 * SECOND_NS + 10 * SECOND_NS)
    );
}

/// Trading hours that open before the PnL marks have been valid for the
/// resume delay open paused, and the resume follows at its own deadline.
#[test]
fn trading_hours_opening_before_the_resume_delay_open_paused() {
    let mut engine = engine_with_trading_hours(Some(
        r#"{"time_zone": "UTC", "start": "00:00:03", "end": "00:00:20"}"#,
    ));
    let open = 3 * SECOND_NS;
    let cycle = engine
        .on_deadline(open, engine.deadline_trigger_at(open))
        .unwrap();
    assert_eq!(engine.strategy.state.mode, StrategyMode::NormalPaused);
    assert_eq!(submits(&cycle), 0);
    assert_eq!(
        engine.next_deadline(),
        Some((1 + RESUME_DELAY_NS, ActionTriggerType::PnlMarkResume))
    );
}

/// An operator setting `Normal` or `ReducePosition` outside trading hours
/// gets the outside-trading-hours mode at the next cycle; `Stopped` stays.
#[test]
fn modes_set_outside_trading_hours_wait_for_them() {
    let mut engine = engine_with_trading_hours(Some(TEN_TO_TWENTY_SECONDS));
    for (set, expected) in [
        (
            StrategyMode::Normal,
            StrategyMode::NormalOutsideTradingHours,
        ),
        (
            StrategyMode::ReducePosition,
            StrategyMode::ReducePositionOutsideTradingHours,
        ),
        (StrategyMode::Stopped, StrategyMode::Stopped),
    ] {
        engine
            .strategy
            .state
            .set_mode(set, "set by control command");
        let cycle = engine.on_manual_control(2 * SECOND_NS).unwrap();
        assert_eq!(engine.strategy.state.mode, expected, "set {set:?}");
        assert_eq!(submits(&cycle), 0, "set {set:?}");
    }
    // Stopped stays Stopped when trading hours open.
    engine
        .on_deadline(10 * SECOND_NS, ActionTriggerType::TradingHours)
        .unwrap();
    assert_eq!(engine.strategy.state.mode, StrategyMode::Stopped);
}

#[test]
fn drawdown_outside_trading_hours_reduces_without_trading() {
    let mut state = StrategyState::new(100.0, 0.0, DrawdownParams::new(50.0, 0.0))
        .with_trading_hours(serde_json::from_str(TEN_TO_TWENTY_SECONDS).unwrap());
    state.apply_trading_hours(SECOND_NS);
    assert_eq!(state.mode, StrategyMode::NormalOutsideTradingHours);

    state.mark_to_position_value_at(100.0, -60.0, 0.0, 2 * SECOND_NS);
    state.apply_trading_hours(2 * SECOND_NS);
    assert_eq!(state.mode, StrategyMode::ReducePositionOutsideTradingHours);

    state.apply_trading_hours(10 * SECOND_NS);
    assert_eq!(state.mode, StrategyMode::ReducePosition);
}

/// A Quoter whose submits a venue refused over its rate limit quotes again in
/// the cycle that comes due when the mute ends, though no packet arrives to
/// prompt it.
#[test]
fn a_deadline_cycle_quotes_again_when_a_rate_limit_mute_ends() {
    let mut engine = paused_with_marks_valid_since_1ns();
    let resumed_ns = 1 + RESUME_DELAY_NS;
    let cycle = engine
        .on_deadline(resumed_ns, ActionTriggerType::PnlMarkResume)
        .unwrap();
    assert!(submits(&cycle) > 0);
    for request in &cycle.order_requests {
        engine
            .on_order_event(OrderEvent::Rejected {
                timestamp: resumed_ns,
                internal_order_id: request.internal_order_id().clone(),
                reason: monte_execution::RejectReason::RateLimited("rate limited".to_owned()),
                transaction_hash: None,
            })
            .unwrap();
    }
    let mute_end_ns = resumed_ns + 1_000_000_000;
    assert_eq!(
        engine.next_deadline(),
        Some((mute_end_ns, ActionTriggerType::RateLimitBackoff))
    );

    let cycle = engine
        .on_deadline(mute_end_ns, ActionTriggerType::RateLimitBackoff)
        .unwrap();

    assert!(submits(&cycle) > 0, "the Quoter quotes again");
    assert!(
        cycle
            .action_records
            .iter()
            .all(|record| record.trigger_type == ActionTriggerType::RateLimitBackoff)
    );
    assert_eq!(engine.next_deadline_ns(), None);
}

fn accept_all_submits(
    engine: &mut StrategyEngine,
    cycle: &StrategyEngineCycle,
    timestamp: Timestamp,
) {
    for request in cycle.order_requests.clone() {
        let OrderRequest::Submit(submit) = request else {
            continue;
        };
        engine
            .on_order_event(OrderEvent::Accepted {
                timestamp,
                internal_order_id: submit.internal_order_id.clone(),
                venue_order_id: VenueOrderId::from(submit.internal_order_id.as_str()),
                transaction_hash: None,
            })
            .unwrap();
    }
}

fn empty_snapshot(timestamp: Timestamp, instrument: &str) -> MarketDataPacket {
    MarketDataPacket::book_snapshot(BookSnapshot::new(
        timestamp,
        instrument,
        Vec::<FeedBookLevel>::new(),
        Vec::<FeedBookLevel>::new(),
    ))
}

/// Switching to `Stopped` while a feed is unseeded must still cancel resting
/// orders rather than letting the invalid-feed early return skip them.
#[test]
fn manual_stop_cancels_resting_orders_while_feed_is_unseeded() {
    let mut engine = paused_with_marks_valid_since_1ns();
    let resumed_ns = 1 + RESUME_DELAY_NS;
    let quote_cycle = engine
        .on_deadline(resumed_ns, ActionTriggerType::PnlMarkResume)
        .unwrap();
    assert_eq!(submits(&quote_cycle), 2);
    accept_all_submits(&mut engine, &quote_cycle, resumed_ns + 1);

    // An empty snapshot on the quoted feed unseeds it without invalidating the
    // reference feed's PnL mark, so the strategy stays in `Normal`.
    let unseed_cycle = engine
        .on_market_data_packet(empty_snapshot(resumed_ns + 2, "KURU1.MONUSDC"))
        .unwrap();
    assert!(!engine.feeds_valid());
    assert_eq!(engine.strategy.state.mode, StrategyMode::Normal);
    assert_eq!(cancels(&unseed_cycle), 0);

    engine
        .strategy
        .state
        .set_mode(StrategyMode::Stopped, "set by control command");
    let stop_cycle = engine.on_manual_control(resumed_ns + 3).unwrap();
    assert_eq!(engine.strategy.state.mode, StrategyMode::Stopped);
    assert_eq!(submits(&stop_cycle), 0);
    assert_eq!(cancels(&stop_cycle), 2);
    assert!(
        stop_cycle
            .action_records
            .iter()
            .all(|record| record.trigger_type == ActionTriggerType::ManualControl)
    );

    // Orders are now PendingCancel, so another cycle does not re-cancel them.
    let follow_up = engine.on_manual_control(resumed_ns + 4).unwrap();
    assert_eq!(cancels(&follow_up), 0);
}

/// A trading-hours close boundary must cancel resting orders even when a feed
/// is unseeded at the close timestamp.
#[test]
fn trading_hours_close_cancels_resting_orders_while_feed_is_unseeded() {
    let mut engine = engine_with_trading_hours(Some(TEN_TO_TWENTY_SECONDS));
    let open = 10 * SECOND_NS;
    let open_cycle = engine
        .on_deadline(open, engine.deadline_trigger_at(open))
        .unwrap();
    assert_eq!(submits(&open_cycle), 2);
    accept_all_submits(&mut engine, &open_cycle, 11 * SECOND_NS);

    engine
        .on_market_data_packet(empty_snapshot(15 * SECOND_NS, "KURU1.MONUSDC"))
        .unwrap();
    assert!(!engine.feeds_valid());
    assert_eq!(engine.strategy.state.mode, StrategyMode::Normal);

    let close = 20 * SECOND_NS;
    let close_cycle = engine
        .on_deadline(close, engine.deadline_trigger_at(close))
        .unwrap();
    assert_eq!(
        engine.strategy.state.mode,
        StrategyMode::NormalOutsideTradingHours
    );
    assert_eq!(submits(&close_cycle), 0);
    assert_eq!(cancels(&close_cycle), 2);
    assert!(
        close_cycle
            .action_records
            .iter()
            .all(|record| record.trigger_type == ActionTriggerType::TradingHours)
    );
}

/// Switching to `ReducePosition` while a feed is unseeded must cancel resting
/// orders rather than leaving risk-increasing or unmanageable orders live.
#[test]
fn manual_reduce_position_cancels_resting_orders_while_feed_is_unseeded() {
    let mut engine = paused_with_marks_valid_since_1ns();
    let resumed_ns = 1 + RESUME_DELAY_NS;
    let quote_cycle = engine
        .on_deadline(resumed_ns, ActionTriggerType::PnlMarkResume)
        .unwrap();
    assert_eq!(submits(&quote_cycle), 2);
    accept_all_submits(&mut engine, &quote_cycle, resumed_ns + 1);

    engine
        .on_market_data_packet(empty_snapshot(resumed_ns + 2, "KURU1.MONUSDC"))
        .unwrap();
    assert!(!engine.feeds_valid());
    assert_eq!(engine.strategy.state.mode, StrategyMode::Normal);

    engine
        .strategy
        .state
        .set_mode(StrategyMode::ReducePosition, "set by control command");
    let reduce_cycle = engine.on_manual_control(resumed_ns + 3).unwrap();
    assert_eq!(engine.strategy.state.mode, StrategyMode::ReducePosition);
    assert_eq!(submits(&reduce_cycle), 0);
    assert_eq!(cancels(&reduce_cycle), 2);
    assert!(
        reduce_cycle
            .action_records
            .iter()
            .all(|record| record.trigger_type == ActionTriggerType::ManualControl)
    );
}

/// An empty snapshot on the PnL-mark feed both unseeds the feed and pauses the
/// strategy; resting orders must be cancelled in that cycle.
#[test]
fn invalid_pnl_mark_pause_cancels_resting_orders_when_empty_snapshot_unseeds_feed() {
    let mut engine = paused_with_marks_valid_since_1ns();
    let resumed_ns = 1 + RESUME_DELAY_NS;
    let quote_cycle = engine
        .on_deadline(resumed_ns, ActionTriggerType::PnlMarkResume)
        .unwrap();
    assert_eq!(submits(&quote_cycle), 2);
    accept_all_submits(&mut engine, &quote_cycle, resumed_ns + 1);

    let pause_cycle = engine
        .on_market_data_packet(empty_snapshot(resumed_ns + 2, "REF.MONUSDC"))
        .unwrap();
    assert!(!engine.feeds_valid());
    assert_eq!(engine.strategy.state.mode, StrategyMode::NormalPaused);
    assert_eq!(submits(&pause_cycle), 0);
    assert_eq!(cancels(&pause_cycle), 2);
    assert!(
        pause_cycle
            .action_records
            .iter()
            .all(|record| record.trigger_type == ActionTriggerType::MarketData)
    );
}

#[test]
fn guarded_reference_cancels_resting_quotes_when_silent_or_unseeded() {
    let config = StrategyConfig::from_json(
        r#"{
        "actors":[{"id":"Quoter:test","type":"Quoter","valuation":"GuardedReference:test",
        "instrument":"KURU1.MONUSDC","quantity":1000,"iterations_widen":50,"iterations_max":100,
        "baseline_edge_bps":2,"prop_skew_entry":0.5,"prop_skew_exit":0.25,"prop_maintain":0.3}],
        "signals":[{"id":"Midpoint:mark","type":"Midpoint","instrument":"KURU1.MONUSDC"},
        {"id":"GuardedReference:test","type":"GuardedReference","instrument":"KURU1.MONUSDC",
        "reference":"BINANCE.MONUSDTP","span":120,"alpha":0,"max_local_age_ms":1500,
        "max_reference_age_ms":2000,"max_abs_basis_bps":35,"max_basis_deviation_bps":20,
        "max_fv_deviation_bps":15,"basis_warmup_seconds":2}],
        "feeds":[{"instrument":"KURU1.MONUSDC"},{"instrument":"BINANCE.MONUSDTP"}],
        "native_bbo_feeds":["BINANCE.MONUSDTP"],"pnl_mark_signal":"Midpoint:mark",
        "pnl_monitor_params":{"drawdown_reduce":500,"drawdown_shutdown":1500}
    }"#,
    )
    .unwrap();
    for (empty, mismatch) in [(false, false), (true, false), (false, true)] {
        let mut engine = StrategyEngine::from_config(
            &config,
            &RuntimeBuildOptions::new(0.01),
            &SignalRegistry::with_builtins(),
        )
        .unwrap();
        for instrument in ["KURU1.MONUSDC", "BINANCE.MONUSDTP"] {
            engine
                .on_market_data_packet(MarketDataPacket::book_snapshot(BookSnapshot::new(
                    1,
                    instrument,
                    vec![FeedBookLevel::aggregate(99., 10000.)],
                    vec![FeedBookLevel::aggregate(101., 10000.)],
                )))
                .unwrap();
        }
        let clocks = &[monte_signals::GUARD_INTERVAL_NS];
        assert_eq!(
            submits(&engine.on_time_clock(100_000_000, clocks).unwrap()),
            0
        );
        let quote = engine.on_time_clock(1_000_000_000, clocks).unwrap();
        assert_eq!(submits(&quote), 2);
        accept_all_submits(&mut engine, &quote, 1_000_000_001);
        if mismatch {
            let id = InstrumentId::from("BINANCE.MONUSDTP");
            engine
                .on_market_data_packet(MarketDataPacket::book_snapshot(BookSnapshot::new(
                    1_300_000_000,
                    "KURU1.MONUSDC",
                    vec![FeedBookLevel::aggregate(99., 10000.)],
                    vec![FeedBookLevel::aggregate(101., 10000.)],
                )))
                .unwrap();
            engine
                .market_data
                .signal_graph
                .set_reference_depth(&id, Some((2_000_000_000, 99., 101.)));
            assert_eq!(
                cancels(&engine.on_time_clock(2_100_000_000, clocks).unwrap()),
                0
            );
            engine
                .market_data
                .signal_graph
                .set_reference_depth(&id, Some((2_110_000_000, 99., 101.01)));
            let hold = engine.on_time_clock(2_110_000_000, &[]).unwrap();
            assert_eq!(cancels(&hold), 2);
            assert_eq!(submits(&hold), 0);
            continue;
        }
        let hold = if empty {
            engine
                .on_market_data_packet(empty_snapshot(1_100_000_000, "BINANCE.MONUSDTP"))
                .unwrap()
        } else {
            engine.on_time_clock(1_600_000_000, clocks).unwrap()
        };
        assert_eq!(cancels(&hold), 2);
        assert_eq!(submits(&hold), 0);
        for request in hold.order_requests {
            let OrderRequest::Cancel(cancel) = request else {
                panic!("unexpected non-cancel")
            };
            engine
                .on_order_event(OrderEvent::CancelAccepted {
                    timestamp: 1_700_000_000,
                    internal_order_id: cancel.internal_order_id,
                    transaction_hash: None,
                })
                .unwrap();
        }
        for instrument in ["KURU1.MONUSDC", "BINANCE.MONUSDTP"] {
            let reseed = engine
                .on_market_data_packet(MarketDataPacket::book_snapshot(BookSnapshot::new(
                    1_900_000_000,
                    instrument,
                    vec![FeedBookLevel::aggregate(99., 10000.)],
                    vec![FeedBookLevel::aggregate(101., 10000.)],
                )))
                .unwrap();
            assert_eq!(submits(&reseed), 0);
        }
        assert_eq!(
            submits(&engine.on_time_clock(2_000_000_000, clocks).unwrap()),
            0
        );
        assert_eq!(
            submits(&engine.on_time_clock(3_000_000_000, clocks).unwrap()),
            2
        );
    }
}
