using Microsoft.Data.Sqlite;
using Microsoft.Win32.SafeHandles;
using System.Diagnostics;

namespace SteadySync;

internal static class OptimizationSelfTest
{
    private static void Check(bool condition, string message)
    {
        if (!condition) throw new InvalidOperationException(message);
    }

    internal static async Task RunAsync(string root)
    {
        TestCountersAndFairness(Path.Combine(root, "counters"));
        TestJournalFiltering();
        TestSelfExclusions(root);
        TestCooldown(Path.Combine(root, "cooldown"));
        await TestWorkerRecoveryAsync(Path.Combine(root, "persistent"));
        await TestReservationExpiryAsync(Path.Combine(root, "expired-reservations"));
        Console.WriteLine("Optimization tests: transactional counters, fair dispatch, coalescing/filtering, persistent cooldown, bounded workers and reservation recovery passed.");
    }

    private static AppConfig Config(string root) => new()
    {
        StateFile = Path.Combine(root, "state.db"),
        LogFile = Path.Combine(root, "log.txt"),
        ChangeDebounceSeconds = 0,
        MaxFilesPerSecond = 100_000,
        MaxMegabytesPerSecond = 1024
    };

    private static VolumeState Volume(StateStore store, string root)
    {
        var source = Path.Combine(root, "source") + Path.DirectorySeparatorChar;
        Directory.CreateDirectory(source);
        return store.EnsureVolume(new(source, Path.Combine(root, "destination") + Path.DirectorySeparatorChar),
            "optimization-test", "NTFS", new(7, 0, 100, 0, 1024));
    }

    private static DiscoveredEntry Entry(string key, long usn, int priority = 10) => new(key, null, usn, JobKind.File, key, priority);

    private static void AssertCounters(StateStore store, string path, long volume)
    {
        using var connection = new SqliteConnection($"Data Source={path};Pooling=False"); connection.Open();
        using var command = connection.CreateCommand();
        command.CommandText = """
            SELECT SUM(state IN ('pending','in_progress')),SUM(state='retry'),SUM(state='failed'),
                SUM(CASE WHEN state IN ('pending','retry','in_progress') THEN partial_bytes ELSE 0 END),
                SUM(priority=10 AND state IN ('pending','retry','in_progress')) FROM jobs WHERE volume_id=$volume;
            """;
        command.Parameters.AddWithValue("$volume", volume);
        using var reader = command.ExecuteReader(); reader.Read();
        var actual = store.GetStatus().Single();
        long Value(int index) => reader.IsDBNull(index) ? 0 : reader.GetInt64(index);
        Check(actual.Pending == Value(0) && actual.Retrying == Value(1) && actual.Failed == Value(2) && actual.PartialBytes == Value(3),
            "Incremental counters disagreed with a full queue scan.");
        Check(store.GetBaselineJobCount(volume) == Value(4) && store.GetActiveJobCount(volume) == actual.Pending + actual.Retrying,
            "Admission counters disagreed with the queue.");
    }

