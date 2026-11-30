#!/usr/bin/env python3
"""One offline report for the ten Milestone 3 areas. Standard library only."""
import argparse
from collections import defaultdict, Counter
from contextlib import contextmanager
import io
import json
import math
from pathlib import Path, PurePosixPath
import re
import sys
import zipfile

KV = re.compile(r'\b([a-zA-Z_][a-zA-Z_0-9]*)=("[^"\n]*"|[^\s]+)')
ANSI = re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]')


def fields(line):
    out = {}
    for key, raw in KV.findall(line):
        value = raw.strip('"')
        try:
            value = int(value)
        except ValueError:
            try:
                value = float(value)
                if not math.isfinite(value):
                    continue
            except ValueError:
                pass
        out[key] = value
    return out


def stats(values):
    a = sorted(v for v in values if isinstance(v, (int, float)) and math.isfinite(v))
    if not a:
        return {'n': 0}
    def p(q):
        x = (len(a)-1)*q
        i = int(x)
        return a[i] + (a[min(i+1, len(a)-1)]-a[i])*(x-i)
    return {'n': len(a), 'min': a[0], 'median': p(.5), 'p95': p(.95), 'p99': p(.99), 'max': a[-1], 'sum': sum(a)}


class Bundle:
    def __init__(self, path):
        self.path = Path(path)
        self.zip = zipfile.ZipFile(path) if self.path.is_file() else None
        self.names = [n for n in self.zip.namelist() if not n.endswith('/')] if self.zip else [p.relative_to(path).as_posix() for p in self.path.rglob('*') if p.is_file()]
        if len(set(self.names)) != len(self.names):
            raise ValueError('Duplicate file names in archive')
    @contextmanager
    def open(self, name):
        with (self.zip.open(name) if self.zip else (self.path/name).open('rb')) as stream:
            with io.TextIOWrapper(stream, encoding='utf-8-sig', errors='replace') as text:
                yield text
    def close(self):
        if self.zip:
            self.zip.close()


# Textual periodic reports from the existing diagnostics. Explicit units and
# independent populations: they are never summed into a frame critical path.
PATTERNS = {
    'dynamic_tables_asked_per_frame': r'dynamic slots: ([\d.]+) tables asked',
    'dynamic_tables_refused_per_frame': r'dynamic slots: [\d.]+ tables asked, ([\d.]+) refused',
    'dynamic_search_ms_per_frame': r'dynamic slots: [\d.]+ tables asked, [\d.]+ refused, ([\d.]+) ms searching',
    'descriptor_slots_examined_per_frame': r'changed heap pages, ([\d.]+) slots looked at',
    'descriptor_wait_ms_per_frame': r'new ones of draws\' tables left to the draws, [\d.]+ that waited for a draw first, [\d.]+ ms \(([\d.]+) ms waited for\)',
    'descriptor_create_ms_per_frame': r'ms asking, [\d.]+ reading and comparing, ([\d.]+) making',
    'reset_lists_ms_per_frame': r'lists reset in ([\d.]+) ms',
    'host_lists_made_per_frame': r'([\d.]+) host lists made [\d.]+ ms',
    'host_list_make_ms_per_frame': r'host lists made ([\d.]+) ms',
    'first_submission_ms_per_frame': r'([\d.]+) ms until the first submission',
    'relay_landing_ms_per_frame': r'was ([\d.]+) ms landing in all',
    'relay_fetch_wait_ms_per_frame': r'and ([\d.]+) ms for fetches of card copies',
    'relay_readbacks_lists_ms_per_frame': r'read-backs and lists ([\d.]+)',
    'relay_guard_ms_per_frame': r'([\d.]+) ms opening or noting guards',
    'relay_ranges_done_ms_per_frame': r'ranges done with ([\d.]+) ms',
    'relay_title_told_ms_per_frame': r'the title told ([\d.]+)',
    'guard_wait_ms_per_frame': r'([\d.]+) ms waiting for the guards, [\d.]+ ms changing protections',
    'guard_protection_ms_per_frame': r'([\d.]+) ms changing protections',
    'guard_kernel_asks_per_frame': r'asking about title memory per frame, all threads: ([\d.]+) kernel askings',
    'settle_cpu_read_count_per_frame': r'title memory read ([\d.]+) \x28by a buffer copy',
    'settle_cpu_read_ms_per_frame': r'title memory read ([\d.]+), a step of ours',
    'texture_remap_wait_ms_per_frame': r'([\d.]+) ms waiting for title memory to hold still',
    'watch_slow_ms_per_frame': r'write-watch askings of a millisecond or more: [\d.]+ a frame, ([\d.]+) ms a frame',
    'card_copy_count': r"host copies in the card's memory: ([\d.]+) copies",
    'card_copy_mib': r"host copies in the card's memory: [\d.]+ copies ([\d.]+) MB",
    'card_upload_mb_per_frame': r'their bytes from before [\d.]+ MB; per frame: ([\d.]+) MB sent up',
    'card_fetch_mb_per_frame': r'pieces compared on the card, [\d.]+ of them fetched \(([\d.]+) MB\)',
}
PATTERNS = {k: re.compile(v) for k, v in PATTERNS.items()}
STRUCTURED = ('os', 'dxgi', 'title', 'shadows', 'commands', 'caches', 'traffic', 'physical_identity')


