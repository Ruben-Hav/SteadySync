using System.Security.Cryptography;
using System.Runtime.InteropServices;
using System.Text;

namespace SteadySync;

internal static class Program
{
    private static async Task<int> Main(string[] args)
    {
        try
        {
            var background = Has(args, "--background") || Has(args, "--minimized");
            if (background)
            {
                // Detach only this process; hiding a shared console window would
                // also hide the terminal that launched SteadySync manually.
                WindowsNative.FreeConsole();
                if (WindowsNative.GetConsoleWindow() != IntPtr.Zero)
                    throw WindowsNative.LastError("Unable to detach the background console");
                Console.SetOut(TextWriter.Null);
                Console.SetError(TextWriter.Null);
            }

            if (Has(args, "--help") || Has(args, "-h") || Has(args, "/?"))
            {
                PrintHelp();
                return 0;
            }
            if (Has(args, "--self-test"))
            {
                return SelfTest.Run();
            }
            if (Has(args, "--open-id-probe"))
            {
                return OpenIdProbe(args);
            }
            if (Has(args, "--probe"))
            {
                return Probe(args);
            }

            var configPath = ResolveConfigPath(args);
            var config = Configuration.Load(configPath);

            var findJobIndex = Array.FindIndex(args, arg => arg.Equals("--find-job", StringComparison.OrdinalIgnoreCase));
            if (findJobIndex >= 0)
            {
                if (findJobIndex + 1 >= args.Length) throw new ArgumentException("--find-job requires a source key.");
                using var diagnosticStore = new StateStore(config.StateFile, readOnly: true);
                diagnosticStore.InitializeReadOnly();
                Console.WriteLine(diagnosticStore.GetJobDiagnostic(args[findJobIndex + 1]) ?? "Job not found.");
                return 0;
            }

            if (Has(args, "--check-config"))
            {
                Console.WriteLine($"Configuration is valid: {configPath}");
                foreach (var mapping in config.Mappings)
                {
                    Console.WriteLine($"  {mapping.Local} -> {mapping.Remote}");
                }
                Console.WriteLine($"  state: {config.StateFile}");
                Console.WriteLine($"  log: {config.LogFile}");
                return 0;
            }

            if (Has(args, "--status"))
            {
                using var statusStore = new StateStore(config.StateFile, readOnly: true);
                statusStore.InitializeReadOnly();
                PrintStatus(statusStore.GetStatus());
                return 0;
            }

            var mutexName = "SteadySync-" + Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(Path.GetFullPath(configPath))))[..20];
            using var mutex = new Mutex(true, mutexName, out var isFirstInstance);
            if (!isFirstInstance)
            {
                Console.Error.WriteLine("Another SteadySync process is already using this configuration.");
                return 3;
            }

            using var log = new Log(config.LogFile);
            using var store = new StateStore(config.StateFile, config: config);
            store.Initialize();
            using var engine = new SyncEngine(config, store, log);
            engine.Initialize();

            using var cancellation = new CancellationTokenSource();
            if (!background)
            {
                Console.CancelKeyPress += (_, eventArgs) =>
                {
                    eventArgs.Cancel = true;
                    cancellation.Cancel();
                };
            }

