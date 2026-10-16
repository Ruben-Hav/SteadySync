namespace SteadySync;

internal sealed record MappingConfig(string Local, string Remote);

internal sealed class AppConfig
{
    public double MaxMegabytesPerSecond { get; init; } = 10;
    public int MaxFilesPerSecond { get; init; } = 250;
    public string LogFile { get; init; } = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData),
        "SteadySync",
        "sync.log");
    public string StateFile { get; init; } = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData),
        "SteadySync",
        "state.db");
    public int MaxPendingBaselineJobs { get; init; } = 25_000;
    public int CopyCheckpointMegabytes { get; init; } = 32;
    public int IdlePollSeconds { get; init; } = 5;
    public int CopyWorkers { get; init; } = 2;
    public int JournalPollMilliseconds { get; init; } = 1_000;
    public int StateBatchSize { get; init; } = 16;
    public int StateFlushMilliseconds { get; init; } = 250;
    public int DirectoryCacheEntries { get; init; } = 1_024;
    public int ChangeDebounceSeconds { get; init; } = 5;
    public int MaxChangeDebounceSeconds { get; init; } = 30;
    public int SqliteCacheMegabytes { get; init; } = 2;
    public int ClaimBatchSize { get; init; } = 16;
    public int ChangedCopyCooldownSeconds { get; init; } = 30;
    public int MaxChangedCopyCooldownSeconds { get; init; } = 300;
    // Internal switches permit controlled benchmarks of each change.
    internal bool QueueCounters { get; init; } = true;
    internal bool BaselineFairness { get; init; } = true;
    internal bool JournalCoalescing { get; init; } = true;
    internal bool AdaptiveClaims { get; init; } = true;
    internal bool ChangedCopyCooldown { get; init; } = true;
    internal bool KeepLegacyQueueIndex { get; init; }
    public IReadOnlyList<MappingConfig> Mappings { get; init; } = [];
    public IReadOnlySet<string> IgnoredDirectoryNames { get; init; } = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
}

internal sealed record VolumeState(
    long Id,
    string LocalRoot,
    string RemoteRoot,
    string VolumeSerial,
    string FileSystem,
    ulong JournalId,
    long NextUsn,
    ulong MftCursor,
    string BaselineState,
    bool JournalGap,
    long CopiedFiles,
    long CopiedBytes,
    long SkippedLocked,
    long FailedFiles)
{
    public bool BaselineCompleted => BaselineState == "complete";
    public bool Repairing => BaselineState == "repair";
}

internal enum JobKind
{
    File = 1,
    Directory = 2
}

internal enum JobPriority
{
    Baseline = 10,
    Journal = 100
}

internal sealed record PendingJob(
    long Id,
    long VolumeId,
    string SourceKey,
    string? FileReference,
    long SourceUsn,
    JobKind Kind,
    string? RelativePath,
    long? ExpectedSize,
    long? ExpectedModifiedTicks,
    long PartialBytes,
    string? TemporaryName,
    int Attempts,
    int Priority);

internal sealed record DiscoveredEntry(
    string SourceKey,
    string? FileReference,
    long SourceUsn,
    JobKind Kind,
    string? RelativePath,
    int Priority,
    uint Reason = uint.MaxValue);

internal sealed record JournalInfo(
    ulong JournalId,
    long FirstUsn,
    long NextUsn,
    long LowestValidUsn,
    ulong MaximumSize);

internal sealed record MftBatch(
    ulong NextCursor,
    IReadOnlyList<DiscoveredEntry> Entries,
    bool Completed);

internal sealed record JournalBatch(
    long NextUsn,
    IReadOnlyList<DiscoveredEntry> Entries,
    bool HadRecords);

internal sealed record ResolvedSource(
    string Path,
    bool IsDirectory,
    long Length,
    long ModifiedUtcTicks,
    FileAttributes Attributes);

internal sealed record VolumeStatus(
    string LocalRoot,
    string RemoteRoot,
    string BaselineState,
    ulong MftCursor,
    long NextUsn,
    bool JournalGap,
    long Pending,
    long Retrying,
    long Failed,
    long CopiedFiles,
    long CopiedBytes,
    long PartialBytes,
    long SkippedLocked,
    long FailedFiles,
    string? LastError,
    string UpdatedUtc);
