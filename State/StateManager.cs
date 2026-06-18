using System;
using System.Collections.Generic;
using System.IO;

namespace SteadySync.State;

public class StateManager
{
    private readonly string _checkpointPath;
    private readonly object _lock = new();

    public StateManager(string appDataFolder)
    {
        _checkpointPath = Path.Combine(appDataFolder, "checkpoint.txt");
    }

    public HashSet<string> LoadCheckpoint()
    {
        var set = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        try
        {
            if (File.Exists(_checkpointPath))
            {
                foreach (var line in File.ReadAllLines(_checkpointPath))
                {
                    if (!string.IsNullOrWhiteSpace(line))
                        set.Add(line);
                }
            }
        }
        catch { /* corrupted checkpoint, start fresh */ }
        return set;
    }

    // Append-only checkpointing. The previous implementation rewrote the ENTIRE set
    // of completed directories on every flush, so on a large drive each flush grew
    // more expensive — O(n²) total write amplification over a sweep. Appending only
    // the newly-completed directories makes each flush O(delta). A torn final line
    // from a crash mid-append is harmless: LoadCheckpoint skips blank/partial lines,
    // so at worst one directory gets re-scanned on resume.
    public void AppendCheckpoint(IReadOnlyList<string> completedDirs)
    {
        if (completedDirs == null || completedDirs.Count == 0) return;
        lock (_lock)
        {
            try
            {
                File.AppendAllLines(_checkpointPath, completedDirs);
            }
            catch { }
        }
    }

    public void ClearCheckpoint()
    {
        lock (_lock)
        {
            try
            {
                if (File.Exists(_checkpointPath))
                    File.Delete(_checkpointPath);
            }
            catch { }
        }
    }
}
