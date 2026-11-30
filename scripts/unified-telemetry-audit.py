#!/usr/bin/env python3
"""Combine existing offline diagnostics and PSO records; never change renderer settings."""
import argparse
import collections
import json
import math
import os
import re
import statistics
import subprocess
import sys
import zipfile
from pathlib import Path, PurePosixPath

LOG = re.compile(r'^stderr-\d+\.log$')
PAIR = re.compile(r'\b([a-z_][a-z_0-9]*)=(?:"([^"\n]*)"|(Some\(\d+\)|None|true|false|\d+)(?=\s|$))')
STAGES = ('total_us', 'shader_us', 'open_us', 'load_guard_us', 'load_us',
          'create_us', 'store_guard_us', 'store_us')


def fields(line):
    result = {}
    for key, string, value in PAIR.findall(line):
        if string:
            result[key] = string
        elif value == 'None':
            result[key] = None
        elif value in ('true', 'false'):
            result[key] = value == 'true'
        else:
            result[key] = int(value[5:-1] if value.startswith('Some(') else value)
    return result


def stats(values):
    values = sorted(values)
    if not values:
        return {'n': 0}
    def percentile(p):
        x = (len(values) - 1) * p
        lo, hi = math.floor(x), math.ceil(x)
        return values[lo] + (values[hi] - values[lo]) * (x - lo)
    return {'n': len(values), 'median': statistics.median(values),
            'p95': percentile(.95), 'p99': percentile(.99), 'max': values[-1]}


class Session:
    def __init__(self, path):
        self.path = path
        self.zip = zipfile.ZipFile(path) if path.is_file() else None
        names = self.zip.namelist() if self.zip else [p.relative_to(path).as_posix() for p in path.rglob('*') if p.is_file()]
        roots = [n for n in names if PurePosixPath(n).name == 'session.json']
        if len(roots) != 1:
            self.close()
            raise ValueError('Expected exactly one session.json')
        root = PurePosixPath(roots[0]).parent
        self.names = {PurePosixPath(n).name: n for n in names if PurePosixPath(n).parent == root}
        if len(self.names) != len([n for n in names if PurePosixPath(n).parent == root]):
            self.close()
            raise ValueError('Duplicate session member names')

    def close(self):
        if self.zip:
            self.zip.close()

    def lines(self, name):
        if name not in self.names:
            return
        path = self.names[name]
        with (self.zip.open(path) if self.zip else (self.path / path).open('rb')) as stream:
            for line in stream:
                yield line.decode('utf-8-sig', errors='replace').rstrip('\r\n')

    def obj(self, name):
        return json.loads('\n'.join(self.lines(name))) if name in self.names else {}

    def logs(self):
        for name in sorted((n for n in self.names if LOG.fullmatch(n)), key=lambda n: int(n[7:-4])):
            yield from self.lines(name)


def canonical_audit(lines):
    rows = []
    malformed = 0
    required = ('elapsed_ms', 'registered', 'bound', 'invalid_bindings',
                'logical_bytes', 'virtual_union_bytes', 'virtual_overlap_excess_bytes')
    for line in lines:
        if 'canonical.registry.summary' not in line:
            continue
        r = fields(line)
        if r.get('schema') != 1 or not all(type(r.get(k)) is int for k in required):
            malformed += 1
            continue
        if not (0 <= r['invalid_bindings'] <= r['bound'] <= r['registered'] and
                0 <= r['virtual_union_bytes'] <= r['logical_bytes'] and
                r['virtual_overlap_excess_bytes'] == r['logical_bytes'] - r['virtual_union_bytes']):
            malformed += 1
            continue
        rows.append(r)
    return {'reports': len(rows), 'malformed': malformed,
            'last': rows[-1] if rows else None,
            'max_invalid_bindings': max((r['invalid_bindings'] for r in rows), default=None),
            'limitations': 'Registered virtual spans only; no physical alias or freshness proof.'}