            var once = Has(args, "--once");
            using var tray = once ? null : new TrayStatusIcon(engine.ReadStatusSnapshot, log);
            tray?.Start();
            var launchMode = background ? "Running in background; console detached." : "Press Ctrl+C for a durable shutdown.";
            log.Info($"SteadySync 2.2.0 starting with {config.CopyWorkers} copy worker(s). {launchMode}");
            try
            {
                await engine.RunAsync(once, cancellation.Token);
            }
            catch (OperationCanceledException) when (cancellation.IsCancellationRequested)
            {
                log.Info("Shutdown requested; durable state is already committed.");
            }
            return 0;
        }
        catch (Exception exception)
        {
            Console.Error.WriteLine($"SteadySync failed: {exception.Message}");
            return 1;
        }
    }

    private static string ResolveConfigPath(string[] args)
    {
        for (var i = 0; i < args.Length; i++)
        {
            if (args[i].Equals("--config", StringComparison.OrdinalIgnoreCase))
            {
                if (i + 1 >= args.Length) throw new ArgumentException("--config requires a path.");
                return Path.GetFullPath(args[i + 1]);
            }
        }

        var current = Path.Combine(Environment.CurrentDirectory, "config.toml");
        if (File.Exists(current)) return current;
        var executableDirectory = Environment.ProcessPath is null ? null : Path.GetDirectoryName(Environment.ProcessPath);
        var executable = executableDirectory is null ? null : Path.Combine(executableDirectory, "config.toml");
        if (executable is not null && File.Exists(executable)) return executable;
        var parent = executableDirectory is null ? null : Directory.GetParent(executableDirectory)?.FullName;
        var parentConfig = parent is null ? null : Path.Combine(parent, "config.toml");
        if (parentConfig is not null && File.Exists(parentConfig)) return parentConfig;
        throw new FileNotFoundException("No config.toml was found. Run from its directory or pass --config <path>.");
    }

    private static bool Has(string[] args, string value) => args.Any(arg => arg.Equals(value, StringComparison.OrdinalIgnoreCase));

    private static void PrintStatus(IReadOnlyList<VolumeStatus> statuses)
    {
        if (statuses.Count == 0)
        {
            Console.WriteLine("No SteadySync volume state exists yet.");
            return;
        }

        foreach (var status in statuses)
        {
            Console.WriteLine($"{status.LocalRoot} -> {status.RemoteRoot}");
            Console.WriteLine($"  baseline: {status.BaselineState}, MFT cursor: {status.MftCursor}");
            Console.WriteLine($"  journal USN: {status.NextUsn}, gap: {status.JournalGap}");
            Console.WriteLine($"  pending: {status.Pending}, retrying: {status.Retrying}, failed jobs: {status.Failed}");
            Console.WriteLine($"  copied: {status.CopiedFiles} files / {FormatBytes(status.CopiedBytes)}");
            Console.WriteLine($"  locked skipped: {status.SkippedLocked}, terminal failures: {status.FailedFiles}");
            if (status.LastError is not null) Console.WriteLine($"  last error: {status.LastError}");
            Console.WriteLine($"  updated: {status.UpdatedUtc}");
        }
    }

    private static string FormatBytes(long bytes)
    {
        string[] units = ["B", "KiB", "MiB", "GiB", "TiB"];
        var value = (double)bytes;
        var unit = 0;
        while (value >= 1024 && unit < units.Length - 1)
        {
            value /= 1024;
            unit++;
        }
        return $"{value:0.##} {units[unit]}";
    }

    private static void PrintHelp()
    {
        Console.WriteLine(
            """
            SteadySync 2.2.0 - restart-safe, eventually consistent NTFS-to-NAS backup

            Usage:
              SteadySync.exe [--config <path>] [--once | --background]
              SteadySync.exe [--config <path>] --status
              SteadySync.exe [--config <path>] --check-config
              SteadySync.exe --probe [C:\]
              SteadySync.exe --self-test
              SteadySync.exe --help

            The default mode runs continuously. Baseline MFT enumeration, USN journal
            position, pending work, retries, and partial file offsets survive restarts.

            --background detaches the console and keeps the tray icon and file log.
            --minimized is supported as an alias for existing startup tasks.

            Run as administrator so SteadySync can read NTFS journals and enable backup
            privileges. Destination deletions are intentionally disabled in this build.
            """);
    }

    private static int Probe(string[] args)
    {
        var index = Array.FindIndex(args, arg => arg.Equals("--probe", StringComparison.OrdinalIgnoreCase));
        var root = index >= 0 && index + 1 < args.Length && !args[index + 1].StartsWith('-')
            ? args[index + 1]
            : "C:\\";
        WindowsNative.TryEnableBackupPrivilege(out var privilegeError);
        if (privilegeError is not null) Console.WriteLine($"Backup privilege: {privilegeError}");
        using var volume = new NtfsVolume(root);
        var journal = volume.QueryJournal();
        var batch = volume.EnumerateMft(0);
        Console.WriteLine($"Root: {volume.Root}");
        Console.WriteLine($"Filesystem: {volume.FileSystem}; serial: {volume.SerialNumber}");
        Console.WriteLine($"Journal: {journal.JournalId}; first USN: {journal.FirstUsn}; next USN: {journal.NextUsn}");
        Console.WriteLine($"First MFT batch: {batch.Entries.Count} records; next cursor: {batch.NextCursor}; completed: {batch.Completed}");
        return 0;
    }

    private static int OpenIdProbe(string[] args)
    {
        var index = Array.FindIndex(args, arg => arg.Equals("--open-id-probe", StringComparison.OrdinalIgnoreCase));
        if (index < 0 || index + 2 >= args.Length) throw new ArgumentException("--open-id-probe requires a hint path and hexadecimal file ID.");
        var hintPath = Path.GetFullPath(args[index + 1]);
        if (!ulong.TryParse(args[index + 2], System.Globalization.NumberStyles.HexNumber, null, out var fileId))
        {
            throw new ArgumentException("The file ID must be hexadecimal.");
        }

        using var hint = WindowsNative.CreateFileW(
            hintPath,
            WindowsNative.GenericRead,
            WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete,
            IntPtr.Zero,
            WindowsNative.OpenExisting,
            WindowsNative.FileFlagBackupSemantics,
            IntPtr.Zero);
        if (hint.IsInvalid) throw WindowsNative.LastError($"Unable to open probe hint {hintPath}");

        foreach (var type in new[] { WindowsNative.FileIdType.FileId, WindowsNative.FileIdType.ExtendedFileId })
        {
            foreach (var size in new uint[] { 24, 16 })
            {
                foreach (var flags in new uint[] { WindowsNative.FileFlagBackupSemantics, 0 })
                {
                    var descriptor = new WindowsNative.FileIdDescriptor
                    {
                        Size = size,
                        Type = type,
                        FileId = unchecked((long)fileId)
                    };
                    using var opened = WindowsNative.OpenFileById(
                        hint,
                        ref descriptor,
                        0,
                        WindowsNative.ShareRead | WindowsNative.ShareWrite | WindowsNative.ShareDelete,
                        IntPtr.Zero,
                        flags);
                    var error = opened.IsInvalid ? System.Runtime.InteropServices.Marshal.GetLastWin32Error() : 0;
                    var path = opened.IsInvalid ? null : NtfsVolume.GetPath(opened);
                    Console.WriteLine($"type={type}, size={size}, flags=0x{flags:X8}: error={error}, path={path}");
                }
            }
        }
        return 0;
    }
}

