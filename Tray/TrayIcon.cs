using System;
using System.Diagnostics;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using H.NotifyIcon;
using Microsoft.Win32;

namespace SteadySync.Tray;

public class TrayIcon : IDisposable
{
    private TaskbarIcon? _taskbarIcon;
    private MenuItem? _statusMenuItem;
    private MenuItem? _pauseMenuItem;
    private MenuItem? _scanStatusMenuItem;
    
    private readonly string _logPath;
    private readonly string _configPath;
    private readonly Action _onExit;
    private readonly Action _onReloadConfig;
    
    public bool IsPaused { get; private set; }

    public TrayIcon(string logPath, string configPath, Action onExit, Action onReloadConfig)
    {
        _logPath = logPath;
        _configPath = configPath;
        _onExit = onExit;
        _onReloadConfig = onReloadConfig;
    }

    public void Initialize()
    {
        _taskbarIcon = new TaskbarIcon
        {
            Icon = System.Drawing.SystemIcons.Information,
            ToolTipText = "SteadySync",
            Visibility = Visibility.Visible
        };
        _taskbarIcon.ForceCreate();

        var contextMenu = new ContextMenu();

        _statusMenuItem = new MenuItem { Header = "● Status: Initializing...", IsEnabled = false, Width = 280 };
        contextMenu.Items.Add(_statusMenuItem);
        _scanStatusMenuItem = new MenuItem { Header = "○ Scanning — Initializing...", IsEnabled = false, Width = 280 };
        contextMenu.Items.Add(_scanStatusMenuItem);
        contextMenu.Items.Add(new Separator());

        var openLogItem = new MenuItem { Header = "Open log file" };
        openLogItem.Click += (s, e) => OpenFile(_logPath);
        contextMenu.Items.Add(openLogItem);

        var openConfigItem = new MenuItem { Header = "Open config file" };
        openConfigItem.Click += (s, e) => OpenFile(_configPath);
        contextMenu.Items.Add(openConfigItem);

        var reloadItem = new MenuItem { Header = "Reload config" };
        reloadItem.Click += (s, e) => _onReloadConfig();
        contextMenu.Items.Add(reloadItem);

        _pauseMenuItem = new MenuItem { Header = "Pause" };
        _pauseMenuItem.Click += (s, e) => TogglePause();
        contextMenu.Items.Add(_pauseMenuItem);

        contextMenu.Items.Add(new Separator());

        var exitItem = new MenuItem { Header = "Exit" };
        exitItem.Click += (s, e) => _onExit();
        contextMenu.Items.Add(exitItem);

        _taskbarIcon.ContextMenu = contextMenu;
        
        SetStartupRegistry();
    }

    public void UpdateStatus(string lastSyncedFile, int totalSynced)
    {
        System.Windows.Application.Current.Dispatcher.InvokeAsync(() =>
        {
            if (_statusMenuItem != null)
            {
                var fileName = Path.GetFileName(lastSyncedFile);
                if (fileName.Length > 25) fileName = fileName.Substring(0, 22) + "...";
                _statusMenuItem.Header = $"● Syncing ({totalSynced}) — {fileName}";
            }
        });
    }

    public void UpdateScanningStatus(string folder)
    {
        System.Windows.Application.Current.Dispatcher.InvokeAsync(() =>
        {
            if (_scanStatusMenuItem != null)
            {
                var folderName = Path.GetFileName(folder);
                if (string.IsNullOrEmpty(folderName)) folderName = folder;
                if (folderName.Length > 25) folderName = folderName.Substring(0, 22) + "...";
                _scanStatusMenuItem.Header = $"○ Scanning — {folderName}";
            }
        });
    }

    private void TogglePause()
    {
        IsPaused = !IsPaused;
        if (_pauseMenuItem != null)
        {
            _pauseMenuItem.Header = IsPaused ? "Resume" : "Pause";
        }
        
        if (_statusMenuItem != null && IsPaused)
        {
            _statusMenuItem.Header = "● Paused";
        }
    }

    private void OpenFile(string path)
    {
        if (File.Exists(path))
        {
            Process.Start(new ProcessStartInfo(path) { UseShellExecute = true });
        }
    }

    private void SetStartupRegistry()
    {
        try
        {
            using var key = Registry.CurrentUser.OpenSubKey(@"Software\Microsoft\Windows\CurrentVersion\Run", writable: true);
            var exePath = Process.GetCurrentProcess().MainModule?.FileName;
            if (exePath != null)
            {
                key?.SetValue("SteadySync", $"\"{exePath}\" --minimized");
            }
        }
        catch { /* Ignore registry errors */ }
    }

    public void Dispose()
    {
        _taskbarIcon?.Dispose();
    }
}
