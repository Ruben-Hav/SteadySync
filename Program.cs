using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Forms;
using SteadySync.Config;
using SteadySync.Crawler;
using SteadySync.Logging;
using SteadySync.Queue;
using SteadySync.State;
using SteadySync.Throttle;
using SteadySync.Tray;
using SteadySync.Uploader;
using SteadySync.Watcher;
using SteadySync.Security;

namespace SteadySync;

public class Program
{
    private static int _totalSynced = 0;
    private static AppConfig _config = null!;
    private static readonly object _configLock = new();

    private static AppConfig GetConfig()
    {
        lock (_configLock) { return _config; }
    }

    private static void SetConfig(AppConfig config)
    {
        lock (_configLock) { _config = config; }
    }

    // Resolve which mapping a local path belongs to. Matching is done on directory
    // boundaries (not a raw StartsWith, which would let "C:\Data" capture
    // "C:\DataBackup\..."), and the most specific (longest) root wins so that nested
    // mappings like C:\Users and C:\Users\Name route to the right remote.
    private static MappingConfig? ResolveMapping(AppConfig config, string localPath)
    {
        MappingConfig? best = null;
        int bestLen = -1;
        foreach (var m in config.Mappings)
        {
            if (IsUnderRoot(localPath, m.Local) && m.Local.Length > bestLen)
            {
                best = m;
                bestLen = m.Local.Length;
            }
        }
        return best;
    }

    private static bool IsUnderRoot(string path, string root)
    {
        if (string.IsNullOrEmpty(root)) return false;
        var normRoot = root.TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
        if (path.Equals(normRoot, StringComparison.OrdinalIgnoreCase)) return true;
        return path.StartsWith(normRoot + Path.DirectorySeparatorChar, StringComparison.OrdinalIgnoreCase)
            || path.StartsWith(normRoot + Path.AltDirectorySeparatorChar, StringComparison.OrdinalIgnoreCase);
    }

    [STAThread]
    public static void Main(string[] args)
    {
        // Must run before any control is created.
        Application.EnableVisualStyles();
        Application.SetCompatibleTextRenderingDefault(false);

        // Single-instance check
        using var mutex = new Mutex(true, "Global\\SteadySync_SingleInstance", out bool createdNew);
        if (!createdNew)
        {
            MessageBox.Show("SteadySync is already running.", "SteadySync", MessageBoxButtons.OK, MessageBoxIcon.Information);
            return;
        }

        Process.GetCurrentProcess().PriorityClass = ProcessPriorityClass.BelowNormal;

        var appData = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "SteadySync");
        SteadySync.Security.IgnoreHelper.AppDataFolder = appData;
        Directory.CreateDirectory(appData);

        var configPath = Path.Combine(appData, "config.toml");

        try
        {
            if (!File.Exists(configPath))
            {
                var defaultLogPath = Path.Combine(appData, "sync.log").Replace("\\", "\\\\");
                var defaultConfig = $"""
                [settings]
                max_megabytes_per_second = 0.0
                max_files_per_second = 100.0
                log_file = "{defaultLogPath}"
                # Number of concurrent upload workers draining the queue.
                max_parallel_uploads = 4
                # A changed file is only uploaded once it has been quiet for this
                # many seconds. Prevents thrashing on active log/cache files.
                watch_debounce_seconds = 300.0

                [[mappings]]
                local = "C:\\Users\\YourName\\Documents"
                remote = "\\\\nas\\backup\\documents"
                
                [ignore]
                file_patterns = ["*.tmp", "*.lock", "desktop.ini", "thumbs.db"]
                directories = [".git", "node_modules", "$RECYCLE.BIN"]
                """;
                File.WriteAllText(configPath, defaultConfig);
            }
            _config = ConfigLoader.Load(configPath);
        }
        catch (Exception ex)
        {
            MessageBox.Show($"Failed to load config: {ex.Message}", "SteadySync Error", MessageBoxButtons.OK, MessageBoxIcon.Error);
            return;
        }

        var logger = new SilentLogger(_config.Settings.LogFile);
        var stateManager = new StateManager(appData);
        
        var uploader = new SmbUploader(logger.Log);
        var bandwidthThrottle = new TokenBucket(_config.Settings.MaxMegabytesPerSecond * 1024 * 1024);
        var crawlerThrottle = new TokenBucket(_config.Settings.MaxFilesPerSecond);
        var queue = new UploadQueue();
        var crawler = new UnifiedCrawler(_config.Ignore);

        TrayIcon trayIcon = null!;
        var cts = new CancellationTokenSource();

