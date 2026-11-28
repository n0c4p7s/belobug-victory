# External telemetry supervisor for VIctory. Windows PowerShell 5.1 / PowerShell 7.
param(
    [Parameter(Mandatory)][string]$Victory,
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('Standard','Deep')][string]$Mode = 'Standard'
)
$ErrorActionPreference = 'Stop'
$root = Join-Path $env:LOCALAPPDATA 'victory\telemetry'
# Never write session data into a source checkout, including through junctions.
$cursor = [IO.Path]::GetFullPath($root)
while ($cursor) {
    if (Test-Path -LiteralPath (Join-Path $cursor '.victory-root')) { throw 'Telemetry directory is inside the source tree.' }
    if (Test-Path -LiteralPath $cursor) {
        if ((Get-Item -LiteralPath $cursor -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Telemetry path contains a reparse point: $cursor" }
    }
    $parent = [IO.Directory]::GetParent($cursor)
    $cursor = if ($parent) { $parent.FullName } else { $null }
}
$session = Join-Path $root (([DateTime]::UtcNow.ToString('yyyyMMdd-HHmmss-fff')) + '-' + [Guid]::NewGuid().ToString('N').Substring(0,8))
$null = [IO.Directory]::CreateDirectory($session)
$env:VICTORY_TELEMETRY_DIR = $session
$env:VICTORY_TELEMETRY = '1'
if ($Mode -eq 'Deep' -and -not $env:VICTORY_TIMELINE) {
    $env:VICTORY_TIMELINE = '30+90+180,3,' + (Join-Path $session 'timeline.json')
}
$utf8 = [System.Text.UTF8Encoding]::new($false)

# The child writes to pipes; independent native .NET readers drain both pipes.
# Raw bytes are preserved, including stderr from the game and fatal errors.
# Per stream: first segment plus latest 15 x 32 MiB; retention loss is counted.
if (-not ('VictoryTelemetry.Capture' -as [type])) {
Add-Type -Language CSharp -TypeDefinition @'
using System;
using System.IO;
using System.Diagnostics;
using System.Threading;
using System.Runtime.InteropServices;
using System.Collections.Generic;
using System.Globalization;
using System.Text;
namespace VictoryTelemetry {
    public sealed class Capture {
        private const long Segment = 32L * 1024 * 1024;
        private const int Keep = 16;
        private readonly Stream input;
        private readonly string directory, prefix;
        private readonly Thread thread;
        public long BytesRead, BytesNotWritten, RotatedSegments;
        public string Error;
        public Capture(Stream input, string directory, string prefix) {
            this.input = input; this.directory = directory; this.prefix = prefix;
            thread = new Thread(Run); thread.IsBackground = true; thread.Name = "victory-log-" + prefix; thread.Start();
        }
        private string Name(int index) { return Path.Combine(directory, prefix + "-" + index.ToString("D6") + ".log"); }
        private void Run() {
            byte[] buffer = new byte[65536]; FileStream file = null; long length = 0; int index = 0;
            bool failed = false;
            try {
                while (true) {
                    int n = input.Read(buffer, 0, buffer.Length); if (n == 0) break;
                    Interlocked.Add(ref BytesRead, n);
                    if (failed) { Interlocked.Add(ref BytesNotWritten, n); continue; }
                    int offset = 0;
                    try {
                        while (offset < n) {
                            if (file == null) file = new FileStream(Name(index), FileMode.CreateNew, FileAccess.Write, FileShare.Read, 4096);
                            int count = (int)Math.Min(n - offset, Segment - length);
                            file.Write(buffer, offset, count); offset += count; length += count;
                            if (length == Segment) {
                                file.Dispose(); file = null; length = 0; index++;
                                // Retain segment zero and the most recent 15 segments.
                                if (index >= Keep) {
                                    File.Delete(Name(index - Keep + 1)); Interlocked.Increment(ref RotatedSegments);
                                }
                            }
                        }
                        if (file != null) file.Flush();
                    } catch (Exception e) {
                        Error = e.ToString(); failed = true;
                        Interlocked.Add(ref BytesNotWritten, n - offset);
                        try { if (file != null) file.Dispose(); } catch {} file = null;
                        // Continue draining: an unavailable log disk must not block the game.
                    }
                }
            } catch (Exception e) { Error = e.ToString(); }
            finally { try { if (file != null) file.Dispose(); } catch (Exception e) { Error = e.ToString(); } }
        }
        public bool Join(int milliseconds) { return thread.Join(milliseconds); }
        public Dictionary<string,object> Status() {
            return new Dictionary<string,object> { {"bytes_read", Interlocked.Read(ref BytesRead)}, {"bytes_not_written", Interlocked.Read(ref BytesNotWritten)}, {"rotated_segments", Interlocked.Read(ref RotatedSegments)}, {"error", Error} };
        }
    }
    public sealed class SystemSampler {
        private readonly ManualResetEvent stop = new ManualResetEvent(false);
        private readonly Thread thread;
        private readonly int pid, logical;
        private readonly string path;
        private readonly Stopwatch clock;
        public volatile Dictionary<string,object> Last;
        public long PeakPrivate, PeakWorking, Samples;
        public string Error;
        public SystemSampler(int pid, string path, Stopwatch clock, int logical) {
            this.pid = pid; this.path = path; this.clock = clock; this.logical = Math.Max(1, logical);
            thread = new Thread(Run); thread.IsBackground = true; thread.Name = "victory-system-sampler"; thread.Start();
        }
        private static string Quote(string value) {
            var b = new StringBuilder(); b.Append('"');
            foreach (char c in value) {
                if (c == '"' || c == '\\') { b.Append('\\'); b.Append(c); }
                else if (c < 32) { b.Append("\\u"); b.Append(((int)c).ToString("x4")); }
                else b.Append(c);
            }
            return b.Append('"').ToString();
        }
        private static string Json(Dictionary<string,object> data) {
            var b = new StringBuilder("{"); bool first = true;
            foreach (var item in data) {
                if (!first) b.Append(','); first = false;
                b.Append(Quote(item.Key)).Append(':');
                if (item.Value == null) b.Append("null");
                else if (item.Value is string) b.Append(Quote((string)item.Value));
                else if (item.Value is bool) b.Append((bool)item.Value ? "true" : "false");
                else b.Append(Convert.ToString(item.Value, CultureInfo.InvariantCulture));
            }
            return b.Append('}').ToString();
        }
        private void Run() {
            try {
                using (var p = Process.GetProcessById(pid))
                using (var writer = new StreamWriter(path, false, new UTF8Encoding(false))) {
                    writer.AutoFlush = true; long previousTime = 0; double previousCpu = 0; bool havePrevious = false;
                    while (!stop.WaitOne(0) && !p.HasExited) {
                        long now = clock.ElapsedMilliseconds;
                        var sample = Native.Sample(p);
                        sample["utc"] = DateTime.UtcNow.ToString("o"); sample["elapsed_ms"] = now; sample["pid"] = pid;
                        if (sample.ContainsKey("cpu_user_ms_total") && sample.ContainsKey("cpu_kernel_ms_total")) {
                            double cpu = Convert.ToDouble(sample["cpu_user_ms_total"]) + Convert.ToDouble(sample["cpu_kernel_ms_total"]);
                            if (havePrevious && now > previousTime) sample["cpu_percent_all_logical"] = 100.0 * (cpu - previousCpu) / ((now - previousTime) * (double)logical);
                            previousCpu = cpu; previousTime = now; havePrevious = true;
                        }
                        if (sample.ContainsKey("private_commit_bytes")) PeakPrivate = Math.Max(PeakPrivate, Convert.ToInt64(sample["private_commit_bytes"]));
                        if (sample.ContainsKey("working_set_bytes")) PeakWorking = Math.Max(PeakWorking, Convert.ToInt64(sample["working_set_bytes"]));
                        writer.WriteLine(Json(sample)); Last = sample; Samples++;
                        if (stop.WaitOne((int)Math.Max(50, 1000 - (clock.ElapsedMilliseconds - now)))) break;
                    }
                }
            } catch (Exception e) { Error = e.ToString(); }
        }
        public bool Finish(int milliseconds) { stop.Set(); return thread.Join(milliseconds); }
    }
    public static class Native {
        [StructLayout(LayoutKind.Sequential)] private struct PMC {
            public uint cb, PageFaultCount; public UIntPtr PeakWorkingSetSize, WorkingSetSize, QuotaPeakPagedPoolUsage, QuotaPagedPoolUsage, QuotaPeakNonPagedPoolUsage, QuotaNonPagedPoolUsage, PagefileUsage, PeakPagefileUsage, PrivateUsage;
        }
        [StructLayout(LayoutKind.Sequential)] private struct PI {
            public uint cb; public UIntPtr CommitTotal, CommitLimit, CommitPeak, PhysicalTotal, PhysicalAvailable, SystemCache, KernelTotal, KernelPaged, KernelNonpaged, PageSize; public uint HandleCount, ProcessCount, ThreadCount;
        }
        [StructLayout(LayoutKind.Sequential)] private struct IO {
            public ulong ReadOperationCount, WriteOperationCount, OtherOperationCount, ReadTransferCount, WriteTransferCount, OtherTransferCount;
        }
        [DllImport("psapi.dll", SetLastError=true)] [return: MarshalAs(UnmanagedType.Bool)] private static extern bool GetProcessMemoryInfo(IntPtr process, ref PMC counters, uint size);
        [DllImport("psapi.dll", SetLastError=true)] [return: MarshalAs(UnmanagedType.Bool)] private static extern bool GetPerformanceInfo(ref PI counters, uint size);
        [DllImport("kernel32.dll", SetLastError=true)] [return: MarshalAs(UnmanagedType.Bool)] private static extern bool GetProcessIoCounters(IntPtr process, out IO counters);
        public static Dictionary<string,object> Sample(Process p) {
            var d = new Dictionary<string,object>();
            var m = new PMC(); m.cb = (uint)Marshal.SizeOf(typeof(PMC));
            var s = new PI(); s.cb = (uint)Marshal.SizeOf(typeof(PI));
            if (GetPerformanceInfo(ref s, s.cb)) {
                ulong page = s.PageSize.ToUInt64();
                d["system_commit_bytes"] = s.CommitTotal.ToUInt64()*page; d["system_commit_limit_bytes"] = s.CommitLimit.ToUInt64()*page;
                d["system_commit_peak_bytes"] = s.CommitPeak.ToUInt64()*page; d["physical_total_bytes"] = s.PhysicalTotal.ToUInt64()*page;
                d["physical_available_bytes"] = s.PhysicalAvailable.ToUInt64()*page; d["system_cache_bytes"] = s.SystemCache.ToUInt64()*page;
                d["kernel_paged_bytes"] = s.KernelPaged.ToUInt64()*page; d["kernel_nonpaged_bytes"] = s.KernelNonpaged.ToUInt64()*page;
                d["system_threads"] = s.ThreadCount; d["system_handles"] = s.HandleCount; d["system_processes"] = s.ProcessCount;
            } else d["performance_info_error"] = Marshal.GetLastWin32Error();
            try {
                p.Refresh(); IntPtr h = p.Handle;
                if (GetProcessMemoryInfo(h, ref m, m.cb)) {
                    d["working_set_bytes"] = m.WorkingSetSize.ToUInt64(); d["peak_working_set_bytes"] = m.PeakWorkingSetSize.ToUInt64();
                    d["private_commit_bytes"] = m.PrivateUsage.ToUInt64(); d["peak_commit_bytes"] = m.PeakPagefileUsage.ToUInt64();
                    d["page_faults_total"] = m.PageFaultCount; d["process_paged_pool_bytes"] = m.QuotaPagedPoolUsage.ToUInt64(); d["process_nonpaged_pool_bytes"] = m.QuotaNonPagedPoolUsage.ToUInt64();
                } else d["process_memory_error"] = Marshal.GetLastWin32Error();
                IO io;
                if (GetProcessIoCounters(h, out io)) {
                    d["io_read_bytes_total"] = io.ReadTransferCount; d["io_write_bytes_total"] = io.WriteTransferCount; d["io_other_bytes_total"] = io.OtherTransferCount;
                    d["io_read_ops_total"] = io.ReadOperationCount; d["io_write_ops_total"] = io.WriteOperationCount; d["io_other_ops_total"] = io.OtherOperationCount;
                } else d["process_io_error"] = Marshal.GetLastWin32Error();
                d["cpu_user_ms_total"] = p.UserProcessorTime.TotalMilliseconds; d["cpu_kernel_ms_total"] = p.PrivilegedProcessorTime.TotalMilliseconds;
                d["threads"] = p.Threads.Count; d["handles"] = p.HandleCount; d["virtual_bytes"] = p.VirtualMemorySize64;
            } catch (Exception e) { d["process_sample_error"] = e.Message; }
            return d;
        }
    }
}
'@
}

function Write-JsonLine($Writer, $Value) { $Writer.WriteLine(($Value | ConvertTo-Json -Depth 8 -Compress)); }
function Get-Counters([string]$Class, [string[]]$Fields, [string]$Filter = '') {
    try {
        $params = @{ ClassName = $Class; OperationTimeoutSec = 3; ErrorAction = 'Stop' }
        if ($Filter) { $params.Filter = $Filter }
        $rows = @(Get-CimInstance @params | Select-Object -Property $Fields)
        return @{ rows = $rows }
    } catch { return @{ error = $_.Exception.Message; rows = @() } }
}
function Get-Threads($Process) {
    $rows = New-Object 'System.Collections.Generic.List[object]'
    $Process.Refresh()
    foreach ($t in $Process.Threads) {
        try {
            $state = $t.ThreadState.ToString()
            $wait = if ($state -eq 'Wait') { try { $t.WaitReason.ToString() } catch { $null } } else { $null }
            $rows.Add(@{ tid=$t.Id; state=$state; wait_reason=$wait; cpu_ms_total=$t.TotalProcessorTime.TotalMilliseconds; user_ms_total=$t.UserProcessorTime.TotalMilliseconds; kernel_ms_total=$t.PrivilegedProcessorTime.TotalMilliseconds; base_priority=$t.BasePriority; current_priority=$t.CurrentPriority })
        } catch { $rows.Add(@{ tid=$t.Id; error=$_.Exception.Message }) }
    }
    return $rows.ToArray()
}
$settings = [ordered]@{}
Get-ChildItem Env:VICTORY_* | Sort-Object Name | ForEach-Object {
    # Do not persist paths or arbitrary free text from user-defined settings.
    if ($_.Name -notmatch '(_DIR|_FILE|_PATH|_CONFIG|_TIMELINE|_DUMP|_SAVE|_CAPTURE|_TITLES)$' -and $_.Value -match '^[A-Za-z0-9_.=,+-]{1,120}$') { $settings[$_.Name] = $_.Value }
}
$metadata = [ordered]@{
    schema=1; started_utc=[DateTime]::UtcNow.ToString('o'); mode=$Mode; logical_processors=[Environment]::ProcessorCount; settings=$settings
    os=(Get-Counters 'Win32_OperatingSystem' @('Caption','Version','BuildNumber'))
    cpu=(Get-Counters 'Win32_Processor' @('Name','NumberOfCores','NumberOfLogicalProcessors','L3CacheSize'))
    gpu=(Get-Counters 'Win32_VideoController' @('Name','DriverVersion'))
    ram=(Get-Counters 'Win32_PhysicalMemory' @('Capacity','Speed','ConfiguredClockSpeed'))
}
try { $metadata['git_commit'] = (& git rev-parse HEAD 2>$null | Select-Object -First 1); $metadata['git_dirty'] = [bool](& git status --porcelain --untracked-files=no 2>$null) } catch {}
try { $metadata['binary_sha256'] = (Get-FileHash -LiteralPath $Victory -Algorithm SHA256).Hash } catch {}
[IO.File]::WriteAllText((Join-Path $session 'session.json'), ($metadata | ConvertTo-Json -Depth 8), $utf8)
Write-Host "Telemetry session: $session"
Write-Host 'Raw game output is saved to stderr/stdout log segments; do not close this supervisor while playing.'
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = [IO.Path]::GetFullPath($Victory)
$psi.Arguments = 'run "' + $Exe + '" --execute'
$psi.WorkingDirectory = (Get-Location).Path
$psi.UseShellExecute = $false
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$p = New-Object System.Diagnostics.Process
$p.StartInfo = $psi
$counterWriter = [IO.StreamWriter]::new((Join-Path $session 'counters.jsonl'), $false, $utf8)
$threadWriter = [IO.StreamWriter]::new((Join-Path $session 'threads.jsonl'), $false, $utf8)
$counterWriter.AutoFlush = $true; $threadWriter.AutoFlush = $true
$clock = [Diagnostics.Stopwatch]::StartNew()
$outCapture = $null; $errCapture = $null; $sampler = $null; $started = $false; $exitCode = 1
$nextCounters = 0L
$counterPeriod = if ($Mode -eq 'Deep') { 2000 } else { 5000 }
try {
    $started = $p.Start(); if (-not $started) { throw 'Cannot start VIctory.' }
    $outCapture = [VictoryTelemetry.Capture]::new($p.StandardOutput.BaseStream, $session, 'stdout')
    $errCapture = [VictoryTelemetry.Capture]::new($p.StandardError.BaseStream, $session, 'stderr')
    $gamePid = $p.Id
    $sampler = [VictoryTelemetry.SystemSampler]::new($gamePid, (Join-Path $session 'system.jsonl'), $clock, [Environment]::ProcessorCount)
    $metadata['pid'] = $gamePid
    [IO.File]::WriteAllText((Join-Path $session 'session.json'), ($metadata | ConvertTo-Json -Depth 8), $utf8)
    while (-not $p.HasExited) {
        $now = $clock.ElapsedMilliseconds
        if ($now -ge $nextCounters) {
            $nextCounters = $now + $counterPeriod
            $stamp = @{utc=[DateTime]::UtcNow.ToString('o'); elapsed_ms=$clock.ElapsedMilliseconds; pid=$gamePid}
            try { Write-JsonLine $threadWriter ($stamp + @{threads=@(Get-Threads $p)}) } catch { Write-JsonLine $threadWriter ($stamp + @{error=$_.Exception.Message}) }
            $prefix = "pid_${gamePid}_"
            $gpuFields = @('Name','UtilizationPercentage')
            $gpuMemoryFields = @('Name','DedicatedUsage','SharedUsage','TotalCommitted')
            # Keep the provider's engine/adapter identifiers; never sum engine percentages.
            $queries = [ordered]@{
                cpu=(Get-Counters 'Win32_PerfFormattedData_Counters_ProcessorInformation' @('Name','PercentProcessorTime','PercentPrivilegedTime','PercentUserTime','PercentIdleTime','ProcessorFrequency','PercentProcessorPerformance','InterruptsPersec','DPCRate'))
                memory=(Get-Counters 'Win32_PerfFormattedData_PerfOS_Memory' @('AvailableBytes','CommittedBytes','CommitLimit','PagesInputPersec','PagesOutputPersec','PageReadsPersec','PageWritesPersec','PageFaultsPersec','CacheBytes','PoolPagedBytes','PoolNonpagedBytes'))
                scheduler=(Get-Counters 'Win32_PerfFormattedData_PerfOS_System' @('ContextSwitchesPersec','ProcessorQueueLength','SystemCallsPersec','Threads'))
                thread_raw=(Get-Counters 'Win32_PerfRawData_PerfProc_Thread' @('IDThread','IDProcess','ContextSwitchesPersec','ThreadState','ThreadWaitReason','Timestamp_Sys100NS') "IDProcess = $gamePid")
                paging_file=(Get-Counters 'Win32_PerfFormattedData_PerfOS_PagingFile' @('Name','PercentUsage','PercentUsagePeak'))
                disk=(Get-Counters 'Win32_PerfFormattedData_PerfDisk_PhysicalDisk' @('Name','DiskReadBytesPersec','DiskWriteBytesPersec','DiskReadsPersec','DiskWritesPersec','AvgDiskQueueLength','AvgDisksecPerRead','AvgDisksecPerWrite'))
                gpu_engines=(Get-Counters 'Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine' $gpuFields "Name LIKE '${prefix}%'")
                gpu_process_memory=(Get-Counters 'Win32_PerfFormattedData_GPUPerformanceCounters_GPUProcessMemory' $gpuMemoryFields "Name LIKE '${prefix}%'")
                gpu_adapter_memory=(Get-Counters 'Win32_PerfFormattedData_GPUPerformanceCounters_GPUAdapterMemory' $gpuMemoryFields)
            }
            Write-JsonLine $counterWriter ($stamp + @{ended_elapsed_ms=$clock.ElapsedMilliseconds; counters=$queries})
            $sample = $sampler.Last
            if ($sample -and $sample.ContainsKey('working_set_bytes') -and $sample.ContainsKey('private_commit_bytes') -and $sample.ContainsKey('physical_available_bytes')) { Write-Host ('[{0:hh\:mm\:ss}] RAM working set {1:N2} GiB; private commit {2:N2} GiB; system available {3:N2} GiB' -f $clock.Elapsed, ($sample['working_set_bytes']/1GB), ($sample['private_commit_bytes']/1GB), ($sample['physical_available_bytes']/1GB)) }
        }
        $delay = [Math]::Max(50, 1000 - ($clock.ElapsedMilliseconds - $now))
        if ($p.WaitForExit([int]$delay)) { break }
    }
    $p.WaitForExit(); $exitCode = $p.ExitCode
} finally {
    # Do not kill the game if the collector fails. Readers keep draining while
    # this PowerShell process remains alive; a normal exit waits for both EOFs.
    $alive = $started -and -not $p.HasExited
    $outComplete = if ($outCapture -and -not $alive) { $outCapture.Join(5000) } else { $false }
    $errComplete = if ($errCapture -and -not $alive) { $errCapture.Join(5000) } else { $false }
    $samplerComplete = if ($sampler) { $sampler.Finish(5000) } else { $false }
    $summary = @{ ended_utc=[DateTime]::UtcNow.ToString('o'); elapsed_ms=$clock.ElapsedMilliseconds; child_still_running=$alive; exit_code=if ($alive -or -not $started) {$null} else {$p.ExitCode}; peak_sampled_private_bytes=if ($sampler) {$sampler.PeakPrivate} else {$null}; peak_sampled_working_set_bytes=if ($sampler) {$sampler.PeakWorking} else {$null}; native_sampler_complete=$samplerComplete; native_sampler_samples=if ($sampler) {$sampler.Samples} else {0}; native_sampler_error=if ($sampler) {$sampler.Error} else {$null}; stdout_complete=$outComplete; stderr_complete=$errComplete; stdout=if ($outCapture) {$outCapture.Status()} else {$null}; stderr=if ($errCapture) {$errCapture.Status()} else {$null} }
    try { [IO.File]::WriteAllText((Join-Path $session 'summary.json'), ($summary | ConvertTo-Json -Depth 6), $utf8) } catch { Write-Warning $_.Exception.Message }
    $counterWriter.Dispose(); $threadWriter.Dispose()
    if (-not $alive) { $p.Dispose() }
    else { Write-Warning 'Collector ended before VIctory. The session is incomplete; close the game normally.' }
    Write-Host "Telemetry saved: $session"
}
exit $exitCode
