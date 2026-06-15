using System;
using System.Threading;
using System.Threading.Tasks;

namespace SteadySync.Throttle;

public class TokenBucket
{
    private double _tokens;
    private double _rate;
    private double _capacity;
    private DateTime _lastRefill = DateTime.UtcNow;
    private readonly SemaphoreSlim _lock = new(1, 1);

    public TokenBucket(double ratePerSecond)
    {
        UpdateRate(ratePerSecond);
    }

    public async Task AcquireAsync(double tokens)
    {
        if (_capacity <= 0) return;

        while (tokens > 0)
        {
            await _lock.WaitAsync();
            try
            {
                Refill();
                double toConsume = Math.Min(tokens, _tokens);
                if (toConsume > 0)
                {
                    _tokens -= toConsume;
                    tokens -= toConsume;
                }
            }
            finally 
            { 
                _lock.Release(); 
            }

            if (tokens > 0)
            {
                await Task.Delay(50);
            }
        }
    }

    private void Refill()
    {
        if (_capacity <= 0) return;
        var now = DateTime.UtcNow;
        var elapsed = (now - _lastRefill).TotalSeconds;
        _tokens = Math.Min(_capacity, _tokens + elapsed * _rate);
        _lastRefill = now;
    }

    public void UpdateRate(double ratePerSecond)
    {
        _lock.Wait();
        try
        {
            if (ratePerSecond <= 0)
            {
                _rate = _capacity = 0;
            }
            else
            {
                _rate = _capacity = ratePerSecond;
                _tokens = Math.Min(_tokens, _capacity);
            }
        }
        finally
        {
            _lock.Release();
        }
    }
}
