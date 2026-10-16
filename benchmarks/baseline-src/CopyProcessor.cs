using System.Buffers;
using System.ComponentModel;

namespace SteadySync;

internal sealed class CopyProcessor : IDisposable
{
    private const int BufferSize = 512 * 1024;
    private readonly AppConfig _config;
    private readonly StateStore _store;
    private readonly Log _log;
    private readonly RateLimiter _limiter;
    private readonly string[] _selfPaths;
    private readonly DestinationDirectories _directories;
    private readonly DestinationLocks _destinations = new();

    public CopyProcessor(AppConfig config, StateStore store, Log log)
    {
        _config = config;
        _store = store;
        _log = log;
        _limiter = new RateLimiter(config.MaxMegabytesPerSecond, config.MaxFilesPerSecond);
        _selfPaths = [Path.GetFullPath(config.StateFile), Path.GetFullPath(config.LogFile)];
        _directories = new DestinationDirectories(config.DirectoryCacheEntries);
    }

    public async Task ProcessAsync(VolumeState volume, ISourceVolume ntfs, PendingJob job, CancellationToken cancellationToken)
    {
        string? destinationParent = null;
        try
        {
            await _limiter.WaitForFileAsync(cancellationToken);
            var source = ResolveSource(volume, ntfs, job);
            if (source is null)
            {
                _store.CompleteJob(job.Id, volume.Id, 0, false);
                return;
            }

            var relative = GetRelativePath(volume.LocalRoot, source.Path);
            if (relative is null || IsIgnored(source.Path, relative))
            {
                _store.CompleteJob(job.Id, volume.Id, 0, false);
                return;
            }

            var destination = relative.Length == 0
                ? Path.TrimEndingDirectorySeparator(volume.RemoteRoot)
                : Path.Combine(volume.RemoteRoot, relative);

            using var destinationLease = await _destinations.EnterAsync(destination, cancellationToken);

            if (source.IsDirectory)
            {
                _directories.Ensure(destination);
                _store.CompleteJob(job.Id, volume.Id, 0, false);
                return;
            }

            if ((source.Attributes & FileAttributes.ReparsePoint) != 0)
            {
                _log.Warning($"Skipped reparse point: {source.Path}");
                _store.CompleteJob(job.Id, volume.Id, 0, false);
                return;
            }

            if (DestinationMatches(destination, source))
            {
                _store.CompleteJob(job.Id, volume.Id, 0, false);
                return;
            }

            destinationParent = Path.GetDirectoryName(destination)!;
            _directories.Ensure(destinationParent);

            var temporary = job.TemporaryName ?? BuildTemporaryName(destination, job);
            var metadataChanged = job.ExpectedSize is not null &&
                (job.ExpectedSize != source.Length || job.ExpectedModifiedTicks != source.ModifiedUtcTicks);
            if (metadataChanged)
            {
                TryDeleteTemporary(temporary);
            }

            var temporaryInfo = new FileInfo(temporary);
            // Length can include writes that were never durably checkpointed.
            var partial = !metadataChanged && temporaryInfo.Exists ? Math.Min(temporaryInfo.Length, job.PartialBytes) : 0;
            if (partial < 0 || partial > source.Length)
            {
                TryDeleteTemporary(temporary);
                partial = 0;
            }
            _store.SetResolvedMetadata(job.Id, relative, source.Length, source.ModifiedUtcTicks, temporary, partial);

            await CopyFileAsync(volume, ntfs, job, source, destination, temporary, partial, cancellationToken);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            throw;
        }
        catch (Exception exception) when (IsLocked(exception))
        {
            _log.Warning($"Locked, accepted loss: {job.RelativePath ?? job.SourceKey}");
            _store.SkipLocked(job.Id, volume.Id);
        }
        catch (UnauthorizedAccessException exception)
        {
            _log.Error($"Access denied: {job.RelativePath ?? job.SourceKey} - {exception.Message}");
            _store.FailJob(job.Id, volume.Id, exception.Message);
        }
        catch (Win32Exception exception) when (exception.NativeErrorCode == WindowsNative.ErrorAccessDenied)
        {
            _log.Error($"Access denied: {job.RelativePath ?? job.SourceKey} - {exception.Message}");
            _store.FailJob(job.Id, volume.Id, exception.Message);
        }
        catch (FileNotFoundException)
        {
            _store.CompleteJob(job.Id, volume.Id, 0, false);
        }
        catch (DirectoryNotFoundException exception)
        {
            if (destinationParent is not null) _directories.Invalidate(destinationParent);
            if (SourceHasDisappeared(volume, ntfs, job))
            {
                _store.CompleteJob(job.Id, volume.Id, 0, false);
            }
            else
            {
                Retry(volume, job, exception);
            }
        }
        catch (IOException exception)
        {
            Retry(volume, job, exception);
        }
        catch (Win32Exception exception)
        {
            Retry(volume, job, exception);
        }
    }

