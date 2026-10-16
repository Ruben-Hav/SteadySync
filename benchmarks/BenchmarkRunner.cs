using Microsoft.Data.Sqlite;
using Microsoft.Win32.SafeHandles;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace SteadySync;

internal sealed class BenchmarkResult
{
    public string Build { get; set; } = "";
    public string Case { get; set; } = "";
    public string Variant { get; set; } = "";
    public double ElapsedMs { get; set; }
    public double CpuMs { get; set; }
    public long AllocatedBytes { get; set; }
    public double WorkingMiB { get; set; }
    public double PrivateMiB { get; set; }
    public double ActiveWorkingMiB { get; set; }
    public double ActivePrivateMiB { get; set; }
    public double ActivePrivateWorkingMiB { get; set; }
    public string? DatasetSha256 { get; set; }
    public ulong ReadBytes { get; set; }
    public ulong WriteBytes { get; set; }
    public ulong WriteOperations { get; set; }
    public long Jobs { get; set; }
    public Dictionary<string, double> Details { get; set; } = new();
}

[JsonSerializable(typeof(BenchmarkResult))]
internal partial class BenchmarkJsonContext : JsonSerializerContext { }

internal static class BenchmarkRunner
{
    private static string _variant = "all";
    private static int _cache = 2;
    private static string _root = "";
    private static string _case = "";
    private static BenchmarkResult _result = new();

    private static async Task<int> Main(string[] args)
    {
        try
        {
            _case = args[0]; _variant = args.Length > 1 ? args[1] : "all";
            _cache = args.Length > 2 ? int.Parse(args[2]) : 2;
            var baseRoot = Path.GetFullPath(args.Length > 3 ? args[3] : @"D:\SteadySync\benchmarks\CrossDevice\runs");
            if (baseRoot.StartsWith(@"\\", StringComparison.Ordinal) || !baseRoot.Split(Path.DirectorySeparatorChar).Contains("CrossDevice"))
                throw new ArgumentException("Benchmarks require a local directory containing the ignored CrossDevice segment.");
            _root = Path.Combine(baseRoot, Guid.NewGuid().ToString("N")); Directory.CreateDirectory(_root);
            _result = new() { Case = _case, Variant = _variant };
#if UPDATED
            _result.Build = "candidate";
#else
            _result.Build = "baseline";
#endif
            await WarmupAsync();
            switch (_case)
            {
                case "status": Status(); break;
                case "queue": Queue(); break;
                case "fairness": Fairness(); break;
                case "journal-duplicates": Journal(10, false); break;
                case "journal-unique": Journal(1, false); break;
                case "journal-filter": Journal(1, true); break;
                case "copy-small": await CopiesAsync(1024, 16 * 1024, false, 0); break;
                case "copy-latency": await CopiesAsync(512, 4 * 1024, false, 5); break;
                case "copy-capped": await CopiesAsync(1024, 16 * 1024, true, 0); break;
                case "copy-large": await CopiesAsync(8, 8 * 1024 * 1024, true, 0); break;
                case "copy-steady": await CopiesAsync(8192, 16 * 1024, true, 0); break;
                case "copy-steady-tray": await CopiesAsync(8192, 16 * 1024, true, 0); break;
                case "cooldown": Cooldown(); break;
                case "tray": await TrayAsync(); break;
                default: throw new ArgumentException("Unknown case: " + _case);
            }
            // Report settled residency separately from construction peaks.
            GC.Collect(2, GCCollectionMode.Forced, true, true); GC.WaitForPendingFinalizers();
            await Task.Delay(250);
            using var process = Process.GetCurrentProcess(); process.Refresh();
            _result.WorkingMiB = process.WorkingSet64 / 1048576d;
            _result.PrivateMiB = process.PrivateMemorySize64 / 1048576d;
            Console.WriteLine(JsonSerializer.Serialize(_result, BenchmarkJsonContext.Default.BenchmarkResult));
            // The caller retains the result; generated files are disposable.
            if (!_root.StartsWith(baseRoot.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase))
                throw new InvalidOperationException("Fixture cleanup escaped its benchmark root.");
            try { Directory.Delete(_root, recursive: true); }
            catch (IOException exception) { Console.Error.WriteLine("Fixture cleanup deferred: " + exception.Message); }
            return 0;
        }
        catch (Exception exception) { Console.Error.WriteLine(exception); return 1; }
    }