    private static void TestCountersAndFairness(string root)
    {
        var config = Config(root);
        using var store = new StateStore(config.StateFile, config: config); store.Initialize(); var volume = Volume(store, root);
        store.PersistMftBatch(volume.Id, new(80, Enumerable.Range(0, 80).Select(i => Entry("base" + i, i)).ToArray(), false), false);
        store.PersistJournalBatch(volume.Id, 7, new(1000, Enumerable.Range(0, 800).Select(i => Entry("journal" + i, 100 + i, 100)).ToArray(), true));
        Check(store.GetBaselineJobCount(volume.Id) == 80, "Journal pressure consumed the baseline admission allowance.");
        var jobs = store.ClaimNextJobs([volume.Id], 64);
        Check(jobs.Count(job => job.Priority == 10) == 8, "Baseline did not receive one in eight dispatches under journal pressure.");
        AssertCounters(store, config.StateFile, volume.Id);
        store.SetResolvedMetadata(jobs[0].Id, jobs[0].SourceKey, 100, 200, "partial", 0);
        store.UpdatePartial(jobs[0].Id, 32);
        store.RetryJob(jobs[0].Id, "transient", TimeSpan.FromMinutes(1));
        store.FailJob(jobs[1].Id, volume.Id, "denied");
        store.RequeueChanged(jobs[2].Id, 9000, "changed");
        store.CompleteJob(jobs[3].Id, volume.Id, 30, true);
        store.SkipLocked(jobs[4].Id, volume.Id);
        store.FlushCompletions();
        store.PersistJournalBatch(volume.Id, 7, new(10001, [Entry(jobs[1].SourceKey, 10000, 100) with { Reason = 0x80000800 }], true));
        Check(store.GetStatus().Single().Failed == 0, "A permission change did not revive a previously unreadable file.");
        store.ReleaseClaims(jobs.Skip(5));
        AssertCounters(store, config.StateFile, volume.Id);
        var lookahead = store.ClaimNextJobs([volume.Id], 8);
        store.ReleaseClaims(lookahead);
        Check(store.ClaimNextJob(volume.Id)!.Priority == 10,
            "Expiring lookahead spent the baseline's dispatch turn without starting its copy.");
        using (var connection = new SqliteConnection($"Data Source={config.StateFile};Pooling=False"))
        {
            connection.Open(); using var transaction = connection.BeginTransaction();
            using var command = connection.CreateCommand(); command.Transaction = transaction;
            command.CommandText = "UPDATE jobs SET state='failed',partial_bytes=999; DELETE FROM jobs WHERE id IN (SELECT id FROM jobs LIMIT 3);";
            command.ExecuteNonQuery(); transaction.Rollback();
        }
        AssertCounters(store, config.StateFile, volume.Id);
        using var status = new StateStore(config.StateFile, readOnly: true); status.InitializeReadOnly();
        Check(status.GetStatus().SequenceEqual(store.GetStatus()), "Read-only status disagreed with shared status.");
    }

    private static void TestJournalFiltering()
    {
        var entries = new[]
        {
            Entry("mixed", 1) with { Reason = 1 },
            Entry("mixed", 9) with { Reason = 0x80000800 },
            Entry("security", 3) with { Reason = 0x80000800 },
            Entry("stream", 4) with { Reason = 0x80200010 },
            Entry("renamed", 5) with { Reason = 0x80003000 },
            Entry("unknown", 6) with { Reason = 0x40000000 },
            Entry("old-name", 7) with { Reason = 0x80001000 },
            Entry("deleted", 8) with { Reason = 0x80000200 }
        };
        var result = JournalCoalescer.Coalesce(entries).ToArray();
        Check(result.Length == 4 && result.Any(entry => entry.SourceKey == "security") &&
            result.Single(entry => entry.SourceKey == "mixed").SourceUsn == 9 &&
            result.Any(entry => entry.SourceKey == "renamed") && result.Any(entry => entry.SourceKey == "unknown"),
            "Coalescing lost a content change, combined rename, or unknown reason.");
        var many = Enumerable.Range(0, JournalCoalescer.Capacity * 2 + 1).Select(i => Entry("u" + i, i)).ToArray();
        Check(JournalCoalescer.Coalesce(many).Count() == many.Length, "Bounded coalescing dropped a window boundary.");
    }

    private static void TestSelfExclusions(string root)
    {
        var path = Path.Combine(root, "self-exclusion.bin"); File.WriteAllBytes(path, [1]);
        using var handle = WindowsNative.CreateFileW(path, WindowsNative.FileReadAttributes,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete, IntPtr.Zero,
            WindowsNative.OpenExisting, 0, IntPtr.Zero);
        Check(WindowsNative.GetFileInformationByHandle(handle, out var info), "Self-file identity could not be read.");
        var reference = (((ulong)info.IndexHigh << 32) | info.IndexLow).ToString("X16");
        var exclusions = new SelfFileExclusions(root, [path]);
        Check(exclusions.Contains(reference, 1), "Own state/log identity was not excluded early.");
        Check(!exclusions.Contains(reference, 0x2000) && !exclusions.Contains(reference, 1), "Rename retained a stale self-file exclusion.");
        exclusions = new SelfFileExclusions(root, [path]); exclusions.Contains("a renamed parent", 0x2000);
        Check(!exclusions.Contains(reference, 1), "A parent rename retained a stale self-file exclusion.");
        exclusions = new SelfFileExclusions(root, [path]); exclusions.Clear();
        Check(!exclusions.Contains(reference, 1), "Journal gap retained a stale self-file exclusion.");
    }

