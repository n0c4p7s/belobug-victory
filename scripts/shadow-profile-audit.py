#!/usr/bin/env python3
"""Read observation-only shadow profiles from one telemetry ZIP or folder."""
import argparse
import json
import re
import sys
import zipfile
from pathlib import Path

FIELDS = ('refresh_requested_bytes_total', 'gpu_write_declared_bytes_total',
          'watch_checked_bytes_total', 'watch_selected_bytes_total',
          'fallback_bytes_total', 'clean_fast_bytes_total', 'landing_notified_bytes_total')
PAIR = re.compile(r'\b([a-z_][a-z_0-9]*)=(?:"([^"\n]*)"|(\d+)(?=\s|$))')
LOG = re.compile(r'^stderr-\d+\.log$')


def records(lines):
    for line in lines:
        if 'shadow.profile.object' not in line and 'shadow.profile.summary' not in line:
            continue
        fields = {k: (s if s else int(n)) for k, s, n in PAIR.findall(line) if s or n}
        if fields.get('schema') != 1 or 'elapsed_ms' not in fields:
            continue
        yield fields


def read(path):
    if path.is_file():
        with zipfile.ZipFile(path) as z:
            names = sorted(n for n in z.namelist() if LOG.fullmatch(Path(n).name))
            if len({str(Path(n).parent) for n in names}) > 1:
                raise ValueError('Expected one session, not multiple log directories')
            for n in names:
                with z.open(n) as f:
                    yield from records((line.decode('utf-8', errors='replace') for line in f))
    else:
        names = sorted(p for p in path.iterdir() if LOG.fullmatch(p.name))
        for n in names:
            with n.open(encoding='utf-8', errors='replace') as f:
                yield from records(f)


def analyze(rows):
    last = {}
    intervals = []
    summaries = []
    for r in rows:
        if 'shadow_id' not in r:
            summaries.append(r)
            continue
        if any(f not in r for f in FIELDS):
            continue
        ident = r['shadow_id']
        old = last.get(ident)
        if old is not None:
            elapsed = r['elapsed_ms'] - old['elapsed_ms']
            d = {f.removesuffix('_total'): r[f] - old[f] for f in FIELDS}
            if elapsed > 0 and min(d.values()) >= 0:
                # Relaxed snapshots are not atomic; do not clamp a temporarily
                # inconsistent ratio into a falsely precise efficiency result.
                checked = d['watch_checked_bytes']
                selected = d['watch_selected_bytes']
                ratio = selected / checked if 0 < checked and selected <= checked else None
                intervals.append({'shadow_id': ident, 'class': r.get('class'),
                    'backing': r.get('backing'), 'span_bytes': r.get('span_bytes'),
                    'from_ms': old['elapsed_ms'], 'to_ms': r['elapsed_ms'],
                    'gap_ms': elapsed, **d, 'watch_selected_fraction': ratio,
                    'selected_plus_fallback_bytes_per_s': (selected + d['fallback_bytes']) * 1000 / elapsed})
        last[ident] = r
    hottest = sorted(intervals, key=lambda r: r['selected_plus_fallback_bytes_per_s'], reverse=True)[:20]
    return {'summary_reports': len(summaries), 'observed_ids': len(last),
            'matched_intervals': len(intervals), 'last_summary': summaries[-1] if summaries else None,
            'highest_observed_work_intervals': hottest,
            'limitations': 'Biased sample of live shadow copies, not all resources. Requested/selected bytes are logical work, not PCIe traffic. No inference of true shader bounds or CPU read dependencies.'}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('session', type=Path)
    args = p.parse_args()
    try:
        report = analyze(read(args.session))
        print(json.dumps(report, indent=2))
        if not report['summary_reports']:
            print('No profiler reports found; verify the build, flag, and session duration.', file=sys.stderr)
            return 2
        return 0
    except (OSError, ValueError, zipfile.BadZipFile) as e:
        print(str(e), file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
