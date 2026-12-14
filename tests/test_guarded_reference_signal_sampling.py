"""Exercise the guarded valuation with two independent book streams."""
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from monte.signal_sampling import ClockSampler, SignalSampling, SignalSamplingSpec
from monte.signals import Midpoint
from monte.signals.signal import Signal
from tests.signal_sampling_fixture import assert_matches_fixture

FIXTURES = Path(__file__).resolve().parent / "fixtures"


class GuardedReferenceSignalSamplingTests(unittest.TestCase):
    def test_reference_expiry(self):
        guard = Signal("GuardedReference", dict(
            instrument="COINBASE.MONUSD", reference="BINANCE.MONUSDTP",
            alpha=0, span=120, basis_warmup_seconds=3,
            max_local_age_ms=1500, max_reference_age_ms=2000,
            max_abs_basis_bps=500, max_basis_deviation_bps=100,
            max_fv_deviation_bps=100,
        ))
        fields = [guard, Midpoint("COINBASE.MONUSD"), Midpoint("BINANCE.MONUSDTP")]
        with TemporaryDirectory() as tmp:
            output = Path(tmp) / "samples.csv"
            spec = SignalSamplingSpec(
                signals=fields, output_signals=fields, samplers=[ClockSampler(1000)],
                init_ts="2026-06-28T14:45:00 GMT",
                start_ts="2026-06-28T15:00:00 GMT",
                end_ts="2026-06-28T15:01:00 GMT",
                output_path=str(output), output_format="csv",
            )
            SignalSampling.run(spec, env={"MARKET_DATA_ROOT": FIXTURES / "market_data"})
            assert_matches_fixture(self, output.read_text(), FIXTURES / "guarded_reference.csv")