def parse_logs(bundle):
    runtime = defaultdict(list)
    structured = defaultdict(list)
    periodic = defaultdict(list)
    bad = 0
    for name in sorted(bundle.names):
        if not re.fullmatch(r'(?:stderr|stdout)-\d+\.log', PurePosixPath(name).name):
            continue
        with bundle.open(name) as stream:
            for raw in stream:
                line = ANSI.sub('', raw)
                if 'roadmap.profile.metric' in line:
                    f = fields(line)
                    required = ('sample','elapsed_ms','frame','calls_total','units_total','ns_total','max_ns')
                    if f.get('schema') != 1 or not isinstance(f.get('metric'), str) or not all(isinstance(f.get(k), int) and f[k]>=0 for k in required):
                        bad += 1
                        continue
                    runtime[f['metric']].append({k: f[k] for k in required})
                elif 'memory.accounting.' in line:
                    for group in STRUCTURED:
                        if re.search(r'\bmemory\.accounting\.'+group+r'\b', line):
                            f = fields(line)
                            if f.get('schema') == 1:
                                structured[group].append({k:v for k,v in f.items() if isinstance(v,(int,float))})
                            break
                elif any(s in line for s in ('dynamic slots:', 'descriptor records the title', 'frame account per frame', 'the relay per frame', 'landing per frame', 'write-watch askings', "host copies in the card's memory", "asking about title memory per frame", "settled for:", "of the waiting for the card in settles", "texture refreshes per frame")):
                    for key, pattern in PATTERNS.items():
                        m = pattern.search(line)
                        if m:
                            periodic[key].append(float(m[1]))
    out = {}
    for metric, rows in runtime.items():
        rows.sort(key=lambda r:r['sample'])
        resets = sum(any(b[k]<a[k] for k in ('calls_total','units_total','ns_total','max_ns')) or b['sample']<=a['sample'] for a,b in zip(rows,rows[1:]))
        out[metric] = {'reports':len(rows),'nonmonotonic_intervals':resets,'last':rows[-1],
                       'observed': rows[-1]['calls_total']>0,
                       'intervals':[{'from_ms':a['elapsed_ms'],'to_ms':b['elapsed_ms'],
                                     **{k.removesuffix('_total'):b[k]-a[k] for k in ('calls_total','units_total','ns_total')}}
                                    for a,b in zip(rows,rows[1:]) if b['sample']>a['sample'] and b['elapsed_ms']>a['elapsed_ms'] and all(b[k]>=a[k] for k in ('calls_total','units_total','ns_total'))]}
    accounting={}
    for group, rows in structured.items():
        rows.sort(key=lambda r:r.get('sample',0))
        keys=set().union(*(row.keys() for row in rows))-{'schema','sample','elapsed_ms','frame'}
        accounting[group]={'reports':len(rows),'last':rows[-1], 'fields':{key:stats([r[key] for r in rows if key in r]) for key in sorted(keys)},'samples':rows}
    return out, accounting, {k:stats(v) for k,v in sorted(periodic.items())}, bad