    private static AppConfig Config(string folder, bool capped = false) => new()
    {
        StateFile = Path.Combine(folder, "state.db"), LogFile = Path.Combine(folder, "sync.log"),
        ChangeDebounceSeconds = _case == "cooldown" ? 5 : 0, MaxFilesPerSecond = capped ? 250 : 100_000,
        MaxMegabytesPerSecond = capped ? 10 : 1024, CopyCheckpointMegabytes = 32,
        StateBatchSize = 16, StateFlushMilliseconds = 250, CopyWorkers = 2,
#if UPDATED
        SqliteCacheMegabytes = _cache,
        QueueCounters = _variant != "no-counters",
        BaselineFairness = _variant != "no-fairness",
        JournalCoalescing = _variant != "no-coalescing",
        AdaptiveClaims = _variant != "no-batching",
        ChangedCopyCooldown = _variant != "no-cooldown",
        KeepLegacyQueueIndex = _variant == "legacy-index",
#endif
    };

    private static VolumeState Volume(StateStore store, string folder, string name = "source")
    {
        var source = Path.Combine(folder, name) + Path.DirectorySeparatorChar; Directory.CreateDirectory(source);
        return store.EnsureVolume(new(source, Path.Combine(folder, "destination", name) + Path.DirectorySeparatorChar),
            "BENCH-" + name, "NTFS", new(7, 0, 1, 0, 1024));
    }

    private static DiscoveredEntry Entry(string key, long usn, int priority = 10, uint reason = 1, string? path = null) =>
#if UPDATED
        new(key, null, usn, JobKind.File, path ?? key, priority, reason);
#else
        new(key, null, usn, JobKind.File, path ?? key, priority);
#endif

    private static void Seed(StateStore store, VolumeState volume, int count, int priority = 10, string prefix = "q")
    {
        for (var first = 0; first < count; first += 2000)
        {
            var end = Math.Min(first + 2000, count);
            var entries = Enumerable.Range(first, end - first).Select(i => Entry(prefix + i, i, priority)).ToArray();
            store.PersistMftBatch(volume.Id, new((ulong)end, entries, false), false);
        }
    }

    private static void Checkpoint(string path)
    {
        using var connection = new SqliteConnection($"Data Source={path};Pooling=False"); connection.Open();
        using var command = connection.CreateCommand(); command.CommandText = "PRAGMA wal_checkpoint(TRUNCATE);"; command.ExecuteNonQuery();
    }

    private static async Task WarmupAsync()
    {
        var folder = Path.Combine(_root, "warmup"); var config = Config(folder);
        using var store = new StateStore(config.StateFile, config: config); store.Initialize(); var volume = Volume(store, folder);
        Seed(store, volume, 128);
        for (var i = 0; i < 32; i++) File.WriteAllBytes(Path.Combine(volume.LocalRoot, "q" + i), new byte[16 * 1024]);
        using var log = new Log(config.LogFile); using var processor = new CopyProcessor(config, store, log);
        // Exercise the same database and scheduling paths without timed disk copies.
        await DrainAsync(config, store, processor, volume, new LocalSource(), 128);
        for (var i = 0; i < 20; i++) { store.GetStatus(); store.GetActiveJobCount(volume.Id); }
    }

