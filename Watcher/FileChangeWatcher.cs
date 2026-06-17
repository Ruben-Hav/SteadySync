using System;
using System.Collections.Concurrent;
using System.IO;
using System.Threading;
using SteadySync.Queue;

namespace SteadySync.Watcher;

public class FileChangeWatcher : IDisposable
{
    private readonly FileSystemWatcher _watcher;
    private readonly UploadQueue _queue;
    private readonly Action<string> _logError;
    private readonly System.Threading.Timer _debounceTimer;
    private readonly ConcurrentDictionary<string, SyncAction> _pending = new(StringComparer.OrdinalIgnoreCase);
    private readonly SteadySync.Config.IgnoreConfig _ignore;

    public FileChangeWatcher(string path, UploadQueue queue, SteadySync.Config.IgnoreConfig ignore, Action<string> logError)
    {
        _queue = queue;
        _ignore = ignore;
        _logError = logError;

        _watcher = new FileSystemWatcher(path)
        {
            NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.DirectoryName,
            IncludeSubdirectories = true,
            InternalBufferSize = 65536 // 64 KB to prevent buffer overflow during bulk copies
        };

        _watcher.Created += (s, e) => QueueEvent(e.FullPath, SyncAction.Upload);
        _watcher.Changed += (s, e) => QueueEvent(e.FullPath, SyncAction.Upload);
        _watcher.Renamed += (s, e) => QueueEvent(e.FullPath, SyncAction.Upload);
        _watcher.Deleted += (s, e) => QueueEvent(e.FullPath, SyncAction.Delete);
        _watcher.Error += (s, e) => _logError($"[WATCHER] Buffer overflow — events may have been lost. The background crawler will catch up.");
        
        _debounceTimer = new System.Threading.Timer(DrainQueue, null, Timeout.Infinite, Timeout.Infinite);
    }

    private void QueueEvent(string path, SyncAction action)
    {
        if (SteadySync.Security.IgnoreHelper.ShouldIgnore(path, _ignore)) return;
        _pending[path] = action;
        _debounceTimer.Change(1000, Timeout.Infinite);
    }

    public void Start() => _watcher.EnableRaisingEvents = true;

    private void DrainQueue(object? state)
    {
        var keys = _pending.Keys;
        foreach (var key in keys)
        {
            if (_pending.TryRemove(key, out var action))
            {
                _queue.FastTrack.Writer.TryWrite(new SyncTask(key, null, action));
            }
        }
    }

    public void Dispose()
    {
        _watcher.Dispose();
        _debounceTimer.Dispose();
    }
}