    private async Task CopyFileAsync(
        VolumeState volume,
        ISourceVolume ntfs,
        PendingJob job,
        ResolvedSource source,
        string destination,
        string temporary,
        long partial,
        CancellationToken cancellationToken)
    {
        await using var input = ntfs.OpenRead(source.Path);
        var openingUsn = ntfs.GetFileUsn(input.SafeFileHandle);
        if (openingUsn is not null && openingUsn > job.SourceUsn)
        {
            TryDeleteTemporary(temporary);
            _store.RequeueChanged(job.Id, openingUsn.Value, "Source changed before copying.");
            return;
        }

        var currentInfo = new FileInfo(source.Path);
        if (!currentInfo.Exists)
        {
            _store.CompleteJob(job.Id, volume.Id, 0, false);
            return;
        }
        if (currentInfo.Length != source.Length || currentInfo.LastWriteTimeUtc.Ticks != source.ModifiedUtcTicks)
        {
            TryDeleteTemporary(temporary);
            _store.RequeueChanged(job.Id, openingUsn ?? checked(job.SourceUsn + 1), "Source metadata changed before copying.");
            return;
        }

        await using var output = new FileStream(
            temporary,
            FileMode.OpenOrCreate,
            FileAccess.Write,
            FileShare.Read,
            1,
            FileOptions.SequentialScan | FileOptions.Asynchronous);
        output.SetLength(partial);
        input.Seek(partial, SeekOrigin.Begin);
        output.Seek(partial, SeekOrigin.Begin);

        var buffer = ArrayPool<byte>.Shared.Rent(BufferSize);
        var completed = partial;
        var lastCheckpoint = partial;
        var checkpointBytes = (long)_config.CopyCheckpointMegabytes * 1024 * 1024;
        try
        {
            while (true)
            {
                var read = await input.ReadAsync(buffer.AsMemory(0, BufferSize), cancellationToken);
                if (read == 0) break;
                await _limiter.WaitForBytesAsync(read, cancellationToken);
                await output.WriteAsync(buffer.AsMemory(0, read), cancellationToken);
                completed += read;
                if (completed - lastCheckpoint >= checkpointBytes)
                {
                    // FULL SQLite commits may only acknowledge a prefix after
                    // Windows/SMB has completed the explicit durable flush.
                    output.Flush(flushToDisk: true);
                    _store.UpdatePartial(job.Id, completed);
                    lastCheckpoint = completed;
                }
            }
            output.Flush(flushToDisk: true);
        }
        finally
        {
            ArrayPool<byte>.Shared.Return(buffer);
        }

        var closingUsn = ntfs.GetFileUsn(input.SafeFileHandle);
        currentInfo.Refresh();
        if (!currentInfo.Exists || currentInfo.Length != source.Length ||
            currentInfo.LastWriteTimeUtc.Ticks != source.ModifiedUtcTicks ||
            (openingUsn is not null && closingUsn is not null && openingUsn != closingUsn))
        {
            output.Close();
            TryDeleteTemporary(temporary);
            _store.RequeueChanged(job.Id, closingUsn ?? checked(job.SourceUsn + 1), "Source changed while copying.");
            return;
        }

        output.Close();
        File.SetLastWriteTimeUtc(temporary, new DateTime(source.ModifiedUtcTicks, DateTimeKind.Utc));
        File.Move(temporary, destination, true);
        TrySetAttributes(destination, source.Attributes);
        _store.CompleteJob(job.Id, volume.Id, source.Length, true);
    }

    private ResolvedSource? ResolveSource(VolumeState volume, ISourceVolume ntfs, PendingJob job)
    {
        if (job.FileReference is not null)
        {
            return ntfs.Resolve(job.FileReference);
        }
        if (job.RelativePath is null) return null;
        var path = Path.GetFullPath(Path.Combine(volume.LocalRoot, job.RelativePath));
        if (Directory.Exists(path))
        {
            var attributes = File.GetAttributes(path);
            return new ResolvedSource(path, true, 0, Directory.GetLastWriteTimeUtc(path).Ticks, attributes);
        }
        var info = new FileInfo(path);
        return info.Exists
            ? new ResolvedSource(path, false, info.Length, info.LastWriteTimeUtc.Ticks, info.Attributes)
            : null;
    }