    private static void TestCooldown(string root)
    {
        var config = Config(root); long volumeId, jobId;
        using (var store = new StateStore(config.StateFile, config: config))
        {
            store.Initialize(); var volume = Volume(store, root); volumeId = volume.Id;
            store.PersistMftBatch(volume.Id, new(1, [Entry("hot", 1)], false), false);
            jobId = store.ClaimNextJob(volume.Id)!.Id;
            store.RequeueChanged(jobId, 2, "first invalidation");
            Check(store.ClaimNextJob(volume.Id) is not null, "First invalidation bypassed the configured zero debounce.");
            store.RequeueChanged(jobId, 3, "second invalidation");
            store.PersistJournalBatch(volume.Id, 7, new(5, [Entry("hot", 4, 100)], true));
            Check(store.ClaimNextJob(volume.Id) is null, "A journal update bypassed the hot-file cooldown.");
            AssertCounters(store, config.StateFile, volume.Id);
        }
        using var reopened = new StateStore(config.StateFile, config: config); reopened.Initialize();
        Check(reopened.ClaimNextJob(volumeId) is null, "Restart bypassed the hot-file cooldown.");
        using var connection = new SqliteConnection($"Data Source={config.StateFile};Pooling=False"); connection.Open();
        using var command = connection.CreateCommand();
        command.CommandText = "UPDATE jobs SET next_attempt_utc='2000-01-01T00:00:00.0000000Z',change_not_before_utc=NULL WHERE id=$id;";
        command.Parameters.AddWithValue("$id", jobId); command.ExecuteNonQuery();
        var job = reopened.ClaimNextJob(volumeId)!;
        Check(job.SourceUsn == 4, "Cooldown lost the latest source version.");
        reopened.RequeueChanged(job.Id, 5, "third invalidation");
        command.CommandText = "SELECT change_failures,change_not_before_utc FROM jobs WHERE id=$id;";
        using var reader = command.ExecuteReader(); reader.Read();
        Check(reader.GetInt32(0) == 3 && DateTime.Parse(reader.GetString(1)).ToUniversalTime() > DateTime.UtcNow.AddSeconds(55),
            "Repeated invalidation did not increase the durable cooldown.");
    }

    private static async Task TestWorkerRecoveryAsync(string root)
    {
        var config = Config(root); var bytes = new byte[4096];
        long volumeId;
        using (var store = new StateStore(config.StateFile, config: config))
        {
            store.Initialize(); var volume = Volume(store, root); volumeId = volume.Id;
            for (var i = 0; i < 160; i++) File.WriteAllBytes(Path.Combine(volume.LocalRoot, "file" + i), bytes);
            store.PersistMftBatch(volume.Id, new(160, Enumerable.Range(0, 160).Select(i => Entry("file" + i, i)).ToArray(), true), false);
            using var log = new Log(config.LogFile); using var processor = new CopyProcessor(config, store, log);
            using var cancel = new CancellationTokenSource(); var source = new LocalSource();
            await using (var pool = new CopyWorkerPool(config, store, processor, [new(volume, source)], cancel.Token))
            {
                var timeout = Stopwatch.StartNew();
                while (Interlocked.Read(ref pool.CompletedJobs) < 40)
                {
                    Check(timeout.Elapsed < TimeSpan.FromSeconds(10), "Persistent workers stalled.");
                    pool.Schedule(); await pool.WaitAsync(TimeSpan.FromMilliseconds(100), cancel.Token);
                }
                cancel.Cancel();
            }
            store.FlushCompletions(); AssertCounters(store, config.StateFile, volume.Id);
            // Reserve more jobs without starting them, simulating a process exit.
            store.ClaimNextJobs([volume.Id], 16);
        }
        using var reopened = new StateStore(config.StateFile, config: config); reopened.Initialize();
        using var reopenedLog = new Log(config.LogFile); using var reopenedProcessor = new CopyProcessor(config, reopened, reopenedLog);
        var state = reopened.GetVolumes().Single();
        await using (var pool = new CopyWorkerPool(config, reopened, reopenedProcessor, [new(state, new LocalSource())], CancellationToken.None))
        {
            var timeout = Stopwatch.StartNew();
            while (true)
            {
                pool.Schedule(); reopened.FlushCompletions(false);
                if (!pool.IsBusy && reopened.GetActiveJobCount(volumeId) == 0) break;
                Check(timeout.Elapsed < TimeSpan.FromSeconds(10), "Recovered worker reservations did not drain.");
                await pool.WaitAsync(TimeSpan.FromMilliseconds(100), CancellationToken.None);
            }
        }
        reopened.FlushCompletions();
        Check(reopened.GetStatus().Single().CopiedFiles == 160 && Directory.GetFiles(state.RemoteRoot).Length == 160,
            "Worker restart duplicated statistics or lost files.");
        AssertCounters(reopened, config.StateFile, volumeId);
    }

