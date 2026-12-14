from __future__ import annotations

from collections import OrderedDict
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any

from monte.project_time import PROJECT_TIMEZONE
from monte.fit_signals import FitSignal
from monte.signals import Constant, LinearCombination, Signal


@dataclass(frozen=True)
class TargetColumns:
    """Column names needed to fit price-change targets across lookahead horizons."""

    source_col: str
    future_cols_by_horizon: dict[float, str]
    target_cols_by_horizon: dict[float, str]
    selected_seconds: float

    @property
    def future_cols(self) -> list[str]:
        """Return future-price lookahead columns in horizon order."""
        return list(self.future_cols_by_horizon.values())

    @property
    def target_cols(self) -> list[str]:
        """Return fitted price-change target columns in horizon order."""
        return list(self.target_cols_by_horizon.values())

    @property
    def selected_future_col(self) -> str:
        """Return the future-price column for the selected strategy horizon."""
        return self.future_cols_by_horizon[self.selected_seconds]

    @property
    def selected_target_col(self) -> str:
        """Return the price-change target column for the selected strategy horizon."""
        return self.target_cols_by_horizon[self.selected_seconds]

    def preview_cols(self) -> list[str]:
        """Return source, future, and target columns useful for notebook previews."""
        cols = ["datetime_utc8", self.source_col]
        for seconds in self.future_cols_by_horizon:
            cols.extend(
                [
                    self.future_cols_by_horizon[seconds],
                    self.target_cols_by_horizon[seconds],
                ]
            )
        return cols


@dataclass(frozen=True)
class RegressionFeatureSpec:
    """Describe how one regression feature maps back to sample table column labels."""

    source_signal: str
    subtracted_signal: str | None
    transform: str


@dataclass(frozen=True)
class RegressionFeatureData:
    """Bundle regression feature data, metadata, and notebook summary stats."""

    dataframe: Any
    feature_specs: OrderedDict[str, RegressionFeatureSpec]
    feature_signals: dict[str, Signal]
    feature_columns: list[str]
    feature_stats: Any


def build_target_columns(
    fit_instrument_name: str,
    fit_lookahead_labels: Mapping[float, str],
    selected_seconds: float,
) -> TargetColumns:
    """Build the source, future, and target column names for a fit instrument."""
    source_col = f"{fit_instrument_name}_midpoint"
    future_cols_by_horizon = {
        seconds: f"{fit_instrument_name}_midpoint_lookahead_{label}"
        for seconds, label in fit_lookahead_labels.items()
    }
    target_cols_by_horizon = {
        seconds: f"{fit_instrument_name}_price_change_{label}"
        for seconds, label in fit_lookahead_labels.items()
    }
    if selected_seconds not in target_cols_by_horizon:
        raise ValueError("selected_seconds must be one of fit_lookahead_labels")
    return TargetColumns(
        source_col=source_col,
        future_cols_by_horizon=future_cols_by_horizon,
        target_cols_by_horizon=target_cols_by_horizon,
        selected_seconds=selected_seconds,
    )


def add_price_change_targets(df: Any, target_columns: TargetColumns) -> tuple[Any, Any]:
    """Copy a sample table frame and add future-minus-current price-change targets."""
    import pandas as pd

    if df.empty:
        raise ValueError(
            "No rows remain after filtering out invalid signal moments. "
            "Use a sampling window where all selected reference signals become valid, "
            "or remove signals that should not be required for this fit."
        )
    missing_target_cols = [col for col in target_columns.future_cols if col not in df.columns]
    if missing_target_cols:
        raise ValueError(
            "Missing fit-instrument midpoint TimeLookahead columns; rebuild the signal sampling spec: "
            + ", ".join(missing_target_cols)
        )

    model_df = df.copy().sort_values("timestamp")
    for seconds, target_col in target_columns.target_cols_by_horizon.items():
        future_col = target_columns.future_cols_by_horizon[seconds]
        model_df[target_col] = model_df[future_col] - model_df[target_columns.source_col]

    target_row_counts = pd.DataFrame(
        {
            "lookahead_seconds": list(target_columns.target_cols_by_horizon),
            "target_col": target_columns.target_cols,
            "fulfilled_rows": [
                int(model_df[target_col].notna().sum())
                for target_col in target_columns.target_cols
            ],
        }
    )
    if target_row_counts["fulfilled_rows"].max() == 0:
        raise ValueError(
            "No rows have a fulfilled future fit-instrument midpoint lookahead "
            "after signal-validity filtering."
        )
    return model_df, target_row_counts


