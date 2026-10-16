using System.Globalization;
using System.Text;

namespace SteadySync;

internal static class Configuration
{
    public static AppConfig Load(string path)
    {
        if (!File.Exists(path))
        {
            throw new FileNotFoundException("Configuration file was not found.", path);
        }

        double maxMegabytesPerSecond = 10;
        int maxFilesPerSecond = 250;
        int maxPendingBaselineJobs = 25_000;
        int copyCheckpointMegabytes = 32;
        int idlePollSeconds = 5;
        int copyWorkers = 2;
        int journalPollMilliseconds = 1_000;
        int stateBatchSize = 16;
        int stateFlushMilliseconds = 250;
        int directoryCacheEntries = 1_024;
        int sqliteCacheMegabytes = 2;
        int claimBatchSize = 16;
        int changedCopyCooldownSeconds = 30;
        int maxChangedCopyCooldownSeconds = 300;
        int changeDebounceSeconds = 5;
        int maxChangeDebounceSeconds = 30;
        string? logFile = null;
        string? stateFile = null;
        var mappings = new List<MappingConfig>();
        var ignored = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        string section = string.Empty;
        string? mappingLocal = null;
        string? mappingRemote = null;

        void FinishMapping()
        {
            if (mappingLocal is null && mappingRemote is null)
            {
                return;
            }

            if (string.IsNullOrWhiteSpace(mappingLocal) || string.IsNullOrWhiteSpace(mappingRemote))
            {
                throw new InvalidDataException("Every [[mappings]] entry needs both local and remote values.");
            }

            mappings.Add(new MappingConfig(NormalizeRoot(mappingLocal), NormalizeRoot(mappingRemote)));
            mappingLocal = null;
            mappingRemote = null;
        }

        foreach (var rawLine in File.ReadLines(path))
        {
            var line = StripComment(rawLine).Trim();
            if (line.Length == 0)
            {
                continue;
            }

            if (line.Equals("[[mappings]]", StringComparison.OrdinalIgnoreCase))
            {
                FinishMapping();
                section = "mappings";
                continue;
            }

            if (line.StartsWith('[') && line.EndsWith(']'))
            {
                FinishMapping();
                section = line[1..^1].Trim().ToLowerInvariant();
                continue;
            }

            var equals = line.IndexOf('=');
            if (equals <= 0)
            {
                throw new InvalidDataException($"Invalid configuration line: {rawLine}");
            }

            var key = line[..equals].Trim().ToLowerInvariant();
            var value = line[(equals + 1)..].Trim();

            switch (section)
            {
                case "settings":
                    switch (key)
                    {
                        case "max_megabytes_per_second":
                            maxMegabytesPerSecond = double.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "max_files_per_second":
                            maxFilesPerSecond = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "log_file":
                            logFile = ParseString(value);
                            break;
                        case "state_file":
                            stateFile = ParseString(value);
                            break;
                        case "max_pending_baseline_jobs":
                            maxPendingBaselineJobs = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "copy_checkpoint_megabytes":
                            copyCheckpointMegabytes = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "idle_poll_seconds":
                            idlePollSeconds = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "copy_workers":
                            copyWorkers = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "journal_poll_milliseconds":
                            journalPollMilliseconds = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "state_batch_size":
                            stateBatchSize = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "state_flush_milliseconds":
                            stateFlushMilliseconds = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "directory_cache_entries":
                            directoryCacheEntries = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "change_debounce_seconds":
                            changeDebounceSeconds = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "max_change_debounce_seconds":
                            maxChangeDebounceSeconds = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "sqlite_cache_megabytes":
                            sqliteCacheMegabytes = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "claim_batch_size":
                            claimBatchSize = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "changed_copy_cooldown_seconds":
                            changedCopyCooldownSeconds = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                        case "max_changed_copy_cooldown_seconds":
                            maxChangedCopyCooldownSeconds = int.Parse(value, CultureInfo.InvariantCulture);
                            break;
                    }
                    break;

                case "mappings":
                    if (key == "local") mappingLocal = ParseString(value);
                    if (key == "remote") mappingRemote = ParseString(value);
                    break;

                case "ignore":
                    if (key == "directories")
                    {
                        foreach (var item in ParseStringArray(value))
                        {
                            ignored.Add(item);
                        }
                    }
                    break;
            }
        }

        FinishMapping();

        if (mappings.Count == 0)
        {
            throw new InvalidDataException("At least one [[mappings]] entry is required.");
        }

        if (!double.IsFinite(maxMegabytesPerSecond) || maxMegabytesPerSecond <= 0 ||
            maxMegabytesPerSecond > 1_048_576 || maxFilesPerSecond <= 0 ||
            maxPendingBaselineJobs < 100 || copyCheckpointMegabytes < 1 || idlePollSeconds < 1)
        {
            throw new InvalidDataException("Rate limits, queue size, checkpoint size, and poll interval must be positive.");
        }

        if (copyWorkers is < 1 or > 2 || journalPollMilliseconds is < 100 or > 60_000 ||
            stateBatchSize is < 1 or > 256 || stateFlushMilliseconds is < 10 or > 5_000 ||
            directoryCacheEntries is < 0 or > 16_384 || changeDebounceSeconds is < 0 or > 300 ||
            maxChangeDebounceSeconds < changeDebounceSeconds || maxChangeDebounceSeconds > 3_600 ||
            sqliteCacheMegabytes is < 1 or > 64 || claimBatchSize < copyWorkers || claimBatchSize > 16 ||
            changedCopyCooldownSeconds is < 0 or > 300 || maxChangedCopyCooldownSeconds < changedCopyCooldownSeconds ||
            maxChangedCopyCooldownSeconds > 3_600)
        {
            throw new InvalidDataException("Invalid worker, polling, batch, directory-cache, or debounce limits.");
        }

        return new AppConfig
        {
            MaxMegabytesPerSecond = maxMegabytesPerSecond,
            MaxFilesPerSecond = maxFilesPerSecond,
            LogFile = ExpandPath(logFile ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "SteadySync", "sync.log"), path),
            StateFile = ExpandPath(stateFile ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData), "SteadySync", "state.db"), path),
            MaxPendingBaselineJobs = maxPendingBaselineJobs,
            CopyCheckpointMegabytes = copyCheckpointMegabytes,
            IdlePollSeconds = idlePollSeconds,
            CopyWorkers = copyWorkers,
            JournalPollMilliseconds = journalPollMilliseconds,
            StateBatchSize = stateBatchSize,
            StateFlushMilliseconds = stateFlushMilliseconds,
            DirectoryCacheEntries = directoryCacheEntries,
            ChangeDebounceSeconds = changeDebounceSeconds,
            MaxChangeDebounceSeconds = maxChangeDebounceSeconds,
            SqliteCacheMegabytes = sqliteCacheMegabytes,
            ClaimBatchSize = claimBatchSize,
            ChangedCopyCooldownSeconds = changedCopyCooldownSeconds,
            MaxChangedCopyCooldownSeconds = maxChangedCopyCooldownSeconds,
            Mappings = mappings,
            IgnoredDirectoryNames = ignored
        };
    }

    private static string NormalizeRoot(string value)
    {
        var full = Path.GetFullPath(Environment.ExpandEnvironmentVariables(value));
        var volumeRoot = Path.GetPathRoot(full);
        if (volumeRoot is not null && full.Equals(volumeRoot, StringComparison.OrdinalIgnoreCase))
        {
            return volumeRoot;
        }
        return Path.TrimEndingDirectorySeparator(full) + Path.DirectorySeparatorChar;
    }

    private static string ExpandPath(string value, string configPath)
    {
        var expanded = Environment.ExpandEnvironmentVariables(value);
        if (!Path.IsPathRooted(expanded))
        {
            expanded = Path.Combine(Path.GetDirectoryName(Path.GetFullPath(configPath))!, expanded);
        }
        return Path.GetFullPath(expanded);
    }

    private static string StripComment(string line)
    {
        var quoted = false;
        var escaped = false;
        for (var i = 0; i < line.Length; i++)
        {
            var c = line[i];
            if (escaped)
            {
                escaped = false;
                continue;
            }
            if (c == '\\' && quoted)
            {
                escaped = true;
                continue;
            }
            if (c == '"')
            {
                quoted = !quoted;
                continue;
            }
            if (c == '#' && !quoted)
            {
                return line[..i];
            }
        }
        return line;
    }

    private static string ParseString(string value)
    {
        if (value.Length < 2 || value[0] != '"' || value[^1] != '"')
        {
            throw new InvalidDataException($"Expected quoted TOML string, got: {value}");
        }

        var builder = new StringBuilder(value.Length - 2);
        for (var i = 1; i < value.Length - 1; i++)
        {
            var c = value[i];
            if (c != '\\')
            {
                builder.Append(c);
                continue;
            }

            if (++i >= value.Length - 1)
            {
                throw new InvalidDataException("Incomplete TOML escape sequence.");
            }

            builder.Append(value[i] switch
            {
                '\\' => '\\',
                '"' => '"',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                _ => throw new InvalidDataException($"Unsupported TOML escape sequence: \\{value[i]}")
            });
        }
        return builder.ToString();
    }

    private static IEnumerable<string> ParseStringArray(string value)
    {
        if (!value.StartsWith('[') || !value.EndsWith(']'))
        {
            throw new InvalidDataException($"Expected TOML string array, got: {value}");
        }

        var content = value[1..^1];
        var current = new StringBuilder();
        var quoted = false;
        var escaped = false;
        foreach (var c in content)
        {
            if (escaped)
            {
                current.Append('\\').Append(c);
                escaped = false;
                continue;
            }
            if (c == '\\' && quoted)
            {
                escaped = true;
                continue;
            }
            if (c == '"')
            {
                quoted = !quoted;
                current.Append(c);
                continue;
            }
            if (c == ',' && !quoted)
            {
                var item = current.ToString().Trim();
                if (item.Length > 0) yield return ParseString(item);
                current.Clear();
                continue;
            }
            current.Append(c);
        }

        var final = current.ToString().Trim();
        if (final.Length > 0) yield return ParseString(final);
    }
}
