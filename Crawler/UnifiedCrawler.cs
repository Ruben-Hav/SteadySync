using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Threading;
using System.Threading.Tasks;
using SteadySync.Config;
using SteadySync.Queue;
using SteadySync.Tray;

namespace SteadySync.Crawler;

public class UnifiedCrawler
{
    private readonly IgnoreConfig _ignore;

    public UnifiedCrawler(IgnoreConfig ignore)
    {
        _ignore = ignore;
    }

    public async IAsyncEnumerable<SyncTask> CrawlAsync(string localBase, string remoteBase, Action<string> onFolderScan, [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        var stack = new Stack<(string Local, string Remote)>();
        stack.Push((localBase, remoteBase));

        while (stack.Count > 0)
        {
            if (cancellationToken.IsCancellationRequested) yield break;

            var (currentLocal, currentRemote) = stack.Pop();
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

            foreach (var kvp in localFilesMap)
            {
                var fileName = kvp.Key;
                var lPath = kvp.Value;
                var rPath = Path.Combine(currentRemote, fileName);

                yield return new SyncTask(lPath, rPath, SyncAction.Upload);
            }

            foreach (var kvp in remoteFilesMap)
            {
                var fileName = kvp.Key;
                var rPath = kvp.Value;
                
                if (!localFilesMap.ContainsKey(fileName))
                {
                    yield return new SyncTask(Path.Combine(currentLocal, fileName), rPath, SyncAction.Delete);
                }
            }

            var localDirsMap = localDirs.Where(d => !ShouldIgnore(d)).ToDictionary(Path.GetFileName, StringComparer.OrdinalIgnoreCase);
            var remoteDirsMap = remoteDirs.Where(d => !ShouldIgnore(d)).ToDictionary(Path.GetFileName, StringComparer.OrdinalIgnoreCase);

            foreach (var kvp in localDirsMap)
            {
                var dirName = kvp.Key;
                var lDir = kvp.Value;
                var rDir = Path.Combine(currentRemote, dirName);

                if (!remoteDirsMap.ContainsKey(dirName))
                {
                    yield return new SyncTask(lDir, rDir, SyncAction.Upload);
                }

                stack.Push((lDir, rDir));
            }

            foreach (var kvp in remoteDirsMap)
            {
                var dirName = kvp.Key;
                var rDir = kvp.Value;
                if (!localDirsMap.ContainsKey(dirName))
                {
                    yield return new SyncTask(Path.Combine(currentLocal, dirName), rDir, SyncAction.Delete);
                }
            }
        }
    }

    private bool ShouldIgnore(string path)
    {
        var name = Path.GetFileName(path);
        if (name.Equals(".steadysync_id", StringComparison.OrdinalIgnoreCase)) return true;
        
        foreach (var dir in _ignore.Directories)
        {
            if (path.Contains(Path.DirectorySeparatorChar + dir + Path.DirectorySeparatorChar) || path.EndsWith(Path.DirectorySeparatorChar + dir))
                return true;
        }

        foreach (var pattern in _ignore.FilePatterns)
        {
            if (MatchesPattern(name, pattern)) return true;
        }

        return false;
    }

    private bool MatchesPattern(string text, string pattern)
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
