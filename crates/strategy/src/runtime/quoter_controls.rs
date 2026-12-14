use super::{ActorSlot, StrategyRuntime};
use monte_core::ActorId;
use monte_core::strategy_telemetry::{QuoterControlsSnapshot, QuoterSettings, QuoterTuning};

impl StrategyRuntime {
    /// Position controls apply to an instrument quoted by a single Actor,
    /// so its working orders account for the full strategy exposure there.
    pub fn quoter_controls(&self, slot: &ActorSlot) -> Option<QuoterControlsSnapshot> {
        if self
            .actors
            .iter()
            .filter(|actor| actor.instrument == slot.instrument)
            .count()
            != 1
        {
            return None;
        }
        slot.actor.quoter_controls()
    }

    pub fn set_quoter_controls(
        &mut self,
        actor_id: &ActorId,
        half_spread_bps: f64,
        fair_mid_offset_bps: Option<f64>,
        order_notional_limit: f64,
        max_position_notional: f64,
    ) -> Result<(), String> {
        let index = self
            .actors
            .iter()
            .position(|slot| slot.actor.id() == actor_id)
            .ok_or_else(|| format!("unknown actor {actor_id}"))?;
        let slot = &self.actors[index];
        let Some(previous) = self.quoter_controls(slot) else {
            return Err(
                "quote controls require a single-level Quoter with its own instrument".to_owned(),
            );
        };
        let settings = QuoterSettings {
            half_spread_bps,
            fair_mid_offset_bps: fair_mid_offset_bps.unwrap_or(previous.fair_mid_offset_bps),
            order_notional_limit,
            max_position_notional,
            tuning: None,
        };
        validate_quote_limits(slot, &settings)?;
        if !self.actors[index].actor.set_quoter_controls(
            half_spread_bps,
            settings.fair_mid_offset_bps,
            order_notional_limit,
            max_position_notional,
        ) {
            return Err("actor did not accept quote controls".to_owned());
        }
        Ok(())
    }

    pub fn set_quoter_settings(
        &mut self,
        actor_id: &ActorId,
        settings: QuoterSettings,
    ) -> Result<(), String> {
        let index = self
            .actors
            .iter()
            .position(|slot| slot.actor.id() == actor_id)
            .ok_or_else(|| format!("unknown actor {actor_id}"))?;
        let slot = &self.actors[index];
        if !self
            .quoter_controls(slot)
            .is_some_and(|controls| controls.supports_notional_settings)
        {
            return Err(
                "quote settings require a single-level Quoter with its own instrument".into(),
            );
        }
        validate_quote_limits(slot, &settings)?;
        self.actors[index].actor.set_quoter_settings(settings)
    }

    pub fn set_quoter_tuning(
        &mut self,
        actor_id: &ActorId,
        tuning: QuoterTuning,
    ) -> Result<(), String> {
        let index = self
            .actors
            .iter()
            .position(|slot| slot.actor.id() == actor_id)
            .ok_or_else(|| format!("unknown actor {actor_id}"))?;
        if !self
            .quoter_controls(&self.actors[index])
            .is_some_and(|controls| controls.tuning.is_some())
        {
            return Err(
                "quote tuning requires a single-level Quoter with its own instrument".into(),
            );
        }
        let slot = &mut self.actors[index];
        slot.actor.set_quoter_tuning(tuning)?;
        slot.order_quantity = tuning.quantity;
        Ok(())
    }
}

fn validate_quote_limits(slot: &ActorSlot, settings: &QuoterSettings) -> Result<(), String> {
    if !settings.fair_mid_offset_bps.is_finite() || settings.fair_mid_offset_bps <= -10_000.0 {
        return Err("fair mid offset must be finite and greater than -10000 bps".into());
    }
    if !settings.half_spread_bps.is_finite() || !(0.0..10_000.0).contains(&settings.half_spread_bps)
    {
        return Err("half spread must be between 0 and 10000 bps, excluding 10000".into());
    }
    let order_cap = settings.order_notional_limit;
    if !order_cap.is_finite() || order_cap <= 0.0 || order_cap < slot.order_rules.min_notional {
        return Err(format!(
            "order notional limit must be positive and at least the venue minimum of {}",
            slot.order_rules.min_notional
        ));
    }
    if !settings.max_position_notional.is_finite() || settings.max_position_notional <= 0.0 {
        return Err("maximum position notional must be finite and positive".into());
    }
    Ok(())
}