internal static class SelfTest
{
    public static int Run()
    {
        var root = Path.Combine(Path.GetTempPath(), "SteadySync-self-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root);
        try
        {
            if (Marshal.SizeOf<WindowsNative.MftEnumData>() != 24) throw new InvalidOperationException("MFT_ENUM_DATA layout is invalid.");
            if (Marshal.SizeOf<WindowsNative.ReadUsnJournalData>() != 40) throw new InvalidOperationException("READ_USN_JOURNAL_DATA layout is invalid.");
            if (Marshal.SizeOf<WindowsNative.FileIdDescriptor>() != 24) throw new InvalidOperationException("FILE_ID_DESCRIPTOR layout is invalid.");
            if (CopyProcessor.GetRelativePath("C:\\", "C:\\Windows\\example.txt") != "Windows\\example.txt")
            {
                throw new InvalidOperationException("Drive-root containment is invalid.");
            }

            var statePath = Path.Combine(root, "state.db");
            var mapping = new MappingConfig("C:\\", Path.Combine(root, "remote") + Path.DirectorySeparatorChar);
            using (var store = new StateStore(statePath))
            {
                store.Initialize();
                var volume = store.EnsureVolume(mapping, "TEST0001", "NTFS", new JournalInfo(7, 0, 100, 0, 1024));
                var entry = new DiscoveredEntry("F:0000000000000042", "0000000000000042", 10, JobKind.File, null, (int)JobPriority.Baseline);
                store.PersistMftBatch(volume.Id, new MftBatch(43, [entry], false), false);
                if (store.GetActiveJobCount(volume.Id) != 1) throw new InvalidOperationException("Job persistence failed.");
                var job = store.ClaimNextJob(volume.Id) ?? throw new InvalidOperationException("Job claim failed.");
                store.RetryJob(job.Id, "test", TimeSpan.Zero);
                _ = store.ClaimNextJob(volume.Id) ?? throw new InvalidOperationException("Retry claim failed.");
                store.PersistJournalBatch(volume.Id, 7, new JournalBatch(120, [], false));
            }

            using (var reopened = new StateStore(statePath))
            {
                reopened.Initialize();
                var volume = reopened.GetVolumes().Single();
                if (volume.MftCursor != 43 || volume.NextUsn != 120) throw new InvalidOperationException("Cursor persistence failed.");
                var job = reopened.ClaimNextJob(volume.Id) ?? throw new InvalidOperationException("Restart recovery failed.");
                reopened.CompleteJob(job.Id, volume.Id, 123, true);
                reopened.FlushCompletions();
                if (reopened.GetActiveJobCount(volume.Id) != 0) throw new InvalidOperationException("Job completion failed.");
                var status = reopened.GetStatus().Single();
                if (status.CopiedFiles != 1 || status.CopiedBytes != 123) throw new InvalidOperationException("Statistics persistence failed.");
            }

            PerformanceSelfTest.RunAsync(root).GetAwaiter().GetResult();
            Console.WriteLine("SteadySync self-test passed.");
            return 0;
        }
        catch (Exception exception)
        {
            Console.Error.WriteLine($"SteadySync self-test failed: {exception}");
            return 1;
        }
        finally
        {
            try
            {
                var temporaryRoot = Path.TrimEndingDirectorySeparator(Path.GetFullPath(Path.GetTempPath())) + Path.DirectorySeparatorChar;
                if (Path.GetFullPath(root).StartsWith(temporaryRoot, StringComparison.OrdinalIgnoreCase)) Directory.Delete(root, true);
            }
            catch { }
        }
    }
}
