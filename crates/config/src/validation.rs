use crate::{
    ActorConfig, ActorFields, BinanceCategoryConfig, BinanceVenueConfig, BybitCategoryConfig,
    BybitVenueConfig, CoinbaseVenueConfig, CrystalVenueConfig, FeedConfig, FeedSettings,
    GlobalPositionProjectorConfig, HelloTradeVenueConfig, HyperliquidVenueConfig,
    KrakenVenueConfig, KuruVenueConfig, LighterVenueConfig, LookaheadConfig, OkxVenueConfig,
    PerplVenueConfig, PnlMarkSignalConfig, PnlMonitorParams, PostTradeConfig, PriceChangeMode,
    QuoterConfig, SamplerConfig, SignalConfig, StrategyConfig, VenueConfig,
};
use monte_core::fees::{MAX_FEE_BPS, valid_fee_bps};
use monte_core::venue_capabilities::{AmendSupport, venue_capabilities};
use monte_core::{InstrumentId, SignalId, StrategyId};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::iteration_validation::{
    GLOBAL_ITERATION_FIELDS, LOCAL_ITERATION_FIELDS, validate_iteration_params,
};

impl SignalConfig {
    pub fn dependencies(&self) -> BTreeSet<SignalId> {
        let mut dependencies = BTreeSet::new();
        for value in self.params.values() {
            collect_signal_references(value, &mut dependencies);
        }
        dependencies
    }
}

#[derive(Clone, Debug)]
pub struct ValidationRegistry {
    signal_types: BTreeSet<String>,
    sampler_types: BTreeSet<String>,
}

impl ValidationRegistry {
    const DEFAULT_SAMPLER_TYPES: &'static [&'static str] = &[
        "BookSampler",
        "TradeSampler",
        "ClockSampler",
        "EOPSignalSampler",
        "ImpulseSampler",
        "EndSampler",
    ];

    pub fn new(
        signal_types: impl IntoIterator<Item = impl Into<String>>,
        sampler_types: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            signal_types: signal_types.into_iter().map(Into::into).collect(),
            sampler_types: sampler_types.into_iter().map(Into::into).collect(),
        }
    }

    pub fn with_default_samplers(
        signal_types: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::new(signal_types, Self::DEFAULT_SAMPLER_TYPES.iter().copied())
    }

    pub fn register_signal_type(&mut self, signal_type: impl Into<String>) {
        self.signal_types.insert(signal_type.into());
    }

    pub fn contains_signal_type(&self, signal_type: &str) -> bool {
        self.signal_types.contains(signal_type)
    }

    pub fn signal_types(&self) -> impl Iterator<Item = &str> {
        self.signal_types.iter().map(String::as_str)
    }

    pub fn contains_sampler_type(&self, sampler_type: &str) -> bool {
        self.sampler_types.contains(sampler_type)
    }

    pub fn sampler_types(&self) -> impl Iterator<Item = &str> {
        self.sampler_types.iter().map(String::as_str)
    }
}

impl Default for ValidationRegistry {
    fn default() -> Self {
        Self::with_default_samplers([
            "PriceForSize",
            "PriceForNotional",
            "PriceForRestingQuantity",
            "Midpoint",
            "GuardedReference",
            "Microprice",
            "LinearCombination",
            "Constant",
            "Invalid",
            "Cond",
            "TimeClock",
            "EMA",
            "WeightedEMA",
            "VolumeClockedEMA",
            "BollingerBand",
            "Expression",
            "Accumulator",
            "Aggregate",
            "Hold",
            "PreviousPacket",
            "BookField",
            "PassiveOFIImpulse",
            "BlockchainAttr",
            "TradeAttrImpulse",
            "TradePacketAccumulatorImpulse",
            "MarketDataCounter",
            "Now",
            "TreeEnsemble",
        ])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub path: String,
    pub message: String,
}

impl ValidationError {
    pub(crate) fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

#[derive(Debug)]
pub enum ConfigError {
    Json(serde_json::Error),
    Validation(Vec<ValidationError>),
}

impl ConfigError {
    pub fn validation_errors(&self) -> &[ValidationError] {
        match self {
            Self::Validation(errors) => errors,
            Self::Json(_) => &[],
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => error.fmt(f),
            Self::Validation(errors) => {
                write!(f, "config validation failed")?;
                for error in errors {
                    write!(f, "\n- {error}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<serde_json::Error> for ConfigError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

#[derive(Default)]
pub(crate) struct SignalGraph {
    pub(crate) signal_ids: BTreeSet<SignalId>,
    pub(crate) dependencies: BTreeMap<SignalId, BTreeSet<SignalId>>,
}

pub(crate) fn validate_signals(
    signals: &[SignalConfig],
    registry: &ValidationRegistry,
    errors: &mut Vec<ValidationError>,
) -> SignalGraph {
    let mut graph = SignalGraph::default();

    for (index, signal) in signals.iter().enumerate() {
        let path = format!("signals[{index}]");
        let Some(id) = &signal.id else {
            errors.push(ValidationError::new(path, "missing signal id"));
            continue;
        };

        if !is_valid_signal_id(id.as_str()) {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                "signal id must have the form SignalName:identifier",
            ));
        }

        if !graph.signal_ids.insert(id.clone()) {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                format!("duplicate signal id {id}"),
            ));
        }

        let Some(signal_type) = &signal.signal_type else {
            errors.push(ValidationError::new(
                format!("{path}.type"),
                "missing signal type",
            ));
            continue;
        };

        if !registry.contains_signal_type(signal_type) {
            errors.push(ValidationError::new(
                format!("{path}.type"),
                format!("unknown signal type {signal_type}"),
            ));
        }

        if let Some((family, _)) = id.as_str().split_once(':')
            && family != signal_type
        {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                format!("signal id family {family} does not match type {signal_type}"),
            ));
        }
    }

    for (index, signal) in signals.iter().enumerate() {
        let Some(id) = &signal.id else {
            continue;
        };
        let dependencies = signal.dependencies();

        for dependency in &dependencies {
            if !graph.signal_ids.contains(dependency) {
                errors.push(ValidationError::new(
                    format!("signals[{index}]"),
                    format!("unknown signal dependency {dependency}"),
                ));
            }
        }

        graph.dependencies.insert(id.clone(), dependencies);
    }

    if let Some(cycle) = find_signal_cycle(&graph.dependencies) {
        let cycle = cycle
            .into_iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(" -> ");
        errors.push(ValidationError::new(
            "signals",
            format!("signal dependency cycle detected: {cycle}"),
        ));
    }

    graph
}

pub(crate) fn validate_output_signals(
    output_signals: &[SignalId],
    signal_ids: &BTreeSet<SignalId>,
    errors: &mut Vec<ValidationError>,
) {
    let mut seen = BTreeSet::new();
    for (index, signal_id) in output_signals.iter().enumerate() {
        if !signal_ids.contains(signal_id) {
            errors.push(ValidationError::new(
                format!("output_signals[{index}]"),
                format!("unknown output signal {signal_id}"),
            ));
        }
        if !seen.insert(signal_id.clone()) {
            errors.push(ValidationError::new(
                format!("output_signals[{index}]"),
                format!("duplicate output signal {signal_id}"),
            ));
        }
    }
}

pub(crate) fn validate_lookaheads(
    lookaheads: &[LookaheadConfig],
    signal_ids: &BTreeSet<SignalId>,
    errors: &mut Vec<ValidationError>,
) {
    let mut lookahead_ids = BTreeSet::new();
    for (index, lookahead) in lookaheads.iter().enumerate() {
        let path = format!("lookaheads[{index}]");
        match &lookahead.id {
            Some(id) => {
                if !is_valid_component_id(id) {
                    errors.push(ValidationError::new(
                        format!("{path}.id"),
                        "lookahead id must have the form LookaheadName:identifier",
                    ));
                }
                if !lookahead_ids.insert(id.clone()) {
                    errors.push(ValidationError::new(
                        format!("{path}.id"),
                        format!("duplicate lookahead id {id}"),
                    ));
                }
            }
            None => errors.push(ValidationError::new(
                format!("{path}.id"),
                "missing lookahead id",
            )),
        }

        let Some(lookahead_type) = &lookahead.lookahead_type else {
            errors.push(ValidationError::new(
                format!("{path}.type"),
                "missing lookahead type",
            ));
            continue;
        };

        match lookahead_type.as_str() {
            "TimeLookahead" => {
                validate_signal_ref_param(
                    &lookahead.params,
                    &path,
                    "signal",
                    signal_ids,
                    errors,
                );
                validate_positive_param(&lookahead.params, &path, "seconds", errors);
            }
            "TradeCountLookahead" | "BBOPriceChangeLookahead" | "BBOQuantityChangeLookahead" => {
                validate_signal_ref_param(
                    &lookahead.params,
                    &path,
                    "signal",
                    signal_ids,
                    errors,
                );
                validate_string_param(&lookahead.params, &path, "instrument", errors);
                validate_positive_integer_param(&lookahead.params, &path, "length", errors);
            }
            "VolumeLookahead" => {
                validate_signal_ref_param(
                    &lookahead.params,
                    &path,
                    "signal",
                    signal_ids,
                    errors,
                );
                validate_string_param(&lookahead.params, &path, "instrument", errors);
                validate_positive_param(&lookahead.params, &path, "volume", errors);
            }
            "SignalLookahead" => {
                for field in ["observation_signal", "clock_signal", "threshold_signal"] {
                    validate_signal_ref_param(
                        &lookahead.params,
                        &path,
                        field,
                        signal_ids,
                        errors,
                    );
                }
            }
            other => errors.push(ValidationError::new(
                format!("{path}.type"),
                format!("unknown lookahead type {other}"),
            )),
        }
    }
}

pub(crate) fn validate_actors(
    actors: &[ActorConfig],
    signal_ids: &BTreeSet<SignalId>,
    global_projectors: &BTreeMap<String, usize>,
    errors: &mut Vec<ValidationError>,
) {
    let mut actor_ids = BTreeSet::new();

    for (index, actor) in actors.iter().enumerate() {
        let path = format!("actors[{index}]");
        let fields = actor.fields();
        let owner = fields.id.to_string();

        if !actor_ids.insert(fields.id.clone()) {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                format!("duplicate actor id {}", fields.id),
            ));
        }

