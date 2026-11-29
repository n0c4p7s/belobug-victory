#!/usr/bin/env python3
"""Read-only audit of a telemetry directory or ZIP. Python 3.9+, stdlib only."""
import argparse
import collections
import json
import math
import re
import statistics
import sys
import zipfile
from pathlib import Path, PurePosixPath

NUM = r'(\d+(?:\.\d+)?)'
PRESENT = re.compile(r'present_sample kind="host" frame=(\d+) elapsed_us=(\d+) interval_us=(\d+) host_present_cpu_us=(\d+) queued=(\d+) os_tid=(\d+)')
REPORTS = {
    'preparing_ms': re.compile(NUM + r' preparing: copies'),
    'gpu_work_ms': re.compile(NUM + r' on the GPU;'),
    'copyback_ms': re.compile(NUM + r' copying back '),
    'dropped_per_frame': re.compile(r'dropped ' + NUM + r' without a host pipeline \('),
    'pending_pso': re.compile(r'\((\d+) being made\)'),
    'pipeline_wait_ms': re.compile(NUM + r' ms waiting for pipelines'),
    'gpu_unqueued_ms': re.compile(r"card's clock per frame: nothing of ours queued " + NUM + r' ms'),
    'gpu_unqueued_while_submit_ms': re.compile(NUM + r' ms of that while the submitting thread was working'),
    'title_copy_mb': re.compile(r'\d+ title copies ' + NUM + r' MB'),
    'requested_refresh_mb': re.compile(r'\d+ refreshes ' + NUM + r' MB'),
    'watch_checked_mb': re.compile(NUM + r' MB checked, '),
    'watch_unchanged_mb': re.compile(NUM + r' MB unchanged;'),
    'bus_upload_mb': re.compile(r'bytes of host copies over the bus per frame: ' + NUM + r' MB up'),
    'bus_fetch_mb': re.compile(r'bytes of host copies over the bus per frame: .*?, ' + NUM + r' MB fetched'),
    'loose_copy_span_bytes': re.compile(r'\bloose_copy_span_bytes=(\d+)'),
    'loose_overlap_span_bytes': re.compile(r'\bloose_overlap_span_bytes=(\d+)'),
    'loose_unsized_copy_span_bytes': re.compile(r'\bloose_unsized_copy_span_bytes=(\d+)'),
}
DROP_REASON = re.compile(r'dropped ' + NUM + r'/frame without a host pipeline: (.+)$')
ERROR = re.compile(r'\sERROR\s|\bpanicked at\b|DXGI_ERROR_DEVICE_(?:REMOVED|HUNG|RESET)|DXGI_ERROR_DRIVER_INTERNAL_ERROR', re.I)
EXPERIMENTS = ('VICTORY_NATIVE_LISTS', 'VICTORY_NATIVE_POOL', 'VICTORY_PSO_LOAD_SERIAL', 'VICTORY_PSO_STALL_DIAGNOSTICS')


def percentile(values, p):
    v = sorted(values)
    if not v:
        return None
    i = (len(v) - 1) * p
    lo, hi = math.floor(i), math.ceil(i)
    return v[lo] + (v[hi] - v[lo]) * (i - lo)


def stats(values):
    if not values:
        return {'n': 0}
    return {'n': len(values), 'median': statistics.median(values), 'p95': percentile(values, .95), 'p99': percentile(values, .99), 'max': max(values)}


class Session:
    def __init__(self, path):
        self.path = Path(path)
        self.zip = zipfile.ZipFile(self.path) if self.path.is_file() else None
        names = self.zip.namelist() if self.zip else [str(p.relative_to(self.path).as_posix()) for p in self.path.rglob('*') if p.is_file()]
        roots = [n for n in names if PurePosixPath(n).name == 'session.json']
        if len(roots) != 1:
            self.close()
            raise ValueError('Expected exactly one session.json')
        self.root = str(PurePosixPath(roots[0]).parent)
        self.names = {PurePosixPath(n).name: n for n in names if str(PurePosixPath(n).parent) == self.root}

    def close(self):
        if self.zip:
            self.zip.close()

    def lines(self, name):
        if name not in self.names:
            return
        p = self.names[name]
        with (self.zip.open(p) if self.zip else (self.path / p).open('rb')) as f:
            for line in f:
                yield line.decode('utf-8-sig', errors='replace').rstrip('\r\n')

    def obj(self, name):
        return json.loads('\n'.join(self.lines(name))) if name in self.names else {}