M_NAMES=('map_calls','map_pages','map_ms','map_longest_ms','map_lock_ms','alias_calls','alias_ms','unmap_calls','unmap_ms','split_calls','split_ms','map_view_calls','map_view_ms','commit_calls','commit_ms')


def parse_stream(bundle):
    names=[n for n in bundle.names if PurePosixPath(n).name=='dstorage.tsv']
    if len(names)!=1:
        return {'status':'missing' if not names else 'ambiguous','files':len(names)}
    requests=defaultdict(list)
    per_second=defaultdict(lambda: {'requests':0,'failures':0,'destination_bytes':0,'max_execution_ms':0,'max_queue_ms':0})
    by_options=defaultdict(Counter)
    counts=Counter(); bad=0; invalid_clock=0; mapping=[]
    with bundle.open(names[0]) as stream:
        for line in stream:
            parts=line.rstrip('\r\n').split('\t')
            counts[parts[0]]+=1
            try:
                if parts[0]=='M':
                    if len(parts)!=17: raise ValueError('M field count')
                    vals=list(map(int,parts[1:]))
                    if min(vals)<0: raise ValueError('negative M')
                    mapping.append({'unix_ms':vals[0],**dict(zip(M_NAMES,vals[1:]))})
                elif parts[0]=='R':
                    if len(parts)!=13: raise ValueError('R field count')
                    src,dst=map(int,parts[5:7]);options=int(parts[7],16)
                    enqueue,submit,start,done=map(int,parts[8:12]);result=int(parts[12],16)
                    if min(src,dst,enqueue,submit,start,done)<0: raise ValueError('negative R')
                    group=by_options[str(options)]
                    group.update(requests=1,failed=int(result!=0),source_bytes=src,destination_bytes=dst)
                    t=per_second[done//1000*1000];t['requests']+=1;t['failures']+=int(result!=0);t['destination_bytes']+=dst
                    if not enqueue<=submit<=start<=done:
                        invalid_clock+=1;continue
                    for key,val in (('enqueue_to_submit_ms',submit-enqueue),('submit_to_start_ms',start-submit),('execution_ms',done-start),('total_ms',done-enqueue)):
                        requests[key].append(val)
                    t['max_execution_ms']=max(t['max_execution_ms'],done-start)
                    t['max_queue_ms']=max(t['max_queue_ms'],start-submit)
            except (ValueError,IndexError):
                bad+=1
    return {'status':'available','records':dict(counts),'malformed':bad,'invalid_clock_order':invalid_clock,
            'requests':{k:stats(v) for k,v in requests.items()}, 'by_options':dict(by_options),
            'request_completion_seconds':[{'unix_ms':k,**v} for k,v in sorted(per_second.items())],
            'mapping':{'reports':len(mapping),'fields':{k:stats([r[k] for r in mapping]) for k in M_NAMES},'samples':mapping}}


# Timeline summaries provide critical path attribution, not just inclusive
# span durations. Do not equate capture labels with the OS sampler clock.
FRAME = re.compile(r'^frame of ([\d.]+) ms,.*the chain it came out of, by cause')
CAUSE = re.compile(r'^\s*([\d.]+) ms\s+(.+)$')
SPAN_NAMES={"the title's CopyPageMappings", "the title's XMemMapPhysicalPages", 'streaming: a request',
            'VirtualProtect','GetWriteWatch','MapViewOfFile3','UnmapViewOfFile2','VirtualFree','VirtualAlloc',
            'resetting a host list','wait', "the title's Present", "the host's Present",'ExecuteCommandLists',
            'landing: read-backs, telling the title','submit: the lists\' steps',"a copy's refresh"}


def parse_traces(bundle):
    traces={}
    for name in sorted(bundle.names):
        base=PurePosixPath(name).name
        if not re.fullmatch(r'timeline(?:\.\d+)?\.(?:json|txt)',base):continue
        key=base.rsplit('.',1)[0];row=traces.setdefault(key,{})
        try:
            with bundle.open(name) as stream:
                if base.endswith('.json'):
                    data=json.load(stream);events=data.get('traceEvents',[]) if isinstance(data,dict) else data
                    spans=defaultdict(list);counts=Counter()
                    for event in events:
                        if not isinstance(event,dict):continue
                        counts[event.get('ph','?')]+=1
                        n=event.get('name','');d=event.get('dur')
                        if event.get('ph')=='X' and isinstance(n,str) and (n in SPAN_NAMES or n.startswith('roadmap: ')) and isinstance(d,(int,float)) and math.isfinite(d) and d>=0:
                            spans[n].append(d/1000)
                    row.update(events=len(events), event_phases=dict(counts), span_ms={k:stats(v) for k,v in sorted(spans.items())})
                else:
                    first=stream.readline().strip();frames=[];cur=None
                    for line in stream:
                        m=FRAME.match(line)
                        if m:
                            cur={'frame_ms':float(m[1]),'causes':[]};frames.append(cur);continue
                        if cur is not None:
                            m=CAUSE.match(line)
                            if m:cur['causes'].append({'ms':float(m[1]),'cause':m[2].strip()})
                            elif not line.strip():cur=None
                    row.update(summary_header=first, critical_frames=frames)
        except (ValueError,TypeError,AttributeError,OSError) as exc:
            row['error']=str(exc)
    return traces


AREAS={
 'physical_page_mapping':['AliasRange','AliasBatch','AliasRangePages','AliasBatchRanges','MapViewPath','UnmapViewPath'],
 'virtual_address_space_contention':['PhysicalLock','RemapGate'],
 'directstorage_critical_path':['StorageExecute','StorageRead','StorageReadBytes','StorageInflate','StorageBcpack','StorageDestination','StoragePages'],
 'redundant_page_mapping':['SerialChecked','SerialSameBacking','BatchChecked','BatchSameBacking'],
 'batched_virtual_memory_operations':['AliasBatchRequestedPages','AliasBatchAdjacentPairs','AliasBatchSerial','AliasBatchParallel','BatchChange','BatchPages','BatchAdjacentPairs'],
 'physical_memory_mapping_optimization':['BatchPrepare','BatchKernel','BatchPublish','MapViewPath','UnmapViewPath'],
 'native_command_allocator_lifecycle':['NativeAllocatorCreate','NativeListCreate','PreludeCreate','NativeAllocatorReset','NativeListReset','NativeAllocatorReplacementReuse','NativeIdlePoolHit','NativeIdlePoolMiss','NativeIdlePoolPressureSweep','NativeIdlePoolTrim','NativeIdlePoolTrimWork','NativeThinBackHit','NativeThinBackMiss','NativeThinBackPressureSweep','NativeThinBackCool','NativeThinBackCoolWork','NativeThinBackRehydrate','NativeThinBackRehydrateFail'],
 'gpu_resident_resource_architecture':['ResidencyOom','ResidencyStagingDeferred'],
 'relay_landing_optimization':['RelayLanding','RelayReadbacks','RelayCardDone','RelayOwnLanded','RelayDescriptorRelease','RelaySignal','RelayWrite','RelayBury'],
 'descriptor_optimization':['DynamicLockSample','DynamicFindSample','DynamicTakeSample','DynamicReleaseSample','DynamicSlotsRequested','DynamicSlotsReleased','TableLookup','TableHit','TableReadyHit','RootBindRequest','RootBindWrite','NullTemplateAttempt','NullTemplateHit'],
}


def audit(bundle):
    runtime, accounting, periodic, bad=parse_logs(bundle)
    stream=parse_stream(bundle);traces=parse_traces(bundle)
    coverage={}
    for area, metrics in AREAS.items():
        present=[m for m in metrics if m in runtime]; observed=[m for m in present if runtime[m]['observed']]
        coverage[area]={'runtime_status':'observed' if observed else 'zero_calls_in_report' if present else 'not_reported',
                        'observed':observed,'zero_calls':[m for m in present if m not in observed], 'missing':[m for m in metrics if m not in present]}
    # Legacy data remain useful even if the new profiler was not enabled.
    coverage['physical_page_mapping']['legacy_stream']=stream['status']
    coverage['physical_page_mapping']['identity_census']='available' if 'physical_identity' in accounting else 'missing'
    coverage['virtual_address_space_contention']['legacy_stream']=stream['status']
    coverage['directstorage_critical_path']['legacy_stream']=stream['status']
    coverage['virtual_address_space_contention']['legacy_periodic']=[k for k in periodic if k.startswith(('guard_','watch_','texture_remap_'))]
    coverage['gpu_resident_resource_architecture']['cpu_read_dependency_indicators']=[k for k in periodic if k.startswith('settle_cpu_read_')]
    coverage['physical_memory_mapping_optimization']['legacy_stream']=stream['status']
    coverage['native_command_allocator_lifecycle']['legacy_accounting']='available' if 'commands' in accounting else 'missing'
    coverage['gpu_resident_resource_architecture']['legacy_accounting']={g:'available' if g in accounting else 'missing' for g in ('dxgi','shadows','caches','traffic')}
    for area,prefix in [('relay_landing_optimization','relay_'),('descriptor_optimization','descriptor_')]:
        coverage[area]['legacy_periodic']=[k for k in periodic if k.startswith(prefix) or (prefix=='descriptor_' and k.startswith('dynamic_'))]
    return {'schema':1,'coverage':coverage,'runtime':runtime,'memory_accounting':accounting,'periodic':periodic,
            'stream':stream,'timeline':traces,'malformed_runtime_records':bad,
            'limitations':['Inclusive wall times and worker times overlap; no additive frame budget.',
             'Profile totals end at the last periodic memory report; relaxed snapshots are not transactional.',
             'Sampled descriptor internals are deterministic 1/64 per thread; not extrapolated to all calls.',
             'Same backing and adjacent pairs are observational only; serial candidates use a bounded prefix of up to 64 disjoint aligned pages per range. Group metrics can be zero in serial-only paths.',
             'M alias counts can include both wrapper and nested range; kernel duration includes scheduling/other costs, not pure address-space lock time.',
             'DirectStorage destination includes the fill; read/decode/page stages overlap. R timestamps have millisecond resolution.',
             'DXGI usage/budgets and shadow spans do not prove physical residency, exclusive ownership, or actual shader/CPU access bounds.',
             'Physical identity census uses a bounded prefix of registered buffers and only fully covered contiguous section ranges. Alias excess is logical overlap of notified backing, not reclaimable memory; no GPU access/lifetime proof.',
             'Timeline durations omit unrecorded short spans; trace filenames are requested times, not aligned clocks.',
             'No automatic skip, residency, remapping, retirement, or correctness decisions.']}


def main():
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument('session',type=Path);args=parser.parse_args()
    bundle=None
    try:
        bundle=Bundle(args.session);result=audit(bundle)
        print(json.dumps(result,ensure_ascii=False,allow_nan=False))
        return 0 if result['runtime'] or result['memory_accounting'] or result['periodic'] or result['stream']['status']=='available' or result['timeline'] else 2
    except (OSError,ValueError,zipfile.BadZipFile) as exc:
        print(json.dumps({'error':str(exc)}));return 1
    finally:
        if bundle:bundle.close()

if __name__=='__main__':
    sys.exit(main())