        if !signal_ids.contains(fields.valuation) {
            errors.push(ValidationError::new(
                format!("{path}.valuation"),
                format!("unknown valuation signal {}", fields.valuation),
            ));
        }
        for (field, side_valuation) in [
            ("bid_valuation", fields.bid_valuation),
            ("ask_valuation", fields.ask_valuation),
        ] {
            let Some(side_valuation) = side_valuation else {
                continue;
            };
            if actor.as_quoter().is_none() {
                errors.push(ValidationError::new(
                    format!("{path}.{field}"),
                    format!("only a Quoter takes {field}"),
                ));
            } else if !signal_ids.contains(side_valuation) {
                errors.push(ValidationError::new(
                    format!("{path}.{field}"),
                    format!("unknown valuation signal {side_valuation}"),
                ));
            }
        }

        // Iterations divide by the quantity, so it must be positive.
        validate_positive_option(Some(fields.quantity), &format!("{owner}.quantity"), errors);
        for (field, value) in [
            ("baseline_edge_bps", fields.baseline_edge_bps),
            ("prop_skew_entry", fields.prop_skew_entry),
            ("prop_skew_exit", fields.prop_skew_exit),
        ] {
            validate_non_negative_option(Some(value), &format!("{owner}.{field}"), errors);
        }
        let is_quoter = actor.as_quoter().is_some();
        validate_iteration_params(
            &fields.iterations,
            &owner,
            is_quoter,
            LOCAL_ITERATION_FIELDS,
            errors,
        );
        validate_actor_global_position_params(
            &fields,
            &owner,
            is_quoter,
            global_projectors,
            errors,
        );

        if let Some(quoter) = actor.as_quoter() {
            validate_non_negative_option(
                Some(quoter.prop_maintain),
                &format!("{owner}.prop_maintain"),
                errors,
            );
            validate_non_negative_option(
                Some(quoter.prop_improve),
                &format!("{owner}.prop_improve"),
                errors,
            );
            validate_quoter_levels(quoter, &owner, errors);
            validate_quoter_venue_rules(quoter, actor.instrument(), &path, errors);
        }
    }
}

/// What the actor's venue lets a Quoter do, from the venue capability table,
/// so live validation and strategy simulation refuse the same strategies.
///
/// - A `amend` Quoter needs a venue with a native amend. Sent as a cancel
///   and a separate submit, an amend of an order that has just filled still
///   rests the new order while the strategy sees the filled one as resting;
///   each requote then stacks another order. KURU2 sends a post-only Quoter's
///   amend as one in-place `replaceBySlotPacked` op, so it takes a post-only
///   `amend` Quoter only.
/// - Crystal and Perpl refuse resting orders that could take liquidity, so a
///   Quoter left at the default `post_only: false` would have every order
///   rejected.
fn validate_quoter_venue_rules(
    quoter: &QuoterConfig,
    instrument: &InstrumentId,
    path: &str,
    errors: &mut Vec<ValidationError>,
) {
    let venue = instrument
        .as_str()
        .split_once('.')
        .map_or(instrument.as_str(), |(venue, _)| venue);
    let capabilities = venue_capabilities(venue);
    if quoter.price_change_mode == PriceChangeMode::Amend
        && !capabilities.allows_amend(quoter.post_only)
    {
        let message = if capabilities.amend == AmendSupport::PostOnlyOnly {
            format!(
                "{venue} sends an amend as one in-place replace only for a post-only Quoter; set \
                 post_only: true, or use cancel_then_submit, cancel_and_submit, or submit_then_cancel"
            )
        } else {
            format!(
                "{venue} has no native amend; use cancel_then_submit, cancel_and_submit, or submit_then_cancel"
            )
        };
        errors.push(ValidationError::new(
            format!("{path}.price_change_mode"),
            message,
        ));
    }
    if capabilities.requires_post_only && !quoter.post_only {
        errors.push(ValidationError::new(
            format!("{path}.post_only"),
            format!("{venue} only accepts post-only resting orders; set post_only to true"),
        ));
    }
}

pub(crate) fn validate_global_position_projectors(
    projectors: &[GlobalPositionProjectorConfig],
    errors: &mut Vec<ValidationError>,
) -> BTreeMap<String, usize> {
    let mut projector_ids = BTreeMap::new();

    for (index, projector) in projectors.iter().enumerate() {
        let path = format!("global_position_projectors[{index}]");
        let Some(id) = &projector.id else {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                "missing projector id",
            ));
            continue;
        };

        if !is_valid_component_id(id) {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                "projector id must have the form ProjectorName:identifier",
            ));
        }

        if projector_ids.insert(id.clone(), 0).is_some() {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                format!("duplicate projector id {id}"),
            ));
        }

        let Some(projector_type) = &projector.projector_type else {
            errors.push(ValidationError::new(
                format!("{path}.type"),
                "missing projector type",
            ));
            continue;
        };

        if let Some((family, _)) = id.split_once(':')
            && family != projector_type
        {
            errors.push(ValidationError::new(
                format!("{path}.id"),
                format!("projector id family {family} does not match type {projector_type}"),
            ));
        }

        match projector_type.as_str() {
            "LinearProjector" => {
                if let Some(len) = validate_linear_projector(&projector.params, &path, errors) {
                    projector_ids.insert(id.clone(), len);
                }
            }
            other => errors.push(ValidationError::new(
                format!("{path}.type"),
                format!("unknown global position projector type {other}"),
            )),
        }
    }

    projector_ids
}

pub(crate) fn validate_pnl_monitor_params(
    params: &PnlMonitorParams,
    errors: &mut Vec<ValidationError>,
) {
    let reduce = validate_non_negative_option(
        params.drawdown_reduce,
        "pnl_monitor_params.drawdown_reduce",
        errors,
    );
    let shutdown = validate_non_negative_option(
        params.drawdown_shutdown,
        "pnl_monitor_params.drawdown_shutdown",
        errors,
    );
    validate_optional_non_negative_number(
        params.pnl_mark_resume_delay_seconds,
        "pnl_monitor_params.pnl_mark_resume_delay_seconds",
        errors,
    );

    if let (Some(reduce), Some(shutdown)) = (reduce, shutdown)
        && reduce > shutdown
    {
        errors.push(ValidationError::new(
            "pnl_monitor_params",
            "drawdown_reduce must be less than or equal to drawdown_shutdown",
        ));
    }
}

