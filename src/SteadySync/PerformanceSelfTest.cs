using Microsoft.Data.Sqlite;
using Microsoft.Win32.SafeHandles;
using System.Diagnostics;
using System.Security.Cryptography;

namespace SteadySync;

// All destinations and databases live under the self-test's unique temporary
// directory. This never loads the user's mappings or opens a volume device.
internal static class PerformanceSelfTest
{
    public static async Task RunAsync(string root)
    {
        TestConfiguration(root);
        TestSchemaUpgrade(root);
        TestReadyQueue(root);
        TestVersionHandoff(root);
        TestDebounce(root);
        TestDirectoryCache(root);
        TestNativeAsyncMetadata(root);
        await TestGlobalLimitsAsync();
        await TestDestinationLocksAsync();
        await TestConcurrentCopiesAsync(root);
        await TestCheckpointResumeAsync(root);
        await TestChangedSourceAsync(root);
        await OptimizationSelfTest.RunAsync(root);
    }

    private static void Check(bool condition, string message)
    {
        if (!condition) throw new InvalidOperationException(message);
    }

    private static AppConfig Config(string root, double rate = 256, int checkpoint = 1, int debounce = 0, int workers = 2, bool cooldown = true) => new()
    {
        StateFile = Path.Combine(root, "state.db"),
        LogFile = Path.Combine(root, "sync.log"),
        MaxMegabytesPerSecond = rate,
        MaxFilesPerSecond = 100_000,
        CopyCheckpointMegabytes = checkpoint,
        ChangeDebounceSeconds = debounce,
        StateBatchSize = 16,
        StateFlushMilliseconds = 250,
        DirectoryCacheEntries = 4,
        CopyWorkers = workers,
        ChangedCopyCooldown = cooldown
    };

    private static VolumeState Volume(StateStore store, string root, string name = "source")
    {
        var source = Path.Combine(root, name) + Path.DirectorySeparatorChar;
        Directory.CreateDirectory(source);
        return store.EnsureVolume(new(source, Path.Combine(root, "destination", name) + Path.DirectorySeparatorChar),
            "TEST-" + name, "NTFS", new(7, 0, 100, 0, 1024));
    }

    private static DiscoveredEntry Entry(string key, long usn, int priority = 10, string? path = null) =>
        new(key, null, usn, JobKind.File, path ?? key, priority);

    private static void TestConfiguration(string root)
    {
        var path = Path.Combine(root, "test-config.toml");
        File.WriteAllText(path, """
            [settings]
            copy_workers = 1
            journal_poll_milliseconds = 2000
            state_batch_size = 8
            state_flush_milliseconds = 500
            directory_cache_entries = 0
            change_debounce_seconds = 2
            max_change_debounce_seconds = 20
            [[mappings]]
            local = "C:\\"
            remote = "D:\\"
            """);
        var config = Configuration.Load(path);
        Check(config.CopyWorkers == 1 && config.StateBatchSize == 8 && config.ChangeDebounceSeconds == 2 &&
            config.JournalPollMilliseconds == 2000 && config.DirectoryCacheEntries == 0,
            "Performance settings did not parse.");
        File.WriteAllText(path, File.ReadAllText(path).Replace("copy_workers = 1", "copy_workers = 3"));
        try { Configuration.Load(path); throw new InvalidOperationException("Unbounded workers were accepted."); }
        catch (InvalidDataException) { }
    }

