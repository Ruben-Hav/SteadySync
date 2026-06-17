using System;
using System.IO;

namespace SteadySync.Logging;

public class SilentLogger : IDisposable
{
    private readonly string _logPath;
    private StreamWriter? _writer;
    private readonly object _lock = new();

    public SilentLogger(string logPath)
    {
        _logPath = logPath;
        RotateIfNecessary();
        try
        {
            _writer = new StreamWriter(logPath, append: true) { AutoFlush = false };
        }
        catch { }
    }

    public void Log(string message)
    {
        try
        {
            lock (_lock)
            {
                _writer?.WriteLine($"{DateTime.UtcNow:yyyy-MM-dd HH:mm:ss} {message}");
                _writer?.Flush();
            }
        }
        catch { /* logger itself must never throw */ }
    }

    private void RotateIfNecessary()
    {
        try
        {
            if (File.Exists(_logPath))
            {
                var fileInfo = new FileInfo(_logPath);
                if (fileInfo.Length > 10 * 1024 * 1024) // 10 MB
                {
                    File.Move(_logPath, _logPath + ".old", overwrite: true);
                }
            }
        }
        catch { /* ignore */ }
    }

    public void Dispose()
    {
        lock (_lock)
        {
            _writer?.Flush();
            _writer?.Dispose();
            _writer = null;
        }
    }
}