    internal static string? GetRelativePath(string root, string path)
    {
        var normalizedRoot = Path.GetFullPath(root);
        var normalizedPath = Path.GetFullPath(path);
        var rootPrefix = Path.EndsInDirectorySeparator(normalizedRoot)
            ? normalizedRoot
            : normalizedRoot + Path.DirectorySeparatorChar;
        if (!normalizedPath.Equals(normalizedRoot, StringComparison.OrdinalIgnoreCase) &&
            !normalizedPath.StartsWith(rootPrefix, StringComparison.OrdinalIgnoreCase))
        {
            return null;
        }
        var relative = Path.GetRelativePath(normalizedRoot, normalizedPath);
        return relative == "." ? string.Empty : relative;
    }

    private bool IsIgnored(string sourcePath, string relativePath)
    {
        foreach (var selfPath in _selfPaths)
        {
            if (sourcePath.Equals(selfPath, StringComparison.OrdinalIgnoreCase) ||
                sourcePath.StartsWith(selfPath + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase) ||
                sourcePath.StartsWith(selfPath + "-", StringComparison.OrdinalIgnoreCase))
            {
                return true;
            }
        }

        return relativePath
            .Split([Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar], StringSplitOptions.RemoveEmptyEntries)
            .Any(segment => _config.IgnoredDirectoryNames.Contains(segment));
    }

    private static bool DestinationMatches(string destination, ResolvedSource source)
    {
        var info = new FileInfo(destination);
        if (!info.Exists || info.Length != source.Length) return false;
        return Math.Abs((info.LastWriteTimeUtc.Ticks - source.ModifiedUtcTicks) / TimeSpan.TicksPerSecond) <= 2;
    }

    private static string BuildTemporaryName(string destination, PendingJob job)
    {
        var identity = (job.FileReference ?? job.SourceKey).Replace(":", string.Empty, StringComparison.Ordinal);
        if (identity.Length > 20) identity = identity[^20..];
        return $"{destination}.steadysync-partial-{identity}-{job.SourceUsn:X}";
    }

    private static bool IsLocked(Exception exception)
    {
        if (exception is Win32Exception win32)
        {
            return win32.NativeErrorCode is WindowsNative.ErrorSharingViolation or WindowsNative.ErrorLockViolation;
        }
        if (exception is IOException io)
        {
            var code = io.HResult & 0xFFFF;
            return code is WindowsNative.ErrorSharingViolation or WindowsNative.ErrorLockViolation;
        }
        return false;
    }

    private void Retry(VolumeState volume, PendingJob job, Exception exception)
    {
        var exponent = Math.Min(job.Attempts, 8);
        var delay = TimeSpan.FromSeconds(Math.Min(3600, 5 * (1 << exponent)));
        _log.Warning($"Deferred {job.RelativePath ?? job.SourceKey} for {delay.TotalSeconds:0}s: {exception.Message}");
        _store.RetryJob(job.Id, exception.Message, delay);
        _store.SetVolumeError(volume.Id, exception.Message);
    }

    private bool SourceHasDisappeared(VolumeState volume, ISourceVolume ntfs, PendingJob job)
    {
        try
        {
            return ResolveSource(volume, ntfs, job) is null;
        }
        catch
        {
            // If the source cannot be rechecked, preserve the job and retry it.
            return false;
        }
    }

    private static void TryDeleteTemporary(string path)
    {
        if (!path.Contains(".steadysync-partial-", StringComparison.OrdinalIgnoreCase)) return;
        try
        {
            if (File.Exists(path)) File.Delete(path);
        }
        catch
        {
            // A stale temporary file is safe to revisit on a later attempt.
        }
    }

    private static void TrySetAttributes(string path, FileAttributes attributes)
    {
        try
        {
            var safe = attributes & ~(FileAttributes.Directory | FileAttributes.ReparsePoint | FileAttributes.Device | FileAttributes.Offline);
            File.SetAttributes(path, safe);
        }
        catch
        {
            // Content correctness takes precedence over non-portable attributes on an SMB target.
        }
    }

    public void Dispose() => _limiter.Dispose();
}
