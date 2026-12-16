"""Chronological holdout estimate of phase timing, including time held before send."""
import csv
import statistics
import sys
import time
from collections import defaultdict
from pathlib import Path


def evaluate(rows):
    rows.sort()
    train = rows[:len(rows)//2]
    test = rows[len(train):]
    bins = defaultdict(list)
    for sent, latency in train:
        bins[sent // 5_000_000 % 10].append(latency)
    if len(bins) < 10 or min(map(len, bins.values())) < 5:
        return None
    best = min(bins, key=lambda b: statistics.mean(bins[b]))
    baseline = statistics.mean(t for _, t in test)
    shifted = [t for s,t in test if s // 5_000_000 % 10 == best]
    if len(shifted) < 5:
        return None
    wait = statistics.mean((best * 50 // 10 - s / 1e6) % 50
                           if s // 5_000_000 % 10 != best else 0 for s,_ in test)
    return [len(test), best*5, round(baseline,2), round(wait,2),
            round(statistics.mean(shifted)+wait,2), len(shifted)]


if __name__ == '__main__':
    rows = defaultdict(list)
    start = time.time_ns()-int(sys.argv[1])*10**9
    for path in Path('/var/lib').glob('monte-aster-*/*-actions.csv'):
        if path.stat().st_mtime_ns < start:
            continue
        with path.open() as f:
            for a in csv.DictReader(f):
                if a.get('request_sent')!='true' or not a['send_start_ts'] or not a['send_done_ts']:
                    continue
                sent = int(a['send_start_ts'])
                if sent < start:
                    continue
                latency = (int(a['send_done_ts']) - sent)/1e6
                for key in (a['action_type'], a['instrument']+' '+a['action_type']):
                    rows[key].append((sent,latency))
    for key, data in sorted(rows.items()):
        result = evaluate(data)
        if result:
            print(key, *result)
