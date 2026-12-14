from __future__ import annotations

import argparse
import csv
from dataclasses import dataclass
from datetime import date, datetime, time, timedelta
from monte.project_time import PROJECT_TIMEZONE
import json
import os
from pathlib import Path
import tempfile
from typing import Any, Callable, Sequence

from monte.market_data.colo import (
    DEFAULT_CATALOG_BASE,
    DEFAULT_MARKET_DATA_BASE,
    colo_root,
    sibling_catalog_root,
)
from monte.signal_sampling import SignalSamplingSpec, TradeSampler
from monte.signal_sampling.historical_research import HistoricalResearchClient, HistoricalResearchConfig
from monte.signals import TradeAttrImpulse
from monte.market_stats._common import (
    add_remote_args,
    build_remote_stats_command,
    number_to_formatted_text,
    rounded_number,
    run_remote_command,
)

JsonObject = dict[str, Any]
Runner = Callable[[list[str]], object]
HOUR_NS = 60 * 60 * 1_000_000_000
DAY_HOURS = 24
DEFAULT_CHANNEL = "default"


@dataclass(frozen=True)
class HourlyVolumeRow:
    instrument: str
    hour_start_ns: int
    hour_start: str
    trade_count: int
    base_volume: float
    notional_volume: float

    def to_dict(self, *, volume_decimals: int | None = None) -> JsonObject:
        return {
            "instrument": self.instrument,
            "hour_start_ns": self.hour_start_ns,
            "hour_start": self.hour_start,
            "trade_count": self.trade_count,
            "base_volume": rounded_volume(self.base_volume, volume_decimals),
            "notional_volume": rounded_volume(self.notional_volume, volume_decimals),
        }


@dataclass(frozen=True)
class InstrumentVolumeSummary:
    instrument: str
    trade_count: int
    base_volume: float
    notional_volume: float

    def to_dict(self, *, volume_decimals: int | None = None) -> JsonObject:
        return {
            "instrument": self.instrument,
            "trade_count": self.trade_count,
            "base_volume": rounded_volume(self.base_volume, volume_decimals),
            "notional_volume": rounded_volume(self.notional_volume, volume_decimals),
        }


@dataclass(frozen=True)
class DailyHourlyVolumeResult:
    date: date
    start_ns: int
    end_ns: int
    instruments: tuple[str, ...]
    rows: tuple[HourlyVolumeRow, ...]

    @property
    def daily(self) -> tuple[InstrumentVolumeSummary, ...]:
        summaries = []
        for instrument in self.instruments:
            rows = [row for row in self.rows if row.instrument == instrument]
            summaries.append(
                InstrumentVolumeSummary(
                    instrument=instrument,
                    trade_count=sum(row.trade_count for row in rows),
                    base_volume=sum(row.base_volume for row in rows),
                    notional_volume=sum(row.notional_volume for row in rows),
                )
            )
        return tuple(summaries)

    def to_dict(self, *, volume_decimals: int | None = None) -> JsonObject:
        return {
            "date": self.date.isoformat(),
            "start_ns": self.start_ns,
            "end_ns": self.end_ns,
            "start": ns_to_iso(self.start_ns),
            "end": ns_to_iso(self.end_ns),
            "instrument_count": len(self.instruments),
            "instruments": list(self.instruments),
            "daily": [
                summary.to_dict(volume_decimals=volume_decimals)
                for summary in self.daily
            ],
            "hourly": [
                row.to_dict(volume_decimals=volume_decimals) for row in self.rows
            ],
        }


def compute_daily_hourly_volume(
    *,
    day: date,
    instruments: Sequence[str] | None = None,
    market_data_root: str | Path,
    catalog_root: str | Path | None = None,
    remote: str | None = None,
    colo: str,
    signal_sampling_binary_path: str | Path | Sequence[str | Path] | None = None,
    fetch: bool = False,
    refresh_manifest: bool = False,
    fetch_runner: Runner | None = None,
) -> DailyHourlyVolumeResult:
    market_data_root = Path(market_data_root)
    catalog_root_path = Path(catalog_root) if catalog_root is not None else None
    selected_instruments = tuple(
        normalize_instrument(instrument)
        for instrument in (
            instruments
            if instruments
            else discover_instruments(catalog_root_path, day, channel=DEFAULT_CHANNEL)
        )
    )
    if not selected_instruments:
        raise ValueError(
            "no instruments provided or discovered; pass --instrument or --catalog-root"
        )

    start_ns = day_start_ns(day)
    end_ns = start_ns + DAY_HOURS * HOUR_NS
    client = HistoricalResearchClient(
        HistoricalResearchConfig(
            colo=colo,
            market_data_root=market_data_root,
            catalog_root=catalog_root_path or sibling_catalog_root(market_data_root, colo),
            remote=remote,
            signal_sampling_binary_path=signal_sampling_binary_path,
        )
    )

    rows: list[HourlyVolumeRow] = []
    with tempfile.TemporaryDirectory(prefix="monte-hourly-volume-") as tmpdir:
        tmpdir_path = Path(tmpdir)
        for instrument in selected_instruments:
            output_path = tmpdir_path / f"{safe_name(instrument)}.csv"
            spec = volume_signal_sampling_spec(
                instrument=instrument,
                start_ns=start_ns,
                end_ns=end_ns,
                output_path=output_path,
            )
            client.sample_signals(
                spec,
                output_path=output_path,
                fetch=fetch,
                refresh_manifest=refresh_manifest,
                fetch_runner=fetch_runner,
            )
            rows.extend(
                aggregate_sampling_csv(
                    output_path,
                    instrument=instrument,
                    day=day,
                    start_ns=start_ns,
                )
            )

    return DailyHourlyVolumeResult(
        date=day,
        start_ns=start_ns,
        end_ns=end_ns,
        instruments=selected_instruments,
        rows=tuple(rows),
    )


