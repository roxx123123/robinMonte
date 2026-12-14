"""Check the entries of instrument-metadata.json against the venues' APIs,
without modifying the catalog.

The catalog lists only instruments that can size in contracts (Gate USDT
perpetuals, KuCoin linear perpetuals, and OKX swaps) and any other whose
quantity multiplier is not 1; every other instrument's venue states base units
and has no entry to check.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime
from monte.project_time import PROJECT_TIMEZONE
from decimal import Decimal
import json
from pathlib import Path
import sys
from typing import Callable

from ._metadata_check_common import CheckError, Client, Observation, number, require
from ._metadata_check_sources import FETCHERS

CATALOG = Path(__file__).resolve().parents[3] / 'crates/market_data/config/instrument-metadata.json'


@dataclass(frozen=True)
class Result:
    instrument: str
    status: str
    detail: str


def read_json(path: Path) -> dict:
    def unique_pairs(pairs):
        result = {}
        for key, value in pairs:
            require(key not in result, f'duplicate JSON key {key!r} in {path.name}')
            result[key] = value
        return result
    return json.loads(path.read_text(), parse_float=Decimal, object_pairs_hook=unique_pairs)


def catalog_multipliers(path: Path) -> dict[str, Decimal]:
    catalog = read_json(path)
    require(set(catalog) == {'schema_version', 'instruments'}, 'invalid metadata top-level fields')
    require(type(catalog['schema_version']) is int and catalog['schema_version'] == 1,
            'unsupported metadata schema_version')
    multipliers = {}
    for instrument, metadata in catalog['instruments'].items():
        require(isinstance(metadata, dict) and set(metadata) == {'quantity_multiplier'},
                f'unsupported metadata fields: {instrument}')
        venue, _, symbol = instrument.partition('.')
        require(bool(venue) and bool(symbol), f'invalid metadata instrument {instrument}')
        multipliers[instrument] = number(metadata['quantity_multiplier'])
    return multipliers


def check_entry(instrument: str, expected: Decimal, client: Client,
                fetcher: Callable | None, require_api: bool = False) -> Result:
    venue, _, symbol = instrument.partition('.')
    try:
        require(fetcher is not None, f'no checker implemented for venue {venue}')
        observation: Observation = fetcher(client, symbol)
        actual = number(observation.multiplier)
        if actual != expected:
            return Result(instrument, 'CHANGED',
                          f'quantity_multiplier catalog={expected} observed={actual}; {observation.basis}')
        fixed = observation.basis.startswith('FIXED:')
        require(not (require_api and fixed), 'no API check available for this venue')
        return Result(instrument, 'FIXED' if fixed else 'OK', f'quantity_multiplier={actual}; {observation.basis}')
    except (CheckError, LookupError, ValueError, TypeError, OSError, AttributeError) as exc:
        return Result(instrument, 'ERROR', str(exc))


def run_checks(expected: dict[str, Decimal], timeout: float = 20,
               fetchers: dict | None = None, client_factory: Callable = Client,
               require_api: bool = False) -> list[Result]:
    fetchers = FETCHERS if fetchers is None else fetchers
    groups: dict[str, list[str]] = {}
    for instrument in expected:
        groups.setdefault(instrument.partition('.')[0], []).append(instrument)

    def check_group(item):
        venue, instruments = item
        client = client_factory(timeout)
        return [check_entry(i, expected[i], client, fetchers.get(venue), require_api) for i in instruments]

    with ThreadPoolExecutor(max_workers=max(1, min(6, len(groups)))) as pool:
        results = [result for group in pool.map(check_group, groups.items()) for result in group]
    return sorted(results, key=lambda result: result.instrument)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--metadata', type=Path, default=CATALOG, help='defaults to the checked-in catalog')
    parser.add_argument('--exchanges', nargs='+', help='optional explicit subset, e.g. OKX')
    parser.add_argument('--timeout', type=float, default=20, help='seconds per HTTP request')
    parser.add_argument('--require-api', action='store_true', help='also fail fixed-unit checks that have no API')
    args = parser.parse_args(argv)
    try:
        require(0 < args.timeout <= 120, '--timeout must be in (0, 120]')
        today = datetime.now(PROJECT_TIMEZONE).date()
        expected = catalog_multipliers(args.metadata)
        if args.exchanges is not None:
            venues = {venue.upper() for venue in args.exchanges}
            expected = {i: m for i, m in expected.items() if i.partition('.')[0] in venues}
            missing = venues - {i.partition('.')[0] for i in expected}
            require(not missing, f'no catalog entries for {", ".join(sorted(missing))}')
        require(bool(expected), 'no catalog entries to check')
        results = run_checks(expected, timeout=args.timeout, require_api=args.require_api)
    except (CheckError, OSError, ValueError, TypeError, LookupError, AttributeError) as exc:
        print(f'ERROR: {exc}', file=sys.stderr)
        return 1
    print(f'Instrument metadata check for {today} UTC; {len(expected)} catalog entries; read-only')
    for result in results:
        print(f'{result.status} {result.instrument}: {result.detail}')
    counts = {status: sum(r.status == status for r in results) for status in ('OK', 'FIXED', 'CHANGED', 'ERROR')}
    print(', '.join(f'{count} {status}' for status, count in counts.items()))
    return int(bool(counts['CHANGED'] or counts['ERROR']))


if __name__ == '__main__':
    raise SystemExit(main())