        // Wire up the tray, watchers, and background workers, then hand control to the
        // WinForms message loop below. Scoped in a block to keep setup-only locals
        // (watchers/workerTasks) out of the surrounding method body.
        {
            var watchers = new List<FileChangeWatcher>();
            var workerTasks = new List<Task>();

            Action reloadConfig = () => 
            {
                try
                {
                    var newConfig = ConfigLoader.Load(configPath);
                    bandwidthThrottle.UpdateRate(newConfig.Settings.MaxMegabytesPerSecond * 1024 * 1024);
                    crawlerThrottle.UpdateRate(newConfig.Settings.MaxFilesPerSecond);
                    
                    foreach(var w in watchers) w.Dispose();
                    watchers.Clear();

                    foreach (var mapping in newConfig.Mappings)
                    {
                        if (Directory.Exists(mapping.Local))
                        {
                            if (!FingerprintManager.VerifyOrInitialize(mapping.Local, mapping.Remote))
                            {
                                trayIcon.UpdateScanningStatus("LOCKED: Mismatched Drive");
                                continue;
                            }
                            var watcher = new FileChangeWatcher(mapping.Local, queue, newConfig.Ignore, logger.Log,
                                TimeSpan.FromSeconds(newConfig.Settings.WatchDebounceSeconds));
                            watcher.Start();
                            watchers.Add(watcher);
                        }
                    }

                    SetConfig(newConfig);
                }
                catch { }
            };

            trayIcon = new TrayIcon(_config.Settings.LogFile, configPath, () =>
            {
                cts.Cancel();
                // Let in-flight uploads finish (cancellation only stops the queue
                // loops, not a copy already underway) so we don't abandon a transfer
                // mid-write. Capped so a huge file can't hang shutdown forever.
                try { Task.WhenAll(workerTasks).Wait(TimeSpan.FromSeconds(10)); } catch { }
                logger.Dispose();
                trayIcon.Dispose();
                Application.ExitThread();
            }, reloadConfig);
            trayIcon.Initialize();

            foreach (var mapping in _config.Mappings)
            {
                if (Directory.Exists(mapping.Local))
                {
                    if (!FingerprintManager.VerifyOrInitialize(mapping.Local, mapping.Remote))
                    {
                        trayIcon.UpdateScanningStatus("LOCKED: Mismatched Drive");
                        continue;
                    }
                    var watcher = new FileChangeWatcher(mapping.Local, queue, _config.Ignore, logger.Log,
                        TimeSpan.FromSeconds(_config.Settings.WatchDebounceSeconds));
                    watcher.Start();
                    watchers.Add(watcher);
                }
            }

            // Spin up a pool of upload workers so one large file (or a flood of tiny
            // ones) can't block the whole queue. They share the bandwidth throttle, so
            // the total network cap is still respected across all workers.
            int workerCount = Math.Max(1, _config.Settings.MaxParallelUploads);
            for (int i = 0; i < workerCount; i++)
            {
                workerTasks.Add(Task.Run(() => UploadWorkerAsync(queue, bandwidthThrottle, uploader, trayIcon, cts.Token)));
            }
            _ = Task.Run(() => CrawlerLoopAsync(crawler, queue, crawlerThrottle, stateManager, trayIcon, cts.Token));
        }