def volume_signal_sampling_spec(
    *,
    instrument: str,
    start_ns: int,
    end_ns: int,
    output_path: str | Path,
) -> SignalSamplingSpec:
    trade_quantity = TradeAttrImpulse(instrument, "quantity")
    trade_price = TradeAttrImpulse(instrument, "price")
    return SignalSamplingSpec(
        signals=[trade_quantity, trade_price],
        output_signals=[trade_quantity, trade_price],
        samplers=[TradeSampler(instrument, intra_packet=True)],
        start_ts=start_ns,
        end_ts=end_ns,
        output_path=output_path,
        output_format="csv",
    )


def aggregate_sampling_csv(
    path: str | Path,
    *,
    instrument: str,
    day: date,
    start_ns: int,
) -> list[HourlyVolumeRow]:
    buckets = [
        {"trade_count": 0, "base_volume": 0.0, "notional_volume": 0.0}
        for _ in range(DAY_HOURS)
    ]
    with Path(path).open(newline="", encoding="utf-8") as handle:
        reader = csv.DictReader(handle)
        for row in reader:
            timestamp_raw = row.get("timestamp")
            quantity_raw = row.get("trade_quantity")
            price_raw = row.get("trade_price")
            if not timestamp_raw or not quantity_raw:
                continue
            timestamp_ns = int(timestamp_raw)
            bucket_index = (timestamp_ns - start_ns) // HOUR_NS
            if bucket_index < 0 or bucket_index >= DAY_HOURS:
                continue
            quantity = float(quantity_raw)
            price = float(price_raw) if price_raw else 0.0
            bucket = buckets[int(bucket_index)]
            bucket["trade_count"] += 1
            bucket["base_volume"] += quantity
            bucket["notional_volume"] += quantity * price

    return [
        HourlyVolumeRow(
            instrument=instrument,
            hour_start_ns=start_ns + hour * HOUR_NS,
            hour_start=hour_start_iso(day, hour),
            trade_count=int(bucket["trade_count"]),
            base_volume=float(bucket["base_volume"]),
            notional_volume=float(bucket["notional_volume"]),
        )
        for hour, bucket in enumerate(buckets)
    ]


def discover_instruments(
    catalog_root: Path | None,
    day: date,
    *,
    channel: str,
) -> list[str]:
    if catalog_root is None:
        return []
    date_text = day.isoformat()
    instruments: list[str] = []
    for manifest_path in sorted(catalog_root.glob(f"*/*/{channel}/{date_text}/manifest.json")):
        try:
            with manifest_path.open(encoding="utf-8") as handle:
                manifest = json.load(handle)
        except (OSError, json.JSONDecodeError):
            continue
        instrument_id = manifest.get("instrument_id")
        if isinstance(instrument_id, str) and instrument_id:
            instruments.append(normalize_instrument(instrument_id))
            continue
        parts = manifest_path.parts
        if len(parts) >= 5:
            instruments.append(normalize_instrument(f"{parts[-5]}.{parts[-4]}"))
    return sorted(dict.fromkeys(instruments))


def render_csv(result: DailyHourlyVolumeResult, *, volume_decimals: int | None) -> str:
    lines = [
        "date,hour_start,hour_start_ns,instrument,trade_count,base_volume,notional_volume"
    ]
    for row in result.rows:
        lines.append(
            ",".join(
                [
                    result.date.isoformat(),
                    row.hour_start,
                    str(row.hour_start_ns),
                    row.instrument,
                    str(row.trade_count),
                    float_to_text(row.base_volume, volume_decimals=volume_decimals),
                    float_to_text(row.notional_volume, volume_decimals=volume_decimals),
                ]
            )
        )
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    args = arg_parser().parse_args(argv)
    args.market_data_root = args.market_data_root or default_market_data_root(args.colo)
    args.catalog_root = args.catalog_root or default_catalog_root(args.colo)
    day = parse_date_arg(args.date)
    if args.remote_host:
        return run_remote(args, day)

    result = compute_daily_hourly_volume(
        day=day,
        instruments=args.instrument,
        market_data_root=args.market_data_root,
        catalog_root=args.catalog_root,
        remote=args.remote,
        colo=args.colo,
        signal_sampling_binary_path=args.signal_sampling_binary,
        fetch=args.fetch,
        refresh_manifest=args.refresh_manifest,
    )
    output = (
        render_csv(result, volume_decimals=args.volume_decimals)
        if args.format == "csv"
        else f"{json.dumps(result.to_dict(volume_decimals=args.volume_decimals), indent=2, sort_keys=True)}\n"
    )
    if args.output:
        Path(args.output).parent.mkdir(parents=True, exist_ok=True)
        Path(args.output).write_text(output, encoding="utf-8")
    else:
        print(output, end="")
    return 0


def arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="hourly-volume",
        description=(
            "Compute hourly trade volume for a UTC+8 day by running SignalSampling "
            "over TradeAttrImpulse price/quantity signals."
        ),
    )
    parser.add_argument(
        "--date",
        help="UTC+8 date to compute, YYYY-MM-DD. Defaults to yesterday UTC+8.",
    )
    parser.add_argument(
        "--instrument",
        action="append",
        help=(
            "instrument to compute, e.g. COINBASE.MONUSD. Repeat for multiple; "
            "if omitted, instruments are discovered from catalog manifests."
        ),
    )
    parser.add_argument(
        "--market-data-root",
        help="the colo's local market data tree; defaults to $MARKET_DATA_ROOT or /data/market_data/{colo}",
    )
    parser.add_argument(
        "--catalog-root",
        help="the colo's catalog tree, for instrument discovery and prefetch; defaults to $CATALOG_ROOT or /data/monte-catalog/{colo}",
    )
    parser.add_argument("--remote", help="rclone remote, e.g. hetzner:your-bucket-name")
    parser.add_argument(
        "--colo", required=True, help="the colo whose recordings to replay"
    )
    parser.add_argument(
        "--signal-sampling-binary",
        help="optional signal_sampling binary path; defaults to the repo build path",
    )
    parser.add_argument(
        "--fetch",
        action="store_true",
        help="prefetch required market-data partitions before running signal_sampling",
    )
    parser.add_argument(
        "--refresh-manifest",
        action="store_true",
        help="refresh object-store manifests during prefetch",
    )
    parser.add_argument("--output", help="write results to this file instead of stdout")
    parser.add_argument("--format", choices=["json", "csv"], default="json")
    parser.add_argument(
        "--volume-decimals",
        type=int,
        default=0,
        help="decimal places for printed base_volume and notional_volume; use -1 for unrounded",
    )
    add_remote_args(parser, job_label="volume")
    return parser


def run_remote(args: argparse.Namespace, day: date) -> int:
    return run_remote_command(
        remote_hourly_volume_command(args, day),
        output_path=args.output,
    )


def remote_hourly_volume_command(args: argparse.Namespace, day: date) -> list[str]:
    return build_remote_stats_command(
        args,
        day,
        script="scripts/market_data/hourly_volume.py",
        extra_args=("--volume-decimals", str(args.volume_decimals)),
    )


def parse_date_arg(value: str | None) -> date:
    if value is None:
        return datetime.now(PROJECT_TIMEZONE).date() - timedelta(days=1)
    return date.fromisoformat(value)


def day_start_ns(day: date) -> int:
    return int(datetime.combine(day, time.min, tzinfo=PROJECT_TIMEZONE).timestamp() * 1_000_000_000)


def ns_to_iso(timestamp_ns: int) -> str:
    dt = datetime.fromtimestamp(timestamp_ns / 1_000_000_000, PROJECT_TIMEZONE)
    return dt.isoformat().replace("+00:00", "Z")


def hour_start_iso(day: date, hour: int) -> str:
    return ns_to_iso(day_start_ns(day) + hour * HOUR_NS)


def normalize_instrument(value: str) -> str:
    value = value.strip().upper()
    if "." not in value:
        raise ValueError(f"instrument must include exchange prefix: {value}")
    return value


def safe_name(value: str) -> str:
    return "".join(ch if ch.isalnum() or ch in "._-" else "_" for ch in value)


def rounded_volume(value: float, volume_decimals: int | None) -> float | int:
    return rounded_number(value, volume_decimals)


def float_to_text(value: float, *, volume_decimals: int | None) -> str:
    return number_to_formatted_text(value, decimals=volume_decimals)


def default_market_data_root(colo: str) -> str:
    return os.environ.get("MARKET_DATA_ROOT") or str(colo_root(DEFAULT_MARKET_DATA_BASE, colo))


def default_catalog_root(colo: str) -> str:
    return os.environ.get("CATALOG_ROOT") or str(colo_root(DEFAULT_CATALOG_BASE, colo))


if __name__ == "__main__":
    raise SystemExit(main())
