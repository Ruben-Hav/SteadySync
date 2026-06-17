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

            string[] localFiles = Array.Empty<string>();
            string[] localDirs = Array.Empty<string>();
            try
            {
                if (Directory.Exists(currentLocal))
                {
                    localFiles = Directory.GetFiles(currentLocal);
                    localDirs = Directory.GetDirectories(currentLocal);
                }
            }
            catch (UnauthorizedAccessException) { }

            string[] remoteFiles = Array.Empty<string>();
            string[] remoteDirs = Array.Empty<string>();
            try
            {
                if (Directory.Exists(currentRemote))
                {
                    remoteFiles = Directory.GetFiles(currentRemote);
                    remoteDirs = Directory.GetDirectories(currentRemote);
                }
            }
            catch { }

            var localFilesMap = localFiles.Where(f => !ShouldIgnore(f)).ToDictionary(Path.GetFileName, StringComparer.OrdinalIgnoreCase);
            var remoteFilesMap = remoteFiles.Where(f => !ShouldIgnore(f)).ToDictionary(Path.GetFileName, StringComparer.OrdinalIgnoreCase);

            // Only yield files that actually need syncing (identity check inline)
            foreach (var kvp in localFilesMap)
            {
                var fileName = kvp.Key;
                var lPath = kvp.Value;
                var rPath = Path.Combine(currentRemote, fileName!);

                if (!IsIdentical(lPath, rPath))
                {
                    yield return new SyncTask(lPath, rPath, SyncAction.Upload);
                    filesSinceCheckpoint++;
                }
            }

            // Delete remote files that no longer exist locally
            foreach (var kvp in remoteFilesMap)
            {
                var fileName = kvp.Key;
                var rPath = kvp.Value;
                
                if (!localFilesMap.ContainsKey(fileName!))
                {
                    yield return new SyncTask(Path.Combine(currentLocal, fileName!), rPath, SyncAction.Delete);
                    filesSinceCheckpoint++;
                }
            }

            var localDirsMap = localDirs.Where(d => !ShouldIgnore(d)).ToDictionary(Path.GetFileName, StringComparer.OrdinalIgnoreCase);
            var remoteDirsMap = remoteDirs.Where(d => !ShouldIgnore(d)).ToDictionary(Path.GetFileName, StringComparer.OrdinalIgnoreCase);

            foreach (var kvp in localDirsMap)
            {
                var dirName = kvp.Key;
                var lDir = kvp.Value;
                var rDir = Path.Combine(currentRemote, dirName!);

                if (!remoteDirsMap.ContainsKey(dirName!))
                {
                    yield return new SyncTask(lDir, rDir, SyncAction.Upload);
                }

                stack.Push((lDir, rDir));
            }

            foreach (var kvp in remoteDirsMap)
            {
                var dirName = kvp.Key;
                var rDir = kvp.Value;
                if (!localDirsMap.ContainsKey(dirName!))
                {
                    yield return new SyncTask(Path.Combine(currentLocal, dirName!), rDir, SyncAction.Delete);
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

    private bool IsIdentical(string localPath, string remotePath)
    {
        try
        {
            if (!File.Exists(remotePath)) return false;

            var li = new FileInfo(localPath);
            var ri = new FileInfo(remotePath);

            return li.Length == ri.Length && li.LastWriteTimeUtc == ri.LastWriteTimeUtc;
        }
        catch
        {
            return false; // if we can't check, assume not identical and re-sync
        }
    }

    private bool ShouldIgnore(string path)
    {
        return SteadySync.Security.IgnoreHelper.ShouldIgnore(path, _ignore);
    }
}
