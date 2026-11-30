import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
import zipfile

spec=importlib.util.spec_from_file_location('audit',Path(__file__).with_name('roadmap-telemetry-audit.py'))
a=importlib.util.module_from_spec(spec);spec.loader.exec_module(a)

class RoadmapAudit(unittest.TestCase):
    def test_stats(self):
        self.assertEqual(a.stats([]),{'n':0})
        self.assertEqual(a.stats([1,3])['median'],2)
    def test_integrated_fixture(self):
        with tempfile.TemporaryDirectory() as d:
            path=Path(d)/'data.zip'
            def row(sample,calls,units,ns):
                return f'INFO roadmap.profile.metric schema=1 sample={sample} elapsed_ms={sample*1000} frame={sample*10} metric="AliasRange" calls_total={calls} units_total={units} ns_total={ns} max_ns=50\n'
            with zipfile.ZipFile(path,'w') as z:
                z.writestr('stderr-000000.log',row(1,2,0,90)+row(2,4,0,150)+'INFO memory.accounting.commands schema=1 sample=1 elapsed_ms=1000 frame=10 host_lists_alive=50\n'+'INFO dynamic slots: 100 tables asked, 0 refused, 3.0 ms searching\n')
                z.writestr('dstorage.tsv','M\t1000\t'+'\t'.join(map(str,range(1,16)))+'\nR\t1\t2\ta\t0\t100\t200\t0\t10\t15\t20\t30\t0\nR\t1\t3\ta\t0\t100\t200\t0\t50\t40\t60\t70\t0\n')
                z.writestr('timeline.96.json',json.dumps({'traceEvents':[{'ph':'X','name':'roadmap: alias range','dur':1500}]}))
                z.writestr('timeline.96.txt','8 frames in 100 ms\n\nframe of 40.0 ms, present: the chain it came out of, by cause\n  25.0 ms  CopyPageMappings\n\n')
            b=a.Bundle(path)
            try:r=a.audit(b)
            finally:b.close()
            self.assertEqual(len(r['coverage']),10)
            self.assertEqual(r['runtime']['AliasRange']['intervals'][0]['ns'],60)
            self.assertEqual(r['stream']['requests']['execution_ms']['median'],10)
            self.assertEqual(r['stream']['invalid_clock_order'],1)
            self.assertEqual(r['stream']['mapping']['samples'][0]['commit_ms'],15)
            self.assertEqual(r['timeline']['timeline.96']['span_ms']['roadmap: alias range']['median'],1.5)
            self.assertEqual(r['timeline']['timeline.96']['critical_frames'][0]['causes'][0]['ms'],25)
            self.assertEqual(r['coverage']['physical_page_mapping']['runtime_status'],'observed')
            self.assertEqual(r['coverage']['redundant_page_mapping']['runtime_status'],'not_reported')
            self.assertEqual(r['memory_accounting']['commands']['last']['host_lists_alive'],50)
    def test_missing_and_zero_are_distinct(self):
        with tempfile.TemporaryDirectory() as d:
            path=Path(d);(path/'stderr-000000.log').write_text('roadmap.profile.metric schema=1 sample=1 elapsed_ms=1000 frame=1 metric=BatchPages calls_total=0 units_total=0 ns_total=0 max_ns=0\n',encoding='utf-8')
            b=a.Bundle(path)
            try:r=a.audit(b)
            finally:b.close()
            self.assertEqual(r['coverage']['batched_virtual_memory_operations']['runtime_status'],'zero_calls_in_report')
            self.assertEqual(r['stream']['status'],'missing')

    def test_physical_identity_census_is_optional_and_gauges(self):
        with tempfile.TemporaryDirectory() as d:
            path=Path(d)
            log=path/'stderr-000000.log'
            log.write_text('INFO memory.accounting.physical_identity_unavailable schema=1 sample=1 elapsed_ms=1000 frame=1\n',encoding='utf-8')
            b=a.Bundle(path)
            try:r=a.audit(b)
            finally:b.close()
            self.assertEqual(r['coverage']['physical_page_mapping']['identity_census'],'missing')
            with log.open('a',encoding='utf-8') as f:
                f.write('INFO memory.accounting.physical_identity schema=1 sample=2 elapsed_ms=2000 frame=2 sampled_buffers=3 known_buffers=2 unknown_buffers=1 known_logical_bytes=131072 known_virtual_union_bytes=131072 known_backing_union_bytes=65536 physical_alias_excess_bytes=65536\n')
            b=a.Bundle(path)
            try:r=a.audit(b)
            finally:b.close()
            self.assertEqual(r['coverage']['physical_page_mapping']['identity_census'],'available')
            self.assertEqual(r['memory_accounting']['physical_identity']['reports'],1)
            self.assertEqual(r['memory_accounting']['physical_identity']['last']['physical_alias_excess_bytes'],65536)

if __name__=='__main__':unittest.main()
