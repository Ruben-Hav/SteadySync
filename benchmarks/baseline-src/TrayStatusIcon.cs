using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;

namespace SteadySync;

internal sealed class TrayStatusIcon : IDisposable
{
    private const uint NifMessage = 0x00000001;
    private const uint NifIcon = 0x00000002;
    private const uint NifTip = 0x00000004;
    private const uint NifShowTip = 0x00000080;
    private const uint NimAdd = 0x00000000;
    private const uint NimModify = 0x00000001;
    private const uint NimDelete = 0x00000002;
    private const uint NimSetVersion = 0x00000004;
    private const uint NotifyIconVersion4 = 4;

    private const uint WmDestroy = 0x0002;
    private const uint WmActivate = 0x0006;
    private const uint WmPaint = 0x000F;
    private const uint WmClose = 0x0010;
    private const uint WmEraseBackground = 0x0014;
    private const uint WmKeyDown = 0x0100;
    private const uint WmTimer = 0x0113;
    private const uint WmLeftButtonDown = 0x0201;
    private const uint WmLeftButtonUp = 0x0202;
    private const uint WmContextMenu = 0x007B;
    private const uint NinSelect = 0x0400;
    private const uint NinKeySelect = 0x0401;
    private const uint WmApp = 0x8000;
    private const uint TrayCallbackMessage = WmApp + 1;

    private const uint TimerId = 1;
    private const uint TimerIntervalMilliseconds = 5_000;
    private const uint WindowStylePopup = 0x80000000;
    private const uint WindowExStyleTopmost = 0x00000008;
    private const uint WindowExStyleToolWindow = 0x00000080;
    private const uint SetWindowPositionNoActivate = 0x0010;
    private const uint SetWindowPositionShowWindow = 0x0040;
    private const uint SetWindowPositionNoOwnerOrder = 0x0200;
    private const uint MonitorDefaultToNearest = 0x00000002;
    private const int ShowWindowHide = 0;
    private const int VirtualKeyEscape = 0x1B;
    private const int DwmUseImmersiveDarkMode = 20;
    private const int DwmWindowCornerPreference = 33;
    private const int DwmBorderColor = 34;
    private const int DwmCornerRound = 2;
    private const uint DwmColorNone = 0xFFFFFFFE;
    private const uint DrawTextFlags = 0x00000004 | 0x00000020 | 0x00000800 | 0x00008000;
    private const uint DarkBackground = 0x00242120;
    private const uint DarkHeader = 0x001D1A19;
    private const uint LightText = 0x00F4F3F1;
    private const uint SecondaryText = 0x00CCC8C6;
    private const uint AccentBlue = 0x00FAA560;
    private const int TransparentBackground = 1;
    private const int DefaultGuiFont = 17;
    private const int ClearTypeQuality = 5;
    private const int FontWeightNormal = 400;
    private const int FontWeightSemiBold = 600;
    private const int PopupWidthDip = 360;
    private const int HeaderHeightDip = 46;
    private const int RowHeightDip = 28;
    private const int BodyTopPaddingDip = 8;
    private const int BottomPaddingDip = 10;
    private const int IdiInformation = 32516;
    private const int IdcArrow = 32512;

    private static readonly IntPtr TopmostWindow = new(-1);
    private static readonly IntPtr PerMonitorAwareV2 = new(-4);

    private readonly string _statePath;
    private readonly Log _log;
    private readonly Thread _thread;
    private readonly ManualResetEventSlim _started = new(false);
    private readonly string _className = $"SteadySync.Tray.{Environment.ProcessId}";
    private WindowProcedure? _windowProcedure;
    private StateStore? _store;
    private NotifyIconData _iconData;
    private IntPtr _window;
    private IntPtr _statusWindow;
    private IntPtr _instance;
    private IntPtr _icon;
    private IntPtr _bodyFont;
    private IntPtr _headerFont;
    private uint _fontDpi;
    private uint _taskbarCreated;
    private bool _iconAdded;
    private bool _ownsIcon;
    private bool _disposed;
    private long _lastDurableBytes;
    private long _lastSampleTimestamp;
    private string[] _statusLines = ["SteadySync - starting"];

    public TrayStatusIcon(string statePath, Log log)
    {
        _statePath = statePath;
        _log = log;
        _thread = new Thread(ThreadMain)
        {
            IsBackground = true,
            Name = "SteadySync tray status"
        };
        _thread.SetApartmentState(ApartmentState.STA);
    }