    private static void TestReadyQueue(string root)
    {
        var path = Path.Combine(root, "queue.db");
        long volumeId;
        using (var store = new StateStore(path, config: Config(root)))
        {
            store.Initialize();
            var volume = Volume(store, root, "queue-source");
            volumeId = volume.Id;
            var entries = Enumerable.Range(0, 35_000).Select(i => Entry("q" + i, i, i < 10_000 ? 100 : 10)).ToArray();
            store.PersistMftBatch(volume.Id, new(35_001, entries, false), false);
        }
        using (var connection = new SqliteConnection($"Data Source={path};Pooling=False"))
        {
            connection.Open();
            using var command = connection.CreateCommand();
            command.CommandText = "UPDATE jobs SET state='retry',next_attempt_utc='2099-01-01T00:00:00.0000000Z' WHERE priority=100;";
            command.ExecuteNonQuery();
            command.CommandText = "EXPLAIN QUERY PLAN " + StateStore.ReadyJobSql;
            command.Parameters.AddWithValue("$volume", volumeId);
            using var reader = command.ExecuteReader();
            var plan = new List<string>();
            while (reader.Read()) plan.Add(reader.GetString(3));
            Check(plan.Any(line => line.Contains("ix_jobs_pending_order")) &&
                plan.All(line => !line.Contains("TEMP B-TREE")), "Ready selection regressed to sorting the queue.");
        }
        using (var store = new StateStore(path, config: Config(root)))
        {
            store.Initialize();
            var watch = Stopwatch.StartNew();
            var jobs = store.ClaimNextJobs([volumeId], 2);
            watch.Stop();
            Check(jobs.Count == 2 && jobs[0].SourceUsn == 10_000 && jobs[1].SourceUsn == 10_001,
                "Future retries blocked ready baseline work.");
            Check(jobs[0].Id != jobs[1].Id, "Two workers claimed the same job.");
            store.RetryJob(jobs[0].Id, "transient", TimeSpan.Zero);
            var due = store.ClaimNextJob(volumeId)!;
            Check(due.Id == jobs[0].Id, "A due retry was not promoted.");
            Console.WriteLine(FormattableString.Invariant($"Queue test: 35,000 jobs / 10,000 future retries; two durable claims in {watch.Elapsed.TotalMilliseconds:0.###} ms."));
        }
    }

    private static void TestSchemaUpgrade(string root)
    {
        var path = Path.Combine(root, "upgrade.db");
        long id;
        using (var store = new StateStore(path, config: Config(root)))
        {
            store.Initialize(); var volume = Volume(store, root, "upgrade-source"); id = volume.Id;
            store.PersistMftBatch(id, new(12345, [Entry("resume", 10)], false), false);
            var job = store.ClaimNextJob(id)!;
            store.SetResolvedMetadata(job.Id, "resume", 100, 200, "test.steadysync-partial-resume", 0);
            store.UpdatePartial(job.Id, 32);
        }
        // Recreate the 2.0 schema around real checkpoint and baseline state.
        using (var connection = new SqliteConnection($"Data Source={path};Pooling=False"))
        {
            connection.Open(); using var command = connection.CreateCommand();
            command.CommandText = """
                DROP INDEX ix_jobs_pending_order;
                DROP INDEX ix_jobs_due;
                DROP TRIGGER jobs_count_insert;
                DROP TRIGGER jobs_count_update;
                DROP TRIGGER jobs_count_delete;
                DROP TRIGGER volumes_count_insert;
                DROP TABLE queue_counts;
                ALTER TABLE jobs DROP COLUMN next_source_usn;
                ALTER TABLE jobs DROP COLUMN debounce_started_utc;
                ALTER TABLE jobs DROP COLUMN change_failures;
                ALTER TABLE jobs DROP COLUMN change_not_before_utc;
                CREATE INDEX ix_jobs_ready ON jobs(volume_id,state,priority DESC,next_attempt_utc,id);
                """;
            command.ExecuteNonQuery();
        }
        using (var upgraded = new StateStore(path, config: Config(root)))
        {
            upgraded.Initialize();
            Check(upgraded.GetVolumes().Single().MftCursor == 12345, "Schema upgrade reset the baseline cursor.");
            var job = upgraded.ClaimNextJob(id)!;
            Check(job.SourceUsn == 10 && job.PartialBytes == 32 && job.ExpectedSize == 100 &&
                job.TemporaryName == "test.steadysync-partial-resume", "Schema upgrade lost a resumable prefix.");
            Check(upgraded.GetStatus().Single().PartialBytes == 32 && upgraded.GetBaselineJobCount(id) == 1,
                "Counter reconciliation lost an existing checkpoint during migration.");
        }
    }