def audit(session, start=0., end=None, visual='unknown'):
    meta, summary = session.obj('session.json'), session.obj('summary.json')
    settings = meta.get('settings', {})
    reports = collections.defaultdict(list)
    reasons = collections.defaultdict(list)
    frames, errors = [], []
    error_count = 0
    for name in sorted(n for n in session.names if re.fullmatch(r'stderr-\d+\.log', n)):
        for line in session.lines(name):
            m = PRESENT.search(line)
            if m:
                frames.append(tuple(map(int, m.groups())))
            if ERROR.search(line):
                error_count += 1
                if len(errors) < 12:
                    errors.append(line[:1000])
            for key, pattern in REPORTS.items():
                m = pattern.search(line)
                if m:
                    reports[key].append(float(m[1]))
            m = DROP_REASON.search(line)
            if m:
                reasons[m[2]].append(float(m[1]))
    # Present intervals are relative to first host Present, not process start.
    first = frames[0][1] if frames else 0
    selected = [f for f in frames if f[2] > 0 and (f[1] - first) / 1e6 >= start and (end is None or (f[1] - first) / 1e6 < end)]
    intervals = [f[2] / 1000 for f in selected]
    os_values = collections.defaultdict(list)
    bad_os = 0
    for line in session.lines('system.jsonl'):
        try:
            row = json.loads(line)
        except ValueError:
            bad_os += 1
            continue
        for key in ('private_commit_bytes', 'working_set_bytes', 'physical_available_bytes'):
            if isinstance(row.get(key), (int, float)):
                os_values[key].append(row[key])
        if all(isinstance(row.get(k), (int, float)) for k in ('system_commit_limit_bytes', 'system_commit_bytes')):
            os_values['system_commit_headroom_bytes'].append(row['system_commit_limit_bytes'] - row['system_commit_bytes'])
    issues = []
    if not summary or summary.get('exit_code') != 0 or summary.get('child_still_running') is not False:
        issues.append('Session did not report a clean process exit')
    for stream in ('stdout', 'stderr'):
        s = summary.get(stream, {})
        if summary.get(stream + '_complete') is not True or s.get('bytes_not_written') != 0 or s.get('error'):
            issues.append(stream + ' capture incomplete or unverified')
    if not frames:
        issues.append('No host Present samples')
    if not selected:
        issues.append('No positive host Present intervals in selected window')
    if bad_os:
        issues.append('Malformed system.jsonl records: ' + str(bad_os))
    if error_count:
        issues.append('Error/fatal candidates in log; review samples')
    if any(str(settings.get(k, '0')) != '0' for k in EXPERIMENTS):
        issues.append('Experimental native-list/pool/PSO flags present')
    if frames and summary.get('elapsed_ms') and len(frames) > 1:
        # Different epochs prevent interpreting exit time minus last Present as a stall.
        if max(f[2] for f in frames) >= 5_000_000:
            issues.append('At least one completed Present interval >= 5 s; review context')
    if visual != 'pass':
        issues.append('Visual correctness not approved' if visual == 'unknown' else 'Visual regression reported')
    if reports.get('pending_pso') and reports['pending_pso'][-1] > 0:
        issues.append('Last periodic PSO report still has pending work; not proof of deadlock')
    return {
        'schema': 1, 'session': str(session.path), 'settings': settings,
        'identity': {k: v for k, v in meta.items() if 'git' in k.lower() or 'sha' in k.lower() or 'victory' in k.lower()},
        'capture_and_review_flags': issues, 'visual_review': visual, 'error_candidates': error_count, 'error_examples': errors,
        'host_present_window_seconds': [start, end], 'host_present_samples_total': len(frames),
        'fps': 1000 / statistics.mean(intervals) if intervals else None, 'frame_ms': stats(intervals),
        'periodic_reports_whole_session': {k: {**stats(v), 'last': v[-1]} for k, v in sorted(reports.items())},
        'drop_reason_reports_whole_session': {k: stats(v) for k, v in sorted(reasons.items())},
        'os_whole_session_bytes': {k: {**stats(v), 'min': min(v)} for k, v in sorted(os_values.items())},
        'timeline_files': sorted(n for n in session.names if 'timeline' in n.lower() and n.endswith(('.json', '.txt'))),
        'limitations': ['Periodic report statistics are unweighted and may overlap in time; they are not an additive critical path.', 'Present intervals are not a count of unique rendered frames.', 'No visual approval, fence/resource correctness proof or automatic root-cause attribution can be derived from these logs.', 'Requested/checked shadow spans are not actual transferred bytes.']
    }


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('session', help='Telemetry ZIP or directory')
    ap.add_argument('--start', type=float, default=0, help='Seconds after first host Present')
    ap.add_argument('--end', type=float, help='Exclusive end of Present window')
    ap.add_argument('--visual', choices=('unknown', 'pass', 'fail'), default='unknown', help='Manual visual review')
    ap.add_argument('--output', type=Path, help='Optional JSON output (outside repository recommended)')
    a = ap.parse_args()
    if a.start < 0 or (a.end is not None and a.end <= a.start):
        ap.error('Invalid time window')
    s = Session(a.session)
    try:
        result = audit(s, a.start, a.end, a.visual)
    finally:
        s.close()
    text = json.dumps(result, ensure_ascii=False, indent=2, allow_nan=False) + '\n'
    if a.output:
        a.output.write_text(text, encoding='utf-8')
    else:
        sys.stdout.write(text)


if __name__ == '__main__':
    main()