    public void Start()
    {
        _thread.Start();
        if (!_started.Wait(TimeSpan.FromSeconds(5)))
        {
            _log.Warning("The tray status icon did not initialize within five seconds.");
        }
    }

    private void ThreadMain()
    {
        ushort atom = 0;
        var previousDpiContext = IntPtr.Zero;
        try
        {
            previousDpiContext = SetThreadDpiAwarenessContext(PerMonitorAwareV2);
            _instance = GetModuleHandleW(null);
            _icon = CreateTrayIcon();
            _ownsIcon = _icon != IntPtr.Zero;
            if (_icon == IntPtr.Zero)
            {
                _icon = LoadIconW(IntPtr.Zero, new IntPtr(IdiInformation));
            }
            _windowProcedure = WindowProc;
            var windowClass = new WindowClassEx
            {
                Size = (uint)Marshal.SizeOf<WindowClassEx>(),
                WindowProcedure = _windowProcedure,
                Instance = _instance,
                Icon = _icon,
                Cursor = LoadCursorW(IntPtr.Zero, new IntPtr(IdcArrow)),
                SmallIcon = _icon,
                ClassName = _className
            };
            atom = RegisterClassExW(ref windowClass);
            if (atom == 0)
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to register the tray window class.");
            }

            _taskbarCreated = RegisterWindowMessageW("TaskbarCreated");
            _window = CreateWindowExW(
                0, _className, "SteadySync tray status", 0,
                0, 0, 0, 0, IntPtr.Zero, IntPtr.Zero, _instance, IntPtr.Zero);
            if (_window == IntPtr.Zero)
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to create the tray status window.");
            }