def dirty_audit(lines):
    rows = []
    malformed = 0
    required = ('elapsed_ms', 'plans_total', 'sparse_plans_total', 'range_pages_total',
                'examined_pages_total', 'selected_runs_total', 'selected_bytes_total')
    v2 = ('covered_plans_total', 'eligible_plans_total', 'journal_records_total', 'historical_records_elided_total')
    for line in lines:
        if 'shadow.dirty.summary' not in line:
            continue
        r = fields(line)
        schema = r.get('schema')
        keys = required + v2 if schema == 2 else required
        if schema not in (1, 2) or not all(type(r.get(k)) is int and r[k] >= 0 for k in keys):
            malformed += 1
            continue
        rows.append(r)
    return {'reports': len(rows), 'malformed': malformed, 'last': rows[-1] if rows else None,
            'limitations': 'Relaxed cumulative counters, not an atomic snapshot. Examined pages count planner decisions only. Schema 2 counts input journal records once per plan, not traversal passes; historical elisions are records that need no page-stamp decision in sparse plans. No measure of physical traffic or elapsed time.'}


def refresh_dedup_audit(lines):
    rows = []
    malformed = 0
    required = ('elapsed_ms', 'recorded_steps_elided_total', 'recorded_request_bytes_elided_total',
                'pending_requests_elided_total', 'pending_request_bytes_elided_total')
    for line in lines:
        if 'shadow.refresh_dedup.summary' not in line:
            continue
        r = fields(line)
        if r.get('schema') != 1 or not all(type(r.get(k)) is int and r[k] >= 0 for k in required):
            malformed += 1
            continue
        rows.append(r)
    return {'reports': len(rows), 'malformed': malformed, 'last': rows[-1] if rows else None,
            'limitations': 'Recording and submission counters have different populations. Do not add them or interpret logical request bytes as physical transfers avoided. No freshness or fence proof.'}


def selective_zero_copy_audit(lines):
    rows = []
    malformed = 0
    required = ('elapsed_ms', 'allocation_attempts_total', 'allocations_total',
                'bindings_total', 'binding_refusals_total', 'live_owned_bytes')
    for line in lines:
        if 'shadow.selective_zero_copy.summary' not in line:
            continue
        r = fields(line)
        if r.get('schema') != 1 or not all(type(r.get(k)) is int and r[k] >= 0 for k in required):
            malformed += 1
            continue
        rows.append(r)
    return {'reports': len(rows), 'malformed': malformed, 'last': rows[-1] if rows else None,
            'limitations': 'Explicit owned API only; zero allocations or bindings means no observed use. Live bytes are logical reserved bytes, not physical RAM savings. No proof of fences or alias safety.'}


def pso_audit(lines):
    active = {}
    finished = collections.defaultdict(list)
    begun = completed = ready = malformed = collisions = unmatched = 0
    records = collections.Counter()
    for line in lines:
        if 'victory_pipeline::profile:' not in line:
            continue
        kind = next((k for k in ('PSO job begin', 'PSO job end', 'PSO worker post-job save') if k in line), None)
        if kind is None:
            continue
        row = fields(line)
        slot = row.get('slot')
        if type(slot) is not int:
            malformed += 1
            continue
        records[kind] += 1
        if kind == 'PSO worker post-job save':
            if type(row.get('elapsed_us')) is int:
                finished['post_job_save_us_ge_1000'].append(row['elapsed_us'])
            else:
                malformed += 1
            continue
        key = row.get('key')
        if not isinstance(key, str):
            malformed += 1
            continue
        if kind == 'PSO job begin':
            begun += 1
            if slot in active:
                collisions += 1
            active[slot] = row
            continue
        completed += 1
        if row.get('ready') is True:
            ready += 1
        elif row.get('ready') is not False:
            malformed += 1
        old = active.get(slot)
        if old is None or old.get('key') != key:
            unmatched += 1
            continue
        del active[slot]
        for k in ('queue_us', 'requested_queue_us'):
            if type(old.get(k)) is int:
                finished[k].append(old[k])
        if not all(type(row.get(k)) is int for k in STAGES):
            malformed += 1
            continue
        for k in STAGES:
            finished[k].append(row[k])
        residual = row['total_us'] - sum(row[k] for k in STAGES[1:])
        finished['unattributed_us'].append(residual)
    return {'begin': begun, 'end': completed, 'ready': ready,
            'unclosed_slots': sorted(active), 'overlapping_begin_records': collisions,
            'unmatched_end_records': unmatched, 'malformed_records': malformed,
            'records': dict(records), 'timings_us': {k: stats(v) for k, v in sorted(finished.items())},
            'limitations': ['Only paired job records contribute timing statistics.',
                            'Guard timings combine several operations; shader preparation is not translation-only.',
                            'Save records omit durations below 1 ms; unclosed jobs are not proof of deadlock.',
                            'Queue and job durations are not additive across workers.']}


