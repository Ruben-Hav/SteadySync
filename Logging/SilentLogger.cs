using System;
using System.IO;

namespace SteadySync.Logging;

public class SilentLogger : IDisposable
{
    private const long MaxLogBytes = 10 * 1024 * 1024; // 10 MB
    private readonly string _logPath;
    private StreamWriter? _writer;
    private readonly object _lock = new();
    private int _writesSinceCheck;

    public SilentLogger(string logPath)
    {
        _logPath = logPath;
        RotateAtStartup();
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

                // This is a boot-and-run-forever background app that may not restart
                // for weeks, so the size cap has to be enforced while running — not
                // just once at startup. The length is read from the open stream
                // (in-memory position), so the periodic check is cheap.
                if (++_writesSinceCheck >= 500)
                {
                    _writesSinceCheck = 0;
                    RotateIfOversizedLocked();
                }
            }
        }
        catch { /* logger itself must never throw */ }
    }

    private void RotateAtStartup()
    {
        try
        {
            if (File.Exists(_logPath))
            {
                var fileInfo = new FileInfo(_logPath);
                if (fileInfo.Length > MaxLogBytes)
                {
                    File.Move(_logPath, _logPath + ".old", overwrite: true);
                }
            }
        }
        catch { /* ignore */ }
    }

    // Must be called while holding _lock.
    private void RotateIfOversizedLocked()
    {
        try
        {
            if (_writer == null || _writer.BaseStream.Length <= MaxLogBytes) return;

            _writer.Flush();
            _writer.Dispose();
            _writer = null;

            if (File.Exists(_logPath))
                File.Move(_logPath, _logPath + ".old", overwrite: true);

            _writer = new StreamWriter(_logPath, append: true) { AutoFlush = false };
        }
        catch { /* best effort — keep logging into the existing file if rotation fails */ }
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