    private static void TestVersionHandoff(string root)
    {
        var config = Config(root);
        var path = Path.Combine(root, "handoff.db");
        long id;
        using (var store = new StateStore(path, config: config))
        {
            store.Initialize();
            var volume = Volume(store, root, "handoff-source"); id = volume.Id;
            store.PersistMftBatch(id, new(1, [Entry("file", 10)], false), false);
            var original = store.ClaimNextJob(id)!;
            store.PersistJournalBatch(id, 7, new(20, [Entry("file", 20, 100)], true));
            store.SetResolvedMetadata(original.Id, "file", 100, 200, "own-temporary", 0);
            store.UpdatePartial(original.Id, 32);
            store.CompleteJob(original.Id, id, 100, true);
            store.FlushCompletions();
            var newer = store.ClaimNextJob(id)!;
            Check(newer.SourceUsn == 20 && newer.PartialBytes == 0 && newer.TemporaryName is null,
                "Completing an old version lost its newer journal update.");
            store.PersistJournalBatch(id, 7, new(30, [Entry("file", 30, 100)], true));
        }
        using (var reopened = new StateStore(path, config: config))
        {
            reopened.Initialize();
            var job = reopened.ClaimNextJob(id)!;
            Check(job.SourceUsn == 30 && job.PartialBytes == 0, "Restart lost an in-flight successor.");
            reopened.PersistJournalBatch(id, 7, new(40, [Entry("file", 40, 100)], true));
            reopened.SkipLocked(job.Id, id);
            reopened.FlushCompletions();
            var retrying = reopened.ClaimNextJob(id)!;
            Check(retrying.SourceUsn == 40, "Locked skip dropped a newer version.");
            reopened.PersistJournalBatch(id, 7, new(50, [Entry("file", 50, 100)], true));
            reopened.RetryJob(retrying.Id, "old copy failed", TimeSpan.FromHours(1));
            var failing = reopened.ClaimNextJob(id)!;
            Check(failing.SourceUsn == 50, "An old copy's backoff delayed its newer version.");
            reopened.PersistJournalBatch(id, 7, new(60, [Entry("file", 60, 100)], true));
            reopened.FailJob(failing.Id, id, "old access denied");
            Check(reopened.ClaimNextJob(id)!.SourceUsn == 60 && reopened.GetStatus().Single().FailedFiles == 0,
                "Failing an old version dropped its successor.");
        }
    }

    private static void TestDebounce(string root)
    {
        var path = Path.Combine(root, "debounce.db");
        var config = Config(root, debounce: 5, cooldown: false);
        long volumeId, jobId;
        using (var store = new StateStore(path, config: config))
        {
            store.Initialize(); var volume = Volume(store, root, "debounce-source"); volumeId = volume.Id;
            store.PersistMftBatch(volumeId, new(1, [Entry("hot", 1)], false), false);
            var job = store.ClaimNextJob(volumeId)!; jobId = job.Id;
            store.RequeueChanged(job.Id, 2, "changed");
            Check(store.ClaimNextJob(volumeId) is null, "Hot file was retried without settling.");
        }
        using (var connection = new SqliteConnection($"Data Source={path};Pooling=False"))
        {
            connection.Open(); using var command = connection.CreateCommand();
            command.CommandText = "UPDATE jobs SET debounce_started_utc=$old WHERE id=$id;";
            command.Parameters.AddWithValue("$old", DateTime.UtcNow.AddSeconds(-35).ToString("O"));
            command.Parameters.AddWithValue("$id", jobId); command.ExecuteNonQuery();
        }
        using (var store = new StateStore(path, config: config))
        {
            store.Initialize(); store.RequeueChanged(jobId, 3, "still changing");
            Check(store.ClaimNextJob(volumeId)!.SourceUsn == 3, "Debounce postponed a file beyond its maximum delay.");
            store.RequeueChanged(jobId, 4, "changed during the next attempt");
            Check(store.ClaimNextJob(volumeId) is null, "Expired debounce window caused a hot retry loop.");
        }
    }

