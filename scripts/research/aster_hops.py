"""Aggregate actual live CSV hop clocks, with REST phase and paired acknowledgements."""
import csv
import json
import math
import sys
import time
from collections import defaultdict
from pathlib import Path

HOPS = ('feed_receive_ts','packet_publish_ts','packet_receive_ts','decision_ts',
        'action_enqueue_ts','send_start_ts','send_done_ts','receipt_poll_start_ts')
LABELS = ('recorder','delivery','decision','enqueue','queue','REST','poll')


def rows(path, start, end):
    with path.open() as f:
        for row in csv.DictReader(f):
            ts = row.get('decision_ts') or row.get('answer_observed_ts')
            if ts and ts.isdigit() and start <= int(ts) < end:
                yield row


def collect(root, start, end):
    samples = defaultdict(list)
    for path in root.glob('monte-aster-*/*-actions.csv'):
        if path.stat().st_mtime_ns < start:
            continue
        replies = path.with_name(path.name.replace('-actions.csv','-responses.csv'))
        if not replies.exists():
            continue
        pending = defaultdict(list)
        for a in rows(path,start,end):
            if a.get('request_sent') != 'true':
                continue
            for label, first, last in zip(LABELS,HOPS,HOPS[1:]):
                if a[first] and a[last]:
                    samples[label].append(int(a[last])-int(a[first]))
            if a['send_start_ts'] and a['send_done_ts']:
                sent = int(a['send_start_ts'])
                done = int(a['send_done_ts'])
                kind = a['action_type']
                samples[kind].append(done-sent)
                samples[f'{kind} phase {sent//5000000%10*5:02}'].append(done-sent)
                pending[a['internal_order_id'],kind=='cancel'].append((sent,done,int(a['decision_ts']),a['receipt_poll_start_ts']))
        for r in rows(replies,start,end):
            if not r.get('response_apply_ts'):
                continue
            observed = int(r['answer_observed_ts'])
            samples['apply'].append(int(r['response_apply_ts'])-observed)
            if r['response_type'] not in ('accepted','cancel_accepted','canceled','amended'):
                continue
            key = r['internal_order_id'],r['response_type'].startswith('cancel')
            if len(pending[key])!=1:
                continue
            sent,done,decision,poll = pending[key][0]
            if observed >= sent:
                samples['reply after REST'].append(observed-done)
                samples['decision to ack'].append(observed-decision)
                if poll:
                    samples['poll to reply'].append(observed-int(poll))
    return {k:summary(v) for k,v in samples.items()}


def summary(values):
    v = sorted(values)
    return [len(v)] + [round(v[math.ceil(len(v)*p/100)-1]/1e6,5) for p in (50,90,95,99,100)]


if __name__ == '__main__':
    end = int(sys.argv[2]) if len(sys.argv)>2 else time.time_ns()
    print(json.dumps(collect(Path('/var/lib'),end-int(sys.argv[1])*10**9,end),indent=None))
