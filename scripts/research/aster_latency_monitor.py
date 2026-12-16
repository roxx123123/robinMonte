"""Read-only, incremental, bounded live execution histograms. No API access."""
import csv
import json
import math
import os
import sys
import time
from collections import Counter, defaultdict
from pathlib import Path

from aster_hops import HOPS, LABELS

MINUTE = 60_000_000_000
WINDOWS = {"5m": 5, "1h": 60, "24h": 1440}


def quantiles(hist):
    count = hist.total()
    result = [count]
    ranks = [math.ceil(count * p / 100) for p in (50, 90, 95, 99)]
    cumulative = 0
    for us in sorted(hist):
        cumulative += hist[us]
        while ranks and cumulative >= ranks[0]:
            result.append(us / 1000)
            ranks.pop(0)
    return result


class Monitor:
    def __init__(self):
        self.buckets = defaultdict(lambda: defaultdict(Counter))
        self.offsets = {}
        self.pending = {}

    def add(self, ts, name, ns):
        # Use signed microseconds for REST/stream races and retain 0.1 ms
        # resolution above 10 ms to bound the number of occupied buckets.
        us = round(ns / 1000)
        if abs(us) >= 10000:
            us = round(us, -2)
        self.buckets[ts // MINUTE][name][us] += 1

    def process(self, session, row, start):
        if 'decision_ts' in row:
            if row.get('request_sent') != 'true' or not row['send_start_ts'] or not row['send_done_ts']:
                return
            ts = int(row['decision_ts'])
            if ts < start:
                return
            for name, a, b in zip(LABELS, HOPS, HOPS[1:]):
                if row[a] and row[b]:
                    self.add(ts, name, int(row[b]) - int(row[a]))
            sent, done = int(row['send_start_ts']), int(row['send_done_ts'])
            kind = row['action_type']
            self.add(ts, kind, done - sent)
            key = session, row['internal_order_id'], kind == 'cancel'
            self.pending[key] = (ts, sent, done, row['receipt_poll_start_ts'], key in self.pending)
        elif row['answer_observed_ts'] and row['response_apply_ts']:
            ts = int(row['answer_observed_ts'])
            if ts < start:
                return
            self.add(ts, 'apply', int(row['response_apply_ts']) - ts)
            kind = row['response_type']
            if kind not in ('accepted', 'cancel_accepted'):
                return
            key = session, row['internal_order_id'], kind == 'cancel_accepted'
            action = self.pending.pop(key, None)
            if not action:
                return
            decision, sent, done, poll, ambiguous = action
            if ambiguous or ts < sent:
                return
            self.add(ts, 'reply after REST', ts - done)
            self.add(ts, 'decision to ack', ts - decision)
            if poll:
                self.add(ts, 'poll to reply', ts - int(poll))
            if row['venue_ts'] and int(row['venue_ts']) >= decision:
                label = 'cancel to venue' if key[-1] else 'quote to venue'
                self.add(ts, label, int(row['venue_ts']) - decision)

    def read(self, path, session, start):
        with path.open('rb') as f:
            stat = os.fstat(f.fileno())
            first = f.readline()
            if not first.endswith(b'\n'):
                return
            header = next(csv.reader([first.decode()]))
            inode, offset = self.offsets.get(path, (None, 0))
            if inode == stat.st_ino and f.tell() <= offset <= stat.st_size:
                f.seek(offset)
            while True:
                line = f.readline()
                if not line.endswith(b'\n'):
                    self.offsets[path] = stat.st_ino, f.tell() - len(line)
                    break
                fields = next(csv.reader([line.decode()]))
                if fields != header and len(fields) == len(header):
                    self.process(session, dict(zip(header, fields)), start)

    def snapshot(self, root, now):
        current = now // MINUTE
        start = (current - 1439) * MINUTE
        for path in root.glob('monte-aster-*/*-actions.csv'):
            try:
                if path.stat().st_mtime_ns < start:
                    continue
                session = path.name.removesuffix('-actions.csv')
                self.read(path, session, start)
                self.read(path.with_name(session + '-responses.csv'), session, start)
            except FileNotFoundError:
                continue
        for minute in list(self.buckets):
            if minute * MINUTE < start:
                del self.buckets[minute]
        self.pending = {k: v for k, v in self.pending.items() if now-v[0] < 5*MINUTE}
        data = {'updated': now // 1_000_000}
        for key, length in WINDOWS.items():
            totals = defaultdict(Counter)
            for minute, metrics in self.buckets.items():
                if current - length < minute <= current:
                    for name, counts in metrics.items():
                        totals[name].update(counts)
            data[key] = {name: quantiles(hist) for name, hist in totals.items()}
        return data


if __name__ == '__main__':
    target = Path(sys.argv[1])
    monitor = Monitor()
    while True:
        payload = monitor.snapshot(Path('/var/lib'), time.time_ns())
        tmp = target.with_suffix('.tmp')
        tmp.write_text(json.dumps(payload))
        tmp.replace(target)
        time.sleep(30)
