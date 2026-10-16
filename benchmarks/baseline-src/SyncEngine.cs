using System.ComponentModel;

namespace SteadySync;

internal sealed class SyncEngine : IDisposable
{
    private readonly AppConfig _config;
    private readonly StateStore _store;
    private readonly Log _log;
    private readonly CopyProcessor _copyProcessor;
    private readonly List<RuntimeVolume> _volumes = [];
    private DateTime _nextSummary = DateTime.UtcNow;

    public SyncEngine(AppConfig config, StateStore store, Log log)
    {
        _config = config;
        _store = store;
        _log = log;
        _copyProcessor = new CopyProcessor(config, store, log);
    }

    public void Initialize()
    {
        if (!WindowsNative.TryEnableBackupPrivilege(out var privilegeError))
        {
            _log.Warning($"Backup privilege is unavailable: {privilegeError}");
        }

        foreach (var mapping in _config.Mappings)
        {
            var ntfs = new NtfsVolume(mapping.Local);
            try
            {
                var journal = ntfs.EnsureAndQueryJournal();
                var state = _store.EnsureVolume(mapping, ntfs.SerialNumber, ntfs.FileSystem, journal);
                var runtime = new RuntimeVolume(ntfs, state);

                if (state.JournalId != journal.JournalId ||
                    state.NextUsn < journal.FirstUsn ||
                    state.NextUsn > journal.NextUsn)
                {
                    HandleJournalGap(runtime, journal,
                        $"Journal continuity was lost on {mapping.Local}; a persistent repair pass is required.");
                }
                else if (state.JournalGap && state.BaselineCompleted)
                {
                    _store.StartRepair(state.Id);
                    runtime.MftCursor = 0;
                    runtime.BaselineCompleted = false;
                    runtime.Repairing = true;
                }

                _volumes.Add(runtime);
                _log.Info($"Ready: {mapping.Local} -> {mapping.Remote}; baseline={state.BaselineState}; MFT={runtime.MftCursor}; USN={runtime.NextUsn}");
            }
            catch
            {
                ntfs.Dispose();
                throw;
            }
        }
    }

    public async Task RunAsync(bool once, CancellationToken cancellationToken)
    {
        using var shutdown = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        var running = new List<Task>(_config.CopyWorkers);
        var nextVolume = 0;
        try
        {
            if (once)
            {
                foreach (var volume in _volumes)
                {
                    shutdown.Token.ThrowIfCancellationRequested();
                    ProcessJournal(volume);
                    ProcessBaseline(volume);
                    var job = _store.ClaimNextJob(volume.Id);
                    if (job is not null)
                        await _copyProcessor.ProcessAsync(volume.Snapshot(), volume.Ntfs, job, shutdown.Token);
                }
                return;
            }

            while (true)
            {
                shutdown.Token.ThrowIfCancellationRequested();
                for (var index = running.Count - 1; index >= 0; index--)
                {
                    if (!running[index].IsCompleted) continue;
                    var finished = running[index];
                    running.RemoveAt(index);
                    await finished;
                }
                foreach (var volume in _volumes)
                {
                    // Copy tasks never touch the volume's reusable journal/MFT
                    // buffer. This coordinator owns inventory and discovery.
                    ProcessJournal(volume);
                    ProcessBaseline(volume);
                }
                _store.FlushCompletions(false);

                var available = _config.CopyWorkers - running.Count;
                if (available > 0)
                {
                    var order = Enumerable.Range(0, _volumes.Count)
                        .Select(index => _volumes[(nextVolume + index) % _volumes.Count].Id).ToArray();
                    var jobs = _store.ClaimNextJobs(order, available);
                    foreach (var job in jobs)
                    {
                        var volumeIndex = _volumes.FindIndex(volume => volume.Id == job.VolumeId);
                        var volume = _volumes[volumeIndex];
                        var snapshot = volume.Snapshot();
                        running.Add(Task.Run(() => _copyProcessor.ProcessAsync(snapshot, volume.Ntfs, job, shutdown.Token), shutdown.Token));
                        nextVolume = (volumeIndex + 1) % _volumes.Count;
                    }
                }

                if (DateTime.UtcNow >= _nextSummary)
                {
                    WriteSummary();
                    _nextSummary = DateTime.UtcNow.AddMinutes(5);
                }

                var wait = TimeSpan.FromSeconds(_config.IdlePollSeconds);
                var now = DateTime.UtcNow;
                foreach (var volume in _volumes)
                {
                    wait = MinWait(wait, volume.NextJournalPoll - now);
                    if (!volume.BaselineCompleted) wait = MinWait(wait, volume.NextBaselinePoll - now);
                }
                if (_store.HasBufferedCompletions)
                    wait = MinWait(wait, TimeSpan.FromMilliseconds(_config.StateFlushMilliseconds));
                var timer = Task.Delay(wait, shutdown.Token);
                if (running.Count == 0) await timer;
                else await Task.WhenAny(running.Append(timer));
            }
        }
        finally
        {
            shutdown.Cancel();
            try
            {
                await Task.WhenAll(running);
            }
            catch (OperationCanceledException) when (shutdown.IsCancellationRequested) { }
            finally
            {
                _store.FlushCompletions();
            }
        }
    }

    private static TimeSpan MinWait(TimeSpan current, TimeSpan candidate) =>
        candidate <= TimeSpan.Zero ? TimeSpan.FromMilliseconds(1) : candidate < current ? candidate : current;