    private sealed class Measurement : IDisposable
    {
        private readonly Process _process = Process.GetCurrentProcess();
        private readonly Stopwatch _watch;
        private readonly double _cpu;
        private readonly long _allocated;
        private readonly IoCounters _io;
        private readonly Timer? _steadyTimer;
        private readonly Func<long>? _completed;
        private long _steadyStarted;
        private long _steadyJobs;
        private double _steadyCpu;
        internal Measurement(Func<long>? completed = null)
        {
            GC.Collect(2, GCCollectionMode.Forced, true, true); GC.WaitForPendingFinalizers();
            _process.Refresh(); _cpu = _process.TotalProcessorTime.TotalMilliseconds;
            _allocated = GC.GetTotalAllocatedBytes(true); GetProcessIoCounters(_process.Handle, out _io);
            _watch = Stopwatch.StartNew();
            _completed = completed;
            if (_case.StartsWith("copy-steady", StringComparison.Ordinal))
                _steadyTimer = new Timer(_ =>
                {
                    _steadyJobs = _completed?.Invoke() ?? 0;
                    using var sample = Process.GetCurrentProcess(); sample.Refresh();
                    _steadyCpu = sample.TotalProcessorTime.TotalMilliseconds;
                    _steadyStarted = Stopwatch.GetTimestamp();
                }, null, 5000, Timeout.Infinite);
        }
        public void Dispose()
        {
            _watch.Stop(); GetProcessIoCounters(_process.Handle, out var end); _process.Refresh();
            _result.ElapsedMs = _watch.Elapsed.TotalMilliseconds;
            _result.CpuMs = _process.TotalProcessorTime.TotalMilliseconds - _cpu;
            if (_steadyStarted != 0)
            {
                _result.Details["steady_elapsed_ms"] = Stopwatch.GetElapsedTime(_steadyStarted).TotalMilliseconds;
                _result.Details["steady_cpu_ms"] = _process.TotalProcessorTime.TotalMilliseconds - _steadyCpu;
                _result.Details["steady_jobs"] = (_completed?.Invoke() ?? 0) - _steadyJobs;
            }
            _steadyTimer?.Dispose();
            _result.ActiveWorkingMiB = _process.WorkingSet64 / 1048576d;
            _result.ActivePrivateMiB = _process.PrivateMemorySize64 / 1048576d;
            var memory = new ProcessMemoryCountersEx2 { Size = (uint)Marshal.SizeOf<ProcessMemoryCountersEx2>() };
            if (!GetProcessMemoryInfo(_process.Handle, ref memory, memory.Size))
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            _result.ActivePrivateWorkingMiB = (ulong)memory.PrivateWorkingSet / 1048576d;
            _result.AllocatedBytes = GC.GetTotalAllocatedBytes(true) - _allocated;
            _result.ReadBytes = end.ReadBytes - _io.ReadBytes;
            _result.WriteBytes = end.WriteBytes - _io.WriteBytes;
            _result.WriteOperations = end.WriteOperations - _io.WriteOperations;
            _process.Dispose();
        }
    }

    private static void Status()
    {
        var config = Config(_root); using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        var c = Volume(store, _root); var d = Volume(store, _root, "second");
        Seed(store, c, 132000); Seed(store, d, 28000); Checkpoint(config.StateFile);
        store.GetStatus(); store.GetActiveJobCount(c.Id); store.GetActiveJobCount(d.Id);
        using (new Measurement())
            for (var i = 0; i < 50; i++)
            {
                var statuses = store.GetStatus();
                for (var j = 0; j < 20; j++) { store.GetActiveJobCount(c.Id); store.GetActiveJobCount(d.Id); }
                if (statuses.Sum(status => status.Pending) != 160000) throw new InvalidOperationException("Wrong status counters.");
            }
        _result.Jobs = 160000; _result.Details["status_queries"] = 50; _result.Details["count_queries"] = 2000;
    }

    private static void Queue()
    {
        var config = Config(_root); using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        var volume = Volume(store, _root); Seed(store, volume, 160000); Checkpoint(config.StateFile);
        var count = 4096; var processed = 0;
#if UPDATED
        var batch = _variant == "no-batching" ? 2 : 16;
#else
        var batch = 2;
#endif
        using (new Measurement())
        {
            while (processed < count)
            {
                var jobs = store.ClaimNextJobs([volume.Id], Math.Min(batch, count - processed));
                foreach (var job in jobs) { store.CompleteJob(job.Id, volume.Id, 4096, true); processed++; }
                store.FlushCompletions(false);
            }
            store.FlushCompletions();
        }
        if (store.GetStatus().Single().CopiedFiles != count || store.GetActiveJobCount(volume.Id) != 160000 - count)
            throw new InvalidOperationException("Queue lost work or statistics.");
        _result.Jobs = processed; _result.Details["batch_size"] = batch;
#if UPDATED
        _result.Details["claim_commits"] = store.ClaimTransactions;
#else
        _result.Details["claim_commits"] = Math.Ceiling(count / (double)batch);
#endif
    }

    private static void Fairness()
    {
        var config = Config(_root); using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        var volume = Volume(store, _root); Seed(store, volume, 2000, 10, "baseline"); Seed(store, volume, 20000, 100, "journal");
        var baseline = 0;
        using (new Measurement())
            for (var i = 0; i < 64; i++)
            {
                var jobs = store.ClaimNextJobs([volume.Id], 16);
                baseline += jobs.Count(job => job.Priority == 10);
                foreach (var job in jobs) store.CompleteJob(job.Id, volume.Id, 0, false);
            }
        store.FlushCompletions(); _result.Jobs = 1024;
        _result.Details["baseline_attempts"] = baseline;
        _result.Details["baseline_percent"] = baseline / 10.24;
    }