def build_regression_features(
    model_df: Any,
    *,
    signal_columns: Sequence[str],
    target_cols: Sequence[str],
    target_source_col: str,
    signals_by_label: Mapping[str, Signal],
    fit_signals_by_label: Mapping[str, FitSignal],
) -> RegressionFeatureData:
    """Build regression inputs and feature metadata from a labeled sample table frame."""
    import pandas as pd

    regression_base_df = model_df[["timestamp", *target_cols]].copy()
    regression_base_df.insert(1, "datetime_utc8", pd.to_datetime(model_df["timestamp"], unit="ns", utc=True).dt.tz_convert(PROJECT_TIMEZONE))
    feature_specs: OrderedDict[str, RegressionFeatureSpec] = OrderedDict()
    feature_signals: dict[str, Signal] = {}

    for source_col in signal_columns:
        fit_signal = fit_signals_by_label[source_col]
        if fit_signal.price_centered:
            feature_col = f"{source_col}_minus_{target_source_col}"
            regression_base_df[feature_col] = model_df[source_col] - model_df[target_source_col]
            feature_signals[feature_col] = LinearCombination(
                weights=[1.0, -1.0],
                signals=[signals_by_label[source_col], signals_by_label[target_source_col]],
            )
            spec = RegressionFeatureSpec(
                source_signal=source_col,
                subtracted_signal=target_source_col,
                transform=f"{source_col} - {target_source_col}",
            )
        else:
            feature_col = source_col
            regression_base_df[feature_col] = model_df[source_col]
            feature_signals[feature_col] = signals_by_label[source_col]
            spec = RegressionFeatureSpec(
                source_signal=source_col,
                subtracted_signal=None,
                transform=source_col,
            )

        feature_specs[feature_col] = spec

    feature_columns = [
        col
        for col in feature_specs
        if col in regression_base_df.columns and regression_base_df[col].nunique(dropna=True) > 1
    ]
    feature_stats = pd.DataFrame(
        {
            "feature": list(feature_specs),
            "source_signal": [spec.source_signal for spec in feature_specs.values()],
            "subtracted_signal": [
                spec.subtracted_signal for spec in feature_specs.values()
            ],
            "transform": [spec.transform for spec in feature_specs.values()],
            "observations": [
                int(regression_base_df[col].notna().sum()) for col in feature_specs
            ],
            "unique_values": [
                int(regression_base_df[col].nunique(dropna=True)) for col in feature_specs
            ],
        }
    )

    if not feature_columns:
        raise ValueError("No non-constant features are available for regression after validity filtering.")

    return RegressionFeatureData(
        dataframe=regression_base_df,
        feature_specs=feature_specs,
        feature_signals=feature_signals,
        feature_columns=feature_columns,
        feature_stats=feature_stats,
    )


def fit_target_horizon(
    regression_base_df: Any,
    *,
    feature_columns: Sequence[str],
    target_cols_by_horizon: Mapping[float, str],
    fit_lookahead_labels: Mapping[float, str],
    seconds: float,
) -> dict[str, Any]:
    """Fit one zero-intercept non-negative least-squares model for one horizon."""
    import numpy as np
    from scipy.optimize import nnls

    target_col = target_cols_by_horizon[seconds]
    training_df = regression_base_df.dropna(subset=[target_col, *feature_columns]).copy()
    if len(training_df) <= len(feature_columns):
        raise ValueError(
            f"Need more training rows than features for {target_col}; "
            f"got {len(training_df)} rows and {len(feature_columns)} features."
        )

    X = training_df[list(feature_columns)].to_numpy(dtype=float)
    y = training_df[target_col].to_numpy(dtype=float)

    x_scale = X.std(axis=0)
    x_scale[x_scale == 0.0] = 1.0
    X_scaled = X / x_scale

    scaled_beta, nnls_residual_norm = nnls(X_scaled, y)

    feature_weights = scaled_beta / x_scale
    intercept = 0.0
    predicted_change = intercept + X @ feature_weights
    residual = y - predicted_change
    total_variance = np.sum((y - y.mean()) ** 2)
    r2 = np.nan if total_variance == 0.0 else 1.0 - np.sum(residual**2) / total_variance
    weights = {
        feature: float(weight) for feature, weight in zip(feature_columns, feature_weights)
    }
    return {
        "lookahead_seconds": seconds,
        "lookahead_label": fit_lookahead_labels[seconds],
        "target_col": target_col,
        "training_rows": int(len(training_df)),
        "features_used": int(len(feature_columns)),
        "nnls_residual_norm": float(nnls_residual_norm),
        "r2": float(r2),
        "intercept": float(intercept),
        "weights": weights,
        "scaled_weights": {
            feature: float(weight) for feature, weight in zip(feature_columns, scaled_beta)
        },
        "training_df": training_df,
    }


