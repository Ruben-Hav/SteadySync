//! Native Win32 tray and read-only status panel; no webview or GUI framework.
use crate::{
    bandwidth::{Budget, MIB},
    model::Status,
    native::wide,
    rate::{RateHistory, Rates, Traffic},
};
use anyhow::{Result, anyhow, ensure};
use std::{
    cell::{Cell, RefCell},
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
};
const CALLBACK: u32 = WM_APP + 1;
const STOP: u32 = WM_APP + 2;

pub struct Tray {
    window: usize,
    thread: Option<JoinHandle<()>>,
}
struct Context {
    snapshot: Arc<Mutex<Vec<Status>>>,
    icon: HICON,
    data: Cell<NOTIFYICONDATAW>,
    taskbar: u32,
    body: Cell<HFONT>,
    header: Cell<HFONT>,
    dpi: Cell<u32>,
    history: RefCell<RateHistory>,
    rates: Cell<Rates>,
    traffic: Arc<Traffic>,
    budget: Arc<Budget>,
}
impl Tray {
    pub fn start(
        snapshot: Arc<Mutex<Vec<Status>>>,
        traffic: Arc<Traffic>,
        budget: Arc<Budget>,
    ) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("steadysync-tray".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let result = unsafe { create(snapshot, traffic, budget) };
                match result {
                    Ok((window, context)) => {
                        let _ = sender.send(Ok(window as usize));
                        let mut message: MSG = unsafe { zeroed() };
                        // This thread owns every UI handle and the context for the entire message loop.
                        while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
                            unsafe {
                                TranslateMessage(&message);
                                DispatchMessageW(&message);
                            }
                        }
                        unsafe {
                            Shell_NotifyIconW(NIM_DELETE, &context.data.get());
                            DestroyIcon(context.icon);
                            DeleteObject(context.body.get());
                            DeleteObject(context.header.get());
                        }
                    }
                    Err(e) => {
                        let _ = sender.send(Err(format!("{e:#}")));
                    }
                }
            })?;
        let window = receiver
            .recv()
            .map_err(|_| anyhow!("Tray thread stopped during initialization"))?
            .map_err(|e| anyhow!(e))?;
        Ok(Self {
            window,
            thread: Some(thread),
        })
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        unsafe { PostMessageW(self.window as HWND, STOP, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
unsafe fn create(
    snapshot: Arc<Mutex<Vec<Status>>>,
    traffic: Arc<Traffic>,
    budget: Arc<Budget>,
) -> Result<(HWND, Box<Context>)> {
    // DPI state and window classes are process-local; existing manifest settings take precedence.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let instance = unsafe { GetModuleHandleW(null()) };
    let class = wide("SteadySyncRustStatus");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(procedure),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        ..unsafe { zeroed() }
    };
    let registered = unsafe { RegisterClassW(&wc) };
    ensure!(
        registered != 0 || unsafe { GetLastError() } == ERROR_CLASS_ALREADY_EXISTS,
        "Unable to register tray window"
    );
    let icon = unsafe { make_icon() }?;
    let context = Box::new(Context {
        snapshot,
        icon,
        data: Cell::new(unsafe { zeroed() }),
        taskbar: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
        body: Cell::new(null_mut()),
        header: Cell::new(null_mut()),
        dpi: Cell::new(0),
        history: RefCell::new(RateHistory::new(Instant::now(), traffic.totals())),
        rates: Cell::new(Rates::default()),
        traffic,
        budget,
    });
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class.as_ptr(),
            wide("SteadySync").as_ptr(),
            WS_POPUP,
            0,
            0,
            560,
            250,
            null_mut(),
            null_mut(),
            instance,
            (&*context as *const Context).cast_mut().cast(),
        )
    };
    if window.is_null() {
        unsafe { DestroyIcon(icon) };
        return Err(std::io::Error::last_os_error().into());
    }
    let mut data = context.data.get();
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window;
    data.uID = 1;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = CALLBACK;
    data.hIcon = icon;
    context.data.set(data);
    unsafe { refresh(&context, window) };
    if unsafe { Shell_NotifyIconW(NIM_ADD, &context.data.get()) } == 0 {
        unsafe {
            DestroyWindow(window);
            DestroyIcon(icon)
        };
        return Err(anyhow!("Unable to add notification-area icon"));
    }
    let mut data = context.data.get();
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    context.data.set(data);
    unsafe { Shell_NotifyIconW(NIM_SETVERSION, &context.data.get()) };
    if unsafe { SetTimer(window, 1, 2000, None) } == 0 {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &context.data.get());
            DestroyWindow(window);
            DestroyIcon(icon)
        };
        return Err(anyhow!("Unable to start tray refresh timer"));
    }
    Ok((window, context))
}
unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let creation = unsafe { &*(lparam as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, creation.lpCreateParams as isize) };
    }
    let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const Context;
    if pointer.is_null() {
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    // The boxed state outlives DestroyWindow. Shared references plus Cell permit
    // Windows message re-entry without overlapping exclusive Rust borrows.
    let context = unsafe { &*pointer };
    match message {
        CALLBACK => {
            let event = (lparam as u32) & 0xffff;
            if event == WM_LBUTTONUP
                || event == WM_CONTEXTMENU
                || event == NIN_SELECT
                || event == (NIN_SELECT | 1)
            {
                if unsafe { IsWindowVisible(window) } != 0 {
                    unsafe { ShowWindow(window, SW_HIDE) };
                } else {
                    unsafe { show_panel(context, window) };
                }
            }
            0
        }
        WM_TIMER => {
            unsafe { refresh(context, window) };
            0
        }
        WM_ACTIVATE if wparam & 0xffff == WA_INACTIVE as usize => {
            unsafe { ShowWindow(window, SW_HIDE) };
            0
        }
        WM_KEYDOWN if wparam == 27 => {
            unsafe { ShowWindow(window, SW_HIDE) };
            0
        }
        WM_CLOSE => {
            unsafe { ShowWindow(window, SW_HIDE) };
            0
        }
        WM_DPICHANGED => {
            context.dpi.set(0);
            unsafe { show_panel(context, window) };
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            unsafe { paint(context, window) };
            0
        }
        STOP => {
            unsafe {
                KillTimer(window, 1);
                Shell_NotifyIconW(NIM_DELETE, &context.data.get());
                DestroyWindow(window)
            };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ if message == context.taskbar => {
            unsafe {
                Shell_NotifyIconW(NIM_ADD, &context.data.get());
                Shell_NotifyIconW(NIM_SETVERSION, &context.data.get())
            };
            0
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}
unsafe fn refresh(context: &Context, window: HWND) {
    let statuses = context.snapshot.lock().unwrap().clone();
    let bytes = statuses.iter().map(|s| s.copied_bytes).sum::<i64>();
    let rates = context
        .history
        .borrow_mut()
        .sample(Instant::now(), context.traffic.totals());
    context.rates.set(rates);
    let pending = statuses.iter().map(|s| s.pending + s.retrying).sum::<i64>();
    let tip = format!(
        "SteadySync · {} queued · {:.1} MiB/s now · {:.1} (1m) · {:.1} (1h) · {} copied",
        pending,
        rates.current.bytes / MIB,
        rates.minute.bytes / MIB,
        rates.hour.bytes / MIB,
        bytes_text(bytes)
    );
    let mut data = context.data.get();
    data.szTip.fill(0);
    for (to, from) in data.szTip.iter_mut().take(127).zip(tip.encode_utf16()) {
        *to = from;
    }
    context.data.set(data);
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &context.data.get()) };
    if unsafe { IsWindowVisible(window) } != 0 {
        unsafe { InvalidateRect(window, null(), 0) };
    }
}
unsafe fn fonts(context: &Context, dpi: u32) {
    if context.dpi.get() == dpi && !context.body.get().is_null() {
        return;
    }
    unsafe {
        DeleteObject(context.body.get());
        DeleteObject(context.header.get())
    };
    let face = wide("Segoe UI");
    let height = -((14 * dpi / 96) as i32);
    context.body.set(unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    });
    context.header.set(unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    });
    context.dpi.set(dpi);
}
unsafe fn show_panel(context: &Context, window: HWND) {
    let mut anchor: RECT = unsafe { zeroed() };
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: window,
        uID: 1,
        ..unsafe { zeroed() }
    };
    if unsafe { Shell_NotifyIconGetRect(&id, &mut anchor) } < 0 {
        let mut cursor: POINT = unsafe { zeroed() };
        unsafe { GetCursorPos(&mut cursor) };
        anchor = RECT {
            left: cursor.x,
            right: cursor.x,
            top: cursor.y,
            bottom: cursor.y,
        };
    }
    let point = POINT {
        x: anchor.right,
        y: anchor.bottom,
    };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..unsafe { zeroed() }
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) };
    let dpi = unsafe { GetDpiForWindow(window) }.max(96);
    let count = context.snapshot.lock().unwrap().len().min(12);
    let width = (560 * dpi / 96) as i32;
    let height = ((244 + count as u32 * 76) * dpi / 96) as i32;
    let x = (anchor.right - width)
        .max(info.rcWork.left)
        .min((info.rcWork.right - width).max(info.rcWork.left));
    let y = (anchor.top - height - 8)
        .max(info.rcWork.top)
        .min((info.rcWork.bottom - height).max(info.rcWork.top));
    unsafe {
        SetWindowPos(window, HWND_TOPMOST, x, y, width, height, SWP_SHOWWINDOW);
        SetForegroundWindow(window)
    };
    let dark = 1i32;
    let rounded = 2i32;
    let border = 0xfffffffeu32;
    unsafe {
        DwmSetWindowAttribute(window, 20, (&dark as *const i32).cast(), 4);
        DwmSetWindowAttribute(window, 33, (&rounded as *const i32).cast(), 4);
        DwmSetWindowAttribute(window, 34, (&border as *const u32).cast(), 4);
        InvalidateRect(window, null(), 0)
    };
}
unsafe fn fill(dc: HDC, rect: &RECT, color: u32) {
    let brush = unsafe { CreateSolidBrush(color) };
    unsafe {
        FillRect(dc, rect, brush);
        DeleteObject(brush)
    };
}
unsafe fn text(dc: HDC, value: &str, mut rect: RECT, font: HFONT, color: u32) {
    let value = wide(value);
    let old = unsafe { SelectObject(dc, font) };
    unsafe {
        SetTextColor(dc, color);
        SetBkMode(dc, TRANSPARENT as i32);
        DrawTextW(
            dc,
            value.as_ptr(),
            -1,
            &mut rect,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(dc, old)
    };
}
unsafe fn paint(context: &Context, window: HWND) {
    let mut paint: PAINTSTRUCT = unsafe { zeroed() };
    let dc = unsafe { BeginPaint(window, &mut paint) };
    if dc.is_null() {
        return;
    }
    let mut rect: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(window, &mut rect) };
    let dpi = unsafe { GetDpiForWindow(window) }.max(96);
    unsafe {
        draw_panel(context, dc, rect, dpi);
        EndPaint(window, &paint)
    };
}
unsafe fn draw_panel(context: &Context, dc: HDC, rect: RECT, dpi: u32) {
    unsafe { fonts(context, dpi) };
    let scale = |n: i32| n * dpi as i32 / 96;
    unsafe {
        fill(dc, &rect, 0x00202020);
        fill(
            dc,
            &RECT {
                bottom: scale(44),
                ..rect
            },
            0x002b2b2b,
        );
        fill(
            dc,
            &RECT {
                right: scale(4),
                bottom: scale(44),
                ..rect
            },
            0x00df9b50,
        )
    };
    unsafe {
        text(
            dc,
            "SteadySync · Rust",
            RECT {
                left: scale(18),
                top: 0,
                right: rect.right - scale(14),
                bottom: scale(44),
            },
            context.header.get(),
            0x00f3f3f3,
        )
    };
    let statuses = context.snapshot.lock().unwrap().clone();
    let copied = statuses.iter().map(|s| s.copied_bytes).sum::<i64>();
    let rates = context.rates.get();
    unsafe {
        text(
            dc,
            &format!("Running · {} copied", bytes_text(copied)),
            RECT {
                left: scale(18),
                top: scale(50),
                right: rect.right - scale(14),
                bottom: scale(77),
            },
            context.body.get(),
            0x00cecece,
        )
    };
    for (column, (label, rate, files, unit)) in [
        (
            "Current (~2s)",
            rates.current,
            rates.current.files,
            "files/s",
        ),
        (
            "1 minute",
            rates.minute,
            rates.minute.files * 60.0,
            "files/min",
        ),
        (
            "1 hour",
            rates.hour,
            rates.hour.files * 3600.0,
            "files/hour",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let left = scale(18 + column as i32 * 176);
        let right = left + scale(170);
        for (row, value) in [
            label.to_string(),
            format!("{:.2} MiB/s", rate.bytes / MIB),
            format!("{files:.1} {unit}"),
        ]
        .into_iter()
        .enumerate()
        {
            unsafe {
                text(
                    dc,
                    &value,
                    RECT {
                        left,
                        top: scale(85 + row as i32 * 25),
                        right,
                        bottom: scale(110 + row as i32 * 25),
                    },
                    if row == 0 {
                        context.header.get()
                    } else {
                        context.body.get()
                    },
                    if row == 0 { 0x00f3f3f3 } else { 0x00cecece },
                )
            };
        }
    }
    let history = if rates.history_seconds < 3600.0 {
        format!(
            "History: {:.0}m {:.0}s · averages use available history",
            (rates.history_seconds / 60.0).floor(),
            rates.history_seconds % 60.0
        )
    } else {
        "Rolling averages · idle time included".into()
    };
    unsafe {
        text(
            dc,
            &history,
            RECT {
                left: scale(18),
                top: scale(170),
                right: rect.right - scale(14),
                bottom: scale(195),
            },
            context.body.get(),
            0x009c9c9c,
        );
        text(
            dc,
            &format!(
                "Network: {} · limit {:.2} MiB/s",
                context.budget.state().text(),
                context.budget.rate() as f64 / MIB
            ),
            RECT {
                left: scale(18),
                top: scale(195),
                right: rect.right - scale(14),
                bottom: scale(220),
            },
            context.body.get(),
            0x00dfb477,
        );
    }
    let mut lines = Vec::new();
    for s in statuses.iter().take(12) {
        lines.push(format!("{}  →  {}", s.local_root, s.remote_root));
        lines.push(format!(
            "{} · {} queued · {} retry · {} failed",
            s.baseline_state, s.pending, s.retrying, s.failed
        ));
        lines.push(format!(
            "{} files copied · {} · {} locked{}",
            s.copied_files,
            bytes_text(s.copied_bytes),
            s.skipped_locked,
            if s.journal_gap {
                " · repair required"
            } else {
                ""
            }
        ));
    }
    for (i, line) in lines.iter().enumerate() {
        let top = scale(230 + i as i32 * 25);
        unsafe {
            text(
                dc,
                line,
                RECT {
                    left: scale(18),
                    top,
                    right: rect.right - scale(14),
                    bottom: top + scale(25),
                },
                context.body.get(),
                0x00cecece,
            )
        };
    }
}
/// Draw the same panel into an owned bitmap for visual validation without screen capture.
pub fn render_preview(
    path: &std::path::Path,
    snapshot: Arc<Mutex<Vec<Status>>>,
    rates: Rates,
    budget: Arc<Budget>,
) -> Result<()> {
    use std::io::Write;
    let width = 560;
    let height = 244 + snapshot.lock().unwrap().len().min(12) as i32 * 76;
    let mut info: BITMAPINFO = unsafe { zeroed() };
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { zeroed() }
    };
    let dc = unsafe { CreateCompatibleDC(null_mut()) };
    ensure!(!dc.is_null(), "Unable to create preview drawing context");
    let mut bits = null_mut();
    let bitmap = unsafe { CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if bitmap.is_null() || bits.is_null() {
        unsafe { DeleteDC(dc) };
        return Err(anyhow!("Unable to allocate panel preview"));
    }
    let old = unsafe { SelectObject(dc, bitmap) };
    let context = Context {
        snapshot,
        icon: null_mut(),
        data: Cell::new(unsafe { zeroed() }),
        taskbar: 0,
        body: Cell::new(null_mut()),
        header: Cell::new(null_mut()),
        dpi: Cell::new(0),
        history: RefCell::new(RateHistory::new(Instant::now(), Default::default())),
        rates: Cell::new(rates),
        traffic: Arc::new(Traffic::default()),
        budget,
    };
    let result = (|| -> Result<()> {
        unsafe {
            draw_panel(
                &context,
                dc,
                RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                },
                96,
            );
            GdiFlush()
        };
        ensure!(
            !context.body.get().is_null() && !context.header.get().is_null(),
            "Preview fonts unavailable"
        );
        let size = (width * height * 4) as usize;
        let mut output = std::fs::File::create(path)?;
        output.write_all(b"BM")?;
        output.write_all(&((54 + size) as u32).to_le_bytes())?;
        output.write_all(&0u32.to_le_bytes())?;
        output.write_all(&54u32.to_le_bytes())?;
        // BITMAPINFOHEADER is a 40-byte C-layout value containing only integer fields.
        output.write_all(unsafe {
            std::slice::from_raw_parts(
                (&info.bmiHeader as *const BITMAPINFOHEADER).cast::<u8>(),
                40,
            )
        })?;
        output.write_all(unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), size) })?;
        Ok(())
    })();
    unsafe {
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        DeleteObject(context.body.get());
        DeleteObject(context.header.get())
    };
    result
}
fn bytes_text(bytes: i64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / 1073741824.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / 1048576.0)
    }
}
unsafe fn make_icon() -> Result<HICON> {
    let mut info: BITMAPINFO = unsafe { zeroed() };
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: 32,
        biHeight: -32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { zeroed() }
    };
    let mut pointer = null_mut();
    let color = unsafe {
        CreateDIBSection(
            null_mut(),
            &info,
            DIB_RGB_COLORS,
            &mut pointer,
            null_mut(),
            0,
        )
    };
    ensure!(
        !color.is_null() && !pointer.is_null(),
        "Unable to allocate tray glyph"
    );
    let pixels = unsafe { std::slice::from_raw_parts_mut(pointer as *mut u32, 32 * 32) };
    // Match the original C# glyph, including 4x4 coverage and premultiplied white
    // edges. Rasterize once into the existing bitmap; no render loop or cache.
    const SAMPLES: usize = 4;
    for pixel_y in 0..32 {
        for pixel_x in 0..32 {
            let mut covered = 0u32;
            for sample_y in 0..SAMPLES {
                for sample_x in 0..SAMPLES {
                    let x = pixel_x as f64 + (sample_x as f64 + 0.5) / SAMPLES as f64;
                    let y = pixel_y as f64 + (sample_y as f64 + 0.5) / SAMPLES as f64;
                    covered += u32::from(contains_tray_glyph(x, y));
                }
            }
            let alpha = (covered * 255 + 8) / (SAMPLES * SAMPLES) as u32;
            pixels[pixel_y * 32 + pixel_x] = alpha * 0x01010101;
        }
    }
    let mask = unsafe { CreateBitmap(32, 32, 1, 1, null()) };
    if mask.is_null() {
        unsafe { DeleteObject(color) };
        return Err(anyhow!("Unable to allocate tray mask"));
    }
    let icon = unsafe {
        CreateIconIndirect(&ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        })
    };
    unsafe {
        DeleteObject(mask);
        DeleteObject(color)
    };
    ensure!(!icon.is_null(), "Unable to create tray glyph");
    Ok(icon)
}

