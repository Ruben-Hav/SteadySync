using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Threading;
using System.Runtime.InteropServices;
using System.Threading.Tasks;
using System.Windows;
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

    [DllImport("kernel32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetProcessWorkingSetSize(IntPtr process, UIntPtr minimumWorkingSetSize, UIntPtr maximumWorkingSetSize);

    private static void FlushMemory()
    {
        GC.Collect();
        GC.WaitForPendingFinalizers();
        try
        {
            SetProcessWorkingSetSize(Process.GetCurrentProcess().Handle, unchecked((UIntPtr)(long)-1), unchecked((UIntPtr)(long)-1));
        }
        catch { }
    }

    [STAThread]
    public static void Main(string[] args)
    {
        Process.GetCurrentProcess().PriorityClass = ProcessPriorityClass.BelowNormal;

        var appData = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "SteadySync");
        Directory.CreateDirectory(appData);

        var configPath = Path.Combine(appData, "config.toml");
        var statePath = Path.Combine(appData, "state.json");

        AppConfig config;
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

                [[mappings]]
                local = "C:\\Users\\YourName\\Documents"
                remote = "\\\\nas\\backup\\documents"
                
                [ignore]
                file_patterns = ["*.tmp", "*.lock", "desktop.ini", "thumbs.db"]
                directories = [".git", "node_modules", "$RECYCLE.BIN"]
                """;
                File.WriteAllText(configPath, defaultConfig);
            }
            config = ConfigLoader.Load(configPath);
        }
        catch (Exception ex)
        {
            System.Windows.MessageBox.Show($"Failed to load config: {ex.Message}", "SteadySync Error", MessageBoxButton.OK, MessageBoxImage.Error);
            return;
        }

        var logger = new SilentLogger(config.Settings.LogFile);
        var stateManager = new StateManager(statePath);
        var state = stateManager.Load();
        
        var uploader = new SmbUploader(logger.Log);
        var bandwidthThrottle = new TokenBucket(config.Settings.MaxMegabytesPerSecond * 1024 * 1024);
        var crawlerThrottle = new TokenBucket(config.Settings.MaxFilesPerSecond);
        var queue = new UploadQueue();
        var crawler = new UnifiedCrawler(config.Ignore);

        var wpfApp = new System.Windows.Application { ShutdownMode = ShutdownMode.OnExplicitShutdown };
        TrayIcon trayIcon = null!;
        var cts = new CancellationTokenSource();

        wpfApp.Startup += (s, e) =>
        {
            var watchers = new List<FileChangeWatcher>();
            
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
                            var watcher = new FileChangeWatcher(mapping.Local, queue, logger.Log);
                            watcher.Start();
                            watchers.Add(watcher);
                        }
                    }

                    config.Mappings = newConfig.Mappings;
                    config.Ignore = newConfig.Ignore;
                    config.Settings = newConfig.Settings;
                }
                catch { }
            };

            trayIcon = new TrayIcon(config.Settings.LogFile, configPath, () => 
            {
                cts.Cancel();
                wpfApp.Shutdown();
            }, reloadConfig);
            trayIcon.Initialize();

            foreach (var mapping in config.Mappings)
            {
                if (Directory.Exists(mapping.Local))
                {
                    if (!FingerprintManager.VerifyOrInitialize(mapping.Local, mapping.Remote))
                    {
                        trayIcon.UpdateScanningStatus("LOCKED: Mismatched Drive");
                        continue;
                    }
                    var watcher = new FileChangeWatcher(mapping.Local, queue, logger.Log);
                    watcher.Start();
                    watchers.Add(watcher);
                }
            }

            _ = Task.Run(() => UploadWorkerAsync(queue, bandwidthThrottle, uploader, stateManager, config, trayIcon, cts.Token));
            _ = Task.Run(() => CrawlerLoopAsync(crawler, queue, crawlerThrottle, config, trayIcon, cts.Token));
        };

        wpfApp.Run();
    }

    private static async Task UploadWorkerAsync(
        UploadQueue queue, 
        TokenBucket throttle, 
        SmbUploader uploader, 
        StateManager stateManager, 
        AppConfig config,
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

                var mapping = config.Mappings.FirstOrDefault(m => task.LocalPath.StartsWith(m.Local, StringComparison.OrdinalIgnoreCase));
                if (mapping != null)
                {
                    var relative = Path.GetRelativePath(mapping.Local, task.LocalPath);
                    var remotePath = task.RemotePath ?? Path.Combine(mapping.Remote, relative);

                    if (task.Action == SyncAction.Upload)
                    {
                        if (File.Exists(task.LocalPath))
                        {
                            await uploader.UploadAsync(task.LocalPath, remotePath, throttle);
                            stateManager.Save(task.LocalPath);
                            Interlocked.Increment(ref _totalSynced);
                            trayIcon.UpdateStatus(task.LocalPath, _totalSynced);
                        }
                        else if (Directory.Exists(task.LocalPath))
                        {
                            Directory.CreateDirectory(remotePath);
                            
                            var dirInfo = new DirectoryInfo(task.LocalPath);
                            Directory.SetCreationTimeUtc(remotePath, dirInfo.CreationTimeUtc);
                            Directory.SetLastWriteTimeUtc(remotePath, dirInfo.LastWriteTimeUtc);
                            Directory.SetLastAccessTimeUtc(remotePath, dirInfo.LastAccessTimeUtc);

                            stateManager.Save(task.LocalPath);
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
        AppConfig config, 
        TrayIcon trayIcon,
        CancellationToken cancellationToken)
    {
        while (!cancellationToken.IsCancellationRequested)
        {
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

                await foreach (var task in crawler.CrawlAsync(mapping.Local, mapping.Remote, trayIcon.UpdateScanningStatus, cancellationToken))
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
            
            trayIcon.UpdateScanningStatus("Restarting Sweep...");
            FlushMemory();
            await Task.Delay(1000, cancellationToken); 
        }
    }
}
