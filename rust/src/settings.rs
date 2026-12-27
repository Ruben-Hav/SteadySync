//! Native settings window for config.toml, opened from the tray panel or with --settings.
use crate::{
    form::{Drive, Form},
    native::wide,
    tray::{create_font, fill, make_icon, round_fill, text_aligned},
};
use anyhow::{Result, ensure};
use std::{
    cell::{Cell, RefCell},
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::{Com::*, LibraryLoader::GetModuleHandleW},
    UI::{
        Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::Common::*, Shell::*,
        WindowsAndMessaging::*,
    },
};

/// Which file to edit, and what to do once it has been saved.
#[derive(Clone)]
pub struct Link {
    pub config: PathBuf,
    pub apply: Arc<dyn Fn() + Send + Sync>,
}

// Dialog button numbers, so Enter saves and Escape closes.
const SAVE: u16 = IDOK as u16;
const CANCEL: u16 = IDCANCEL as u16;
const WORKERS: u16 = 10;
const FILES: u16 = 11;
const ADAPTIVE: u16 = 12;
const MEGABYTES: u16 = 13;
const DRIVES: u16 = 14;
const ADD: u16 = 15;
const REMOVE: u16 = 16;
const FROM: u16 = 17;
const BROWSE_FROM: u16 = 18;
const TO: u16 = 19;
const BROWSE_TO: u16 = 20;
const IGNORED: u16 = 21;
const LOG: u16 = 22;
const STATE: u16 = 23;

const WIDTH: i32 = 600;
const HEIGHT: i32 = 652;
const BACKGROUND: u32 = 0x00202020;
const FIELD: u32 = 0x002b2b2b;
const BORDER: u32 = 0x00484848;
const ACCENT: u32 = 0x00df9b50;
const BRIGHT: u32 = 0x00f3f3f3;
const NORMAL: u32 = 0x00cecece;
const MUTED: u32 = 0x009c9c9c;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Line,
    Lines,
    List,
    Button,
}
/// Controls in Tab order: number, kind, caption, and frame as x, y, width, height at 96 dpi.
const CONTROLS: [(u16, Kind, &str, [i32; 4]); 16] = [
    (WORKERS, Kind::Line, "", [200, 44, 72, 28]),
    (FILES, Kind::Line, "", [200, 80, 72, 28]),
    (
        ADAPTIVE,
        Kind::Button,
        "Adapt speed to the network automatically",
        [20, 116, 330, 24],
    ),
    (MEGABYTES, Kind::Line, "", [200, 148, 72, 28]),
    (DRIVES, Kind::List, "", [20, 224, 460, 88]),
    (ADD, Kind::Button, "Add", [492, 224, 88, 28]),
    (REMOVE, Kind::Button, "Remove", [492, 260, 88, 28]),
    (FROM, Kind::Line, "", [66, 322, 130, 28]),
    (BROWSE_FROM, Kind::Button, "...", [202, 322, 32, 28]),
    (TO, Kind::Line, "", [274, 322, 268, 28]),
    (BROWSE_TO, Kind::Button, "...", [548, 322, 32, 28]),
    (IGNORED, Kind::Lines, "", [20, 398, 560, 78]),
    (LOG, Kind::Line, "", [104, 524, 476, 28]),
    (STATE, Kind::Line, "", [104, 560, 476, 28]),
    (CANCEL, Kind::Button, "Cancel", [396, 608, 88, 30]),
    (SAVE, Kind::Button, "Save", [492, 608, 88, 30]),
];

struct State {
    link: Link,
    before: Form,
    drives: RefCell<Vec<Drive>>,
    selected: Cell<Option<usize>>,
    adaptive: Cell<bool>,
    /// Set while the program itself fills fields, so that does not count as typing.
    filling: Cell<bool>,
    dpi: Cell<u32>,
    body: Cell<HFONT>,
    header: Cell<HFONT>,
    background: HBRUSH,
    field: HBRUSH,
    icon: HICON,
    /// The window has its own message loop, which has to end with it.
    alone: bool,
}
impl Drop for State {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.body.get());
            DeleteObject(self.header.get());
            DeleteObject(self.background);
            DeleteObject(self.field);
            DestroyIcon(self.icon);
        }
    }
}
thread_local! {
    static WINDOW: Cell<HWND> = const { Cell::new(null_mut()) };
}