    private static void TestDirectoryCache(string root)
    {
        var cache = new DestinationDirectories(2);
        for (var i = 0; i < 4; i++) cache.Ensure(Path.Combine(root, "cached", i.ToString()));
        Check(cache.Count == 2, "Directory cache exceeded its limit.");
        var path = Path.Combine(root, "cached", "3");
        Directory.Delete(path);
        cache.Invalidate(path); cache.Ensure(path);
        Check(Directory.Exists(path), "Missing destination directory was not recreated.");
    }

    private static void TestNativeAsyncMetadata(string root)
    {
        var path = Path.Combine(root, "native-async.bin"); File.WriteAllBytes(path, [1, 2, 3, 4]);
        using var handle = WindowsNative.CreateFileW(path, WindowsNative.GenericRead,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete, IntPtr.Zero,
            WindowsNative.OpenExisting, WindowsNative.FileFlagOverlapped | WindowsNative.FileFlagSequentialScan, IntPtr.Zero);
        Check(!handle.IsInvalid, "Native asynchronous source handle could not be opened.");
        Check(WindowsNative.GetFileInformationByHandle(handle, out var information) && information.SizeLow == 4,
            "Handle-based metadata lookup failed.");
        Check(NtfsVolume.ReadFileUsn(handle) is not null, "USN lookup on an asynchronous source failed.");
    }

    private static async Task TestGlobalLimitsAsync()
    {
        using var limiter = new RateLimiter(1, 2);
        var watch = Stopwatch.StartNew();
        await Task.WhenAll(Enumerable.Range(0, 6).Select(_ => limiter.WaitForBytesAsync(512 * 1024, CancellationToken.None).AsTask()));
        Check(watch.Elapsed >= TimeSpan.FromSeconds(1.8), "Concurrent workers bypassed the global byte budget.");
        watch.Restart();
        await Task.WhenAll(Enumerable.Range(0, 5).Select(_ => limiter.WaitForFileAsync(CancellationToken.None).AsTask()));
        Check(watch.Elapsed >= TimeSpan.FromSeconds(1.8), "Concurrent workers bypassed the global file budget.");
        using var cancelled = new CancellationTokenSource(); cancelled.Cancel();
        try { await limiter.WaitForFileAsync(cancelled.Token); throw new InvalidOperationException("Limiter ignored cancellation."); }
        catch (OperationCanceledException) { }
    }

    private static async Task TestDestinationLocksAsync()
    {
        var locks = new DestinationLocks();
        using (await locks.EnterAsync("same-path", CancellationToken.None))
        {
            using var cancelled = new CancellationTokenSource();
            var waiting = locks.EnterAsync("SAME-PATH", cancelled.Token).AsTask();
            Check(!waiting.IsCompleted, "Two workers could write the same destination simultaneously.");
            using var independent = await locks.EnterAsync("different-path", CancellationToken.None);
            cancelled.Cancel();
            try { await waiting; throw new InvalidOperationException("Destination lock ignored cancellation."); }
            catch (OperationCanceledException) { }
        }
        using var recovered = await locks.EnterAsync("same-path", CancellationToken.None);
    }

    private static async Task TestConcurrentCopiesAsync(string root)
    {
        var timings = new[] { new List<double>(), new List<double>() };
        for (var trial = 0; trial < 3; trial++)
        {
            foreach (var workers in trial % 2 == 0 ? new[] { 1, 2 } : new[] { 2, 1 })
                timings[workers - 1].Add(await MeasureCopiesAsync(root, workers, trial));
        }
        var one = timings[0].Order().ElementAt(1);
        var two = timings[1].Order().ElementAt(1);
        Console.WriteLine(FormattableString.Invariant($"Local copy trial: 48 verified 16 KiB files, three runs per mode; median one worker {one:0.###} ms, two workers {two:0.###} ms. This is not an SMB benchmark."));
    }

