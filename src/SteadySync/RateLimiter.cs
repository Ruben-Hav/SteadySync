using System.Diagnostics;

namespace SteadySync;

// Admission happens before writing. Both workers share the same budgets.
internal sealed class RateLimiter : IDisposable
{
    private readonly Window _bytes;
    private readonly Window _files;

    public RateLimiter(double megabytesPerSecond, int filesPerSecond)
    {
        _bytes = new Window(Math.Max(1, (long)(megabytesPerSecond * 1024 * 1024)));
        _files = new Window(Math.Max(1, filesPerSecond));
    }

    public ValueTask WaitForBytesAsync(int count, CancellationToken cancellationToken) =>
        _bytes.WaitAsync(count, cancellationToken);

    public ValueTask WaitForFileAsync(CancellationToken cancellationToken) =>
        _files.WaitAsync(1, cancellationToken);

    public void Dispose()
    {
        _bytes.Dispose();
        _files.Dispose();
    }

    private sealed class Window(long limit) : IDisposable
    {
        private readonly SemaphoreSlim _gate = new(1, 1);
        private readonly Stopwatch _clock = Stopwatch.StartNew();
        private long _used;

        public async ValueTask WaitAsync(long amount, CancellationToken cancellationToken)
        {
            await _gate.WaitAsync(cancellationToken);
            try
            {
                while (amount > 0)
                {
                    cancellationToken.ThrowIfCancellationRequested();
                    if (_clock.Elapsed >= TimeSpan.FromSeconds(1))
                    {
                        _clock.Restart();
                        _used = 0;
                    }
                    var admitted = Math.Min(amount, limit - _used);
                    amount -= admitted;
                    _used += admitted;
                    if (amount == 0) return;
                    var delay = TimeSpan.FromSeconds(1) - _clock.Elapsed;
                    if (delay > TimeSpan.Zero) await Task.Delay(delay, cancellationToken);
                }
            }
            finally
            {
                _gate.Release();
            }
        }

        public void Dispose() => _gate.Dispose();
    }
}
