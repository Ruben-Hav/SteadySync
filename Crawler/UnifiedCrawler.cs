using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Threading;
using System.Threading.Tasks;
using SteadySync.Config;
using SteadySync.Queue;

namespace SteadySync.Crawler;

public class UnifiedCrawler
{
    private readonly IgnoreConfig _ignore;

    public UnifiedCrawler(IgnoreConfig ignore)
    {
        _ignore = ignore;
    }

    public async IAsyncEnumerable<SyncTask> CrawlAsync(
        string localBase,
        string remoteBase,
        Action<string> onFolderScan,
        HashSet<string> resumeSet,
        Action<IReadOnlyList<string>> onCheckpoint,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        var stack = new Stack<(string Local, string Remote)>();
        stack.Push((localBase, remoteBase));
        int filesSinceCheckpoint = 0;

        // Directories finished during THIS run, buffered for append-only checkpointing.
        // We deliberately do NOT add them to resumeSet: a depth-first walk visits each
        // directory exactly once per run, so we never need to query our own progress
        // in memory — only the set loaded from a previous (interrupted) run matters.
        // Keeping just the unflushed delta means RAM stays flat once a sweep completes,
        // instead of holding every directory path on the drive.
        var completedThisRun = new List<string>();

        while (stack.Count > 0)
        {
            if (cancellationToken.IsCancellationRequested) yield break;

            var (currentLocal, currentRemote) = stack.Pop();

            // Skip directories already finished in a previous, interrupted run.
            if (resumeSet.Contains(currentLocal))
                continue;

            onFolderScan(currentLocal);

            // Bulk metadata fetch: one DirectoryInfo enumeration pulls every child's
            // name/size/timestamps in a single directory query. Over SMB this collapses
            // the old N+1 per-file FileInfo storm (the ~5k-file stall) into one roundtrip
            // per folder; the FileInfo objects below read straight from this cache.
            FileInfo[] localFiles = Array.Empty<FileInfo>();
            DirectoryInfo[] localDirs = Array.Empty<DirectoryInfo>();
            try
            {
                var di = new DirectoryInfo(currentLocal);
                if (di.Exists)
                {
                    localFiles = di.GetFiles();
                    localDirs = di.GetDirectories();
                }
            }
            catch (UnauthorizedAccessException) { }
            catch (DirectoryNotFoundException) { }

            FileInfo[] remoteFiles = Array.Empty<FileInfo>();
            DirectoryInfo[] remoteDirs = Array.Empty<DirectoryInfo>();
            try
            {
                var di = new DirectoryInfo(currentRemote);
                if (di.Exists)
                {
                    remoteFiles = di.GetFiles();
                    remoteDirs = di.GetDirectories();
                }
            }
            catch { }

            // Clean up ".syncing" temp files left by an upload that crashed mid-write.
            // We only remove ones that no upload is actively holding open (liveness
            // probe), so an in-progress transfer is never disturbed — no matter how
            // long a large file takes. This reuses the walk we're already doing rather
            // than scanning the whole NAS at startup.
            foreach (var rf in remoteFiles)
            {
                if (rf.Name.EndsWith(".syncing", StringComparison.OrdinalIgnoreCase) && IsOrphanTemp(rf.FullName))
                {
                    // LocalPath must sit under the mapping root so the worker can
                    // resolve it; the explicit RemotePath is what actually gets deleted.
                    yield return new SyncTask(Path.Combine(currentLocal, rf.Name), rf.FullName, SyncAction.Delete);
                }
            }

            var localFilesMap = localFiles.Where(f => !ShouldIgnore(f.FullName))
                .ToDictionary(f => f.Name, StringComparer.OrdinalIgnoreCase);
            var remoteFilesMap = remoteFiles.Where(f => !ShouldIgnore(f.FullName))
                .ToDictionary(f => f.Name, StringComparer.OrdinalIgnoreCase);

            // Only yield files that actually need syncing. The identity check is a pure
            // in-memory comparison of already-fetched metadata — zero I/O.
            foreach (var kvp in localFilesMap)
            {
                var fileName = kvp.Key;
                var local = kvp.Value;

                if (!remoteFilesMap.TryGetValue(fileName, out var remote) || !IsIdentical(local, remote))
                {
                    var rPath = remote?.FullName ?? Path.Combine(currentRemote, fileName);
                    yield return new SyncTask(local.FullName, rPath, SyncAction.Upload, SkipRemoteCheck: true);
                    filesSinceCheckpoint++;
                }
            }

            // Delete remote files that no longer exist locally.
            foreach (var kvp in remoteFilesMap)
            {
                var fileName = kvp.Key;
                var remote = kvp.Value;

                if (!localFilesMap.ContainsKey(fileName))
                {
                    yield return new SyncTask(Path.Combine(currentLocal, fileName), remote.FullName, SyncAction.Delete);
                    filesSinceCheckpoint++;
                }
            }

            // Directories: skip reparse points (junctions/symlinks) entirely — following
            // them risks infinite recursion or syncing/deleting huge unintended trees
            // (Windows is full of them: "All Users", "Application Data", etc.). The names
            // of skipped junctions are remembered so the delete pass below doesn't mistake
            // them for "removed locally" and wipe the matching remote tree.
            var localDirsLive = localDirs.Where(d => !ShouldIgnore(d.FullName)).ToArray();
            var skippedReparse = new HashSet<string>(
                localDirsLive.Where(IsReparsePoint).Select(d => d.Name),
                StringComparer.OrdinalIgnoreCase);
            var localDirsMap = localDirsLive.Where(d => !IsReparsePoint(d))
                .ToDictionary(d => d.Name, StringComparer.OrdinalIgnoreCase);
            var remoteDirsMap = remoteDirs.Where(d => !ShouldIgnore(d.FullName))
                .ToDictionary(d => d.Name, StringComparer.OrdinalIgnoreCase);

            foreach (var kvp in localDirsMap)
            {
                var dirName = kvp.Key;
                var lDir = kvp.Value.FullName;
                var rDir = remoteDirsMap.TryGetValue(dirName, out var rInfo)
                    ? rInfo.FullName
                    : Path.Combine(currentRemote, dirName);

                if (!remoteDirsMap.ContainsKey(dirName))
                {
                    yield return new SyncTask(lDir, rDir, SyncAction.Upload, SkipRemoteCheck: true);
                }

                stack.Push((lDir, rDir));
            }

            foreach (var kvp in remoteDirsMap)
            {
                var dirName = kvp.Key;
                var rDir = kvp.Value.FullName;
                if (!localDirsMap.ContainsKey(dirName) && !skippedReparse.Contains(dirName))
                {
                    yield return new SyncTask(Path.Combine(currentLocal, dirName), rDir, SyncAction.Delete);
                }
            }

            // Buffer this finished directory for the next append-only checkpoint flush.
            completedThisRun.Add(currentLocal);

            if (filesSinceCheckpoint >= 1000)
            {
                if (completedThisRun.Count > 0)
                {
                    onCheckpoint(completedThisRun);
                    completedThisRun.Clear();
                }
                filesSinceCheckpoint = 0;
            }
        }

        // Flush the tail so a crash between mappings doesn't lose this run's progress.
        if (completedThisRun.Count > 0)
        {
            onCheckpoint(completedThisRun);
            completedThisRun.Clear();
        }
    }

    // Pure in-memory comparison of metadata already fetched by the bulk enumeration —
    // no filesystem or network access happens here.
    private static bool IsIdentical(FileInfo local, FileInfo remote)
    {
        try
        {
            return local.Length == remote.Length && local.LastWriteTimeUtc == remote.LastWriteTimeUtc;
        }
        catch
        {
            return false; // if we can't compare, assume not identical and re-sync
        }
    }

    private static bool IsReparsePoint(DirectoryInfo d)
    {
        try { return (d.Attributes & FileAttributes.ReparsePoint) != 0; }
        catch { return false; }
    }

    // A ".syncing" temp is orphaned only if no upload currently holds it open. An
    // exclusive open succeeds exactly when there is no active writer.
    private static bool IsOrphanTemp(string path)
    {
        try
        {
            using var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.None);
            return true;
        }
        catch
        {
            return false; // locked by an active upload — leave it alone
        }
    }

    private bool ShouldIgnore(string path)
    {
        return SteadySync.Security.IgnoreHelper.ShouldIgnore(path, _ignore);
    }
}