    private bool ProcessJournal(RuntimeVolume volume)
    {
        var now = DateTime.UtcNow;
        if (now < volume.NextJournalPoll) return false;
        volume.NextJournalPoll = now.AddMilliseconds(_config.JournalPollMilliseconds);
        try
        {
            var current = volume.Ntfs.QueryJournal();
            if (current.JournalId != volume.JournalId ||
                volume.NextUsn < current.FirstUsn ||
                volume.NextUsn > current.NextUsn)
            {
                HandleJournalGap(volume, current,
                    $"Journal continuity was lost on {volume.LocalRoot}; changes during the gap require repair.");
                return true;
            }

            var batch = volume.Ntfs.ReadJournal(volume.NextUsn, volume.JournalId);
            if (batch.NextUsn == volume.NextUsn && !batch.HadRecords) return false;
            _store.PersistJournalBatch(volume.Id, volume.JournalId, batch);
            volume.NextUsn = batch.NextUsn;
            if (volume.NextUsn < current.NextUsn) volume.NextJournalPoll = DateTime.UtcNow;
            return true;
        }
        catch (Win32Exception exception) when (exception.NativeErrorCode is
            WindowsNative.ErrorJournalDeleteInProgress or
            WindowsNative.ErrorJournalNotActive or
            WindowsNative.ErrorJournalEntryDeleted)
        {
            var current = volume.Ntfs.EnsureAndQueryJournal();
            HandleJournalGap(volume, current, exception.Message);
            return true;
        }
        catch (Exception exception)
        {
            _store.SetVolumeError(volume.Id, exception.Message);
            _log.Warning($"USN read deferred for {volume.LocalRoot}: {exception.Message}");
            return false;
        }
    }

    private bool ProcessBaseline(RuntimeVolume volume)
    {
        if (volume.BaselineCompleted) return false;
        var now = DateTime.UtcNow;
        if (now < volume.NextBaselinePoll) return false;
        volume.NextBaselinePoll = now.AddMilliseconds(250);
        if (_store.GetActiveJobCount(volume.Id) >= _config.MaxPendingBaselineJobs) return false;

        try
        {
            var previousCursor = volume.MftCursor;
            var batch = volume.Ntfs.EnumerateMft(volume.MftCursor);
            _store.PersistMftBatch(volume.Id, batch, volume.Repairing);
            volume.MftCursor = batch.NextCursor;

            if (!batch.Completed) return batch.Entries.Count != 0 || batch.NextCursor != previousCursor;

            if (!volume.Repairing && volume.JournalGap)
            {
                _store.StartRepair(volume.Id);
                volume.MftCursor = 0;
                volume.Repairing = true;
                volume.BaselineCompleted = false;
                _log.Warning($"Initial baseline reached the end on {volume.LocalRoot}; starting the required journal-gap repair pass.");
                return true;
            }

            volume.BaselineCompleted = true;
            volume.JournalGap = false;
            volume.Repairing = false;
            _log.Info($"Baseline complete for {volume.LocalRoot}.");
            return true;
        }
        catch (Exception exception)
        {
            _store.SetVolumeError(volume.Id, exception.Message);
            _log.Warning($"MFT enumeration deferred for {volume.LocalRoot}: {exception.Message}");
            return false;
        }
    }

    private void HandleJournalGap(RuntimeVolume volume, JournalInfo current, string message)
    {
        _store.MarkJournalGap(volume.Id, message);
        _store.PersistJournalBatch(volume.Id, current.JournalId, new JournalBatch(current.NextUsn, [], false));
        volume.JournalId = current.JournalId;
        volume.NextUsn = current.NextUsn;
        volume.JournalGap = true;
        if (volume.BaselineCompleted)
        {
            _store.StartRepair(volume.Id);
            volume.MftCursor = 0;
            volume.BaselineCompleted = false;
            volume.Repairing = true;
        }
        _log.Warning(message);
    }

    private void WriteSummary()
    {
        foreach (var status in _store.GetStatus())
        {
            _log.Info(
                $"STATUS {status.LocalRoot} baseline={status.BaselineState} MFT={status.MftCursor} " +
                $"pending={status.Pending} retry={status.Retrying} failed={status.Failed} " +
                $"copied={status.CopiedFiles} locked={status.SkippedLocked} journal_gap={status.JournalGap}");
        }
    }

    public void Dispose()
    {
        foreach (var volume in _volumes) volume.Dispose();
        _volumes.Clear();
        _copyProcessor.Dispose();
    }

    private sealed class RuntimeVolume : IDisposable
    {
        public NtfsVolume Ntfs { get; }
        public long Id { get; }
        public string LocalRoot { get; }
        public string RemoteRoot { get; }
        public string VolumeSerial { get; }
        public string FileSystem { get; }
        public ulong JournalId { get; set; }
        public long NextUsn { get; set; }
        public ulong MftCursor { get; set; }
        public bool BaselineCompleted { get; set; }
        public bool JournalGap { get; set; }
        public bool Repairing { get; set; }
        public DateTime NextJournalPoll { get; set; }
        public DateTime NextBaselinePoll { get; set; }

        public RuntimeVolume(NtfsVolume ntfs, VolumeState state)
        {
            Ntfs = ntfs;
            Id = state.Id;
            LocalRoot = state.LocalRoot;
            RemoteRoot = state.RemoteRoot;
            VolumeSerial = state.VolumeSerial;
            FileSystem = state.FileSystem;
            JournalId = state.JournalId;
            NextUsn = state.NextUsn;
            MftCursor = state.MftCursor;
            BaselineCompleted = state.BaselineCompleted;
            JournalGap = state.JournalGap;
            Repairing = state.Repairing;
        }

        public VolumeState Snapshot() => new(
            Id, LocalRoot, RemoteRoot, VolumeSerial, FileSystem, JournalId, NextUsn,
            MftCursor, BaselineCompleted ? "complete" : Repairing ? "repair" : "running",
            JournalGap, 0, 0, 0, 0);

        public void Dispose() => Ntfs.Dispose();
    }
}
