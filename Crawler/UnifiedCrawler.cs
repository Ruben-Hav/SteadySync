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
        HashSet<string> processedDirs,
        Action<HashSet<string>> onCheckpoint,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        var stack = new Stack<(string Local, string Remote)>();
        stack.Push((localBase, remoteBase));
        int filesSinceCheckpoint = 0;

        while (stack.Count > 0)
        {
            if (cancellationToken.IsCancellationRequested) yield break;

            var (currentLocal, currentRemote) = stack.Pop();

            // Skip directories already processed in a previous run
            if (processedDirs.Contains(currentLocal))
                continue;

            onFolderScan(currentLocal);

            // Bulk metadata fetch: a single DirectoryInfo enumeration pulls every
            // child's name, size, and timestamps in ONE directory query. Over SMB
            // this collapses what used to be an N+1 storm of per-file FileInfo
            // roundtrips (the cause of the ~5k-file stall) into one roundtrip per
            // folder. The FileInfo objects below are read straight from this cached
            // enumeration, so .Length / .LastWriteTimeUtc never touch the network.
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

            var localFilesMap = localFiles.Where(f => !ShouldIgnore(f.FullName))
                .ToDictionary(f => f.Name, StringComparer.OrdinalIgnoreCase);
            var remoteFilesMap = remoteFiles.Where(f => !ShouldIgnore(f.FullName))
                .ToDictionary(f => f.Name, StringComparer.OrdinalIgnoreCase);

            // Only yield files that actually need syncing. The identity check is now
            // a pure in-memory comparison of already-fetched metadata — zero I/O.
            foreach (var kvp in localFilesMap)
            {
                var fileName = kvp.Key;
                var local = kvp.Value;

                if (!remoteFilesMap.TryGetValue(fileName, out var remote) || !IsIdentical(local, remote))
                {
                    var rPath = remote?.FullName ?? Path.Combine(currentRemote, fileName);
                    yield return new SyncTask(local.FullName, rPath, SyncAction.Upload);
                    filesSinceCheckpoint++;
                }
            }

            // Delete remote files that no longer exist locally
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

            var localDirsMap = localDirs.Where(d => !ShouldIgnore(d.FullName))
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
                    yield return new SyncTask(lDir, rDir, SyncAction.Upload);
                }

                stack.Push((lDir, rDir));
            }

            foreach (var kvp in remoteDirsMap)
            {
                var dirName = kvp.Key;
                var rDir = kvp.Value.FullName;
                if (!localDirsMap.ContainsKey(dirName))
                {
                    yield return new SyncTask(Path.Combine(currentLocal, dirName), rDir, SyncAction.Delete);
                }
            }

            // Mark this directory as fully processed
            processedDirs.Add(currentLocal);

            // Checkpoint every 1000 files
            if (filesSinceCheckpoint >= 1000)
            {
                onCheckpoint(processedDirs);
                filesSinceCheckpoint = 0;
            }
        }
    }

    // Pure in-memory comparison of metadata that was already fetched by the bulk
    // DirectoryInfo enumeration — no filesystem or network access happens here.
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

    private bool ShouldIgnore(string path)
    {
        return SteadySync.Security.IgnoreHelper.ShouldIgnore(path, _ignore);
    }
}
