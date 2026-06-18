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
    private readonly System.Threading.Timer _flushTimer;
    private readonly ConcurrentDictionary<string, PendingChange> _pending = new(StringComparer.OrdinalIgnoreCase);
    private readonly SteadySync.Config.IgnoreConfig _ignore;
    private readonly TimeSpan _debounceWindow;

    // Records the most recent intent for a path. The file is only flushed to the
    // queue once it has gone quiet for the full debounce window (trailing debounce).
    private readonly struct PendingChange
    {
        public readonly DateTime LastChangeUtc;
        public readonly SyncAction Action;
        public PendingChange(DateTime lastChangeUtc, SyncAction action)
        {
            LastChangeUtc = lastChangeUtc;
            Action = action;
        }
    }

    public FileChangeWatcher(string path, UploadQueue queue, SteadySync.Config.IgnoreConfig ignore, Action<string> logError, TimeSpan debounceWindow)
    {
        _queue = queue;
        _ignore = ignore;
        _logError = logError;
        _debounceWindow = debounceWindow;

        _watcher = new FileSystemWatcher(path)
        {
            NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.DirectoryName,
            IncludeSubdirectories = true,
            InternalBufferSize = 65536 // 64 KB to prevent buffer overflow during bulk copies
        };

        _watcher.Created += (s, e) => QueueEvent(e.FullPath, SyncAction.Upload);
        _watcher.Changed += (s, e) => QueueEvent(e.FullPath, SyncAction.Upload);
        _watcher.Renamed += (s, e) => OnRenamed(e);
        _watcher.Deleted += (s, e) => QueueEvent(e.FullPath, SyncAction.Delete);
        _watcher.Error += (s, e) => _logError($"[WATCHER] Buffer overflow — events may have been lost. The background crawler will catch up.");

        // The flush timer wakes periodically to drain files that have settled.
        // A fraction of the window keeps post-settle latency small without busy-looping.
        var tick = TimeSpan.FromSeconds(Math.Clamp(_debounceWindow.TotalSeconds / 4.0, 1.0, 30.0));
        _flushTimer = new System.Threading.Timer(FlushSettled, null, tick, tick);
    }

    private void OnRenamed(RenamedEventArgs e)
    {
        if (Directory.Exists(e.FullPath))
        {
            // A directory rename emits a single event — the OS does NOT fire child
            // events. Deleting the old remote tree now would strand the new name
            // empty until its contents are re-walked. So we only register the new
            // directory and let the background crawler reconcile the old tree's
            // removal and the new tree's contents (no window where the backup is
            // missing data).
            QueueEvent(e.FullPath, SyncAction.Upload);
        }
        else
        {
            // File rename: drop the old name on the remote and push the new one.
            QueueEvent(e.OldFullPath, SyncAction.Delete);
            QueueEvent(e.FullPath, SyncAction.Upload);
        }
    }

    private void QueueEvent(string path, SyncAction action)
    {
        if (SteadySync.Security.IgnoreHelper.ShouldIgnore(path, _ignore)) return;
        // Last event wins: a later Delete supersedes an earlier Upload (and vice
        // versa), and each event pushes the settle deadline further out.
        _pending[path] = new PendingChange(DateTime.UtcNow, action);
    }

    public void Start() => _watcher.EnableRaisingEvents = true;

    private void FlushSettled(object? state)
    {
        var now = DateTime.UtcNow;
        foreach (var kvp in _pending)
        {
            if (now - kvp.Value.LastChangeUtc < _debounceWindow) continue;

            if (_pending.TryRemove(kvp.Key, out var change))
            {
                // Re-check after removal: a new event may have arrived in the gap.
                if (now - change.LastChangeUtc >= _debounceWindow)
                {
                    _queue.FastTrack.Writer.TryWrite(new SyncTask(kvp.Key, null, change.Action));
                }
                else
                {
                    // Still active — put the fresher intent back and let it settle.
                    _pending[kvp.Key] = change;
                }
            }
        }
    }

    public void Dispose()
    {
        _watcher.Dispose();
        _flushTimer.Dispose();
    }
}