def fit_target_horizons(
    regression_base_df: Any,
    *,
    feature_columns: Sequence[str],
    target_cols_by_horizon: Mapping[float, str],
    fit_lookahead_labels: Mapping[float, str],
    fit_lookahead_seconds: Sequence[float],
) -> dict[float, dict[str, Any]]:
    """Fit zero-intercept non-negative least-squares models for many horizons."""
    return {
        seconds: fit_target_horizon(
            regression_base_df,
            feature_columns=feature_columns,
            target_cols_by_horizon=target_cols_by_horizon,
            fit_lookahead_labels=fit_lookahead_labels,
            seconds=seconds,
        )
        for seconds in fit_lookahead_seconds
    }


def fit_results_summary_frame(fit_results: Mapping[float, Mapping[str, Any]]) -> Any:
    """Return a notebook-friendly summary table for horizon-level fit results."""
    import pandas as pd

    return pd.DataFrame(
        [
            {
                "lookahead_seconds": result["lookahead_seconds"],
                "target_col": result["target_col"],
                "training_rows": result["training_rows"],
                "features_used": result["features_used"],
                "nnls_residual_norm": result["nnls_residual_norm"],
                "r2": result["r2"],
                "intercept": result["intercept"],
            }
            for result in fit_results.values()
        ]
    )


def fit_feature_summary_frame(
    fit_result: Mapping[str, Any],
    feature_columns: Sequence[str],
) -> Any:
    """Return a notebook-friendly table of selected-horizon feature weights."""
    import pandas as pd

    weights = fit_result["weights"]
    scaled_weights = fit_result["scaled_weights"]
    return pd.DataFrame(
        {
            "feature": ["intercept", *feature_columns],
            "weight": [
                fit_result["intercept"],
                *[weights[col] for col in feature_columns],
            ],
            "scaled_nnls_weight": [
                float("nan"),
                *[scaled_weights[col] for col in feature_columns],
            ],
        }
    )


def fitted_delta_signal(
    fit_result: Mapping[str, Any],
    *,
    feature_columns: Sequence[str],
    feature_specs: Mapping[str, RegressionFeatureSpec],
    signals_by_label: Mapping[str, Signal],
) -> Signal:
    """Convert fit weights into a flattened signal, aggregating repeated subtractions."""
    source_signal_weights: OrderedDict[str, float] = OrderedDict()
    subtracted_signal_weights: OrderedDict[str, float] = OrderedDict()

    intercept = float(fit_result["intercept"])
    if intercept != 0.0:
        raise ValueError(f"Expected a zero-intercept fit, got intercept={intercept}")

    def add_signal_weight(
        weights_by_signal: OrderedDict[str, float],
        signal_label: str,
        weight: float,
    ) -> None:
        weights_by_signal[signal_label] = weights_by_signal.get(signal_label, 0.0) + weight

    fit_weights = fit_result["weights"]
    for feature in feature_columns:
        weight = float(fit_weights[feature])
        if weight == 0.0:
            continue

        spec = feature_specs[feature]
        add_signal_weight(source_signal_weights, spec.source_signal, weight)

        if spec.subtracted_signal is not None:
            add_signal_weight(
                subtracted_signal_weights,
                spec.subtracted_signal,
                -weight,
            )

    signals = []
    weights = []
    for signal_label, weight in [*source_signal_weights.items(), *subtracted_signal_weights.items()]:
        if weight == 0.0:
            continue
        signals.append(signals_by_label[signal_label])
        weights.append(weight)

    if not weights:
        return Constant(0.0)

    return LinearCombination(weights=weights, signals=signals)