            _store = new StateStore(_statePath, readOnly: true);
            _store.InitializeReadOnly();
            _iconData = new NotifyIconData
            {
                Size = (uint)Marshal.SizeOf<NotifyIconData>(),
                Window = _window,
                Id = 1,
                Flags = NifMessage | NifIcon | NifTip | NifShowTip,
                CallbackMessage = TrayCallbackMessage,
                Icon = _icon,
                Tip = "SteadySync: starting",
                Info = string.Empty,
                InfoTitle = string.Empty
            };
            RefreshStatus();
            AddIcon();
            if (SetTimer(_window, new UIntPtr(TimerId), TimerIntervalMilliseconds, IntPtr.Zero) == UIntPtr.Zero)
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to start the tray status timer.");
            }

            _log.Info("Tray status icon is ready.");
            _started.Set();
            while (GetMessageW(out var message, IntPtr.Zero, 0, 0) > 0)
            {
                TranslateMessage(ref message);
                DispatchMessageW(ref message);
            }
        }
        catch (Exception exception)
        {
            _log.Warning($"Tray status icon is unavailable: {exception.Message}");
            _started.Set();
        }
        finally
        {
            RemoveIcon();
            if (_ownsIcon && _icon != IntPtr.Zero)
            {
                DestroyIcon(_icon);
                _icon = IntPtr.Zero;
                _ownsIcon = false;
            }
            if (_statusWindow != IntPtr.Zero)
            {
                DestroyWindow(_statusWindow);
                _statusWindow = IntPtr.Zero;
            }
            ReleaseFonts();
            _store?.Dispose();
            _store = null;
            if (_window != IntPtr.Zero)
            {
                DestroyWindow(_window);
                _window = IntPtr.Zero;
            }
            if (atom != 0)
            {
                UnregisterClassW(_className, _instance);
            }
            if (previousDpiContext != IntPtr.Zero)
            {
                SetThreadDpiAwarenessContext(previousDpiContext);
            }
        }
    }

    private IntPtr WindowProc(IntPtr window, uint message, IntPtr wParam, IntPtr lParam)
    {
        if (window == _statusWindow)
        {
            return StatusWindowProc(window, message, wParam, lParam);
        }
        if (message == TrayCallbackMessage)
        {
            var notification = unchecked((uint)lParam.ToInt64()) & 0xFFFF;
            if (notification is WmLeftButtonUp or WmContextMenu or NinSelect or NinKeySelect)
            {
                ShowStatusPanel();
            }
            return IntPtr.Zero;
        }
        if (message == WmTimer && unchecked((uint)wParam.ToInt64()) == TimerId)
        {
            RefreshStatus();
            if (_statusWindow != IntPtr.Zero && IsWindowVisible(_statusWindow))
            {
                InvalidateRect(_statusWindow, IntPtr.Zero, false);
            }
            return IntPtr.Zero;
        }
        if (_taskbarCreated != 0 && message == _taskbarCreated)
        {
            _iconAdded = false;
            AddIcon();
            return IntPtr.Zero;
        }
        if (message == WmClose)
        {
            DestroyWindow(window);
            return IntPtr.Zero;
        }
        if (message == WmDestroy)
        {
            KillTimer(window, new UIntPtr(TimerId));
            RemoveIcon();
            if (_statusWindow != IntPtr.Zero)
            {
                DestroyWindow(_statusWindow);
            }
            PostQuitMessage(0);
            return IntPtr.Zero;
        }
        return DefWindowProcW(window, message, wParam, lParam);
    }

    private IntPtr StatusWindowProc(IntPtr window, uint message, IntPtr wParam, IntPtr lParam)
    {
        if (message == WmPaint)
        {
            PaintStatusPanel(window);
            return IntPtr.Zero;
        }
        if (message == WmEraseBackground)
        {
            return new IntPtr(1);
        }
        if (message == WmActivate && (wParam.ToInt64() & 0xFFFF) == 0)
        {
            ShowWindow(window, ShowWindowHide);
            return IntPtr.Zero;
        }
        if (message == WmLeftButtonDown)
        {
            ShowWindow(window, ShowWindowHide);
            return IntPtr.Zero;
        }
        if (message == WmKeyDown && wParam.ToInt32() == VirtualKeyEscape)
        {
            ShowWindow(window, ShowWindowHide);
            return IntPtr.Zero;
        }
        if (message == WmClose)
        {
            ShowWindow(window, ShowWindowHide);
            return IntPtr.Zero;
        }
        if (message == WmDestroy)
        {
            _statusWindow = IntPtr.Zero;
            return IntPtr.Zero;
        }
        return DefWindowProcW(window, message, wParam, lParam);
    }

    private void RefreshStatus()
    {
        if (_store is null) return;
        try
        {
            var statuses = _store.GetStatus();
            var copiedBytes = statuses.Sum(status => status.CopiedBytes);
            var durableBytes = copiedBytes + statuses.Sum(status => status.PartialBytes);
            var queued = statuses.Sum(status => status.Pending + status.Retrying);
            var now = Stopwatch.GetTimestamp();
            var bytesPerSecond = 0d;
            if (_lastSampleTimestamp != 0 && durableBytes >= _lastDurableBytes)
            {
                var elapsed = (now - _lastSampleTimestamp) / (double)Stopwatch.Frequency;
                if (elapsed > 0) bytesPerSecond = (durableBytes - _lastDurableBytes) / elapsed;
            }
            _lastDurableBytes = durableBytes;
            _lastSampleTimestamp = now;

            var activity = queued == 0 ? "up to date" : "running";
            var firstLine = bytesPerSecond >= 1024
                ? $"SteadySync: {activity} - {FormatRate(bytesPerSecond)}"
                : $"SteadySync: {activity}";
            var secondLine = $"{FormatBytes(copiedBytes)} copied - {queued:N0} queued";
            var volumeLine = string.Join(" - ", statuses.Select(status =>
            {
                var drive = Path.GetPathRoot(status.LocalRoot)?.TrimEnd(Path.DirectorySeparatorChar) ?? status.LocalRoot;
                return $"{drive} {status.Pending + status.Retrying:N0}";
            }));
            var tooltip = string.Join('\n', new[] { firstLine, secondLine, volumeLine }.Where(line => line.Length != 0));
            if (tooltip.Length > 127) tooltip = tooltip[..127];
            _iconData.Tip = tooltip;

            var locked = statuses.Sum(status => status.SkippedLocked);
            var failures = statuses.Sum(status => status.FailedFiles);
            _statusLines =
            [
                $"SteadySync - {(queued == 0 ? "Up to date" : "Running")}",
                $"Speed: {FormatRate(bytesPerSecond)}",
                $"Copied: {FormatBytes(copiedBytes)}",
                $"Queued: {queued:N0} files",
                .. statuses.Select(status =>
                {
                    var drive = Path.GetPathRoot(status.LocalRoot)?.TrimEnd(Path.DirectorySeparatorChar) ?? status.LocalRoot;
                    return $"{drive}: {status.Pending + status.Retrying:N0} queued - scan {status.BaselineState}";
                }),
                $"Skipped: {locked:N0} locked - {failures:N0} failed"
            ];
            if (_iconAdded)
            {
                Shell_NotifyIconW(NimModify, ref _iconData);
            }
        }
        catch (Exception exception)
        {
            _log.Warning($"Tray status refresh was deferred: {exception.Message}");
        }
    }

    private void ShowStatusPanel()
    {
        try
        {
            RefreshStatus();
            if (_statusWindow != IntPtr.Zero && IsWindowVisible(_statusWindow))
            {
                ShowWindow(_statusWindow, ShowWindowHide);
                return;
            }
            if (!GetCursorPos(out var cursor))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to position the tray status panel.");
            }

            if (_statusWindow == IntPtr.Zero)
            {
                _statusWindow = CreateWindowExW(
                    WindowExStyleTopmost | WindowExStyleToolWindow,
                    _className,
                    "SteadySync status",
                    WindowStylePopup,
                    cursor.X,
                    cursor.Y,
                    1,
                    1,
                    _window,
                    IntPtr.Zero,
                    _instance,
                    IntPtr.Zero);
                if (_statusWindow == IntPtr.Zero)
                {
                    throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to create the tray status panel.");
                }
            }

            SetWindowPos(
                _statusWindow,
                TopmostWindow,
                cursor.X,
                cursor.Y,
                1,
                1,
                SetWindowPositionNoActivate | SetWindowPositionNoOwnerOrder);
            var dpi = GetDpiForWindow(_statusWindow);
            if (dpi == 0) dpi = 96;
            EnsureFonts(dpi);

            var width = Scale(PopupWidthDip, dpi);
            var bodyRows = Math.Max(0, _statusLines.Length - 1);
            var height = Scale(HeaderHeightDip + BodyTopPaddingDip + BottomPaddingDip, dpi)
                + bodyRows * Scale(RowHeightDip, dpi);
            var monitor = MonitorFromPoint(cursor, MonitorDefaultToNearest);
            var monitorInfo = new MonitorInfo { Size = (uint)Marshal.SizeOf<MonitorInfo>() };
            if (monitor == IntPtr.Zero || !GetMonitorInfoW(monitor, ref monitorInfo))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to determine the tray monitor work area.");
            }

            var margin = Scale(8, dpi);
            var x = Math.Clamp(cursor.X - width + Scale(20, dpi), monitorInfo.WorkArea.Left + margin, monitorInfo.WorkArea.Right - width - margin);
            var above = cursor.Y - height - margin;
            var y = above >= monitorInfo.WorkArea.Top + margin
                ? above
                : Math.Min(cursor.Y + margin, monitorInfo.WorkArea.Bottom - height - margin);

            if (!SetWindowPos(
                _statusWindow,
                TopmostWindow,
                x,
                y,
                width,
                height,
                SetWindowPositionShowWindow | SetWindowPositionNoOwnerOrder))
            {
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Unable to show the tray status panel.");
            }
            ApplyWindowAppearance(_statusWindow);
            InvalidateRect(_statusWindow, IntPtr.Zero, true);
            UpdateWindow(_statusWindow);
            SetForegroundWindow(_statusWindow);
            SetFocus(_statusWindow);
        }
        catch (Exception exception)
        {
            _log.Warning($"Tray status panel is unavailable: {exception.Message}");
        }
    }

    private void PaintStatusPanel(IntPtr window)
    {
        var deviceContext = BeginPaint(window, out var paint);
        if (deviceContext == IntPtr.Zero) return;
        try
        {
            var dpi = GetDpiForWindow(window);
            if (dpi == 0) dpi = 96;
            EnsureFonts(dpi);
            if (!GetClientRect(window, out var client)) return;

            FillRectangle(deviceContext, client, DarkBackground);
            var header = client;
            header.Bottom = Math.Min(client.Bottom, Scale(HeaderHeightDip, dpi));
            FillRectangle(deviceContext, header, DarkHeader);
            var accent = header;
            accent.Right = accent.Left + Scale(4, dpi);
            FillRectangle(deviceContext, accent, AccentBlue);

            if (_statusLines.Length == 0) return;
            var textLeft = Scale(18, dpi);
            var textRightPadding = Scale(14, dpi);
            var headerText = header;
            headerText.Left += textLeft;
            headerText.Right -= textRightPadding;
            DrawLine(deviceContext, _statusLines[0], ref headerText, _headerFont, LightText);

            var rowHeight = Scale(RowHeightDip, dpi);
            var bodyTop = header.Bottom + Scale(BodyTopPaddingDip, dpi);
            for (var index = 1; index < _statusLines.Length; index++)
            {
                var row = new Rectangle
                {
                    Left = client.Left + textLeft,
                    Top = bodyTop + (index - 1) * rowHeight,
                    Right = client.Right - textRightPadding,
                    Bottom = bodyTop + index * rowHeight
                };
                DrawLine(deviceContext, _statusLines[index], ref row, _bodyFont, SecondaryText);
            }
        }
        finally
        {
            EndPaint(window, ref paint);
        }
    }

    private void ApplyWindowAppearance(IntPtr window)
    {
        var darkMode = 1;
        DwmSetWindowAttributeInt(window, DwmUseImmersiveDarkMode, ref darkMode, sizeof(int));
        var cornerPreference = DwmCornerRound;
        var roundedByDwm = DwmSetWindowAttributeInt(
            window,
            DwmWindowCornerPreference,
            ref cornerPreference,
            sizeof(int)) >= 0;
        var borderColor = DwmColorNone;
        DwmSetWindowAttributeUInt(window, DwmBorderColor, ref borderColor, sizeof(uint));

        if (!roundedByDwm && GetClientRect(window, out var client))
        {
            var dpi = GetDpiForWindow(window);
            if (dpi == 0) dpi = 96;
            var radius = Scale(12, dpi);
            var region = CreateRoundRectRgn(0, 0, client.Right + 1, client.Bottom + 1, radius, radius);
            if (region != IntPtr.Zero && SetWindowRgn(window, region, true) == 0)
            {
                DeleteObject(region);
            }
        }
    }

    private void EnsureFonts(uint dpi)
    {
        if (_fontDpi == dpi && _bodyFont != IntPtr.Zero && _headerFont != IntPtr.Zero) return;
        ReleaseFonts();
        var fontHeight = -Scale(14, dpi);
        _bodyFont = CreateFontW(
            fontHeight, 0, 0, 0, FontWeightNormal,
            false, false, false, 1, 0, 0, ClearTypeQuality, 0, "Segoe UI");
        _headerFont = CreateFontW(
            fontHeight, 0, 0, 0, FontWeightSemiBold,
            false, false, false, 1, 0, 0, ClearTypeQuality, 0, "Segoe UI");
        _fontDpi = dpi;
    }

    private void ReleaseFonts()
    {
        if (_bodyFont != IntPtr.Zero)
        {
            DeleteObject(_bodyFont);
            _bodyFont = IntPtr.Zero;
        }
        if (_headerFont != IntPtr.Zero)
        {
            DeleteObject(_headerFont);
            _headerFont = IntPtr.Zero;
        }
        _fontDpi = 0;
    }

    private static void DrawLine(IntPtr deviceContext, string text, ref Rectangle rectangle, IntPtr font, uint color)
    {
        if (font == IntPtr.Zero) font = GetStockObject(DefaultGuiFont);
        var previousFont = font == IntPtr.Zero ? IntPtr.Zero : SelectObject(deviceContext, font);
        var previousTextColor = SetTextColor(deviceContext, color);
        var previousBackgroundMode = SetBkMode(deviceContext, TransparentBackground);
        DrawTextW(deviceContext, text, -1, ref rectangle, DrawTextFlags);
        SetBkMode(deviceContext, previousBackgroundMode);
        SetTextColor(deviceContext, previousTextColor);
        if (previousFont != IntPtr.Zero)
        {
            SelectObject(deviceContext, previousFont);
        }
    }

    private static void FillRectangle(IntPtr deviceContext, Rectangle rectangle, uint color)
    {
        var brush = CreateSolidBrush(color);
        if (brush == IntPtr.Zero) return;
        FillRect(deviceContext, ref rectangle, brush);
        DeleteObject(brush);
    }

    private static int Scale(int value, uint dpi) => (int)((value * (long)dpi + 48) / 96);

    private static IntPtr CreateTrayIcon()
    {
        const int size = 32;
        const int samplesPerAxis = 4;
        var pixels = new byte[size * size * 4];
        for (var pixelY = 0; pixelY < size; pixelY++)
        {
            for (var pixelX = 0; pixelX < size; pixelX++)
            {
                var coveredSamples = 0;
                for (var sampleY = 0; sampleY < samplesPerAxis; sampleY++)
                {
                    for (var sampleX = 0; sampleX < samplesPerAxis; sampleX++)
                    {
                        var x = pixelX + (sampleX + 0.5) / samplesPerAxis;
                        var y = pixelY + (sampleY + 0.5) / samplesPerAxis;
                        if (ContainsTrayGlyph(x, y)) coveredSamples++;
                    }
                }

                var alpha = (byte)((coveredSamples * 255 + 8) / (samplesPerAxis * samplesPerAxis));
                var offset = (pixelY * size + pixelX) * 4;
                pixels[offset] = alpha;
                pixels[offset + 1] = alpha;
                pixels[offset + 2] = alpha;
                pixels[offset + 3] = alpha;
            }
        }

        var bitmapInfo = new BitmapInfo
        {
            Header = new BitmapInfoHeader
            {
                Size = (uint)Marshal.SizeOf<BitmapInfoHeader>(),
                Width = size,
                Height = -size,
                Planes = 1,
                BitCount = 32
            }
        };
        var colorBitmap = CreateDIBSection(
            IntPtr.Zero,
            ref bitmapInfo,
            0,
            out var bitmapBits,
            IntPtr.Zero,
            0);
        if (colorBitmap == IntPtr.Zero || bitmapBits == IntPtr.Zero)
        {
            if (colorBitmap != IntPtr.Zero) DeleteObject(colorBitmap);
            return IntPtr.Zero;
        }

        Marshal.Copy(pixels, 0, bitmapBits, pixels.Length);
        var maskBitmap = CreateBitmap(size, size, 1, 1, IntPtr.Zero);
        if (maskBitmap == IntPtr.Zero)
        {
            DeleteObject(colorBitmap);
            return IntPtr.Zero;
        }

        var iconInfo = new IconInfo
        {
            IsIcon = true,
            ColorBitmap = colorBitmap,
            MaskBitmap = maskBitmap
        };
        var icon = CreateIconIndirect(ref iconInfo);
        DeleteObject(maskBitmap);
        DeleteObject(colorBitmap);
        return icon;
    }

    private static bool ContainsTrayGlyph(double x, double y)
    {
        var driveOutline = InsideRoundedRectangle(x, y, 2.5, 17.0, 29.5, 29.0, 3.2)
            && !InsideRoundedRectangle(x, y, 4.8, 19.3, 27.2, 26.7, 1.2);
        const double arrowRadius = 1.2;
        var arrow = DistanceToSegment(x, y, 16.0, 2.5, 16.0, 15.0) <= arrowRadius
            || DistanceToSegment(x, y, 10.5, 9.5, 16.0, 15.0) <= arrowRadius
            || DistanceToSegment(x, y, 21.5, 9.5, 16.0, 15.0) <= arrowRadius;
        var indicator = Math.Pow(x - 24.0, 2) + Math.Pow(y - 23.0, 2) <= 1.55 * 1.55;
        return driveOutline || arrow || indicator;
    }

    private static bool InsideRoundedRectangle(
        double x,
        double y,
        double left,
        double top,
        double right,
        double bottom,
        double radius)
    {
        if (x < left || x > right || y < top || y > bottom) return false;
        var nearestX = Math.Clamp(x, left + radius, right - radius);
        var nearestY = Math.Clamp(y, top + radius, bottom - radius);
        var deltaX = x - nearestX;
        var deltaY = y - nearestY;
        return deltaX * deltaX + deltaY * deltaY <= radius * radius;
    }

    private static double DistanceToSegment(
        double x,
        double y,
        double firstX,
        double firstY,
        double secondX,
        double secondY)
    {
        var segmentX = secondX - firstX;
        var segmentY = secondY - firstY;
        var lengthSquared = segmentX * segmentX + segmentY * segmentY;
        if (lengthSquared == 0) return Math.Sqrt(Math.Pow(x - firstX, 2) + Math.Pow(y - firstY, 2));
        var projection = Math.Clamp(((x - firstX) * segmentX + (y - firstY) * segmentY) / lengthSquared, 0, 1);
        var nearestX = firstX + projection * segmentX;
        var nearestY = firstY + projection * segmentY;
        return Math.Sqrt(Math.Pow(x - nearestX, 2) + Math.Pow(y - nearestY, 2));
    }

    private void AddIcon()
    {
        if (_window == IntPtr.Zero) return;
        _iconData.Window = _window;
        _iconAdded = Shell_NotifyIconW(NimAdd, ref _iconData);
        if (!_iconAdded)
        {
            _log.Warning("Windows rejected the SteadySync tray icon.");
            return;
        }
        _iconData.TimeoutOrVersion = NotifyIconVersion4;
        Shell_NotifyIconW(NimSetVersion, ref _iconData);
    }

    private void RemoveIcon()
    {
        if (!_iconAdded) return;
        Shell_NotifyIconW(NimDelete, ref _iconData);
        _iconAdded = false;
    }

    private static string FormatRate(double bytesPerSecond) => $"{FormatBytes((long)bytesPerSecond)}/s";

    private static string FormatBytes(long bytes)
    {
        string[] units = ["B", "KiB", "MiB", "GiB", "TiB"];
        var value = (double)Math.Max(0, bytes);
        var unit = 0;
        while (value >= 1024 && unit < units.Length - 1)
        {
            value /= 1024;
            unit++;
        }
        return $"{value:0.##} {units[unit]}";
    }

    public void Dispose()
    {
        if (_disposed) return;
        _disposed = true;
        if (_window != IntPtr.Zero)
        {
            PostMessageW(_window, WmClose, IntPtr.Zero, IntPtr.Zero);
        }
        if (_thread.IsAlive)
        {
            _thread.Join(TimeSpan.FromSeconds(5));
        }
        _started.Dispose();
    }

    private delegate IntPtr WindowProcedure(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct WindowClassEx
    {
        public uint Size;
        public uint Style;
        [MarshalAs(UnmanagedType.FunctionPtr)] public WindowProcedure WindowProcedure;
        public int ClassExtraBytes;
        public int WindowExtraBytes;
        public IntPtr Instance;
        public IntPtr Icon;
        public IntPtr Cursor;
        public IntPtr BackgroundBrush;
        public string? MenuName;
        public string ClassName;
        public IntPtr SmallIcon;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct NotifyIconData
    {
        public uint Size;
        public IntPtr Window;
        public uint Id;
        public uint Flags;
        public uint CallbackMessage;
        public IntPtr Icon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Tip;
        public uint State;
        public uint StateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string Info;
        public uint TimeoutOrVersion;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string InfoTitle;
        public uint InfoFlags;
        public Guid ItemGuid;
        public IntPtr BalloonIcon;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Message
    {
        public IntPtr Window;
        public uint Value;
        public IntPtr WParam;
        public IntPtr LParam;
        public uint Time;
        public Point Point;
        public uint Private;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Point
    {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Rectangle
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PaintStruct
    {
        public IntPtr DeviceContext;
        public int Erase;
        public Rectangle PaintRectangle;
        public int Restore;
        public int IncrementalUpdate;
        [MarshalAs(UnmanagedType.ByValArray, SizeConst = 32)] public byte[] Reserved;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MonitorInfo
    {
        public uint Size;
        public Rectangle MonitorArea;
        public Rectangle WorkArea;
        public uint Flags;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct BitmapInfoHeader
    {
        public uint Size;
        public int Width;
        public int Height;
        public ushort Planes;
        public ushort BitCount;
        public uint Compression;
        public uint ImageSize;
        public int XPixelsPerMeter;
        public int YPixelsPerMeter;
        public uint ColorsUsed;
        public uint ColorsImportant;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct BitmapInfo
    {
        public BitmapInfoHeader Header;
        public uint Colors;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct IconInfo
    {
        [MarshalAs(UnmanagedType.Bool)] public bool IsIcon;
        public uint XHotspot;
        public uint YHotspot;
        public IntPtr MaskBitmap;
        public IntPtr ColorBitmap;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr GetModuleHandleW(string? moduleName);

    [DllImport("user32.dll")]
    private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr dpiContext);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern ushort RegisterClassExW(ref WindowClassEx windowClass);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool UnregisterClassW(string className, IntPtr instance);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateWindowExW(
        uint extendedStyle,
        string className,
        string windowName,
        uint style,
        int x,
        int y,
        int width,
        int height,
        IntPtr parent,
        IntPtr menu,
        IntPtr instance,
        IntPtr parameter);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DestroyWindow(IntPtr window);

    [DllImport("user32.dll")]
    private static extern IntPtr DefWindowProcW(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll")]
    private static extern int GetMessageW(out Message message, IntPtr window, uint minimum, uint maximum);

    [DllImport("user32.dll")]
    private static extern bool TranslateMessage(ref Message message);

    [DllImport("user32.dll")]
    private static extern IntPtr DispatchMessageW(ref Message message);

    [DllImport("user32.dll")]
    private static extern void PostQuitMessage(int exitCode);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool PostMessageW(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern UIntPtr SetTimer(IntPtr window, UIntPtr id, uint interval, IntPtr callback);

    [DllImport("user32.dll")]
    private static extern bool KillTimer(IntPtr window, UIntPtr id);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern uint RegisterWindowMessageW(string message);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr LoadIconW(IntPtr instance, IntPtr iconName);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr CreateIconIndirect(ref IconInfo iconInfo);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DestroyIcon(IntPtr icon);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr LoadCursorW(IntPtr instance, IntPtr cursorName);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetCursorPos(out Point point);

    [DllImport("user32.dll")]
    private static extern bool SetForegroundWindow(IntPtr window);

    [DllImport("user32.dll")]
    private static extern IntPtr SetFocus(IntPtr window);

    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr window);

    [DllImport("user32.dll")]
    private static extern bool ShowWindow(IntPtr window, int command);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetWindowPos(
        IntPtr window,
        IntPtr insertAfter,
        int x,
        int y,
        int width,
        int height,
        uint flags);

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr window);

    [DllImport("user32.dll")]
    private static extern IntPtr MonitorFromPoint(Point point, uint flags);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool GetMonitorInfoW(IntPtr monitor, ref MonitorInfo monitorInfo);

    [DllImport("user32.dll")]
    private static extern bool InvalidateRect(IntPtr window, IntPtr rectangle, bool erase);

    [DllImport("user32.dll")]
    private static extern bool UpdateWindow(IntPtr window);

    [DllImport("user32.dll")]
    private static extern IntPtr BeginPaint(IntPtr window, out PaintStruct paint);

    [DllImport("user32.dll")]
    private static extern bool EndPaint(IntPtr window, ref PaintStruct paint);

    [DllImport("user32.dll")]
    private static extern bool GetClientRect(IntPtr window, out Rectangle rectangle);

    [DllImport("user32.dll")]
    private static extern int SetWindowRgn(IntPtr window, IntPtr region, bool redraw);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int DrawTextW(
        IntPtr deviceContext,
        string text,
        int characterCount,
        ref Rectangle rectangle,
        uint format);

    [DllImport("user32.dll")]
    private static extern int FillRect(IntPtr deviceContext, ref Rectangle rectangle, IntPtr brush);

    [DllImport("gdi32.dll")]
    private static extern IntPtr CreateSolidBrush(uint color);

    [DllImport("gdi32.dll", SetLastError = true)]
    private static extern IntPtr CreateDIBSection(
        IntPtr deviceContext,
        ref BitmapInfo bitmapInfo,
        uint usage,
        out IntPtr bits,
        IntPtr section,
        uint offset);

    [DllImport("gdi32.dll", SetLastError = true)]
    private static extern IntPtr CreateBitmap(
        int width,
        int height,
        uint planes,
        uint bitsPerPixel,
        IntPtr bits);

    [DllImport("gdi32.dll")]
    private static extern IntPtr CreateRoundRectRgn(int left, int top, int right, int bottom, int width, int height);

    [DllImport("gdi32.dll")]
    private static extern bool DeleteObject(IntPtr graphicsObject);

    [DllImport("gdi32.dll")]
    private static extern IntPtr GetStockObject(int objectIndex);

    [DllImport("gdi32.dll")]
    private static extern IntPtr SelectObject(IntPtr deviceContext, IntPtr graphicsObject);

    [DllImport("gdi32.dll")]
    private static extern uint SetTextColor(IntPtr deviceContext, uint color);

    [DllImport("gdi32.dll")]
    private static extern int SetBkMode(IntPtr deviceContext, int mode);

    [DllImport("gdi32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr CreateFontW(
        int height,
        int width,
        int escapement,
        int orientation,
        int weight,
        [MarshalAs(UnmanagedType.Bool)] bool italic,
        [MarshalAs(UnmanagedType.Bool)] bool underline,
        [MarshalAs(UnmanagedType.Bool)] bool strikeOut,
        uint characterSet,
        uint outputPrecision,
        uint clipPrecision,
        uint quality,
        uint pitchAndFamily,
        string faceName);

    [DllImport("dwmapi.dll", EntryPoint = "DwmSetWindowAttribute")]
    private static extern int DwmSetWindowAttributeInt(IntPtr window, int attribute, ref int value, int valueSize);

    [DllImport("dwmapi.dll", EntryPoint = "DwmSetWindowAttribute")]
    private static extern int DwmSetWindowAttributeUInt(IntPtr window, int attribute, ref uint value, int valueSize);

    [DllImport("shell32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool Shell_NotifyIconW(uint message, ref NotifyIconData data);
}
