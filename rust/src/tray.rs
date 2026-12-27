//! Native Win32 tray and status panel; no webview or GUI framework.
use crate::{
    bandwidth::{Budget, MIB},
    model::Status,
    native::wide,
    neardisk::{self, Card, Row},
    rate::{RateHistory, Rates, Traffic},
    settings::{self, Link},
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
    UI::{
        Controls::WM_MOUSELEAVE,
        HiDpi::*,
        Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
        Shell::*,
        WindowsAndMessaging::*,
    },
};
const CALLBACK: u32 = WM_APP + 1;
const STOP: u32 = WM_APP + 2;
/// Colors as Windows wants them: blue, green, red. NearDisk's panel has the same ones.
pub const ACCENT: u32 = 0x00ff9b2e;
/// Behind the white text of a state: everything is fine, or it is busy.
const DONE: u32 = 0x00457f1b;
const BUSY: u32 = 0x00db6a1a;
const LIVELY: u32 = 0x00ffbb5c;
const WARNING: u32 = 0x004ab9ff;

pub struct Tray {
    window: usize,
    thread: Option<JoinHandle<()>>,
}
struct Context {
    snapshot: Arc<Mutex<Vec<Status>>>,
    icon: HICON,
    data: Cell<NOTIFYICONDATAW>,
    taskbar: u32,
    /// Whether Windows has the icon. It does not while NearDisk shows the status in its own.
    added: Cell<bool>,
    /// The message for a click on the status in NearDisk's panel.
    open: Cell<u32>,
    /// Where NearDisk's panel was, when a click in there opened this one.
    corner: Cell<Option<POINT>>,
    body: Cell<HFONT>,
    header: Cell<HFONT>,
    dpi: Cell<u32>,
    history: RefCell<RateHistory>,
    rates: Cell<Rates>,
    traffic: Arc<Traffic>,
    budget: Arc<Budget>,
    symbols: Cell<HFONT>,
    /// Shows the gear when there is a configuration to edit.
    settings: Option<Link>,
    gear_hover: Cell<bool>,
}
impl Tray {
    pub fn start(
        snapshot: Arc<Mutex<Vec<Status>>>,
        traffic: Arc<Traffic>,
        budget: Arc<Budget>,
        settings: Option<Link>,
    ) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("steadysync-tray".into())
            // Reserved, not used: the folder picker loads shell extensions into this thread.
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let result = unsafe { create(snapshot, traffic, budget, settings) };
                match result {
                    Ok((window, context)) => {
                        let _ = sender.send(Ok(window as usize));
                        let mut message: MSG = unsafe { zeroed() };
                        // This thread owns every UI handle and the context for the entire message loop.
                        while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
                            if settings::dialog_message(&message) {
                                continue;
                            }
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
                            DeleteObject(context.symbols.get());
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
    settings: Option<Link>,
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
        added: Cell::new(false),
        open: Cell::new(0),
        corner: Cell::new(None),
        body: Cell::new(null_mut()),
        header: Cell::new(null_mut()),
        dpi: Cell::new(0),
        history: RefCell::new(RateHistory::new(Instant::now(), traffic.totals())),
        rates: Cell::new(Rates::default()),
        traffic,
        budget,
        symbols: Cell::new(null_mut()),
        settings,
        gear_hover: Cell::new(false),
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
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    context.data.set(data);
    context.open.set(neardisk::open_message(window));
    // The timer tries again when there is no taskbar yet; the backup does not depend on an icon.
    unsafe { refresh(&context, window) };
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
                    unsafe { show_panel(context, window, None) };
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
            unsafe { show_panel(context, window, context.corner.get()) };
            0
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let over = message == WM_MOUSEMOVE && unsafe { on_gear(window, lparam) };
            if context.gear_hover.replace(over) != over {
                unsafe { InvalidateRect(window, null(), 0) };
            }
            if over {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                unsafe { TrackMouseEvent(&mut track) };
            }
            0
        }
        WM_LBUTTONUP => {
            let link = context.settings.as_ref();
            if let Some(link) = link.filter(|_| unsafe { on_gear(window, lparam) }) {
                context.gear_hover.set(false);
                unsafe { ShowWindow(window, SW_HIDE) };
                settings::open(link);
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            unsafe { paint(context, window) };
            0
        }
        STOP => {
            settings::close();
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
            context.added.set(false);
            unsafe { refresh(context, window) };
            0
        }
        _ if message == context.open.get() => {
            let corner = POINT {
                x: lparam as i16 as i32,
                y: (lparam >> 16) as i16 as i32,
            };
            unsafe { show_panel(context, window, Some(corner)) };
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
    let elsewhere = neardisk::show(window, &card(&statuses, rates.current.bytes));
    unsafe { update_icon(context, elsewhere) };
    if unsafe { IsWindowVisible(window) } != 0 {
        unsafe { InvalidateRect(window, null(), 0) };
    }
}
/// Shows the icon, unless the status is in NearDisk's.
unsafe fn update_icon(context: &Context, elsewhere: bool) {
    let data = context.data.get();
    unsafe {
        if elsewhere {
            if context.added.replace(false) {
                Shell_NotifyIconW(NIM_DELETE, &data);
            }
        } else if context.added.get() {
            Shell_NotifyIconW(NIM_MODIFY, &data);
        } else if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
            context.added.set(true);
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    }
}
/// The status in a few lines, for NearDisk's panel.
fn card(statuses: &[Status], bytes_per_second: f64) -> Card {
    /// More drives than this do not fit there; they are in the panel behind it.
    const DRIVES: usize = 5;
    // What takes longest says most about the whole.
    let state = [
        "Initial scan",
        "Repair scan",
        "Repair pending",
        "Syncing",
        "Waiting",
        UP_TO_DATE,
    ]
    .into_iter()
    .find(|state| statuses.iter().any(|s| mapping_state(s).starts_with(state)))
    .unwrap_or("Starting");
    let queued = |s: &Status| s.pending + s.retrying;
    let total = statuses.iter().map(queued).sum::<i64>();
    let mut rows = statuses
        .iter()
        .take(DRIVES)
        .map(|s| Row {
            left: format!(
                "{} {} queued",
                s.local_root.trim_end_matches(['\\', '/']),
                count_text(queued(s))
            ),
            right: match s.failed {
                0 => mapping_state(s),
                failed => format!("{} · {} failed", mapping_state(s), count_text(failed)),
            },
            warning: s.failed > 0,
        })
        .collect::<Vec<_>>();
    rows.push(Row {
        left: format!("{:.2} MiB/s", bytes_per_second / MIB),
        right: match statuses.len().saturating_sub(DRIVES) {
            0 => String::new(),
            more => format!("and {more} more"),
        },
        warning: false,
    });
    Card {
        title: "SteadySync".into(),
        state: state.into(),
        done: state == UP_TO_DATE,
        tip: format!("SteadySync · {} queued", count_text(total)),
        rows,
    }
}
unsafe fn fonts(context: &Context, dpi: u32) {
    if context.dpi.get() == dpi && !context.body.get().is_null() {
        return;
    }
    for (font, face, size, weight) in [
        (&context.body, "Segoe UI", 14, 400),
        (&context.header, "Segoe UI", 14, 600),
        (&context.symbols, "Segoe MDL2 Assets", 16, 400),
    ] {
        unsafe {
            DeleteObject(font.get());
            font.set(create_font(face, size, weight, dpi));
        }
    }
    context.dpi.set(dpi);
}
pub unsafe fn create_font(face: &str, size: i32, weight: i32, dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -(size * dpi as i32 / 96),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            wide(face).as_ptr(),
        )
    }
}
/// The gear button in the panel's title bar.
fn gear(right: i32, dpi: u32) -> RECT {
    let scale = |n: i32| n * dpi as i32 / 96;
    RECT {
        left: right - scale(42),
        top: scale(6),
        right: right - scale(10),
        bottom: scale(38),
    }
}
unsafe fn on_gear(window: HWND, position: LPARAM) -> bool {
    let mut rect: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(window, &mut rect) };
    let area = gear(rect.right, unsafe { GetDpiForWindow(window) }.max(96));
    let (x, y) = (position as i16 as i32, (position >> 16) as i16 as i32);
    (area.left..area.right).contains(&x) && (area.top..area.bottom).contains(&y)
}
/// Opens the panel at the icon, or with its lower right corner at `corner`.
unsafe fn show_panel(context: &Context, window: HWND, corner: Option<POINT>) {
    context.corner.set(corner);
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
    if let Some(corner) = corner {
        anchor = RECT {
            left: corner.x,
            right: corner.x,
            // It normally stays this far above the icon.
            top: corner.y + 8,
            bottom: corner.y,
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
    let height = ((244 + count as u32 * 120) * dpi / 96) as i32;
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
pub unsafe fn fill(dc: HDC, rect: &RECT, color: u32) {
    let brush = unsafe { CreateSolidBrush(color) };
    unsafe {
        FillRect(dc, rect, brush);
        DeleteObject(brush)
    };
}
unsafe fn text(dc: HDC, value: &str, mut rect: RECT, font: HFONT, color: u32) {
    unsafe { text_aligned(dc, value, &mut rect, font, color, DT_LEFT | DT_END_ELLIPSIS) };
}
pub unsafe fn text_aligned(
    dc: HDC,
    value: &str,
    rect: &mut RECT,
    font: HFONT,
    color: u32,
    alignment: u32,
) {
    let value = wide(value);
    let old = unsafe { SelectObject(dc, font) };
    unsafe {
        SetTextColor(dc, color);
        SetBkMode(dc, TRANSPARENT as i32);
        DrawTextW(
            dc,
            value.as_ptr(),
            -1,
            rect,
            alignment | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        SelectObject(dc, old)
    };
}
fn count_text(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if value < 0 {
        text.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            text.push(',');
        }
        text.push(c);
    }
    text
}
const UP_TO_DATE: &str = "Up to date";
fn mapping_state(status: &Status) -> String {
    let state = match status.baseline_state.as_str() {
        "running" => "Initial scan",
        "repair" => "Repair scan",
        "complete" if status.journal_gap => "Repair pending",
        "complete" if status.pending + status.retrying > 0 => "Syncing",
        "complete" => UP_TO_DATE,
        _ => "Waiting",
    };
    if status.journal_gap && status.baseline_state != "repair" && state != "Repair pending" {
        format!("{state} · repair pending")
    } else {
        state.to_string()
    }
}
pub unsafe fn round_fill(dc: HDC, rect: RECT, radius: i32, color: u32) {
    let region = unsafe {
        CreateRoundRectRgn(
            rect.left,
            rect.top,
            rect.right + 1,
            rect.bottom + 1,
            radius,
            radius,
        )
    };
    let brush = unsafe { CreateSolidBrush(color) };
    unsafe {
        FillRgn(dc, region, brush);
        DeleteObject(region);
        DeleteObject(brush);
    }
}
unsafe fn mapping_card(context: &Context, dc: HDC, s: &Status, rect: RECT, top: i32, dpi: u32) {
    let scale = |n: i32| n * dpi as i32 / 96;
    let card = RECT {
        left: scale(14),
        top: scale(top),
        right: rect.right - scale(14),
        bottom: scale(top + 110),
    };
    unsafe {
        round_fill(dc, card, scale(12), 0x00393939);
        round_fill(
            dc,
            RECT {
                left: card.left + scale(1),
                top: card.top + scale(1),
                right: card.right - scale(1),
                bottom: card.bottom - scale(1),
            },
            scale(11),
            0x00282828,
        );
    }
    let left = card.left + scale(12);
    let right = card.right - scale(12);
    let title = format!("Drive {}", s.local_root.trim_end_matches(['\\', '/']));
    let state = mapping_state(s);
    let label = wide(&state);
    let mut extent: SIZE = unsafe { zeroed() };
    let old = unsafe { SelectObject(dc, context.header.get()) };
    unsafe {
        GetTextExtentPoint32W(dc, label.as_ptr(), label.len() as i32 - 1, &mut extent);
        SelectObject(dc, old);
    }
    let pill = RECT {
        left: (right - extent.cx - scale(20)).max(left + scale(120)),
        top: card.top + scale(8),
        right,
        bottom: card.top + scale(31),
    };
    unsafe {
        round_fill(
            dc,
            pill,
            scale(10),
            if state == UP_TO_DATE { DONE } else { BUSY },
        );
        text(
            dc,
            &state,
            RECT {
                left: pill.left + scale(10),
                right: pill.right - scale(10),
                ..pill
            },
            context.header.get(),
            0x00ffffff,
        );
        text(
            dc,
            &title,
            RECT {
                left,
                top: card.top + scale(8),
                right: pill.left - scale(8),
                bottom: card.top + scale(31),
            },
            context.header.get(),
            0x00f3f3f3,
        );
        text_aligned(
            dc,
            &s.remote_root,
            &mut RECT {
                left,
                top: card.top + scale(34),
                right,
                bottom: card.top + scale(54),
            },
            context.body.get(),
            0x009c9c9c,
            DT_LEFT | DT_PATH_ELLIPSIS,
        );
    }
    let middle = (left + right) / 2;
    let queue = format!(
        "{} queued · {} retry",
        count_text(s.pending),
        count_text(s.retrying)
    );
    let copied = format!("{} copied", bytes_text(s.copied_bytes));
    let files = format!("{} files copied", count_text(s.copied_files));
    let errors = format!(
        "{} failed · {} locked",
        count_text(s.failed),
        count_text(s.skipped_locked)
    );
    unsafe {
        text(
            dc,
            &queue,
            RECT {
                left,
                top: card.top + scale(58),
                right: middle + scale(30),
                bottom: card.top + scale(80),
            },
            context.body.get(),
            0x00cecece,
        );
        text_aligned(
            dc,
            &copied,
            &mut RECT {
                left: middle + scale(30),
                top: card.top + scale(58),
                right,
                bottom: card.top + scale(80),
            },
            context.body.get(),
            0x00cecece,
            DT_RIGHT | DT_END_ELLIPSIS,
        );
        text(
            dc,
            &files,
            RECT {
                left,
                top: card.top + scale(82),
                right: middle,
                bottom: card.top + scale(102),
            },
            context.body.get(),
            0x00adadad,
        );
        text_aligned(
            dc,
            &errors,
            &mut RECT {
                left: middle,
                top: card.top + scale(82),
                right,
                bottom: card.top + scale(102),
            },
            context.body.get(),
            if s.failed > 0 { WARNING } else { 0x00adadad },
            DT_RIGHT | DT_END_ELLIPSIS,
        );
    }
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
            ACCENT,
        )
    };
    unsafe {
        text(
            dc,
            "SteadySync · Rust",
            RECT {
                left: scale(18),
                top: 0,
                right: rect.right - scale(48),
                bottom: scale(44),
            },
            context.header.get(),
            0x00f3f3f3,
        )
    };
    if context.settings.is_some() {
        let mut area = gear(rect.right, dpi);
        let color = if context.gear_hover.get() {
            unsafe { round_fill(dc, area, scale(8), 0x00404040) };
            0x00ffffff
        } else {
            0x00cecece
        };
        unsafe {
            text_aligned(
                dc,
                "\u{E713}",
                &mut area,
                context.symbols.get(),
                color,
                DT_CENTER,
            )
        };
    }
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
                "Network: {} · pacing {:.2} MiB/s",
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
            LIVELY,
        );
    }
    for (i, s) in statuses.iter().take(12).enumerate() {
        unsafe { mapping_card(context, dc, s, rect, 230 + i as i32 * 120, dpi) };
    }
}
/// Draw the same panel into an owned bitmap for visual validation without screen capture.
pub fn render_preview(
    path: &std::path::Path,
    snapshot: Arc<Mutex<Vec<Status>>>,
    rates: Rates,
    budget: Arc<Budget>,
) -> Result<()> {
    render_preview_at(path, snapshot, rates, budget, 96)
}
pub fn render_preview_at(
    path: &std::path::Path,
    snapshot: Arc<Mutex<Vec<Status>>>,
    rates: Rates,
    budget: Arc<Budget>,
    dpi: u32,
) -> Result<()> {
    use std::io::Write;
    let width = (560 * dpi / 96) as i32;
    let height = ((244 + snapshot.lock().unwrap().len().min(12) as u32 * 120) * dpi / 96) as i32;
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
        added: Cell::new(false),
        open: Cell::new(0),
        corner: Cell::new(None),
        body: Cell::new(null_mut()),
        header: Cell::new(null_mut()),
        dpi: Cell::new(0),
        history: RefCell::new(RateHistory::new(Instant::now(), Default::default())),
        rates: Cell::new(rates),
        traffic: Arc::new(Traffic::default()),
        budget,
        symbols: Cell::new(null_mut()),
        settings: Some(Link {
            config: Default::default(),
            apply: Arc::new(|| {}),
        }),
        gear_hover: Cell::new(false),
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
                dpi,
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
        DeleteObject(context.header.get());
        DeleteObject(context.symbols.get())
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
pub unsafe fn make_icon() -> Result<HICON> {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn card_for_neardisk() {
        let drive = |root: &str, state: &str, pending, failed| Status {
            local_root: root.into(),
            baseline_state: state.into(),
            pending,
            failed,
            ..Status::default()
        };
        let both = [
            drive("C:\\", "repair", 12_345, 3),
            drive("D:\\", "complete", 0, 0),
        ];
        let shown = card(&both, 2.5 * MIB);
        assert_eq!((&*shown.state, shown.done), ("Repair scan", false));
        assert_eq!(shown.tip, "SteadySync · 12,345 queued");
        let rows = shown
            .rows
            .iter()
            .map(|r| (r.left.as_str(), r.right.as_str(), r.warning))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("C: 12,345 queued", "Repair scan · 3 failed", true),
                ("D: 0 queued", "Up to date", false),
                ("2.50 MiB/s", "", false),
            ]
        );
        let fine = card(&both[1..], 0.0);
        assert_eq!((&*fine.state, fine.done), ("Up to date", true));
        assert_eq!(card(&[], 0.0).state, "Starting");
        let many = vec![both[1].clone(); 7];
        assert_eq!(card(&many, 0.0).rows.last().unwrap().right, "and 2 more");
    }
}