    private static void Journal(int duplicates, bool filter)
    {
        var config = Config(_root); using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        var volume = Volume(store, _root); var batches = new List<JournalBatch>();
        for (var batch = 0; batch < 40; batch++)
        {
            var entries = new DiscoveredEntry[4000];
            for (var i = 0; i < entries.Length; i++)
                entries[i] = Entry("j" + (batch * (4000 / duplicates) + i / duplicates), batch * 4000L + i, 100,
                    filter && i % 5 != 0 ? 0x80200010u : 0x80000001u);
            batches.Add(new(batch * 4000L + 4000, entries, true));
        }
        Checkpoint(config.StateFile);
        using (new Measurement()) foreach (var batch in batches) store.PersistJournalBatch(volume.Id, 7, batch);
        _result.Jobs = 160000;
        _result.Details["queued_unique"] = store.GetActiveJobCount(volume.Id);
#if UPDATED
        _result.Details["upserts"] = store.JournalUpserts;
#else
        _result.Details["upserts"] = 160000;
#endif
    }

    private static async Task CopiesAsync(int count, int size, bool capped, int latency)
    {
        var config = Config(_root, capped); using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        var volume = Volume(store, _root); var bytes = new byte[size]; new Random(42).NextBytes(bytes);
        _result.DatasetSha256 = Convert.ToHexString(SHA256.HashData(bytes));
        for (var i = 0; i < count; i++)
        {
            var relative = Path.Combine("d" + i % 32, "f" + i); var path = Path.Combine(volume.LocalRoot, relative);
            Directory.CreateDirectory(Path.GetDirectoryName(path)!); File.WriteAllBytes(path, bytes);
        }
        store.PersistMftBatch(volume.Id, new((ulong)count, Enumerable.Range(0, count).Select(i =>
            Entry("f" + i, i, path: Path.Combine("d" + i % 32, "f" + i))).ToArray(), true), false);
        Checkpoint(config.StateFile);
        using var log = new Log(config.LogFile); using var processor = new CopyProcessor(config, store, log);
        var source = new LocalSource(latency);
#if UPDATED
        using var tray = _case.EndsWith("-tray", StringComparison.Ordinal) ? new TrayStatusIcon(store.GetStatus, log) : null;
#else
        using var tray = _case.EndsWith("-tray", StringComparison.Ordinal) ? new TrayStatusIcon(config.StateFile, log) : null;
#endif
        tray?.Start();
        using (new Measurement(() => store.GetStatus().Single().CopiedFiles))
            await DrainAsync(config, store, processor, volume, source, count);
        var expected = SHA256.HashData(bytes);
        foreach (var path in Directory.EnumerateFiles(volume.RemoteRoot, "*", SearchOption.AllDirectories))
            if (!SHA256.HashData(File.ReadAllBytes(path)).SequenceEqual(expected)) throw new InvalidOperationException("Copied content differed.");
        var status = store.GetStatus().Single();
        if (status.CopiedFiles != count || status.CopiedBytes != (long)count * size || store.GetActiveJobCount(volume.Id) != 0 ||
            Directory.EnumerateFiles(volume.RemoteRoot, "*", SearchOption.AllDirectories).Count() != count)
            throw new InvalidOperationException($"Copy benchmark did not protect every file: copied={status.CopiedFiles}, bytes={status.CopiedBytes}, active={store.GetActiveJobCount(volume.Id)}, error={status.LastError}.");
        _result.Jobs = count; _result.Details["bytes"] = (long)count * size;
        _result.Details["files_per_second"] = count * 1000d / _result.ElapsedMs;
        _result.Details["mib_per_second"] = (long)count * size / 1048576d * 1000 / _result.ElapsedMs;
#if UPDATED
        _result.Details["claim_commits"] = store.ClaimTransactions;
#endif
    }

