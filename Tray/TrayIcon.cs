using System;
using System.Diagnostics;
using System.IO;
using System.Windows.Forms;
using Microsoft.Win32;

namespace SteadySync.Tray;

public class TrayIcon : IDisposable
{
    private NotifyIcon? _notifyIcon;
    private ContextMenuStrip? _menu;
    private ToolStripMenuItem? _statusMenuItem;
    private ToolStripMenuItem? _scanStatusMenuItem;
    private ToolStripMenuItem? _pauseMenuItem;

    private readonly string _logPath;
    private readonly string _configPath;
    private readonly Action _onExit;
    private readonly Action _onReloadConfig;

    public bool IsPaused { get; private set; }

    // Status is kept as plain fields and rendered into the menu only when the user
    // actually opens it (ContextMenuStrip.Opening fires on the UI thread). Background
    // workers and the crawler just write these fields under a lock — no per-file UI
    // marshaling and no perpetual refresh timer, which keeps idle CPU at ~zero.
    private readonly object _statusLock = new();
    private string _lastSyncedFile = string.Empty;
    private int _totalSynced;
    private string _scanningFolder = "Initializing...";

    // Used to show an on-demand files/sec rate measured since the menu last opened.
    private int _lastSampleTotal;
    private DateTime _lastSampleTime = DateTime.UtcNow;

    public TrayIcon(string logPath, string configPath, Action onExit, Action onReloadConfig)
    {
        _logPath = logPath;
        _configPath = configPath;
        _onExit = onExit;
        _onReloadConfig = onReloadConfig;
    }

    public void Initialize()
    {
        _menu = new ContextMenuStrip();

        _statusMenuItem = new ToolStripMenuItem("● Status: Initializing...") { Enabled = false };
        _scanStatusMenuItem = new ToolStripMenuItem("○ Scanning — Initializing...") { Enabled = false };
        _menu.Items.Add(_statusMenuItem);
        _menu.Items.Add(_scanStatusMenuItem);
        _menu.Items.Add(new ToolStripSeparator());

        var openLogItem = new ToolStripMenuItem("Open log file");
        openLogItem.Click += (s, e) => OpenFile(_logPath);
        _menu.Items.Add(openLogItem);

        var openConfigItem = new ToolStripMenuItem("Open config file");
        openConfigItem.Click += (s, e) => OpenFile(_configPath);
        _menu.Items.Add(openConfigItem);

        var reloadItem = new ToolStripMenuItem("Reload config");
        reloadItem.Click += (s, e) => _onReloadConfig();
        _menu.Items.Add(reloadItem);

        _pauseMenuItem = new ToolStripMenuItem("Pause");
        _pauseMenuItem.Click += (s, e) => TogglePause();
        _menu.Items.Add(_pauseMenuItem);

        _menu.Items.Add(new ToolStripSeparator());

        var exitItem = new ToolStripMenuItem("Exit");
        exitItem.Click += (s, e) => _onExit();
        _menu.Items.Add(exitItem);

        // Refresh the status labels only at the moment the menu is opened.
        _menu.Opening += (s, e) => RenderStatus();

        _notifyIcon = new NotifyIcon
        {
            Icon = System.Drawing.SystemIcons.Information,
            Text = "SteadySync",
            Visible = true,
            ContextMenuStrip = _menu
        };

        SetStartupTask();
    }

    // Called from any thread — cheap field writes only.
    public void UpdateStatus(string? lastSyncedFile, int totalSynced)
    {
        lock (_statusLock)
        {
            if (lastSyncedFile != null) _lastSyncedFile = lastSyncedFile;
            _totalSynced = totalSynced;
        }
    }

    // Called from any thread — cheap field write only.
    public void UpdateScanningStatus(string folder)
    {
        lock (_statusLock)
        {
            _scanningFolder = folder;
        }
    }

    // Runs on the UI thread via the menu's Opening event.
    private void RenderStatus()
    {
        string file;
        int total;
        string folder;
        int filesPerSecond;

        lock (_statusLock)
        {
            file = _lastSyncedFile;
            total = _totalSynced;
            folder = _scanningFolder;

            var now = DateTime.UtcNow;
            var elapsed = (now - _lastSampleTime).TotalSeconds;
            filesPerSecond = elapsed > 0.5 ? (int)Math.Round((total - _lastSampleTotal) / elapsed) : 0;
            _lastSampleTotal = total;
            _lastSampleTime = now;
        }

        if (_statusMenuItem != null)
        {
            if (IsPaused)
            {
                _statusMenuItem.Text = "● Paused";
            }
            else
            {
                var shortFile = Shorten(Path.GetFileName(file));
                if (string.IsNullOrEmpty(shortFile)) shortFile = Shorten(file);
                var speed = filesPerSecond > 0 ? $" | {filesPerSecond}/s" : "";
                _statusMenuItem.Text = $"● Syncing ({total}{speed}) — {shortFile}";
            }
        }

        if (_scanStatusMenuItem != null)
        {
            var folderName = Path.GetFileName(folder);
            if (string.IsNullOrEmpty(folderName)) folderName = folder;
            _scanStatusMenuItem.Text = $"○ Scanning — {Shorten(folderName)}";
        }
    }

    private static string Shorten(string s)
    {
        if (string.IsNullOrEmpty(s)) return string.Empty;
        return s.Length > 30 ? s.Substring(0, 27) + "..." : s;
    }

    private void TogglePause()
    {
        IsPaused = !IsPaused;
        if (_pauseMenuItem != null)
            _pauseMenuItem.Text = IsPaused ? "Resume" : "Pause";
    }

    private void OpenFile(string path)
    {
        if (File.Exists(path))
        {
            Process.Start(new ProcessStartInfo(path) { UseShellExecute = true });
        }
    }

    private void SetStartupTask()
    {
        try
        {
            using (var key = Registry.CurrentUser.OpenSubKey(@"Software\Microsoft\Windows\CurrentVersion\Run", writable: true))
            {
                key?.DeleteValue("SteadySync", false);
            }

            var exePath = Process.GetCurrentProcess().MainModule?.FileName;
            if (exePath != null)
            {
                var psi = new ProcessStartInfo
                {
                    FileName = "schtasks",
                    Arguments = $"/create /tn \"SteadySync\" /tr \"\\\"{exePath}\\\" --minimized\" /sc onlogon /rl highest /f",
                    UseShellExecute = true,
                    CreateNoWindow = true,
                    WindowStyle = ProcessWindowStyle.Hidden
                };
                Process.Start(psi);
            }
        }
        catch { }
    }

    public void Dispose()
    {
        if (_notifyIcon != null)
        {
            _notifyIcon.Visible = false;
            _notifyIcon.Dispose();
            _notifyIcon = null;
        }
        _menu?.Dispose();
        _menu = null;
    }
}
