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

    public void SaveCheckpoint(HashSet<string> processedDirs)
    {
        lock (_lock)
        {
            try
            {
                var tmp = _checkpointPath + ".tmp";
                File.WriteAllLines(tmp, processedDirs);
                File.Move(tmp, _checkpointPath, overwrite: true);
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