fn validate_linear_projector(
    params: &Map<String, Value>,
    owner: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<usize> {
    let instruments = validate_instrument_array_param(params, owner, "instruments", errors)?;
    let weights = validate_number_array_param(params, owner, "weights", errors)?;

    if instruments.is_empty() {
        errors.push(ValidationError::new(
            format!("{owner}.instruments"),
            "must be non-empty",
        ));
        return None;
    }
    if instruments.len() != weights.len() {
        errors.push(ValidationError::new(
            owner,
            "instruments and weights must have the same length",
        ));
        return None;
    }
    for (index, weight) in weights.iter().enumerate() {
        if *weight == 0.0 {
            errors.push(ValidationError::new(
                format!("{owner}.weights[{index}]"),
                "must be non-zero",
            ));
        }
    }

    Some(instruments.len())
}

fn validate_actor_global_position_params(
    fields: &ActorFields<'_>,
    owner: &str,
    is_quoter: bool,
    global_projectors: &BTreeMap<String, usize>,
    errors: &mut Vec<ValidationError>,
) {
    let Some(projector) = fields.global_position_projector else {
        if fields.any_global_field() {
            errors.push(ValidationError::new(
                owner,
                "global position params require global_position_projector",
            ));
        }
        return;
    };

    let projector_len = match global_projectors.get(projector) {
        Some(projector_len) => Some(*projector_len),
        None => {
            errors.push(ValidationError::new(
                format!("{owner}.global_position_projector"),
                format!("unknown global position projector {projector}"),
            ));
            None
        }
    };

    validate_iteration_params(
        &fields.global_iterations,
        owner,
        is_quoter,
        GLOBAL_ITERATION_FIELDS,
        errors,
    );
    for (field, value) in [
        ("prop_skew_global_entry", fields.prop_skew_global_entry),
        ("prop_skew_global_exit", fields.prop_skew_global_exit),
    ] {
        validate_non_negative_option(value, &format!("{owner}.{field}"), errors);
    }
    let output_index_path = format!("{owner}.global_position_projector_output_index");
    match fields.global_position_projector_output_index {
        None => errors.push(ValidationError::new(
            output_index_path,
            "missing integer field",
        )),
        Some(output_index) => {
            if let Some(projector_len) = projector_len
                && output_index as usize >= projector_len
            {
                errors.push(ValidationError::new(
                    output_index_path,
                    format!("must be less than projector output length {projector_len}"),
                ));
            }
        }
    }
}

pub(crate) fn validate_optional_non_negative_number(
    value: Option<f64>,
    path: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<f64> {
    let value = value?;
    if !value.is_finite() {
        errors.push(ValidationError::new(path, "must be finite"));
        return None;
    }
    if value < 0.0 {
        errors.push(ValidationError::new(path, "must be non-negative"));
        return None;
    }
    Some(value)
}

pub(crate) fn validate_samplers(
    samplers: &[SamplerConfig],
    registry: &ValidationRegistry,
    signal_ids: &BTreeSet<SignalId>,
    errors: &mut Vec<ValidationError>,
) {
    let mut sampler_ids = BTreeSet::new();
    for (index, sampler) in samplers.iter().enumerate() {
        let path = format!("samplers[{index}]");
        if let Some(id) = &sampler.id {
            if !is_valid_component_id(id) {
                errors.push(ValidationError::new(
                    format!("{path}.id"),
                    "sampler id must have the form SamplerName:identifier",
                ));
            }
            if !sampler_ids.insert(id.clone()) {
                errors.push(ValidationError::new(
                    format!("{path}.id"),
                    format!("duplicate sampler id {id}"),
                ));
            }
        }

        let Some(sampler_type) = &sampler.sampler_type else {
            errors.push(ValidationError::new(
                format!("{path}.type"),
                "missing sampler type",
            ));
            continue;
        };

        if !registry.contains_sampler_type(sampler_type) {
            errors.push(ValidationError::new(
                format!("{path}.type"),
                format!("unknown sampler type {sampler_type}"),
            ));
        }

        match sampler_type.as_str() {
            "BookSampler" => {
                validate_string_param(&sampler.params, &path, "instrument", errors);
                if sampler.params.contains_key("bbo_only") {
                    errors.push(ValidationError::new(
                        format!("{path}.bbo_only"),
                        "use bbo_price_only or bbo_quantity_only",
                    ));
                }
                if let Some(value) = sampler.params.get("bbo_price_only") {
                    validate_bool_value(value, &path, "bbo_price_only", errors);
                }
                if let Some(value) = sampler.params.get("bbo_quantity_only") {
                    validate_bool_value(value, &path, "bbo_quantity_only", errors);
                }
                if let Some(value) = sampler.params.get("intra_packet") {
                    validate_bool_value(value, &path, "intra_packet", errors);
                }
            }
            "TradeSampler" => {
                validate_string_param(&sampler.params, &path, "instrument", errors);
                if sampler.params.contains_key("end_of_packet") {
                    errors.push(ValidationError::new(
                        format!("{path}.end_of_packet"),
                        "use intra_packet",
                    ));
                }
                if sampler.params.contains_key("min_quantity") {
                    validate_non_negative_param(&sampler.params, &path, "min_quantity", errors);
                }
                if let Some(value) = sampler.params.get("intra_packet") {
                    validate_bool_value(value, &path, "intra_packet", errors);
                }
            }
            "ClockSampler" => {
                validate_positive_param(&sampler.params, &path, "interval_ms", errors);
            }
            "EOPSignalSampler" => {
                validate_signal_ref_param(
                    &sampler.params,
                    &path,
                    "input_signal",
                    signal_ids,
                    errors,
                );
                validate_signal_ref_param(
                    &sampler.params,
                    &path,
                    "threshold",
                    signal_ids,
                    errors,
                );
                match sampler.params.get("mode").and_then(Value::as_str) {
                    Some("absolute" | "relative") => {}
                    Some(other) => errors.push(ValidationError::new(
                        format!("{path}.mode"),
                        format!("must be absolute or relative, got {other}"),
                    )),
                    None if sampler.params.contains_key("mode") => errors.push(
                        ValidationError::new(format!("{path}.mode"), "must be a string"),
                    ),
                    None => errors.push(ValidationError::new(
                        format!("{path}.mode"),
                        "missing string field",
                    )),
                }
            }
            "ImpulseSampler" => {
                validate_signal_ref_param(
                    &sampler.params,
                    &path,
                    "input_signal",
                    signal_ids,
                    errors,
                );
            }
            _ => {}
        }
    }
}

fn validate_signal_ref_param(
    params: &Map<String, Value>,
    owner: &str,
    field: &str,
    signal_ids: &BTreeSet<SignalId>,
    errors: &mut Vec<ValidationError>,
) {
    let path = format!("{owner}.{field}");
    match params.get(field) {
        Some(Value::String(value)) => {
            let id = SignalId::from(value.as_str());
            if !signal_ids.contains(&id) {
                errors.push(ValidationError::new(
                    path,
                    format!("unknown signal {value}"),
                ));
            }
        }
        Some(_) => errors.push(ValidationError::new(path, "must be a string")),
        None => errors.push(ValidationError::new(path, "missing string field")),
    }
}

pub(crate) fn validate_feeds(feeds: &[FeedConfig], errors: &mut Vec<ValidationError>) {
    for (index, feed) in feeds.iter().enumerate() {
        validate_string_param(
            &feed.params,
            &format!("feeds[{index}]"),
            "instrument",
            errors,
        );
    }
}

/// A feed setting names an instrument the strategy has a feed for, and asks
/// for a depth that can be kept.
pub(crate) fn validate_feed_settings(
    feed_settings: &BTreeMap<InstrumentId, FeedSettings>,
    feeds: &[FeedConfig],
    errors: &mut Vec<ValidationError>,
) {
    let subscribed: BTreeSet<&str> = feeds
        .iter()
        .filter_map(|feed| feed.params.get("instrument").and_then(Value::as_str))
        .collect();
    for (instrument, settings) in feed_settings {
        let owner = format!("feed_settings.{instrument}");
        if !subscribed.contains(instrument.as_str()) {
            errors.push(ValidationError::new(
                owner.clone(),
                "names an instrument with no feed",
            ));
        }
        if let Some(bps) = settings.max_book_depth_bps
            && !(bps.is_finite() && bps >= 0.0)
        {
            errors.push(ValidationError::new(
                format!("{owner}.max_book_depth_bps"),
                "must be a non-negative number of basis points, or 0 to keep every level",
            ));
        }
    }
}

/// Each override names one of the strategy's feeds and allows it a positive
/// number of seconds.
/// The longest `max_feed_silence_seconds` a feed may set: a day. A limit is a
/// wall-clock deadline the live loop wakes for, so it must stay far from
/// overflowing nanoseconds.
const MAX_FEED_SILENCE_SECONDS: f64 = 86_400.0;

pub(crate) fn validate_max_feed_silence(
    max_feed_silence_seconds: &BTreeMap<InstrumentId, f64>,
    feeds: &[FeedConfig],
    errors: &mut Vec<ValidationError>,
) {
    let subscribed: BTreeSet<&str> = feeds
        .iter()
        .filter_map(|feed| feed.params.get("instrument").and_then(Value::as_str))
        .collect();
    for (instrument, seconds) in max_feed_silence_seconds {
        let owner = format!("max_feed_silence_seconds.{instrument}");
        if !subscribed.contains(instrument.as_str()) {
            errors.push(ValidationError::new(
                owner.clone(),
                "names an instrument with no feed",
            ));
        }
        if !(seconds.is_finite() && *seconds > 0.0 && *seconds <= MAX_FEED_SILENCE_SECONDS) {
            errors.push(ValidationError::new(
                owner,
                format!("must be a positive number of seconds, at most {MAX_FEED_SILENCE_SECONDS}"),
            ));
        }
    }
}

pub(crate) fn validate_strategy_id(
    strategy_id: Option<&StrategyId>,
    errors: &mut Vec<ValidationError>,
) {
    let Some(strategy_id) = strategy_id else {
        errors.push(ValidationError::new("strategy_id", "missing strategy id"));
        return;
    };

    if !is_valid_component_id(strategy_id.as_str()) {
        errors.push(ValidationError::new(
            "strategy_id",
            "strategy id must have the form StrategyName:identifier",
        ));
    }
}

/// The config path of venue `index`: `venue` when the file named one,
/// `venues[index]` when it listed them.
pub(crate) fn venue_path(listed_venues: bool, index: usize) -> String {
    if listed_venues {
        format!("venues[{index}]")
    } else {
        "venue".to_owned()
    }
}

/// Every venue on its own, then what holds across them: at least one, one
/// instrument each, and, with several, a separate signing key for each.
pub(crate) fn validate_venues(
    venues: &[VenueConfig],
    listed_venues: bool,
    errors: &mut Vec<ValidationError>,
) {
    if venues.is_empty() {
        errors.push(ValidationError::new(
            "venues",
            "must list at least one venue",
        ));
        return;
    }
    for (index, venue) in venues.iter().enumerate() {
        let mut venue_errors = Vec::new();
        validate_venue(venue, &mut venue_errors);
        validate_private_key_env(venue, &mut venue_errors);
        // The checks name fields `venue.<field>`; name this venue instead.
        let path = venue_path(listed_venues, index);
        errors.extend(venue_errors.into_iter().map(|mut error| {
            if let Some(field) = error.path.strip_prefix("venue.") {
                error.path = format!("{path}.{field}");
            }
            error
        }));
    }
    let mut instruments = BTreeMap::new();
    for (index, venue) in venues.iter().enumerate() {
        let Some(instrument) = venue.instrument() else {
            continue;
        };
        if let Some(first) = instruments.insert(instrument, index) {
            errors.push(ValidationError::new(
                format!("{}.instrument", venue_path(listed_venues, index)),
                format!(
                    "{instrument} is already traded by {}; each instrument has one venue",
                    venue_path(listed_venues, first)
                ),
            ));
        }
    }
    if venues.len() > 1 {
        validate_separate_signing_keys(venues, listed_venues, errors);
    }
}

/// `private_key_env` names an environment variable.
fn validate_private_key_env(venue: &VenueConfig, errors: &mut Vec<ValidationError>) {
    validate_env_names(
        &[(venue.configured_private_key_env(), "venue.private_key_env")],
        errors,
    );
}

/// Venues signing with one key must not collide on its nonces (see
/// [`crate::KeyUse::can_share`]): a KURU2 venue through Relay can share a key
/// with a Perpl or Crystal venue, but two venues that each send their own
/// transactions cannot. A venue that sets no `private_key_env` signs with
/// `STRATEGY_PRIVATE_KEY`. Two names holding the same key are refused at
/// startup, when the keys are read.
fn validate_separate_signing_keys(
    venues: &[VenueConfig],
    listed_venues: bool,
    errors: &mut Vec<ValidationError>,
) {
    let mut by_key: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, venue) in venues.iter().enumerate() {
        if !venue.signs_with_key() {
            continue;
        }
        by_key
            .entry(venue.private_key_env())
            .or_default()
            .push(index);
    }
    for (name, indices) in by_key {
        let uses: Vec<_> = indices
            .iter()
            .map(|&index| venues[index].key_use())
            .collect();
        if crate::KeyUse::can_share(&uses) {
            continue;
        }
        let paths: Vec<_> = indices
            .iter()
            .map(|&index| venue_path(listed_venues, index))
            .collect();
        errors.push(ValidationError::new(
            format!("{}.private_key_env", paths[paths.len() - 1]),
            format!(
                "{} all sign with {name}, and their nonces would collide; give each venue \
                 that sends its own transactions (Perpl, Crystal, Kuru2 direct, Univ3, Univ4) or trades \
                 HelloTrade, Hyperliquid, Kraken, Lighter, or Coinbase its own key. A Kuru2 venue through Relay may share \
                 one",
                paths.join(", ")
            ),
        ));
    }
    // API-key venues (Kraken, OKX, Binance, Bybit, Coinbase) must not share an
    // API key / account across two venues on the same exchange in one strategy.
    validate_distinct_api_key_envs(
        venues,
        listed_venues,
        "api_key_env",
        |venue| match venue {
            VenueConfig::Kraken(kraken) => Some(kraken.api_key_env()),
            _ => None,
        },
        |paths, name| {
            format!(
                "{paths} all use Kraken API key {name}; give each Kraken venue its own API key and account"
            )
        },
        errors,
    );
    validate_distinct_api_key_envs(
        venues,
        listed_venues,
        "api_key_env",
        |venue| match venue {
            VenueConfig::Okx(okx) => Some(okx.api_key_env()),
            _ => None,
        },
        |paths, name| {
            format!(
                "{paths} all use OKX API key {name}; give each OKX venue its own API key and account"
            )
        },
        errors,
    );
    validate_distinct_api_key_envs(
        venues,
        listed_venues,
        "api_key_env",
        |venue| match venue {
            VenueConfig::Binance(binance) => Some(binance.api_key_env()),
            _ => None,
        },
        |paths, name| {
            format!(
                "{paths} all use Binance API key {name}; give each Binance venue its own API key and account"
            )
        },
        errors,
    );
    validate_distinct_api_key_envs(
        venues,
        listed_venues,
        "api_key_env",
        |venue| match venue {
            VenueConfig::Bybit(bybit) => Some(bybit.api_key_env()),
            _ => None,
        },
        |paths, name| {
            format!(
                "{paths} all use Bybit API key {name}; give each Bybit venue its own API key and account"
            )
        },
        errors,
    );
    validate_distinct_api_key_envs(
        venues,
        listed_venues,
        "api_key_name_env",
        |venue| match venue {
            VenueConfig::Coinbase(cb) => Some(cb.api_key_name_env()),
            _ => None,
        },
        |paths, name| {
            format!(
                "{paths} all use Coinbase API key name env {name}; give each Coinbase venue its own API key and portfolio"
            )
        },
        errors,
    );
}

fn validate_distinct_api_key_envs<'a>(
    venues: &'a [VenueConfig],
    listed_venues: bool,
    field: &str,
    env_for: impl Fn(&'a VenueConfig) -> Option<&'a str>,
    message: impl Fn(&str, &str) -> String,
    errors: &mut Vec<ValidationError>,
) {
    let mut by_env: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, venue) in venues.iter().enumerate() {
        if let Some(name) = env_for(venue) {
            by_env.entry(name).or_default().push(index);
        }
    }
    for (name, indices) in by_env {
        if indices.len() <= 1 {
            continue;
        }
        let paths: Vec<_> = indices
            .iter()
            .map(|&index| venue_path(listed_venues, index))
            .collect();
        errors.push(ValidationError::new(
            format!("{}.{field}", paths[paths.len() - 1]),
            message(&paths.join(", "), name),
        ));
    }
}