    private static async Task<double> MeasureCopiesAsync(string root, int workers, int trial)
    {
        var testRoot = Path.Combine(root, $"concurrent-{workers}-{trial}"); Directory.CreateDirectory(testRoot);
        var config = Config(testRoot, workers: workers);
        using var store = new StateStore(config.StateFile, config: config); store.Initialize();
        var volume = Volume(store, testRoot);
        var bytes = RandomNumberGenerator.GetBytes(16 * 1024);
        for (var i = 0; i < 48; i++) File.WriteAllBytes(Path.Combine(volume.LocalRoot, "f" + i), bytes);
        store.PersistMftBatch(volume.Id, new(49, Enumerable.Range(0, 48).Select(i => Entry("f" + i, i)).ToArray(), true), false);
        using var log = new Log(config.LogFile);
        using var processor = new CopyProcessor(config, store, log);
        var source = new LocalSource();
        var watch = Stopwatch.StartNew();
        while (true)
        {
            var jobs = store.ClaimNextJobs([volume.Id], workers);
            if (jobs.Count == 0) break;
            await Task.WhenAll(jobs.Select(job => Task.Run(() => processor.ProcessAsync(volume, source, job, CancellationToken.None))));
        }
        store.FlushCompletions();
        watch.Stop();
        for (var i = 0; i < 48; i++)
            Check(File.ReadAllBytes(Path.Combine(volume.RemoteRoot, "f" + i)).SequenceEqual(bytes), "Concurrent copy content differed.");
        Check(store.GetStatus().Single().CopiedFiles == 48 && store.GetActiveJobCount(volume.Id) == 0,
            "Batched completions or copy counters were incorrect.");
        Check(!Directory.EnumerateFiles(volume.RemoteRoot, "*.steadysync-partial-*").Any(), "Completed copies left partial files.");
        // The destination directory need not be ensured to skip an unchanged file.
        store.PersistJournalBatch(volume.Id, 7, new(100, [Entry("f0", 100, 100)], true));
        await processor.ProcessAsync(volume, source, store.ClaimNextJob(volume.Id)!, CancellationToken.None);
        store.FlushCompletions();
        Check(store.GetStatus().Single().CopiedFiles == 48, "Unchanged file was copied again.");
        return watch.Elapsed.TotalMilliseconds;
    }