    private sealed class LocalSource : ISourceVolume
    {
        public ResolvedSource? Resolve(string reference) => throw new InvalidOperationException(reference);
        public FileStream OpenRead(string path) => new(path, FileMode.Open, FileAccess.Read,
            FileShare.ReadWrite | FileShare.Delete, 1, FileOptions.Asynchronous | FileOptions.SequentialScan);
        public long? GetFileUsn(SafeFileHandle handle) => null;
    }

    private static async Task TestReservationExpiryAsync(string root)
    {
        var config = Config(root);
        using var store = new StateStore(config.StateFile, config: config); store.Initialize(); var volume = Volume(store, root);
        for (var i = 0; i < 64; i++) File.WriteAllBytes(Path.Combine(volume.LocalRoot, "r" + i), [1, 2, 3]);
        store.PersistMftBatch(volume.Id, new(64, Enumerable.Range(0, 64).Select(i => Entry("r" + i, i)).ToArray(), true), false);
        using var log = new Log(config.LogFile); using var processor = new CopyProcessor(config, store, log);
        using var gate = new ManualResetEventSlim(false);
        var source = new BlockingSource(gate);
        await using var pool = new CopyWorkerPool(config, store, processor, [new(volume, source)], CancellationToken.None);
        var timeout = Stopwatch.StartNew();
        while (Volatile.Read(ref source.Blocked) < 2)
        {
            pool.Schedule();
            Check(timeout.Elapsed < TimeSpan.FromSeconds(10), "Reservation test did not reach two active copies.");
            await pool.WaitAsync(TimeSpan.FromMilliseconds(20), CancellationToken.None);
        }
        Check(pool.ReservedCount > 0, "Fast copies did not enable bounded prefetch.");
        Check(pool.SuggestedBatchSize <= 16, "Claim lookahead exceeded its bound.");
        await Task.Delay(2100);
        Check(pool.SuggestedBatchSize == 2, "Slow active copies did not reduce lookahead.");
        gate.Set();
        while (Interlocked.Read(ref pool.CompletedJobs) < 64)
        {
            pool.Schedule(); store.FlushCompletions(false);
            Check(timeout.Elapsed < TimeSpan.FromSeconds(15), "Expired reservations stalled the workers.");
            await pool.WaitAsync(TimeSpan.FromMilliseconds(20), CancellationToken.None);
        }
        store.FlushCompletions();
        Check(pool.ReleasedReservations > 0 && store.GetStatus().Single().CopiedFiles == 64,
            "Expired reservations were not released safely.");
        AssertCounters(store, config.StateFile, volume.Id);
    }

    private sealed class BlockingSource(ManualResetEventSlim gate) : ISourceVolume
    {
        private int _opened;
        internal int Blocked;
        public ResolvedSource? Resolve(string reference) => throw new InvalidOperationException(reference);
        public FileStream OpenRead(string path)
        {
            if (Interlocked.Increment(ref _opened) > 2 && !gate.IsSet)
            {
                Interlocked.Increment(ref Blocked);
                if (!gate.Wait(TimeSpan.FromSeconds(10))) throw new TimeoutException("Reservation test gate was not released.");
            }
            return new(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete, 1,
                FileOptions.Asynchronous | FileOptions.SequentialScan);
        }
        public long? GetFileUsn(SafeFileHandle handle) => null;
    }
}