pub(crate) fn validate_venue(venue: &VenueConfig, errors: &mut Vec<ValidationError>) {
    validate_optional_non_negative_number(
        venue.target_base_quantity(),
        "venue.target_base_quantity",
        errors,
    );
    match venue {
        VenueConfig::Kuru2(config) => validate_kuru2_venue(config, errors),
        VenueConfig::Crystal(config) => validate_crystal_venue(config, errors),
        VenueConfig::HelloTrade(config) => validate_hellotrade_venue(config, errors),
        VenueConfig::Hyperliquid(config) => validate_hyperliquid_venue(config, errors),
        VenueConfig::Kraken(config) => validate_kraken_venue(config, errors),
        VenueConfig::Lighter(config) => validate_lighter_venue(config, errors),
        VenueConfig::Okx(config) => validate_okx_venue(config, errors),
        VenueConfig::Coinbase(config) => validate_coinbase_venue(config, errors),
        VenueConfig::Perpl(config) => validate_perpl_venue(config, errors),
        VenueConfig::Binance(config) => validate_binance_venue(config, errors),
        VenueConfig::Aster(config) => validate_aster_venue(config, errors),
        VenueConfig::Bybit(config) => validate_bybit_venue(config, errors),
        VenueConfig::Univ3(config) => crate::clmm_validation::validate_univ3_venue(config, errors),
        VenueConfig::Univ4(config) => crate::clmm_validation::validate_univ4_venue(config, errors),
    }
}

/// The venue's instrument, which must be one of its own: `VENUE.SYMBOL`.
pub(crate) fn validate_venue_instrument(
    instrument: Option<&InstrumentId>,
    prefix: &str,
    venue: &str,
    errors: &mut Vec<ValidationError>,
) {
    match instrument {
        None => errors.push(ValidationError::new(
            "venue.instrument",
            "missing instrument",
        )),
        Some(instrument) if !instrument.as_str().starts_with(prefix) => {
            errors.push(ValidationError::new(
                "venue.instrument",
                format!("{venue} instruments start with {prefix}"),
            ))
        }
        Some(_) => {}
    }
}

/// Optional limits such as timeouts and gas caps: unset takes the default,
/// but zero is a mistake, not "none".
pub(crate) fn validate_nonzero_options(
    values: &[(Option<u64>, &str)],
    errors: &mut Vec<ValidationError>,
) {
    for (value, path) in values {
        if *value == Some(0) {
            errors.push(ValidationError::new(*path, "must be positive"));
        }
    }
}

