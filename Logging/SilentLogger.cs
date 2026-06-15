using System;
using System.IO;

namespace SteadySync.Logging;

public class SilentLogger
{
    private readonly string _logPath;
    private readonly object _lock = new();

    public SilentLogger(string logPath)
    {
        _logPath = logPath;
        RotateIfNecessary();
    }

    public void Log(string message)
    {
        try
        {
            lock (_lock)
            {
                File.AppendAllText(_logPath, $"{DateTime.UtcNow:yyyy-MM-dd HH:mm:ss} {message}{Environment.NewLine}");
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
}