pub fn message(owner: HWND, text: &str, flags: u32) -> i32 {
    unsafe {
        MessageBoxW(
            owner,
            wide(text).as_ptr(),
            wide("SteadySync").as_ptr(),
            flags | MB_SETFOREGROUND,
        )
    }
}
/// Tab, Enter and Escape for the settings window. True when the message has been handled.
pub fn dialog_message(message: &MSG) -> bool {
    let window = WINDOW.get();
    !window.is_null() && unsafe { IsDialogMessageW(window, message) } != 0
}
pub fn close() {
    let window = WINDOW.get();
    if !window.is_null() {
        unsafe { DestroyWindow(window) };
    }
}
/// Shows the window on the calling thread, which must pump messages.
pub fn open(link: &Link) {
    if let Err(e) = unsafe { create(link.clone(), false) } {
        message(null_mut(), &format!("{e:#}"), MB_ICONWARNING);
    }
}
/// Shows only the settings window and waits for it. True when something was saved.
pub fn run(config: &Path) -> Result<bool> {
    let saved = Arc::new(AtomicBool::new(false));
    let applied = saved.clone();
    let link = Link {
        config: config.to_owned(),
        apply: Arc::new(move || applied.store(true, Ordering::Relaxed)),
    };
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        create(link, true)?;
        let mut message: MSG = zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            if !dialog_message(&message) {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    Ok(saved.load(Ordering::Relaxed))
}

unsafe fn create(link: Link, alone: bool) -> Result<()> {
    if !WINDOW.get().is_null() {
        unsafe { SetForegroundWindow(WINDOW.get()) };
        return Ok(());
    }
    let form = Form::load(&link.config)?;
    let instance = unsafe { GetModuleHandleW(null()) };
    let class = wide("SteadySyncSettings");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(procedure),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        ..unsafe { zeroed() }
    };
    ensure!(
        unsafe { RegisterClassW(&wc) } != 0
            || unsafe { GetLastError() } == ERROR_CLASS_ALREADY_EXISTS,
        "Unable to register the settings window"
    );
    let mut cursor: POINT = unsafe { zeroed() };
    let mut screen = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..unsafe { zeroed() }
    };
    let (mut dpi, mut other) = (96, 96);
    unsafe {
        GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut screen);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut other);
    }
    let work = screen.rcWork;
    // Shrink rather than run off a small screen with large scaling.
    let dpi = dpi.min((work.bottom - work.top).max(480) as u32 * 96 / (HEIGHT as u32 + 48));
    let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: WIDTH * dpi as i32 / 96,
        bottom: HEIGHT * dpi as i32 / 96,
    };
    unsafe { AdjustWindowRectExForDpi(&mut frame, style, 0, WS_EX_APPWINDOW, dpi) };
    let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
    let icon = unsafe { make_icon() }?;
    let state = Box::into_raw(Box::new(State {
        drives: RefCell::new(form.drives.clone()),
        selected: Cell::new((!form.drives.is_empty()).then_some(0)),
        adaptive: Cell::new(form.adaptive),
        filling: Cell::new(true),
        before: form,
        link,
        dpi: Cell::new(dpi),
        body: Cell::new(null_mut()),
        header: Cell::new(null_mut()),
        background: unsafe { CreateSolidBrush(BACKGROUND) },
        field: unsafe { CreateSolidBrush(FIELD) },
        icon,
        alone,
    }));
    // The window owns the state from here on and frees it in WM_NCDESTROY.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            class.as_ptr(),
            wide("SteadySync settings").as_ptr(),
            style,
            (work.left + work.right - width) / 2,
            ((work.top + work.bottom - height) / 2).max(work.top),
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            state.cast(),
        )
    };
    if window.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    WINDOW.set(window);
    let state = unsafe { &*state };
    let dark = 1i32;
    unsafe {
        DwmSetWindowAttribute(window, 20, (&dark as *const i32).cast(), 4);
        SendMessageW(window, WM_SETICON, ICON_SMALL as usize, icon as isize);
        SendMessageW(window, WM_SETICON, ICON_BIG as usize, icon as isize);
        for (id, kind, caption, _) in CONTROLS {
            let (class, extra) = match kind {
                Kind::Line => ("EDIT", ES_AUTOHSCROLL as u32),
                Kind::Lines => (
                    "EDIT",
                    (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32,
                ),
                Kind::List => (
                    "LISTBOX",
                    WS_VSCROLL
                        | (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS)
                            as u32,
                ),
                Kind::Button => ("BUTTON", BS_OWNERDRAW as u32),
            };
            let control = CreateWindowExW(
                0,
                wide(class).as_ptr(),
                wide(caption).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | extra,
                0,
                0,
                0,
                0,
                window,
                id as usize as HMENU,
                instance,
                null(),
            );
            if kind == Kind::List {
                SetWindowTheme(control, wide("DarkMode_Explorer").as_ptr(), null());
            }
        }
        layout(state, window);
    }
    let form = &state.before;
    set_text(window, WORKERS, &form.copy_workers);
    set_text(window, FILES, &form.max_files);
    set_text(window, MEGABYTES, &form.max_megabytes);
    set_text(window, IGNORED, &form.ignored.join("\r\n"));
    set_text(window, LOG, &form.log_file);
    set_text(window, STATE, &form.state_file);
    state.filling.set(false);
    list_drives(state, window);
    unsafe {
        EnableWindow(item(window, MEGABYTES), (!state.adaptive.get()).into());
        ShowWindow(window, SW_SHOW);
        SetForegroundWindow(window);
        SetFocus(item(window, WORKERS));
        SendMessageW(item(window, WORKERS), EM_SETSEL, 0, -1);
    }
    Ok(())
}
fn item(window: HWND, id: u16) -> HWND {
    unsafe { GetDlgItem(window, id.into()) }
}
fn set_text(window: HWND, id: u16, value: &str) {
    unsafe { SetWindowTextW(item(window, id), wide(value).as_ptr()) };
}
fn get_text(window: HWND, id: u16) -> String {
    let control = item(window, id);
    let mut buffer = vec![0u16; unsafe { GetWindowTextLengthW(control) } as usize + 1];
    let n = unsafe { GetWindowTextW(control, buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16_lossy(&buffer[..n as usize])
}
unsafe fn layout(state: &State, window: HWND) {
    let dpi = state.dpi.get();
    let scale = |n: i32| n * dpi as i32 / 96;
    let old = [state.body.get(), state.header.get()];
    state
        .body
        .set(unsafe { create_font("Segoe UI", 14, 400, dpi) });
    state
        .header
        .set(unsafe { create_font("Segoe UI", 14, 600, dpi) });
    for (id, kind, _, [x, y, w, h]) in CONTROLS {
        // Fields sit inside a frame that the window paints around them.
        let (dx, dy) = match kind {
            Kind::Line => (8, 4),
            Kind::Lines => (8, 6),
            Kind::List => (4, 4),
            Kind::Button => (0, 0),
        };
        let control = item(window, id);
        unsafe {
            SetWindowPos(
                control,
                null_mut(),
                scale(x + dx),
                scale(y + dy),
                scale(w - 2 * dx),
                scale(h - 2 * dy),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            SendMessageW(control, WM_SETFONT, state.body.get() as usize, 1);
            if kind == Kind::List {
                SendMessageW(control, LB_SETITEMHEIGHT, 0, scale(24) as isize);
            }
        }
    }
    unsafe {
        DeleteObject(old[0]);
        DeleteObject(old[1]);
        InvalidateRect(window, null(), 1);
    }
}
/// Rebuilds the list and shows the selected drive in the two fields below it.
fn list_drives(state: &State, window: HWND) {
    let drives = state.drives.borrow().clone();
    let list = item(window, DRIVES);
    unsafe {
        SendMessageW(list, LB_RESETCONTENT, 0, 0);
        for drive in &drives {
            let line = wide(format!("{} to {}", drive.local, drive.remote));
            SendMessageW(list, LB_ADDSTRING, 0, line.as_ptr() as isize);
        }
        if let Some(index) = state.selected.get() {
            SendMessageW(list, LB_SETCURSEL, index, 0);
        }
    }
    show_selected(state, window);
}
fn show_selected(state: &State, window: HWND) {
    let drive = state
        .selected
        .get()
        .and_then(|i| state.drives.borrow().get(i).cloned());
    state.filling.set(true);
    let shown = drive.clone().unwrap_or_default();
    set_text(window, FROM, &shown.local);
    set_text(window, TO, &shown.remote);
    state.filling.set(false);
    for id in [FROM, TO, BROWSE_FROM, BROWSE_TO, REMOVE] {
        unsafe {
            EnableWindow(item(window, id), drive.is_some().into());
            InvalidateRect(item(window, id), null(), 1);
        }
    }
}
fn typed(state: &State, window: HWND) {
    let Some(index) = state.selected.get().filter(|_| !state.filling.get()) else {
        return;
    };
    let (local, remote) = (get_text(window, FROM), get_text(window, TO));
    if let Some(drive) = state.drives.borrow_mut().get_mut(index) {
        drive.local = local;
        drive.remote = remote;
    }
    unsafe { InvalidateRect(item(window, DRIVES), null(), 0) };
}
fn collect(state: &State, window: HWND) -> Result<Form> {
    Form {
        copy_workers: get_text(window, WORKERS),
        adaptive: state.adaptive.get(),
        max_megabytes: get_text(window, MEGABYTES),
        max_files: get_text(window, FILES),
        log_file: get_text(window, LOG),
        state_file: get_text(window, STATE),
        drives: state.drives.borrow().clone(),
        ignored: get_text(window, IGNORED)
            .lines()
            .map(str::to_owned)
            .collect(),
    }
    .checked()
}
/// Saves and applies. False keeps the window open.
fn save(state: &State, window: HWND) -> Result<bool> {
    let form = collect(state, window)?;
    if state.link.config.exists() && form == state.before {
        return Ok(true);
    }
    let mut questions = Vec::new();
    for drive in form.moved(&state.before) {
        questions.push(format!(
            "The backup folder for {drive} changed. SteadySync will check the whole drive again and \
             copy what the new folder does not have yet. Files in the old folder stay there."
        ));
    }
    if state.link.config.exists()
        && !form
            .state_file
            .eq_ignore_ascii_case(&state.before.state_file)
    {
        questions.push(
            "The state file holds the backup progress. With a different file, SteadySync will check \
             all drives again."
                .into(),
        );
    }
    if !questions.is_empty() {
        questions.push("Save these settings?".into());
        let answer = message(window, &questions.join("\n\n"), MB_YESNO | MB_ICONQUESTION);
        if answer != IDYES {
            return Ok(false);
        }
    }
    form.save(&state.link.config)?;
    (state.link.apply)();
    Ok(true)
}
fn browse(window: HWND, title: &str) -> Option<String> {
    let title = wide(title);
    let mut path = [0u16; 1024];
    unsafe {
        let com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let info = BROWSEINFOW {
            hwndOwner: window,
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
            ..zeroed()
        };
        let chosen: *mut ITEMIDLIST = SHBrowseForFolderW(&info);
        let found = !chosen.is_null()
            && SHGetPathFromIDListEx(chosen, path.as_mut_ptr(), path.len() as u32, 0) != 0;
        CoTaskMemFree(chosen.cast());
        if com >= 0 {
            CoUninitialize();
        }
        found.then(|| {
            let n = path.iter().position(|c| *c == 0).unwrap_or(path.len());
            String::from_utf16_lossy(&path[..n])
        })
    }
}
fn command(state: &State, window: HWND, id: u16, code: u32) {
    match (id, code) {
        (SAVE, BN_CLICKED) => match save(state, window) {
            Ok(true) => close(),
            Ok(false) => {}
            Err(e) => {
                message(window, &format!("{e:#}"), MB_ICONWARNING);
            }
        },
        (CANCEL, BN_CLICKED) => close(),
        (ADAPTIVE, BN_CLICKED) => {
            state.adaptive.set(!state.adaptive.get());
            unsafe {
                EnableWindow(item(window, MEGABYTES), (!state.adaptive.get()).into());
                InvalidateRect(window, null(), 1);
                InvalidateRect(item(window, ADAPTIVE), null(), 1);
            }
        }
        (ADD, BN_CLICKED) => {
            let last = {
                let mut drives = state.drives.borrow_mut();
                drives.push(Drive::default());
                drives.len() - 1
            };
            state.selected.set(Some(last));
            list_drives(state, window);
            unsafe { SetFocus(item(window, FROM)) };
        }
        (REMOVE, BN_CLICKED) => {
            if let Some(index) = state.selected.get() {
                let left = {
                    let mut drives = state.drives.borrow_mut();
                    drives.remove(index);
                    drives.len()
                };
                state
                    .selected
                    .set(left.checked_sub(1).map(|last| last.min(index)));
                list_drives(state, window);
                unsafe { SetFocus(item(window, DRIVES)) };
            }
        }
        (DRIVES, LBN_SELCHANGE) => {
            let index = unsafe { SendMessageW(item(window, DRIVES), LB_GETCURSEL, 0, 0) };
            state.selected.set(usize::try_from(index).ok());
            show_selected(state, window);
        }
        (FROM | TO, EN_CHANGE) => typed(state, window),
        (BROWSE_FROM, BN_CLICKED) => {
            if let Some(path) = browse(window, "Drive or folder to back up") {
                set_text(window, FROM, &path);
            }
        }
        (BROWSE_TO, BN_CLICKED) => {
            if let Some(path) = browse(window, "Folder on the NAS for this backup") {
                set_text(window, TO, &path);
            }
        }
        _ => {}
    }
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
    let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut State;
    if pointer.is_null() {
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    if message == WM_NCDESTROY {
        // Last message for this window: take the state back and free it.
        let state = unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            Box::from_raw(pointer)
        };
        WINDOW.set(null_mut());
        if state.alone {
            unsafe { PostQuitMessage(0) };
        }
        return 0;
    }
    // Shared references plus Cell and short RefCell borrows permit message re-entry.
    let state = unsafe { &*pointer };
    match message {
        WM_COMMAND => {
            let mut id = (wparam & 0xffff) as u16;
            if id == SAVE {
                // Enter on another button presses that button instead of saving.
                let focus = unsafe { GetDlgCtrlID(GetFocus()) };
                if let Some(button) = CONTROLS
                    .iter()
                    .find(|c| c.1 == Kind::Button && i32::from(c.0) == focus)
                    .filter(|_| unsafe { GetKeyState(VK_RETURN.into()) } < 0)
                {
                    id = button.0;
                }
            }
            command(state, window, id, (wparam >> 16) as u32 & 0xffff);
            0
        }
        DM_GETDEFID => ((DC_HASDEFID as isize) << 16) | SAVE as isize,
        WM_MEASUREITEM => {
            let measure = unsafe { &mut *(lparam as *mut MEASUREITEMSTRUCT) };
            measure.itemHeight = 24 * state.dpi.get() / 96;
            1
        }
        WM_DRAWITEM => {
            unsafe { draw_item(state, &*(lparam as *const DRAWITEMSTRUCT)) };
            1
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC => {
            unsafe {
                SetTextColor(wparam as HDC, BRIGHT);
                SetBkColor(wparam as HDC, FIELD);
            }
            state.field as LRESULT
        }
        WM_ERASEBKGND => {
            let mut rect: RECT = unsafe { zeroed() };
            unsafe {
                GetClientRect(window, &mut rect);
                FillRect(wparam as HDC, &rect, state.background);
            }
            1
        }
        WM_PAINT => {
            unsafe {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(window, &mut paint);
                if !dc.is_null() {
                    draw(state, dc);
                    EndPaint(window, &paint);
                }
            }
            0
        }
        WM_DPICHANGED => {
            let area = unsafe { &*(lparam as *const RECT) };
            state.dpi.set((wparam & 0xffff) as u32);
            unsafe {
                SetWindowPos(
                    window,
                    null_mut(),
                    area.left,
                    area.top,
                    area.right - area.left,
                    area.bottom - area.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                layout(state, window);
            }
            0
        }
        WM_CLOSE => {
            close();
            0
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}
unsafe fn draw(state: &State, dc: HDC) {
    let scale = |n: i32| n * state.dpi.get() as i32 / 96;
    let label = |value: &str, x: i32, y: i32, w: i32, h: i32, font: HFONT, color: u32| unsafe {
        let mut area = RECT {
            left: scale(x),
            top: scale(y),
            right: scale(x + w),
            bottom: scale(y + h),
        };
        text_aligned(dc, value, &mut area, font, color, DT_LEFT | DT_END_ELLIPSIS);
    };
    let (body, header) = (state.body.get(), state.header.get());
    for (title, y) in [
        ("Speed", 14),
        ("Drives to back up", 192),
        ("Ignored folders", 366),
        ("Program files", 492),
    ] {
        label(title, 20, y, 180, 24, header, BRIGHT);
    }
    for (name, x, y) in [
        ("Files copied at once", 20, 44),
        ("Max files per second", 20, 80),
        ("Max megabytes per second", 20, 148),
        ("From", 20, 322),
        ("To", 246, 322),
        ("Log file", 20, 524),
        ("State file", 20, 560),
    ] {
        label(name, x, y, 178, 28, body, NORMAL);
    }
    label("1 to 8 copy workers", 284, 44, 296, 28, body, MUTED);
    let speed = if state.adaptive.get() {
        "Only used when automatic speed is off"
    } else {
        "Fixed upload limit"
    };
    label(speed, 284, 148, 296, 28, body, MUTED);
    label(
        "Folder names to skip on every drive, one per line",
        150,
        366,
        430,
        24,
        body,
        MUTED,
    );
    for (_, _, _, [x, y, w, h]) in CONTROLS.iter().filter(|c| c.1 != Kind::Button) {
        let outer = RECT {
            left: scale(*x),
            top: scale(*y),
            right: scale(x + w),
            bottom: scale(y + h),
        };
        let line = scale(1).max(1);
        unsafe {
            round_fill(dc, outer, scale(8), BORDER);
            round_fill(
                dc,
                RECT {
                    left: outer.left + line,
                    top: outer.top + line,
                    right: outer.right - line,
                    bottom: outer.bottom - line,
                },
                scale(7),
                FIELD,
            );
        }
    }
}
unsafe fn draw_item(state: &State, item: &DRAWITEMSTRUCT) {
    let scale = |n: i32| n * state.dpi.get() as i32 / 96;
    let (dc, area) = (item.hDC, item.rcItem);
    let on = |flag: u32| item.itemState & flag != 0;
    let id = item.CtlID as u16;
    if id == DRIVES {
        let chosen = on(ODS_SELECTED);
        unsafe { fill(dc, &area, if chosen { 0x00584430 } else { FIELD }) };
        if let Some(drive) = state.drives.borrow().get(item.itemID as usize) {
            let middle = area.left + scale(120);
            let shown = |value: &str, left: i32, right: i32, color: u32| unsafe {
                let mut area = RECT {
                    left,
                    right,
                    ..area
                };
                let style = DT_LEFT | DT_PATH_ELLIPSIS;
                text_aligned(dc, value, &mut area, state.body.get(), color, style);
            };
            let local = if drive.local.is_empty() {
                "New drive"
            } else {
                &drive.local
            };
            shown(local, area.left + scale(8), middle - scale(8), BRIGHT);
            shown(&drive.remote, middle, area.right - scale(8), NORMAL);
        }
        return;
    }
    let caption = CONTROLS.iter().find(|c| c.0 == id).map_or("", |c| c.2);
    unsafe { fill(dc, &area, BACKGROUND) };
    if id == ADAPTIVE {
        let size = scale(18);
        let top = (area.top + area.bottom - size) / 2;
        let square = RECT {
            left: area.left,
            top,
            right: area.left + size,
            bottom: top + size,
        };
        let line = scale(1).max(1);
        let checked = state.adaptive.get();
        let edge = if checked || on(ODS_FOCUS) {
            ACCENT
        } else {
            BORDER
        };
        unsafe {
            round_fill(dc, square, scale(6), edge);
            if checked {
                let pen = CreatePen(PS_SOLID, scale(2), BACKGROUND);
                let old = SelectObject(dc, pen);
                MoveToEx(
                    dc,
                    square.left + scale(4),
                    square.top + scale(9),
                    null_mut(),
                );
                LineTo(dc, square.left + scale(8), square.top + scale(13));
                LineTo(dc, square.left + scale(14), square.top + scale(5));
                SelectObject(dc, old);
                DeleteObject(pen);
            } else {
                let inner = RECT {
                    left: square.left + line,
                    top: square.top + line,
                    right: square.right - line,
                    bottom: square.bottom - line,
                };
                round_fill(dc, inner, scale(5), FIELD);
            }
            let mut area = RECT {
                left: square.right + scale(8),
                ..area
            };
            let color = if on(ODS_FOCUS) { BRIGHT } else { NORMAL };
            text_aligned(dc, caption, &mut area, state.body.get(), color, DT_LEFT);
        }
        return;
    }
    let primary = id == SAVE;
    let face = match (primary, on(ODS_SELECTED)) {
        (true, false) => ACCENT,
        (true, true) => 0x00c08040,
        (false, false) => 0x00383838,
        (false, true) => 0x002e2e2e,
    };
    let color = match (primary, on(ODS_DISABLED)) {
        (true, _) => 0x00101010,
        (false, true) => 0x00707070,
        (false, false) => BRIGHT,
    };
    let line = scale(if on(ODS_FOCUS) { 2 } else { 1 }).max(1);
    let edge = match (on(ODS_FOCUS), primary) {
        (true, true) => BRIGHT,
        (true, false) => ACCENT,
        (false, true) => ACCENT,
        (false, false) => BORDER,
    };
    unsafe {
        round_fill(dc, area, scale(8), edge);
        let inner = RECT {
            left: area.left + line,
            top: area.top + line,
            right: area.right - line,
            bottom: area.bottom - line,
        };
        round_fill(dc, inner, scale(7), face);
        let mut area = area;
        text_aligned(dc, caption, &mut area, state.header.get(), color, DT_CENTER);
    }
}
