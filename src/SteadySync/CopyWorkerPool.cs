using System.Diagnostics;
using System.Threading.Channels;

namespace SteadySync;

internal sealed record CopyVolume(VolumeState State, ISourceVolume Source);

// The coordinator owns reservations. Only two jobs can reach the workers;
// unused reservations expire before they can delay fresh journal changes.
internal sealed class CopyWorkerPool : IAsyncDisposable
{
    private readonly StateStore _store;
    private readonly CopyProcessor _processor;
    private readonly AppConfig _config;
    private readonly Dictionary<long, CopyVolume> _volumes;
    private readonly long[] _volumeOrder;
    private readonly Queue<PendingJob> _reserved = new(16);
    private readonly Channel<PendingJob> _work;
    private readonly SemaphoreSlim _wake = new(0, 1);
    private readonly Timer _timer;
    private readonly CancellationTokenSource _shutdown;
    private readonly Task[] _workers;
    private long _reservedAt;
    private long _averageMicroseconds;
    private readonly long[] _started;
    private int _active;
    private int _wakePending;
    private Exception? _failure;
    internal long CompletedJobs;
    internal long ReleasedReservations { get; private set; }
    internal int ReservedCount => _reserved.Count;

    public CopyWorkerPool(AppConfig config, StateStore store, CopyProcessor processor,
        IEnumerable<CopyVolume> volumes, CancellationToken cancellationToken)
    {
        _config = config;
        _store = store;
        _processor = processor;
        _volumes = volumes.ToDictionary(volume => volume.State.Id);
        _volumeOrder = _volumes.Keys.ToArray();
        _shutdown = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        _work = Channel.CreateBounded<PendingJob>(new BoundedChannelOptions(config.CopyWorkers)
        {
            SingleWriter = true,
            SingleReader = config.CopyWorkers == 1,
            AllowSynchronousContinuations = false
        });
        _timer = new Timer(_ => Signal(), null, Timeout.Infinite, Timeout.Infinite);
        _workers = new Task[config.CopyWorkers];
        _started = new long[config.CopyWorkers];
        for (var i = 0; i < _workers.Length; i++)
        {
            var workerIndex = i;
            _workers[i] = Task.Run(() => WorkerAsync(workerIndex));
        }
    }

    internal bool IsBusy => Volatile.Read(ref _active) != 0 || _reserved.Count != 0;
    internal int SuggestedBatchSize
    {
        get
        {
            if (!_config.AdaptiveClaims) return _config.CopyWorkers;
            var average = Interlocked.Read(ref _averageMicroseconds);
            for (var i = 0; i < _started.Length; i++)
            {
                var started = Interlocked.Read(ref _started[i]);
                if (started != 0 && Stopwatch.GetElapsedTime(started).TotalMilliseconds > 100)
                    return _config.CopyWorkers;
            }
            var target = average == 0 || average > 50_000 ? _config.CopyWorkers : average > 10_000 ? 8 : 16;
            return Math.Max(1, Math.Min(_config.ClaimBatchSize, target));
        }
    }

    internal void Schedule()
    {
        var failure = Volatile.Read(ref _failure);
        if (failure is not null) throw new InvalidOperationException("A copy worker failed.", failure);
        if (_shutdown.IsCancellationRequested) _shutdown.Token.ThrowIfCancellationRequested();
        var available = _config.CopyWorkers - Volatile.Read(ref _active);
        if (available == 0) return;
        if (_reserved.Count != 0 && Stopwatch.GetElapsedTime(_reservedAt).TotalSeconds >= 2)
        {
            _store.ReleaseClaims(_reserved);
            ReleasedReservations += _reserved.Count;
            _reserved.Clear();
            Interlocked.Exchange(ref _averageMicroseconds, 100_000);
        }
        if (_reserved.Count == 0)
        {
            var jobs = _store.ClaimNextJobs(_volumeOrder, _config.AdaptiveClaims ? Math.Max(available, SuggestedBatchSize) : available);
            foreach (var job in jobs) _reserved.Enqueue(job);
            _reservedAt = Stopwatch.GetTimestamp();
            if (jobs.Count != 0 && _volumeOrder.Length > 1)
            {
                var last = Array.IndexOf(_volumeOrder, jobs[^1].VolumeId);
                for (var i = 0; i <= last; i++)
                {
                    var first = _volumeOrder[0];
                    Array.Copy(_volumeOrder, 1, _volumeOrder, 0, _volumeOrder.Length - 1);
                    _volumeOrder[^1] = first;
                }
            }
        }
        while (available-- > 0 && _reserved.TryDequeue(out var job))
        {
            Interlocked.Increment(ref _active);
            if (!_work.Writer.TryWrite(job)) throw new InvalidOperationException("Copy admission exceeded its worker bound.");
        }
    }

    internal async Task WaitAsync(TimeSpan timeout, CancellationToken cancellationToken)
    {
        _timer.Change(timeout <= TimeSpan.Zero ? TimeSpan.FromMilliseconds(1) : timeout, Timeout.InfiniteTimeSpan);
        try
        {
            await _wake.WaitAsync(cancellationToken);
            Volatile.Write(ref _wakePending, 0);
        }
        finally { _timer.Change(Timeout.Infinite, Timeout.Infinite); }
    }

    private void Signal()
    {
        if (Interlocked.Exchange(ref _wakePending, 1) == 0) _wake.Release();
    }

    private async Task WorkerAsync(int workerIndex)
    {
        try
        {
            await foreach (var job in _work.Reader.ReadAllAsync(_shutdown.Token))
            {
                var started = Stopwatch.GetTimestamp();
                Interlocked.Exchange(ref _started[workerIndex], started);
                try
                {
                    var volume = _volumes[job.VolumeId];
                    await _processor.ProcessAsync(volume.State, volume.Source, job, _shutdown.Token);
                    var microseconds = (long)(Stopwatch.GetElapsedTime(started).TotalMilliseconds * 1000);
                    var previous = Interlocked.Read(ref _averageMicroseconds);
                    Interlocked.Exchange(ref _averageMicroseconds, previous == 0 ? microseconds : (previous * 7 + microseconds) / 8);
                    Interlocked.Increment(ref CompletedJobs);
                }
                finally
                {
                    Interlocked.Exchange(ref _started[workerIndex], 0);
                    Interlocked.Decrement(ref _active);
                    Signal();
                }
            }
        }
        catch (OperationCanceledException) when (_shutdown.IsCancellationRequested) { }
        catch (Exception exception)
        {
            Interlocked.CompareExchange(ref _failure, exception, null);
            _shutdown.Cancel();
            Signal();
        }
    }

    public async ValueTask DisposeAsync()
    {
        _work.Writer.TryComplete();
        _shutdown.Cancel();
        await Task.WhenAll(_workers);
        if (_reserved.Count != 0) _store.ReleaseClaims(_reserved);
        await _timer.DisposeAsync();
        _wake.Dispose();
        _shutdown.Dispose();
        if (_failure is not null) throw new InvalidOperationException("A copy worker failed.", _failure);
    }
}
