using System.Collections.Generic;

namespace SteadySync.Config;

public class AppConfig
{
    public SettingsConfig Settings { get; set; } = new();
    public List<MappingConfig> Mappings { get; set; } = new();
    public IgnoreConfig Ignore { get; set; } = new();
}

public class SettingsConfig
{
    public double MaxMegabytesPerSecond { get; set; } = 0.0;
    public double MaxFilesPerSecond { get; set; } = 100.0;
    public string LogFile { get; set; } = "sync.log";

    // Number of concurrent upload workers draining the queue.
    public int MaxParallelUploads { get; set; } = 4;

    // Trailing debounce for the live watcher: a changed file is only
    // uploaded once it has been quiet for this many seconds. Prevents
    // thrashing on actively-written files (logs, caches).
    public double WatchDebounceSeconds { get; set; } = 300.0;
}

public class MappingConfig
{
    public string Local { get; set; } = string.Empty;
    public string Remote { get; set; } = string.Empty;
}

public class IgnoreConfig
{
    public List<string> FilePatterns { get; set; } = new();
    public List<string> Directories { get; set; } = new();
}