def run_audit(script, args):
    path = Path(__file__).resolve().with_name(script)
    if not path.is_file():
        return {'status': 'missing_script', 'script': script}
    p = subprocess.run([sys.executable, str(path), *map(str, args)], capture_output=True,
                       encoding='utf-8', errors='replace',
                       env={**os.environ, 'PYTHONIOENCODING': 'utf-8'})
    try:
        result = json.loads(p.stdout)
    except ValueError:
        return {'status': 'failed', 'exit_code': p.returncode, 'stderr': p.stderr[-4000:]}
    return {'status': 'ok' if p.returncode == 0 else 'no_records' if p.returncode == 2 else 'failed',
            'exit_code': p.returncode, 'result': result, 'stderr': p.stderr[-4000:]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('session', type=Path)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--visual', choices=('unknown', 'pass', 'fail'), default='unknown')
    parser.add_argument('--present-start', type=float, default=0)
    parser.add_argument('--present-end', type=float)
    parser.add_argument('--version-start-ms', type=int, default=0)
    parser.add_argument('--version-end-ms', type=int)
    args = parser.parse_args()
    if args.present_start < 0 or (args.present_end is not None and args.present_end <= args.present_start):
        parser.error('Invalid Present window')
    if args.version_start_ms < 0 or (args.version_end_ms is not None and args.version_end_ms <= args.version_start_ms):
        parser.error('Invalid resource-version window')
    try:
        session = Session(args.session)
        try:
            meta, summary = session.obj('session.json'), session.obj('summary.json')
            pso = pso_audit(session.logs())
            canonical = canonical_audit(session.logs())
            dirty = dirty_audit(session.logs())
            dedup = refresh_dedup_audit(session.logs())
            zero_copy = selective_zero_copy_audit(session.logs())
        finally:
            session.close()
        diagnostic_args = [args.session, '--visual', args.visual, '--start', args.present_start]
        version_args = [args.session, '--start-ms', args.version_start_ms]
        if args.present_end is not None:
            diagnostic_args.extend(('--end', args.present_end))
        if args.version_end_ms is not None:
            version_args.extend(('--end-ms', args.version_end_ms))
        audits = {'diagnostic': run_audit('diagnostic-audit.py', diagnostic_args),
                  'shadow': run_audit('shadow-profile-audit.py', [args.session]),
                  'resource_version': run_audit('resource-version-audit.py', version_args),
                  'roadmap': run_audit('roadmap-telemetry-audit.py', [args.session])}
        result = {'schema': 1, 'session': str(args.session), 'identity': {
            k: meta.get(k) for k in ('git_commit', 'git_dirty', 'binary_sha256', 'mode')},
            'settings': meta.get('settings', {}), 'capture': summary,
            'pso': pso, 'audits': audits, 'canonical_registry': canonical, 'dirty_range_tracking': dirty,
            'refresh_deduplication': dedup, 'selective_zero_copy': zero_copy,
            'coverage': {'pso': 'available' if pso['begin'] else 'no_records',
                         **{k: v['status'] for k, v in audits.items()},
                         'canonical_resource_registry': 'available' if canonical['reports'] else 'no_records',
                         'dirty_range_tracking': 'available' if dirty['reports'] else 'no_records',
                         'refresh_deduplication': 'available' if dedup['reports'] else 'no_records',
                         'selective_zero_copy': 'available' if zero_copy['reports'] else 'no_records'},
            'limitations': ['Present window uses time after first host Present; version window uses shadow host elapsed_ms. PSO and shadow audit cover the full session.',
                            'No clock alignment, physical alias proof, visual correctness proof or automatic optimization decision.',
                            'Future component counters must be added with their implementations; no new runtime instrumentation is enabled by this script.']}
        out = json.dumps(result, indent=2, ensure_ascii=False, allow_nan=False) + '\n'
        if args.output:
            args.output.write_text(out, encoding='utf-8')
        else:
            sys.stdout.write(out)
        return 1 if any(v['status'] in ('failed', 'missing_script') for v in audits.values()) else 0
    except (OSError, ValueError, zipfile.BadZipFile) as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
