#!/usr/bin/env python3
"""Summarize observation-only resource-version telemetry from one session."""
import argparse
import json
import re
import sys
import zipfile
from pathlib import Path, PurePosixPath

LOG = re.compile(r'^stderr-\d+\.log$')
PAIR = re.compile(r'\b([a-z_][a-z_0-9]*)=(?:"([^"\n]*)"|(\d+)(?=\s|$))')
COUNTERS = ('observed_checks_total', 'observed_checked_bytes_total',
            'observed_selected_bytes_total', 'unstable_checks_total',
            'missed_probe_stages_total', 'candidates_total', 'candidate_bytes_total',
            'false_candidates_total', 'false_candidate_bytes_total',
            'false_selected_bytes_total', 'candidate_stamp_changed_total',
            'gpu_declare_total', 'gpu_submit_total', 'gpu_retire_notice_total',
            'landing_total', 'fallback_total', 'selected_version', 'event_epoch')


def records(lines):
    for line in lines:
        if 'shadow.version.object' not in line:
            continue
        row = {k: int(n) if n else s for k, s, n in PAIR.findall(line)}
        if row.get('schema') == 1 and all(isinstance(row.get(k), int) for k in (*COUNTERS, 'shadow_id', 'elapsed_ms')):
            yield row


def read(path):
    if path.is_file():
        with zipfile.ZipFile(path) as z:
            names = sorted(n for n in z.namelist() if LOG.fullmatch(PurePosixPath(n).name))
            if len({str(PurePosixPath(n).parent) for n in names}) > 1:
                raise ValueError('Expected exactly one session log directory')
            for n in names:
                with z.open(n) as f:
                    yield from records(line.decode('utf-8', errors='replace') for line in f)
    else:
        for n in sorted(p for p in path.iterdir() if LOG.fullmatch(p.name)):
            with n.open(encoding='utf-8', errors='replace') as f:
                yield from records(f)


def analyze(rows, start=0, end=None):
    last = {}
    totals = {}
    invalid = 0
    count = 0
    for row in rows:
        count += 1
        ident = row['shadow_id']
        old = last.get(ident)
        last[ident] = row
        if old is None or row['elapsed_ms'] <= old['elapsed_ms']:
            continue
        if old['elapsed_ms'] < start or (end is not None and row['elapsed_ms'] > end):
            continue
        delta = {k: row[k] - old[k] for k in COUNTERS}
        if min(delta.values()) < 0 or not (0 <= delta['false_candidates_total'] <= delta['candidates_total'] <= delta['observed_checks_total']) or not (0 <= delta['false_selected_bytes_total'] <= delta['false_candidate_bytes_total'] <= delta['candidate_bytes_total'] <= delta['observed_checked_bytes_total']):
            invalid += 1
            continue
        entry = totals.setdefault(ident, {'shadow_id': ident, 'class': row.get('class'),
            'backing': row.get('backing'), 'span_bytes': row.get('span_bytes'), 'intervals': 0,
            'observed_ms': 0, **dict.fromkeys(COUNTERS, 0)})
        entry['intervals'] += 1
        entry['observed_ms'] += row['elapsed_ms'] - old['elapsed_ms']
        for k, v in delta.items():
            entry[k] += v
    out = sorted(totals.values(), key=lambda r: r['candidate_bytes_total'], reverse=True)
    for r in out:
        c = r['candidates_total']
        checked = r['observed_checked_bytes_total']
        r['false_candidate_fraction'] = r['false_candidates_total'] / c if c else None
        r['candidate_checked_fraction'] = r['candidate_bytes_total'] / checked if checked else None
        r['candidate_bytes_with_zero_selected'] = r['candidate_bytes_total'] - r['false_candidate_bytes_total']
    return {'schema': 1, 'rows': count, 'ids': len(last), 'invalid_intervals': invalid,
            'window_elapsed_ms': [start, end], 'objects': out,
            'limitations': 'Observation-only, bounded biased sample. Candidates are not safe skips. Zero selected bytes is not proof of byte equality. Epochs are notifications, not physical allocation versions. Only matched in-window intervals are counted; no extrapolation.'}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('session', type=Path)
    p.add_argument('--start-ms', type=int, default=0)
    p.add_argument('--end-ms', type=int)
    a = p.parse_args()
    if a.start_ms < 0 or (a.end_ms is not None and a.end_ms <= a.start_ms):
        p.error('invalid window')
    try:
        result = analyze(read(a.session), a.start_ms, a.end_ms)
        print(json.dumps(result, indent=2, allow_nan=False))
        return 0 if result['rows'] else 2
    except (OSError, ValueError, zipfile.BadZipFile) as e:
        print(str(e), file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