        Application.Run();
    }

    private static async Task UploadWorkerAsync(
        UploadQueue queue, 
        TokenBucket throttle, 
        SmbUploader uploader, 
        TrayIcon trayIcon,
        CancellationToken cancellationToken)
    {
        int fastConsecutive = 0;

        while (!cancellationToken.IsCancellationRequested)
        {
            if (trayIcon.IsPaused)
            {
                await Task.Delay(1000, cancellationToken);
                continue;
            }

            SyncTask? task = null;
            bool forceSlow = fastConsecutive >= 10;
            bool readFromFast = false;

            if (!forceSlow && queue.FastTrack.Reader.TryRead(out var fastTask))
            {
                task = fastTask;
                readFromFast = true;
            }
            else if (queue.SlowCrawl.Reader.TryRead(out var slowTask))
            {
                task = slowTask;
            }
            else if (forceSlow && queue.FastTrack.Reader.TryRead(out fastTask))
            {
                task = fastTask;
                readFromFast = true;
            }
            else
            {
                var fTask = queue.FastTrack.Reader.WaitToReadAsync(cancellationToken).AsTask();
                var sTask = queue.SlowCrawl.Reader.WaitToReadAsync(cancellationToken).AsTask();
                
                var completed = await Task.WhenAny(fTask, sTask);
                if (completed == fTask && await fTask)
                {
                    queue.FastTrack.Reader.TryRead(out task);
                    readFromFast = true;
                }
                else if (await sTask)
                {
                    queue.SlowCrawl.Reader.TryRead(out task);
                }
            }

            if (task != null)
            {
                if (readFromFast) fastConsecutive++;
                else fastConsecutive = 0;

                var config = GetConfig();
                var mapping = ResolveMapping(config, task.LocalPath);
                if (mapping != null)
                {
                    var relative = Path.GetRelativePath(mapping.Local, task.LocalPath);
                    var remotePath = task.RemotePath ?? Path.Combine(mapping.Remote, relative);

                    if (task.Action == SyncAction.Upload)
                    {
                        if (File.Exists(task.LocalPath))
                        {
                            await uploader.UploadAsync(task.LocalPath, remotePath, throttle, task.SkipRemoteCheck);
                            Interlocked.Increment(ref _totalSynced);
                            trayIcon.UpdateStatus(task.LocalPath, _totalSynced);
                        }
                        else if (Directory.Exists(task.LocalPath))
                        {
                            Directory.CreateDirectory(remotePath);
                            
                            try
                            {
                                var dirInfo = new DirectoryInfo(task.LocalPath);
                                Directory.SetCreationTimeUtc(remotePath, dirInfo.CreationTimeUtc);
                                Directory.SetLastWriteTimeUtc(remotePath, dirInfo.LastWriteTimeUtc);
                                Directory.SetLastAccessTimeUtc(remotePath, dirInfo.LastAccessTimeUtc);
                            }
                            catch { }

                            Interlocked.Increment(ref _totalSynced);
                            trayIcon.UpdateStatus(task.LocalPath, _totalSynced);
                        }
                    }
                    else if (task.Action == SyncAction.Delete)
                    {
                        await uploader.DeleteAsync(remotePath);
                        trayIcon.UpdateStatus("Deleted: " + Path.GetFileName(task.LocalPath), _totalSynced);
                    }
                }
            }
        }
    }

    private static async Task CrawlerLoopAsync(
        UnifiedCrawler crawler, 
        UploadQueue queue, 
        TokenBucket crawlerThrottle,
        StateManager stateManager,
        TrayIcon trayIcon,
        CancellationToken cancellationToken)
    {
        while (!cancellationToken.IsCancellationRequested)
        {
            // Directories finished by a previous, interrupted run — used to skip
            // re-scanning on resume. Empty after a normally-completed sweep.
            var resumeSet = stateManager.LoadCheckpoint();

            var config = GetConfig();
            bool didWork = false;

            foreach (var mapping in config.Mappings)
            {
                if (!Directory.Exists(mapping.Local)) continue;
                if (string.IsNullOrEmpty(mapping.Remote)) continue;

                if (!FingerprintManager.VerifyOrInitialize(mapping.Local, mapping.Remote))
                {
                    trayIcon.UpdateScanningStatus("LOCKED: Mismatched Drive");
                    continue;
                }

                Directory.CreateDirectory(mapping.Remote);
                didWork = true;

                await foreach (var task in crawler.CrawlAsync(
                    mapping.Local, mapping.Remote,
                    trayIcon.UpdateScanningStatus,
                    resumeSet,
                    dirs => stateManager.AppendCheckpoint(dirs),
                    cancellationToken))
                {
                    while (trayIcon.IsPaused && !cancellationToken.IsCancellationRequested)
                    {
                        await Task.Delay(1000, cancellationToken);
                    }

                    if (cancellationToken.IsCancellationRequested) break;

                    await crawlerThrottle.AcquireAsync(1.0);
                    await queue.SlowCrawl.Writer.WriteAsync(task, cancellationToken);
                }
            }

            // Full sweep completed — clear checkpoint so next sweep starts fresh.
            stateManager.ClearCheckpoint();

            // Back off between sweeps. A real sweep of a large drive already takes a
            // while, so a short pause is fine; but when nothing is syncable (drive
            // unplugged / all mappings locked) the sweep returns instantly, so we wait
            // much longer instead of busy-spinning and burning CPU every second.
            trayIcon.UpdateScanningStatus(didWork ? "Idle — sweep complete" : "Idle — nothing to sync");
            var backoff = didWork ? TimeSpan.FromSeconds(15) : TimeSpan.FromSeconds(60);
            await Task.Delay(backoff, cancellationToken);
        }
    }
}
