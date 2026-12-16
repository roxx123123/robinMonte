import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1] / "scripts/research"), *sys.path]):
    from aster_latency_monitor import MINUTE, Monitor


class AsterLatencyTests(unittest.TestCase):
    def test_partial_rows_negative_reply_and_expiry(self):
        monitor = Monitor()
        now = time.time_ns()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            directory = root / "monte-aster-test"
            directory.mkdir()
            a = directory / "abc-actions.csv"
            r = directory / "abc-responses.csv"
            a.touch()
            r.touch()
            self.assertEqual(monitor.snapshot(root, now)["5m"], {})
            a.write_text("request_sent,feed_receive_ts,packet_publish_ts,packet_receive_ts,decision_ts,action_enqueue_ts,send_start_ts,send_done_ts,receipt_poll_start_ts,action_type,internal_order_id\n"
                         f"true,,,,{now},{now},{now},{now+100000000},,amend,1\n")
            r.write_text("answer_observed_ts,response_apply_ts,venue_ts,response_type,internal_order_id\n"
                         f"{now+90000000},{now+90020000},{now+50000000},accepted,1")
            first = monitor.snapshot(root, now)
            self.assertEqual(first["5m"]["amend"], [1,100,100,100,100])
            self.assertNotIn("apply", first["5m"])
            with r.open("a") as f:
                f.write("\n")
            later = monitor.snapshot(root, now)
            self.assertEqual(later["5m"]["reply after REST"][1], -10)
            self.assertEqual(later["5m"]["quote to venue"][1], 50)
            self.assertEqual(later["5m"]["decision to ack"][1], 90)
            self.assertEqual(monitor.snapshot(root, now), later)
            self.assertFalse(monitor.snapshot(root, now+6*MINUTE)["5m"])
            self.assertEqual(monitor.snapshot(root, now+6*MINUTE)["1h"], later["1h"])
            self.assertFalse(monitor.snapshot(root, now+1441*MINUTE)["24h"])
