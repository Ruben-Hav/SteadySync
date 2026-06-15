using System.IO;
using Tomlyn;

namespace SteadySync.Config;

public static class ConfigLoader
{
    public static AppConfig Load(string path)
    {
        if (!File.Exists(path))
        {
            throw new FileNotFoundException($"Config file not found at: {path}");
        }

        var toml = File.ReadAllText(path);
        // Using Tomlyn's model mapping
        var config = Toml.ToModel<AppConfig>(toml);
        return config;
    }
}