    private static async Task DrainAsync(AppConfig config, StateStore store, CopyProcessor processor, VolumeState volume, LocalSource source, int count)
    {
#if UPDATED
        if (_variant != "tasks")
        {
            await using var pool = new CopyWorkerPool(config, store, processor, [new(volume, source)], CancellationToken.None);
            var timeout = Stopwatch.StartNew();
            while (Interlocked.Read(ref pool.CompletedJobs) < count)
            {
                pool.Schedule(); store.FlushCompletions(false);
                if (timeout.Elapsed > TimeSpan.FromMinutes(2)) throw new TimeoutException("Workers stalled.");
                await pool.WaitAsync(TimeSpan.FromMilliseconds(250), CancellationToken.None);
            }
            store.FlushCompletions(); return;
        }
#endif
        var running = new List<Task>(2); var claimed = 0;
        while (claimed < count || running.Count != 0)
        {
            for (var i = running.Count - 1; i >= 0; i--)
                if (running[i].IsCompleted) { await running[i]; running.RemoveAt(i); }
            store.FlushCompletions(false);
            if (claimed < count && running.Count < 2)
            {
                var jobs = store.ClaimNextJobs([volume.Id], Math.Min(2 - running.Count, count - claimed));
                foreach (var job in jobs)
                    running.Add(Task.Run(() => processor.ProcessAsync(volume, source, job, CancellationToken.None)));
                claimed += jobs.Count;
            }
            if (running.Count != 0) await Task.WhenAny(running.Append(Task.Delay(250)));
        }
        store.FlushCompletions();
    }

    private static void Cooldown()
    {
        var config = Config(_root); using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        var volume = Volume(store, _root); Seed(store, volume, 1);
        using var connection = new SqliteConnection($"Data Source={config.StateFile};Pooling=False"); connection.Open();
        using var due = connection.CreateCommand(); due.CommandText = "UPDATE jobs SET next_attempt_utc=NULL,state='pending';";
        var totalTime = 0d; var attempts = 0; var traffic = 0d;
        using (new Measurement())
            while (totalTime + 10 <= 1800)
            {
                due.ExecuteNonQuery(); var job = store.ClaimNextJob(volume.Id)!;
                store.RequeueChanged(job.Id, attempts + 100, "Simulated source invalidation");
                using var query = connection.CreateCommand(); query.CommandText = "SELECT next_attempt_utc FROM jobs LIMIT 1;";
                var next = query.ExecuteScalar() as string;
                var wait = next is null ? 0 : Math.Round(Math.Max(0, (DateTime.Parse(next).ToUniversalTime() - DateTime.UtcNow).TotalSeconds));
                _result.Details["delay_attempt_" + (attempts + 1)] = Math.Round(wait);
                totalTime += 10 + wait; traffic += 100; attempts++;
            }
        _result.Jobs = attempts; _result.Details["simulated_seconds"] = 1800;
        _result.Details["next_attempt_at_seconds"] = totalTime;
        _result.Details["wasted_mib"] = traffic;
    }

    private static async Task TrayAsync()
    {
        var config = Config(_root); using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        Volume(store, _root); using var log = new Log(config.LogFile);
#if UPDATED
        using var tray = new TrayStatusIcon(store.GetStatus, log);
#else
        using var tray = new TrayStatusIcon(config.StateFile, log);
#endif
        using (new Measurement())
        {
            tray.Start();
#if UPDATED
            if (!tray.IsInitialized) throw new InvalidOperationException("Native tray initialization failed.");
#endif
            await Task.Delay(5500);
        }
        _result.Jobs = 0;
    }

    private sealed class LocalSource(int delay = 0) : ISourceVolume
    {
        public ResolvedSource? Resolve(string reference) => throw new InvalidOperationException(reference);
        public FileStream OpenRead(string path)
        {
            if (delay > 0) Thread.Sleep(delay);
            return new(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete, 1,
                FileOptions.Asynchronous | FileOptions.SequentialScan);
        }
        public long? GetFileUsn(SafeFileHandle handle) => null;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct IoCounters
    {
        public ulong ReadOperations, WriteOperations, OtherOperations, ReadBytes, WriteBytes, OtherBytes;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct ProcessMemoryCountersEx2
    {
        public uint Size, PageFaultCount;
        public nuint PeakWorkingSet, WorkingSet, PeakPagedPool, PagedPool, PeakNonpagedPool, NonpagedPool;
        public nuint PagefileUsage, PeakPagefileUsage, PrivateUsage, PrivateWorkingSet;
        public ulong SharedCommitUsage;
    }
    [DllImport("psapi.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetProcessMemoryInfo(IntPtr process, ref ProcessMemoryCountersEx2 counters, uint size);
    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetProcessIoCounters(IntPtr process, out IoCounters counters);
}
