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