/// The per-order caps every live venue enforces; unset leaves one unchecked.
pub(crate) fn validate_order_caps(
    max_order_quantity: Option<f64>,
    max_order_quote_notional: Option<f64>,
    errors: &mut Vec<ValidationError>,
) {
    for (value, path) in [
        (max_order_quantity, "venue.max_order_quantity"),
        (max_order_quote_notional, "venue.max_order_quote_notional"),
    ] {
        if value.is_some() {
            validate_positive_option(value, path, errors);
        }
    }
}

fn validate_hellotrade_venue(venue: &HelloTradeVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(
        venue.instrument.as_ref(),
        "HELLOTRADE.",
        "HelloTrade",
        errors,
    );
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(venue.native_id.as_deref(), "venue.native_id", errors);
    // HelloTrade takes whole leverage; its cap is checked at startup.
    if let Some(leverage) = validate_positive_option(venue.leverage, "venue.leverage", errors)
        && (leverage.fract() != 0.0 || leverage > f64::from(u32::MAX / 100))
    {
        errors.push(ValidationError::new(
            "venue.leverage",
            "must be a whole number, e.g. 5",
        ));
    }
    for (value, path) in [
        (venue.maker_fee_bps, "venue.maker_fee_bps"),
        (venue.taker_fee_bps, "venue.taker_fee_bps"),
    ] {
        if value.is_some_and(|bps| !valid_fee_bps(bps)) {
            errors.push(ValidationError::new(
                path,
                format!("must be in bps, below {MAX_FEE_BPS} in magnitude (2 is 0.02%)"),
            ));
        }
    }
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_hyperliquid_venue(venue: &HyperliquidVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(
        venue.instrument.as_ref(),
        "HYPERLIQUID.",
        "Hyperliquid",
        errors,
    );
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(venue.native_id.as_deref(), "venue.native_id", errors);
    // Order entry trades main-dex perps only: a spot pair (`@107`,
    // `PURR/USDC`) or a builder-dex perp (`xyz:TSLA`) has other asset IDs.
    if let Some(coin) = venue.native_id.as_deref()
        && (coin.starts_with('@') || coin.contains('/') || coin.contains(':'))
    {
        errors.push(ValidationError::new(
            "venue.native_id",
            "must be a perp on Hyperliquid's main dex, such as BTC",
        ));
    }
    // Hyperliquid takes whole leverage; its cap is checked at startup.
    validate_whole_leverage(venue.leverage, errors);
    if let Some(account) = venue.account_address.as_deref()
        && !is_address(account)
    {
        errors.push(ValidationError::new(
            "venue.account_address",
            "must be a 0x-prefixed 20-byte hex address",
        ));
    }
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_kraken_venue(venue: &KrakenVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "KRAKEN.", "Kraken", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(venue.native_id.as_deref(), "venue.native_id", errors);
    if let Some(pair) = venue.native_id.as_deref()
        && !pair.trim().is_empty()
    {
        let valid_pair = pair
            .split_once('/')
            .is_some_and(|(base, quote)| !base.is_empty() && !quote.is_empty() && !quote.contains('/'));
        if !valid_pair {
            errors.push(ValidationError::new(
                "venue.native_id",
                "must be a Kraken websocket v2 spot pair, such as BTC/USD",
            ));
        }
    }
    validate_env_names(
        &[(venue.api_key_env.as_deref(), "venue.api_key_env")],
        errors,
    );
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_lighter_venue(venue: &LighterVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "LIGHTER.", "Lighter", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    match venue.market_index {
        None => errors.push(ValidationError::new(
            "venue.market_index",
            "missing integer field",
        )),
        Some(index) if index < 0 => errors.push(ValidationError::new(
            "venue.market_index",
            "must be a market index, such as 91",
        )),
        Some(_) => {}
    }
    match venue.account_index {
        None => errors.push(ValidationError::new(
            "venue.account_index",
            "missing integer field",
        )),
        Some(index) if index < 1 => errors.push(ValidationError::new(
            "venue.account_index",
            "must be the account's index, a positive integer",
        )),
        Some(_) => {}
    }
    // Lighter reserves API keys 0 to 3 for its own apps, and 255 is no key.
    match venue.api_key_index {
        None => errors.push(ValidationError::new(
            "venue.api_key_index",
            "missing integer field",
        )),
        Some(index) if !(4..=254).contains(&index) => errors.push(ValidationError::new(
            "venue.api_key_index",
            "must be from 4 to 254",
        )),
        Some(_) => {}
    }
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_okx_venue(venue: &OkxVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "OKX.", "Okx", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(venue.native_id.as_deref(), "venue.native_id", errors);
    if let (Some(instrument), Some(native_id)) = (venue.instrument.as_ref(), venue.native_id.as_deref()) {
        if let Some((_, symbol)) = instrument.as_str().split_once('.') {
            let inst_perp = monte_core::is_perp_symbol(symbol);
            let native_perp = native_id.ends_with("-SWAP");
            if inst_perp != native_perp {
                errors.push(ValidationError::new(
                    "venue.native_id",
                    format!(
                        "native_id {native_id:?} does not match {} instrument {instrument}",
                        if inst_perp { "perpetual" } else { "spot" }
                    ),
                ));
            }
        }
    }
    if venue.is_perp() {
        validate_whole_leverage(venue.leverage, errors);
        if venue.target_base_quantity.is_some() {
            errors.push(ValidationError::new(
                "venue.target_base_quantity",
                "only used for spot pairs, not perpetual swaps",
            ));
        }
    } else {
        if venue.leverage.is_some() {
            errors.push(ValidationError::new(
                "venue.leverage",
                "only used for perpetual swaps, not spot pairs",
            ));
        }
        // `target_base_quantity` is validated once in `validate_venue`.
    }
    validate_env_names(
        &[
            (venue.api_key_env.as_deref(), "venue.api_key_env"),
            (venue.api_secret_env.as_deref(), "venue.api_secret_env"),
            (
                venue.api_passphrase_env.as_deref(),
                "venue.api_passphrase_env",
            ),
        ],
        errors,
    );
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_aster_venue(venue: &crate::AsterVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "ASTER.", "Aster", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(venue.symbol.as_deref(), "venue.symbol", errors);
    if let Some(symbol) = venue.symbol.as_deref()
        && (!symbol.ends_with("USDT") || !symbol.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            || venue.instrument.as_ref().is_some_and(|id| id.as_str() != format!("ASTER.{symbol}P")))
    {
        errors.push(ValidationError::new("venue.symbol", "must match the Aster USDT perpetual instrument"));
    }
    validate_env_names(&[
        (venue.user_env.as_deref(), "venue.user_env"),
        (venue.signer_env.as_deref(), "venue.signer_env"),
        (venue.private_key_env.as_deref(), "venue.private_key_env"),
    ], errors);
    validate_nonzero_options(&[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")], errors);
    validate_order_caps(venue.max_order_quantity, venue.max_order_quote_notional, errors);
}

fn validate_binance_venue(venue: &BinanceVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "BINANCE.", "Binance", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(venue.symbol.as_deref(), "venue.symbol", errors);
    if let Some(symbol) = venue.symbol.as_deref()
        && (symbol.is_empty()
            || !symbol
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
    {
        errors.push(ValidationError::new(
            "venue.symbol",
            "must be uppercase ASCII letters and digits, e.g. BTCUSDT",
        ));
    }

    let inferred = venue
        .instrument
        .as_ref()
        .and_then(|id| id.as_str().strip_prefix("BINANCE."))
        .map(|sym| {
            if monte_core::is_perp_symbol(sym) {
                BinanceCategoryConfig::Perp
            } else {
                BinanceCategoryConfig::Spot
            }
        });
    if let (Some(explicit), Some(inferred)) = (venue.category, inferred)
        && explicit != inferred
    {
        errors.push(ValidationError::new(
            "venue.category",
            "does not match venue.instrument (perp instruments end in P)",
        ));
    }

    match venue.resolved_category() {
        Some(BinanceCategoryConfig::Perp) => {
            validate_whole_leverage(venue.leverage, errors);
            if venue.target_base_quantity.is_some() {
                errors.push(ValidationError::new(
                    "venue.target_base_quantity",
                    "only used for Binance spot; perps read position from the account",
                ));
            }
        }
        Some(BinanceCategoryConfig::Spot) => {
            if venue.leverage.is_some() {
                errors.push(ValidationError::new(
                    "venue.leverage",
                    "only used for Binance perp, not spot",
                ));
            }
        }
        None => {}
    }

    validate_env_names(
        &[
            (venue.api_key_env.as_deref(), "venue.api_key_env"),
            (venue.api_secret_env.as_deref(), "venue.api_secret_env"),
        ],
        errors,
    );
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_coinbase_venue(venue: &CoinbaseVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "COINBASE.", "Coinbase", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(venue.product_id.as_deref(), "venue.product_id", errors);
    if let Some(product_id) = venue.product_id.as_deref()
        && !product_id.trim().is_empty()
    {
        let valid_spot = product_id.split_once('-').is_some_and(|(base, quote)| {
            !base.is_empty()
                && !quote.is_empty()
                && !quote.contains('-')
                && !quote.eq_ignore_ascii_case("PERP")
                && !quote.eq_ignore_ascii_case("INTX")
                && base.bytes().all(|b| b.is_ascii_alphanumeric())
                && quote.bytes().all(|b| b.is_ascii_alphanumeric())
        });
        if !valid_spot {
            errors.push(ValidationError::new(
                "venue.product_id",
                "must be a Coinbase spot product ID, such as MON-USD or BTC-USD",
            ));
        }
    }
    validate_env_names(
        &[(venue.api_key_name_env.as_deref(), "venue.api_key_name_env")],
        errors,
    );
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_whole_leverage(leverage: Option<f64>, errors: &mut Vec<ValidationError>) {
    if let Some(leverage) = validate_positive_option(leverage, "venue.leverage", errors)
        && (leverage.fract() != 0.0 || leverage > f64::from(u32::MAX))
    {
        errors.push(ValidationError::new(
            "venue.leverage",
            "must be a whole number, e.g. 5",
        ));
    }
}

fn validate_env_names(fields: &[(Option<&str>, &str)], errors: &mut Vec<ValidationError>) {
    for &(name, field) in fields {
        if name.is_some_and(|name| !is_env_name(name)) {
            errors.push(ValidationError::new(
                field,
                "must name an environment variable: letters, digits, and underscores",
            ));
        }
    }
}

pub(crate) fn is_address(value: &str) -> bool {
    value
        .strip_prefix("0x")
        .is_some_and(|digits| digits.len() == 40 && digits.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn validate_crystal_venue(venue: &CrystalVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "CRYSTAL.", "Crystal", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(
        venue.market_address.as_deref(),
        "venue.market_address",
        errors,
    );
    if let Some(router) = venue.router_address.as_deref() {
        validate_required_string_option(Some(router), "venue.router_address", errors);
    }
    if venue.deposited_balances.is_none() {
        errors.push(ValidationError::new(
            "venue.deposited_balances",
            "required: true settles from Crystal deposits, false from the wallet",
        ));
    }
    validate_nonzero_options(
        &[
            (venue.pending_timeout_secs, "venue.pending_timeout_secs"),
            (venue.shutdown_grace_secs, "venue.shutdown_grace_secs"),
        ],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn validate_perpl_venue(venue: &PerplVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "PERPL.", "Perpl", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    // The exchange takes leverage in hundredths, and its own cap is checked
    // per order.
    if let Some(leverage) = validate_positive_option(venue.leverage, "venue.leverage", errors)
        && ((leverage * 100.0).round() - leverage * 100.0).abs() > 1e-6
    {
        errors.push(ValidationError::new(
            "venue.leverage",
            "must be a whole number of hundredths, e.g. 5 or 2.5",
        ));
    }
    if let Some(exchange) = venue.exchange_address.as_deref() {
        validate_required_string_option(Some(exchange), "venue.exchange_address", errors);
    }
    validate_nonzero_options(
        &[
            (venue.pending_timeout_secs, "venue.pending_timeout_secs"),
            (venue.shutdown_grace_secs, "venue.shutdown_grace_secs"),
        ],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
    if venue.forwarded() {
        match venue.account_address.as_deref() {
            None => errors.push(ValidationError::new(
                "venue.account_address",
                "required with order_entry forwarded: the wallet that owns the Perpl account",
            )),
            Some(address) if !is_address(address) => errors.push(ValidationError::new(
                "venue.account_address",
                "must be a 0x-prefixed 20-byte address",
            )),
            Some(_) => {}
        }
        if venue.private_key_env.is_some() {
            errors.push(ValidationError::new(
                "venue.private_key_env",
                "not used with order_entry forwarded, which signs no transaction; the API key \
                 comes from api_key_env and api_secret_env",
            ));
        }
        validate_env_names(
            &[
                (venue.api_key_env.as_deref(), "venue.api_key_env"),
                (venue.api_secret_env.as_deref(), "venue.api_secret_env"),
            ],
            errors,
        );
    } else {
        for (set, field) in [
            (venue.account_address.is_some(), "venue.account_address"),
            (venue.api_key_env.is_some(), "venue.api_key_env"),
            (venue.api_secret_env.is_some(), "venue.api_secret_env"),
            (venue.network.is_some(), "venue.network"),
        ] {
            if set {
                errors.push(ValidationError::new(
                    field,
                    "only used with order_entry forwarded",
                ));
            }
        }
    }
}

fn validate_bybit_venue(venue: &BybitVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "BYBIT.", "Bybit", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    let symbol = venue.symbol.as_deref();
    match symbol {
        None | Some("") => errors.push(ValidationError::new(
            "venue.symbol",
            "missing non-empty string field",
        )),
        Some(sym)
            if !sym
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) =>
        {
            errors.push(ValidationError::new(
                "venue.symbol",
                "must be uppercase ASCII letters and digits, e.g. BTCUSDT",
            ));
        }
        Some(_) => {}
    }
    match venue.category {
        None => errors.push(ValidationError::new(
            "venue.category",
            "missing string field: spot or linear",
        )),
        Some(BybitCategoryConfig::Spot) => {
            if let (Some(inst), Some(sym)) = (venue.instrument.as_ref(), symbol)
                && !sym.is_empty()
            {
                let expected = format!("BYBIT.{sym}");
                if inst.as_str() != expected {
                    errors.push(ValidationError::new(
                        "venue.instrument",
                        format!("Bybit spot symbol {sym} must use instrument {expected}"),
                    ));
                }
            }
            if venue.leverage.is_some() {
                errors.push(ValidationError::new(
                    "venue.leverage",
                    "only used for linear perpetuals, not spot",
                ));
            }
        }
        Some(BybitCategoryConfig::Linear) => {
            if let (Some(inst), Some(sym)) = (venue.instrument.as_ref(), symbol)
                && !sym.is_empty()
            {
                let expected = format!("BYBIT.{sym}P");
                if inst.as_str() != expected {
                    errors.push(ValidationError::new(
                        "venue.instrument",
                        format!("Bybit linear symbol {sym} must use instrument {expected}"),
                    ));
                }
            }
            if let Some(leverage) = validate_positive_option(venue.leverage, "venue.leverage", errors)
                && leverage < 1.0
            {
                errors.push(ValidationError::new(
                    "venue.leverage",
                    "must be at least 1",
                ));
            }
            if venue.target_base_quantity.is_some() {
                errors.push(ValidationError::new(
                    "venue.target_base_quantity",
                    "only used for spot, not linear perpetuals",
                ));
            }
        }
    }
    validate_env_names(
        &[
            (venue.api_key_env.as_deref(), "venue.api_key_env"),
            (venue.api_secret_env.as_deref(), "venue.api_secret_env"),
        ],
        errors,
    );
    validate_nonzero_options(
        &[(venue.shutdown_grace_secs, "venue.shutdown_grace_secs")],
        errors,
    );
    validate_order_caps(
        venue.max_order_quantity,
        venue.max_order_quote_notional,
        errors,
    );
}

fn is_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

const KURU2_PARAMS: [&str; 7] = [
    "account_id",
    "gas",
    "max_fee_per_gas_gwei",
    "max_order_quantity",
    "max_order_quote_notional",
    "max_priority_fee_per_gas_gwei",
    "order_entry",
];

/// The gas limits a `direct` KURU2 venue may set in `venue.gas`.
const KURU2_GAS_FIELDS: [&str; 3] = ["ioc", "packed_base", "packed_per_op"];

/// `venue.gas` and the `venue.*_gwei` fee caps: what a `direct` venue's own
/// transactions pay. Under Relay, Kuru pays the gas, so they would do nothing
/// and are refused rather than ignored.
fn validate_kuru2_gas(venue: &KuruVenueConfig, direct: bool, errors: &mut Vec<ValidationError>) {
    if let Some(gas) = venue.params.get("gas") {
        match gas.as_object() {
            None => errors.push(ValidationError::new(
                "venue.gas",
                format!(
                    "must be an object with any of {}",
                    KURU2_GAS_FIELDS.join(", ")
                ),
            )),
            Some(gas) => {
                for (key, value) in gas {
                    let path = format!("venue.gas.{key}");
                    if !KURU2_GAS_FIELDS.contains(&key.as_str()) {
                        errors.push(ValidationError::new(
                            path,
                            format!(
                                "unknown gas field; expected one of {}",
                                KURU2_GAS_FIELDS.join(", ")
                            ),
                        ));
                    } else if value.as_u64().is_none_or(|gas| gas == 0) {
                        errors.push(ValidationError::new(
                            path,
                            "must be a positive whole number of gas",
                        ));
                    }
                }
            }
        }
    }
    let gwei = |key: &str| {
        venue.params.get(key).map(|value| {
            value
                .as_f64()
                .filter(|gwei| gwei.is_finite() && *gwei >= 0.0)
        })
    };
    let max_fee = gwei("max_fee_per_gas_gwei");
    let priority_fee = gwei("max_priority_fee_per_gas_gwei");
    if matches!(max_fee, Some(None) | Some(Some(0.0))) {
        errors.push(ValidationError::new(
            "venue.max_fee_per_gas_gwei",
            "must be a positive number of gwei",
        ));
    }
    if matches!(priority_fee, Some(None)) {
        errors.push(ValidationError::new(
            "venue.max_priority_fee_per_gas_gwei",
            "must be a number of gwei, 0 or more",
        ));
    }
    // Keep in sync with `monte_venues::evm::fees::DEFAULT_MAX_FEE_PER_GAS_WEI` (500 gwei).
    match (max_fee, priority_fee) {
        (Some(Some(max)), Some(Some(prio))) if prio > max => errors.push(ValidationError::new(
            "venue.max_priority_fee_per_gas_gwei",
            "is above venue.max_fee_per_gas_gwei",
        )),
        (None, Some(Some(prio))) if prio > 500.0 => errors.push(ValidationError::new(
            "venue.max_priority_fee_per_gas_gwei",
            "is above the default max fee ceiling (500 gwei); set venue.max_fee_per_gas_gwei explicitly",
        )),
        _ => {}
    }
    if !direct {
        for key in ["gas", "max_fee_per_gas_gwei", "max_priority_fee_per_gas_gwei"] {
            if venue.params.contains_key(key) {
                errors.push(ValidationError::new(
                    format!("venue.{key}"),
                    "only applies with venue.order_entry direct: through Relay, Kuru pays the gas",
                ));
            }
        }
    }
}

/// KURU2 takes its own instruments, an AccountCore
/// `account_id` (a `uint40`), and `order_entry`; `symbol` is not needed.
/// `order_entry` is `relay` (the default: signed intents sent by Kuru Relay)
/// or `direct` (the signer's own transactions). Relay needs `account_id`,
/// since a Relay trading key owns no account.
fn validate_kuru2_venue(venue: &KuruVenueConfig, errors: &mut Vec<ValidationError>) {
    validate_venue_instrument(venue.instrument.as_ref(), "KURU2.", "Kuru2", errors);
    validate_positive_option(venue.tick_size, "venue.tick_size", errors);
    validate_required_string_option(
        venue.market_address.as_deref(),
        "venue.market_address",
        errors,
    );
    // A misspelt safety limit must fail loudly, not fall back to no limit.
    for key in venue.params.keys() {
        if !KURU2_PARAMS.contains(&key.as_str()) {
            errors.push(ValidationError::new(
                format!("venue.{key}"),
                format!(
                    "unknown Kuru2 field; expected one of {}",
                    KURU2_PARAMS.join(", ")
                ),
            ));
        }
    }
    if let Some(account_id) = venue.params.get("account_id")
        && !account_id
            .as_u64()
            .is_some_and(|id| id > 0 && id < (1 << 40))
    {
        errors.push(ValidationError::new(
            "venue.account_id",
            "must be a positive integer below 2^40",
        ));
    }
    match venue.params.get("order_entry").map(Value::as_str) {
        None | Some(Some("relay")) => {
            if !venue.params.contains_key("account_id") {
                errors.push(ValidationError::new(
                    "venue.account_id",
                    "is required when venue.order_entry is relay (the default); a Relay \
                     trading key owns no account, so name the owner's, or set \
                     venue.order_entry to direct",
                ));
            }
        }
        Some(Some("direct")) => {}
        _ => errors.push(ValidationError::new(
            "venue.order_entry",
            "must be \"relay\" or \"direct\"",
        )),
    }
    let direct = venue.params.get("order_entry").and_then(Value::as_str) == Some("direct");
    validate_kuru2_gas(venue, direct, errors);
    validate_kuru_order_params(venue, errors);
}

fn validate_kuru_order_params(venue: &KuruVenueConfig, errors: &mut Vec<ValidationError>) {
    if venue.params.contains_key("max_order_quantity") {
        validate_positive_param(&venue.params, "venue", "max_order_quantity", errors);
    }
    if venue.params.contains_key("max_order_quote_notional") {
        validate_positive_param(&venue.params, "venue", "max_order_quote_notional", errors);
    }
}

pub(crate) fn validate_post_trade(
    post_trade: Option<&PostTradeConfig>,
    errors: &mut Vec<ValidationError>,
) {
    let Some(post_trade) = post_trade else {
        return;
    };
    // Output paths moved to `monte_bot --output-dir`. A config that still
    // names one is rejected rather than ignored, so nobody reads it as where
    // the files are.
    for key in ["jsonl_path", "actions_csv_path", "responses_csv_path"] {
        if post_trade.params.contains_key(key) {
            errors.push(ValidationError::new(
                format!("post_trade.{key}"),
                "was removed; monte_bot writes every run's files to --output-dir, \
                 by default /data/post_trade/<strategy name>",
            ));
        }
    }
    if matches!(post_trade.async_queue_capacity, Some(0)) {
        errors.push(ValidationError::new(
            "post_trade.async_queue_capacity",
            "must be positive",
        ));
    }
}

pub(crate) fn validate_output_format(
    output_format: Option<&str>,
    errors: &mut Vec<ValidationError>,
) {
    match output_format {
        Some("hdf5" | "csv") | None => {}
        Some(output_format) => errors.push(ValidationError::new(
            "output_format",
            format!("unknown output format {output_format}"),
        )),
    }
}

/// Each actor trades on the venue of its instrument, by that venue's rules,
/// and each venue is traded by some actor.
pub(crate) fn validate_strategy_venue_compatibility(
    strategy: &StrategyConfig,
    venues: &[VenueConfig],
    listed_venues: bool,
    errors: &mut Vec<ValidationError>,
) {
    for (index, venue) in venues.iter().enumerate() {
        let Some(venue_instrument) = venue.instrument() else {
            continue;
        };
        // KURU2 learns of maker fills, and frees order slots, only from its
        // own market's feed; without it the venue runs out of slots.
        if matches!(venue, VenueConfig::Kuru2(_))
            && !strategy.feeds.iter().any(|feed| {
                feed.params.get("instrument").and_then(Value::as_str)
                    == Some(venue_instrument.as_str())
            })
        {
            errors.push(ValidationError::new(
                "strategy.feeds",
                format!("must include the Kuru2 venue instrument {venue_instrument}"),
            ));
        }
        // A venue nothing trades would still connect, claim its wallet, and
        // cancel the account's orders at startup.
        if venues.len() > 1
            && !strategy
                .actors
                .iter()
                .any(|actor| actor.instrument() == venue_instrument)
        {
            errors.push(ValidationError::new(
                format!("{}.instrument", venue_path(listed_venues, index)),
                format!("no actor trades {venue_instrument}"),
            ));
        }
    }
    for (index, actor) in strategy.actors.iter().enumerate() {
        let actor_instrument = actor.instrument();
        // Post-only and amend rules follow each actor's own venue already:
        // `validate_quoter_venue_rules` reads it from the instrument.
        if !venues
            .iter()
            .any(|venue| venue.instrument() == Some(actor_instrument))
        {
            // A venue missing its instrument has already been reported.
            if venues.iter().all(|venue| venue.instrument().is_some()) {
                let traded = venues
                    .iter()
                    .filter_map(VenueConfig::instrument)
                    .map(InstrumentId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                let message = if venues.len() == 1 {
                    format!(
                        "actor instrument {actor_instrument} does not match venue instrument \
                         {traded}"
                    )
                } else {
                    format!(
                        "actor instrument {actor_instrument} is not traded by any venue; the \
                         venues trade {traded}"
                    )
                };
                errors.push(ValidationError::new(
                    format!("strategy.actors[{index}].instrument"),
                    message,
                ));
            }
        }
    }
}

pub(crate) fn validate_pnl_mark_signal(
    pnl_mark_signal: Option<&PnlMarkSignalConfig>,
    strategy: &StrategyConfig,
    path: impl Into<String>,
    errors: &mut Vec<ValidationError>,
) {
    let Some(pnl_mark_signal) = pnl_mark_signal else {
        return;
    };
    let path = path.into();
    if let PnlMarkSignalConfig::ByInstrument(signals) = pnl_mark_signal
        && signals.is_empty()
    {
        errors.push(ValidationError::new(
            path.clone(),
            "must contain at least one instrument valuation",
        ));
    }
    for (instrument, signal_id) in pnl_mark_signal.signal_ids() {
        if !strategy
            .signals
            .iter()
            .any(|signal| signal.id.as_ref() == Some(signal_id))
        {
            let signal_path = instrument
                .map(|instrument| format!("{path}.{instrument}"))
                .unwrap_or_else(|| path.clone());
            errors.push(ValidationError::new(
                signal_path,
                format!("unknown PnL mark signal {signal_id}"),
            ));
        }
    }
}

pub(crate) fn validate_non_negative_param(
    params: &Map<String, Value>,
    owner: &str,
    field: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<f64> {
    let path = format!("{owner}.{field}");
    let Some(value) = params.get(field) else {
        errors.push(ValidationError::new(path, "missing numeric field"));
        return None;
    };
    validate_non_negative_value(value, &path, errors)
}

pub(crate) fn validate_positive_param(
    params: &Map<String, Value>,
    owner: &str,
    field: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<f64> {
    let path = format!("{owner}.{field}");
    let Some(value) = params.get(field) else {
        errors.push(ValidationError::new(path, "missing numeric field"));
        return None;
    };
    let value = validate_number_value(value, &path, errors)?;
    if value <= 0.0 {
        errors.push(ValidationError::new(path, "must be positive"));
        return None;
    }
    Some(value)
}

fn validate_positive_integer_param(
    params: &Map<String, Value>,
    owner: &str,
    field: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<u64> {
    let path = format!("{owner}.{field}");
    match params.get(field).and_then(Value::as_u64) {
        Some(value) if value > 0 => Some(value),
        Some(_) => {
            errors.push(ValidationError::new(path, "must be positive"));
            None
        }
        None if params.contains_key(field) => {
            errors.push(ValidationError::new(path, "must be a positive integer"));
            None
        }
        None => {
            errors.push(ValidationError::new(path, "missing integer field"));
            None
        }
    }
}

pub(crate) fn validate_non_negative_option(
    value: Option<f64>,
    path: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<f64> {
    let Some(value) = value else {
        errors.push(ValidationError::new(path, "missing numeric field"));
        return None;
    };
    if value < 0.0 {
        errors.push(ValidationError::new(path, "must be non-negative"));
        return None;
    }
    Some(value)
}

pub(crate) fn validate_positive_option(
    value: Option<f64>,
    path: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<f64> {
    let Some(value) = value else {
        errors.push(ValidationError::new(path, "missing numeric field"));
        return None;
    };
    if !value.is_finite() {
        errors.push(ValidationError::new(path, "must be finite"));
        return None;
    }
    if value <= 0.0 {
        errors.push(ValidationError::new(path, "must be positive"));
        return None;
    }
    Some(value)
}

fn validate_non_negative_value(
    value: &Value,
    path: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<f64> {
    let value = validate_number_value(value, path, errors)?;
    if value < 0.0 {
        errors.push(ValidationError::new(path, "must be non-negative"));
        return None;
    }
    Some(value)
}

fn validate_number_value(
    value: &Value,
    path: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<f64> {
    match value.as_f64() {
        Some(value) => Some(value),
        None => {
            errors.push(ValidationError::new(path, "must be a number"));
            None
        }
    }
}

fn validate_instrument_array_param(
    params: &Map<String, Value>,
    owner: &str,
    field: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<Vec<InstrumentId>> {
    let path = format!("{owner}.{field}");
    let Some(value) = params.get(field) else {
        errors.push(ValidationError::new(path, "missing array field"));
        return None;
    };
    let Some(values) = value.as_array() else {
        errors.push(ValidationError::new(path, "must be an array"));
        return None;
    };

    let mut instruments = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        match value.as_str() {
            Some(instrument) if !instrument.is_empty() => {
                instruments.push(InstrumentId::from(instrument))
            }
            Some(_) => errors.push(ValidationError::new(
                format!("{path}[{index}]"),
                "must be non-empty",
            )),
            None => errors.push(ValidationError::new(
                format!("{path}[{index}]"),
                "must be a string",
            )),
        }
    }
    Some(instruments)
}

fn validate_number_array_param(
    params: &Map<String, Value>,
    owner: &str,
    field: &str,
    errors: &mut Vec<ValidationError>,
) -> Option<Vec<f64>> {
    let path = format!("{owner}.{field}");
    let Some(value) = params.get(field) else {
        errors.push(ValidationError::new(path, "missing array field"));
        return None;
    };
    let Some(values) = value.as_array() else {
        errors.push(ValidationError::new(path, "must be an array"));
        return None;
    };

    let mut numbers = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        let item_path = format!("{path}[{index}]");
        if let Some(number) = validate_number_value(value, &item_path, errors) {
            if !number.is_finite() {
                errors.push(ValidationError::new(item_path, "must be finite"));
            } else {
                numbers.push(number);
            }
        }
    }
    Some(numbers)
}

fn validate_string_param(
    params: &Map<String, Value>,
    owner: &str,
    field: &str,
    errors: &mut Vec<ValidationError>,
) {
    let path = format!("{owner}.{field}");
    match params.get(field) {
        Some(Value::String(_)) => {}
        Some(_) => errors.push(ValidationError::new(path, "must be a string")),
        None => errors.push(ValidationError::new(path, "missing string field")),
    }
}

/// The strategy build also checks `level_spacing` against the tick size,
/// which a strategy config does not carry.
fn validate_quoter_levels(quoter: &QuoterConfig, owner: &str, errors: &mut Vec<ValidationError>) {
    if quoter.num_levels < 1 {
        errors.push(ValidationError::new(
            format!("{owner}.num_levels"),
            "must be a positive integer",
        ));
        return;
    }
    if let Some(spacing) = quoter.level_spacing
        && !(spacing.is_finite() && spacing > 0.0)
    {
        errors.push(ValidationError::new(
            format!("{owner}.level_spacing"),
            "must be a positive number",
        ));
        return;
    }
    if quoter.num_levels > 1 {
        if quoter.level_spacing.is_none() {
            errors.push(ValidationError::new(
                format!("{owner}.level_spacing"),
                "is required when num_levels is greater than 1",
            ));
        }
        if quoter.price_change_mode == PriceChangeMode::Amend {
            errors.push(ValidationError::new(
                format!("{owner}.price_change_mode"),
                "amend is not supported when num_levels is greater than 1",
            ));
        }
    }
}

pub(crate) fn validate_required_string_option(
    value: Option<&str>,
    path: &str,
    errors: &mut Vec<ValidationError>,
) {
    match value {
        Some(value) if !value.trim().is_empty() => {}
        Some(_) => errors.push(ValidationError::new(path, "must be non-empty")),
        None => errors.push(ValidationError::new(path, "missing string field")),
    }
}

fn validate_bool_value(value: &Value, owner: &str, field: &str, errors: &mut Vec<ValidationError>) {
    if !value.is_boolean() {
        errors.push(ValidationError::new(
            format!("{owner}.{field}"),
            "must be a boolean",
        ));
    }
}

pub(crate) fn finish_validation(errors: Vec<ValidationError>) -> Result<(), ConfigError> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::Validation(errors))
    }
}

fn collect_signal_references(value: &Value, dependencies: &mut BTreeSet<SignalId>) {
    match value {
        Value::String(value) if is_valid_signal_id(value) => {
            dependencies.insert(SignalId::from(value.as_str()));
        }
        Value::Array(values) => {
            for value in values {
                collect_signal_references(value, dependencies);
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                collect_signal_references(value, dependencies);
            }
        }
        _ => {}
    }
}

fn is_valid_signal_id(value: &str) -> bool {
    is_valid_component_id(value)
}

fn is_valid_component_id(value: &str) -> bool {
    let Some((family, identifier)) = value.split_once(':') else {
        return false;
    };
    !family.is_empty()
        && !identifier.is_empty()
        && family
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
        && identifier.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisitState {
    Visiting,
    Visited,
}

fn find_signal_cycle(graph: &BTreeMap<SignalId, BTreeSet<SignalId>>) -> Option<Vec<SignalId>> {
    let mut states = BTreeMap::new();
    let mut stack = Vec::new();

    for signal_id in graph.keys() {
        if states.get(signal_id) == Some(&VisitState::Visited) {
            continue;
        }
        if let Some(cycle) = visit_signal(signal_id, graph, &mut states, &mut stack) {
            return Some(cycle);
        }
    }

    None
}

fn visit_signal(
    signal_id: &SignalId,
    graph: &BTreeMap<SignalId, BTreeSet<SignalId>>,
    states: &mut BTreeMap<SignalId, VisitState>,
    stack: &mut Vec<SignalId>,
) -> Option<Vec<SignalId>> {
    match states.get(signal_id) {
        Some(VisitState::Visited) => return None,
        Some(VisitState::Visiting) => {
            let start = stack
                .iter()
                .position(|stacked_id| stacked_id == signal_id)
                .unwrap_or(0);
            let mut cycle = stack[start..].to_vec();
            cycle.push(signal_id.clone());
            return Some(cycle);
        }
        None => {}
    }

    states.insert(signal_id.clone(), VisitState::Visiting);
    stack.push(signal_id.clone());

    if let Some(dependencies) = graph.get(signal_id) {
        for dependency in dependencies {
            if graph.contains_key(dependency)
                && let Some(cycle) = visit_signal(dependency, graph, states, stack)
            {
                return Some(cycle);
            }
        }
    }

    stack.pop();
    states.insert(signal_id.clone(), VisitState::Visited);
    None
}