fn contains_tray_glyph(x: f64, y: f64) -> bool {
    let drive = inside_rounded_rectangle(x, y, [2.5, 17.0, 29.5, 29.0], 3.2)
        && !inside_rounded_rectangle(x, y, [4.8, 19.3, 27.2, 26.7], 1.2);
    let arrow = distance_to_segment(x, y, (16.0, 2.5), (16.0, 15.0)) <= 1.2
        || distance_to_segment(x, y, (10.5, 9.5), (16.0, 15.0)) <= 1.2
        || distance_to_segment(x, y, (21.5, 9.5), (16.0, 15.0)) <= 1.2;
    let indicator = (x - 24.0).powi(2) + (y - 23.0).powi(2) <= 1.55 * 1.55;
    drive || arrow || indicator
}

fn inside_rounded_rectangle(x: f64, y: f64, bounds: [f64; 4], radius: f64) -> bool {
    let [left, top, right, bottom] = bounds;
    if x < left || x > right || y < top || y > bottom {
        return false;
    }
    let nearest_x = x.clamp(left + radius, right - radius);
    let nearest_y = y.clamp(top + radius, bottom - radius);
    (x - nearest_x).powi(2) + (y - nearest_y).powi(2) <= radius * radius
}

fn distance_to_segment(x: f64, y: f64, first: (f64, f64), second: (f64, f64)) -> f64 {
    let segment_x = second.0 - first.0;
    let segment_y = second.1 - first.1;
    let length_squared = segment_x * segment_x + segment_y * segment_y;
    let projection =
        (((x - first.0) * segment_x + (y - first.1) * segment_y) / length_squared).clamp(0.0, 1.0);
    let nearest_x = first.0 + projection * segment_x;
    let nearest_y = first.1 + projection * segment_y;
    ((x - nearest_x).powi(2) + (y - nearest_y).powi(2)).sqrt()
}
