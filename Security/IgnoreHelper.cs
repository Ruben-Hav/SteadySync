using System;
using System.IO;
using SteadySync.Config;

namespace SteadySync.Security;

public static class IgnoreHelper
{
    public static string AppDataFolder { get; set; } = string.Empty;

    public static bool ShouldIgnore(string path, IgnoreConfig ignore)
    {
        if (!string.IsNullOrEmpty(AppDataFolder) && path.StartsWith(AppDataFolder, StringComparison.OrdinalIgnoreCase))
            return true;

        var name = Path.GetFileName(path);
        if (name.Equals(".steadysync_id", StringComparison.OrdinalIgnoreCase)) return true;
        // In-progress upload temp files. Never mirror or delete them by name — the
        // crawler cleans up genuinely orphaned ones via a separate liveness check.
        if (name.EndsWith(".syncing", StringComparison.OrdinalIgnoreCase)) return true;
        
        foreach (var dir in ignore.Directories)
        {
            if (path.Contains(Path.DirectorySeparatorChar + dir + Path.DirectorySeparatorChar) || path.EndsWith(Path.DirectorySeparatorChar + dir))
                return true;
        }

        foreach (var pattern in ignore.FilePatterns)
        {
            if (MatchesPattern(name, pattern)) return true;
        }

        return false;
    }

    private static bool MatchesPattern(string text, string pattern)
    {
        if (pattern.StartsWith("*") && pattern.EndsWith("*"))
        {
            return text.Contains(pattern.Trim('*'), StringComparison.OrdinalIgnoreCase);
        }
        if (pattern.StartsWith("*"))
        {
            return text.EndsWith(pattern.Trim('*'), StringComparison.OrdinalIgnoreCase);
        }
        if (pattern.EndsWith("*"))
        {
            return text.StartsWith(pattern.Trim('*'), StringComparison.OrdinalIgnoreCase);
        }
        return string.Equals(text, pattern, StringComparison.OrdinalIgnoreCase);
    }
}