    private static async Task TestCheckpointResumeAsync(string root)
    {
        var testRoot = Path.Combine(root, "resume"); Directory.CreateDirectory(testRoot);
        var config = Config(testRoot, rate: 2);
        var bytes = RandomNumberGenerator.GetBytes(6 * 1024 * 1024);
        string sourcePath, destinationPath, temporary;
        long durable;
        using (var store = new StateStore(config.StateFile, config: config))
        {
            store.Initialize(); var volume = Volume(store, testRoot);
            sourcePath = Path.Combine(volume.LocalRoot, "large.bin"); destinationPath = Path.Combine(volume.RemoteRoot, "large.bin");
            File.WriteAllBytes(sourcePath, bytes); Directory.CreateDirectory(volume.RemoteRoot);
            File.WriteAllText(destinationPath, "previous complete backup");
            store.PersistMftBatch(volume.Id, new(1, [Entry("large.bin", 1)], true), false);
            var job = store.ClaimNextJob(volume.Id)!;
            using var log = new Log(config.LogFile); using var processor = new CopyProcessor(config, store, log);
            using var cancel = new CancellationTokenSource();
            var copying = Task.Run(() => processor.ProcessAsync(volume, new LocalSource(), job, cancel.Token));
            var timeout = Stopwatch.StartNew();
            while (store.GetStatus().Single().PartialBytes < 1024 * 1024 && !copying.IsCompleted)
            {
                Check(timeout.Elapsed < TimeSpan.FromSeconds(10), "Copy did not reach a checkpoint.");
                await Task.Delay(10);
            }
            cancel.Cancel();
            try { await copying; throw new InvalidOperationException("Interrupted copy unexpectedly completed."); }
            catch (OperationCanceledException) { }
            Check(File.ReadAllText(destinationPath) == "previous complete backup", "Interrupted copy replaced the old backup.");
        }
        using (var reopened = new StateStore(config.StateFile, config: config))
        {
            reopened.Initialize(); var volume = reopened.GetVolumes().Single(); var job = reopened.ClaimNextJob(volume.Id)!;
            durable = job.PartialBytes; temporary = job.TemporaryName ?? throw new InvalidOperationException("Checkpoint lost its temporary filename.");
            Check(durable >= 1024 * 1024 && durable < bytes.Length, "Checkpoint metadata did not survive restart.");
            // Simulate a torn/unacknowledged tail. Trusting apparent length would
            // skip these bytes and publish corrupted content after resuming.
            await using (var tail = new FileStream(temporary, FileMode.Append, FileAccess.Write))
                await tail.WriteAsync(new byte[64 * 1024]);
            using var log = new Log(config.LogFile); using var processor = new CopyProcessor(Config(testRoot), reopened, log);
            await processor.ProcessAsync(volume, new LocalSource(), job, CancellationToken.None);
            reopened.FlushCompletions();
            Check(SHA256.HashData(File.ReadAllBytes(destinationPath)).SequenceEqual(SHA256.HashData(bytes)),
                "Resuming trusted an uncheckpointed tail or damaged the valid prefix.");
            Check(!File.Exists(temporary) && reopened.GetActiveJobCount(volume.Id) == 0, "Resumed file did not complete cleanly.");
        }
        Console.WriteLine(FormattableString.Invariant($"Restart test: recovered {durable / 1024:N0} KiB of flushed prefix; discarded uncommitted tail; final SHA-256 matched."));
    }

    private static async Task TestChangedSourceAsync(string root)
    {
        var testRoot = Path.Combine(root, "changed"); Directory.CreateDirectory(testRoot);
        var config = Config(testRoot, rate: 1);
        using var store = new StateStore(config.StateFile, config: config); store.Initialize(); var volume = Volume(store, testRoot);
        var path = Path.Combine(volume.LocalRoot, "changing.bin"); File.WriteAllBytes(path, new byte[3 * 1024 * 1024]);
        Directory.CreateDirectory(volume.RemoteRoot); var destination = Path.Combine(volume.RemoteRoot, "changing.bin");
        File.WriteAllText(destination, "old backup");
        store.PersistMftBatch(volume.Id, new(1, [Entry("changing.bin", 1)], true), false);
        var job = store.ClaimNextJob(volume.Id)!;
        using var log = new Log(config.LogFile); using var processor = new CopyProcessor(config, store, log);
        var task = Task.Run(() => processor.ProcessAsync(volume, new LocalSource(), job, CancellationToken.None));
        var watch = Stopwatch.StartNew();
        while (store.GetStatus().Single().PartialBytes == 0 && !task.IsCompleted)
        {
            Check(watch.Elapsed < TimeSpan.FromSeconds(10), "Changing-file test did not start copying."); await Task.Delay(10);
        }
        File.SetLastWriteTimeUtc(path, DateTime.UtcNow.AddMinutes(1));
        store.PersistJournalBatch(volume.Id, 7, new(2, [Entry("changing.bin", 2, 100)], true));
        await task;
        Check(File.ReadAllText(destination) == "old backup", "A changing source replaced the last complete backup.");
        Check(store.ClaimNextJob(volume.Id)!.SourceUsn == 2, "Source change did not retain the latest version.");
    }

    private sealed class LocalSource : ISourceVolume
    {
        public ResolvedSource? Resolve(string fileReference) => throw new InvalidOperationException("Local tests must use relative paths.");
        public FileStream OpenRead(string path) => new(path, FileMode.Open, FileAccess.Read,
            FileShare.ReadWrite | FileShare.Delete, 1, FileOptions.Asynchronous | FileOptions.SequentialScan);
        public long? GetFileUsn(SafeFileHandle handle) => null;
    }
}
