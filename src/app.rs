//! The tray icon, its menu, and the hidden window that receives shutdown notices.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::settings::{self, Settings};
use crate::store::Store;
use crate::tracker::{Core, Ev, Shared};
use crate::util::{fmt_duration, lock, log_error, truncate_utf16};
use crate::{autostart, model, tracker, util};

const WM_TRAY: u32 = WM_APP + 1;
const WM_STATE_CHANGED: u32 = WM_APP + 2;
const PBT_APMSUSPEND: usize = 0x4;

const ID_COPY: usize = 10;
const ID_OPEN_LINK: usize = 11;
const ID_OPEN_HISTORY: usize = 20;
const ID_OPEN_NOW: usize = 21;
const ID_OPEN_FOLDER: usize = 22;
const ID_LOOKUP: usize = 30;
const ID_AUTOSTART: usize = 31;
const ID_PAUSE: usize = 32;
const ID_DEBUG: usize = 33;
const ID_LIBRARY: usize = 34;
const ID_CHOOSE_LIBRARY: usize = 35;
const ID_EXIT: usize = 99;

struct App {
    shared: Shared,
    tx: Sender<Ev>,
    dir: PathBuf,
    exe: PathBuf,
    icon: HICON,
    taskbar_created: u32,
}

// HICON is a plain handle value; it's only used from the UI thread.
unsafe impl Send for App {}
unsafe impl Sync for App {}

static APP: OnceLock<App> = OnceLock::new();
static HWND_VALUE: AtomicUsize = AtomicUsize::new(0);

fn app() -> &'static App {
    APP.get().expect("app initialised")
}

pub fn run() {
    std::panic::set_hook(Box::new(|info| log_error(&format!("panic: {info}"))));

    // One copy at a time.
    let _mutex = unsafe { CreateMutexW(None, true, w!("Local\\NowPlayingTracker.SingleInstance")) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            MessageBoxW(
                None,
                w!("Now Playing Tracker is already running.\nLook for its icon in the notification area (system tray)."),
                w!("Now Playing Tracker"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return;
    }

    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("now-playing-tracker.exe"));
    let dir = settings::data_dir(&exe);
    util::init_log(dir.join("debug.log"));
    let settings_path = dir.join("settings.ini");
    let settings = Settings::load(&settings_path);
    util::set_debug(settings.debug_log);
    autostart::refresh_path(&exe);

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let shared: Shared = Arc::new(Mutex::new(Core::new(
        Store::new(&dir),
        settings,
        settings_path,
    )));
    let (tx, rx) = mpsc::channel();

    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let icon = load_tray_icon(hinstance.into());
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let _ = APP.set(App {
        shared: shared.clone(),
        tx: tx.clone(),
        dir,
        exe,
        icon,
        taskbar_created,
    });

    let class = w!("NowPlayingTrackerWindow");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance.into(),
        lpszClassName: class,
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc) };
    // A real (hidden) top-level window: message-only windows don't get shutdown notifications.
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Now Playing Tracker"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            log_error(&format!("could not create window: {e}"));
            return;
        }
    };
    HWND_VALUE.store(hwnd.0 as usize, Ordering::Relaxed);
    tray(NIM_ADD);

    tracker::spawn(shared, tx, rx, notify_ui);

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let _ = app().tx.send(Ev::Quit);
}

/// Called from the tracker thread when something changed: refresh the tooltip.
fn notify_ui() {
    let h = HWND_VALUE.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_STATE_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

fn hwnd() -> HWND {
    HWND(HWND_VALUE.load(Ordering::Relaxed) as *mut _)
}

fn load_tray_icon(hinstance: windows::Win32::Foundation::HINSTANCE) -> HICON {
    unsafe {
        let cx = GetSystemMetrics(SM_CXSMICON);
        let cy = GetSystemMetrics(SM_CYSMICON);
        match LoadImageW(
            hinstance,
            PCWSTR(std::ptr::without_provenance(1)), /* icon resource #1 */
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR,
        ) {
            Ok(h) => HICON(h.0),
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

fn tooltip_text() -> String {
    let core = lock(&app().shared);
    if core.tracking_paused {
        return "Now Playing Tracker (paused)".into();
    }
    match &core.now {
        None => "Now Playing Tracker\nWaiting for Apple Music…".into(),
        Some(np) => {
            let mark = match np.state {
                model::PlayState::Playing => "\u{266A}",
                model::PlayState::Paused => "\u{23F8}",
                _ => "\u{25A0}",
            };
            format!("{mark} {}", np.summary())
        }
    }
}

fn tray(action: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) {
    let a = app();
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd(),
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: a.icon,
        ..Default::default()
    };
    if action != NIM_DELETE {
        let tip = truncate_utf16(&tooltip_text(), nid.szTip.len() - 1);
        nid.szTip[..tip.len()].copy_from_slice(&tip);
    }
    unsafe {
        let _ = Shell_NotifyIconW(action, &nid);
    }
}

fn save_and_quit(reason: &str) {
    lock(&app().shared).final_save(reason);
    tray(NIM_DELETE);
    unsafe {
        let _ = DestroyWindow(hwnd());
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(a) = APP.get() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                show_menu();
            }
            LRESULT(0)
        }
        WM_STATE_CHANGED => {
            tray(NIM_MODIFY);
            LRESULT(0)
        }
        // Windows is shutting down / signing out: save right now, before anything is killed.
        WM_QUERYENDSESSION => {
            lock(&a.shared).final_save("shutdown");
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                lock(&a.shared).final_save("shutdown");
                tray(NIM_DELETE);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            if wparam.0 == PBT_APMSUSPEND {
                lock(&a.shared).final_save("sleep");
            }
            LRESULT(1)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if m == a.taskbar_created && m != 0 => {
            // Explorer restarted: the tray icon must be added again.
            tray(NIM_ADD);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn show_menu() {
    let a = app();
    let (header, detail, has_link, lookup_on, paused, debug_on, library_on, library_status) = {
        let core = lock(&a.shared);
        let (header, detail, has_link) = match &core.now {
            None => ("Waiting for Apple Music…".to_string(), String::new(), false),
            Some(np) => {
                let t = &np.track;
                let mut parts = Vec::new();
                if !t.album.is_empty() {
                    parts.push(t.album.clone());
                }
                if let Some(n) = t.track_number {
                    parts.push(match t.disc_number {
                        Some(d) if d > 1 => format!("disc {d} track {n}"),
                        _ => format!("track {n}"),
                    });
                }
                if !t.genre.is_empty() {
                    parts.push(t.genre.clone());
                }
                parts.push(format!("{} \u{00B7} {}", np.state.label(), np.position));
                if let Some(d) = t.duration_sec {
                    parts
                        .last_mut()
                        .unwrap()
                        .push_str(&format!(" / {}", fmt_duration(d)));
                }
                (
                    format!("\u{266A}  {}", np.summary()),
                    parts.join("  \u{00B7}  "),
                    t.apple_music_url.is_some(),
                )
            }
        };
        (
            header,
            detail,
            has_link,
            core.settings.online_lookup,
            core.tracking_paused,
            core.settings.debug_log,
            core.settings.read_library,
            core.library_status.clone(),
        )
    };

    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let text = HSTRING::from(text.replace('&', "&&"));
            let _ = AppendMenuW(menu, flags, id, &text);
        };
        let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
        add(MF_STRING | MF_DISABLED, 0, &header);
        if !detail.is_empty() {
            add(MF_STRING | MF_DISABLED, 0, &format!("      {detail}"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        add(
            MF_STRING,
            ID_COPY,
            "Copy title + artist (for Apple Music search)",
        );
        add(
            MF_STRING | if has_link { MF_ENABLED } else { MF_GRAYED },
            ID_OPEN_LINK,
            "Open song on music.apple.com",
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        add(MF_STRING, ID_OPEN_HISTORY, "Open history (history.csv)");
        add(
            MF_STRING,
            ID_OPEN_NOW,
            "Open last song details (now_playing.json)",
        );
        add(MF_STRING, ID_OPEN_FOLDER, "Open data folder");
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        add(
            MF_STRING | check(library_on),
            ID_LIBRARY,
            &if library_on && !library_status.is_empty() {
                format!("Use my library edits (library: {library_status})")
            } else {
                "Use my library edits (track #, disc, genre, year)".to_string()
            },
        );
        add(MF_STRING, ID_CHOOSE_LIBRARY, "Choose library file…");
        add(
            MF_STRING | check(lookup_on),
            ID_LOOKUP,
            "Online lookup (track number, year, link)",
        );
        add(
            MF_STRING | check(autostart::is_enabled()),
            ID_AUTOSTART,
            "Start with Windows",
        );
        add(MF_STRING | check(paused), ID_PAUSE, "Pause tracking");
        add(MF_STRING | check(debug_on), ID_DEBUG, "Debug log");
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        add(MF_STRING, ID_EXIT, "Exit");

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd());
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd(),
            None,
        );
        let _ = PostMessageW(hwnd(), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        on_command(cmd.0 as usize);
    }
}

fn on_command(id: usize) {
    let a = app();
    match id {
        ID_COPY => {
            let text = lock(&a.shared)
                .now
                .as_ref()
                .map(|np| np.track.search_text());
            if let Some(t) = text {
                copy_to_clipboard(&t);
            }
        }
        ID_OPEN_LINK => {
            let url = lock(&a.shared)
                .now
                .as_ref()
                .and_then(|np| np.track.apple_music_url.clone());
            if let Some(u) = url {
                open(&u);
            }
        }
        ID_OPEN_HISTORY => {
            let p = lock(&a.shared).store.history_path().to_path_buf();
            if p.exists() {
                open(&p.to_string_lossy());
            } else {
                open(&a.dir.to_string_lossy());
            }
        }
        ID_OPEN_NOW => {
            let p = a.dir.join("now_playing.json");
            if p.exists() {
                unsafe {
                    // JSON often has no default app; Notepad always works.
                    ShellExecuteW(
                        hwnd(),
                        w!("open"),
                        w!("notepad.exe"),
                        &HSTRING::from(format!("\"{}\"", p.display())),
                        None,
                        SW_SHOWNORMAL,
                    );
                }
            }
        }
        ID_OPEN_FOLDER => open(&a.dir.to_string_lossy()),
        ID_LOOKUP => {
            let mut core = lock(&a.shared);
            core.settings.online_lookup = !core.settings.online_lookup;
            core.settings.save(&core.settings_path);
            drop(core);
            let _ = a.tx.send(Ev::Refresh);
        }
        ID_AUTOSTART => {
            let on = autostart::is_enabled();
            if !autostart::set(&a.exe, !on) {
                log_error("could not change the Start with Windows setting");
            }
        }
        ID_PAUSE => {
            let mut core = lock(&a.shared);
            core.tracking_paused = !core.tracking_paused;
            let resumed = !core.tracking_paused;
            drop(core);
            if resumed {
                let _ = a.tx.send(Ev::Refresh);
            }
            tray(NIM_MODIFY);
        }
        ID_DEBUG => {
            let mut core = lock(&a.shared);
            core.settings.debug_log = !core.settings.debug_log;
            util::set_debug(core.settings.debug_log);
            core.settings.save(&core.settings_path);
            drop(core);
            let _ = a.tx.send(Ev::Refresh); // log the current state right away
        }
        ID_LIBRARY => {
            let mut core = lock(&a.shared);
            core.settings.read_library = !core.settings.read_library;
            core.settings.save(&core.settings_path);
            drop(core);
            let _ = a.tx.send(Ev::Refresh);
        }
        ID_CHOOSE_LIBRARY => {
            let current = lock(&a.shared).settings.library_file();
            if let Some(path) = choose_library_file(current.as_deref()) {
                let mut core = lock(&a.shared);
                core.settings.library_path = path;
                core.settings.read_library = true;
                core.settings.save(&core.settings_path);
                drop(core);
                let _ = a.tx.send(Ev::Refresh);
            }
        }
        ID_EXIT => save_and_quit("exit"),
        _ => {}
    }
}

/// Standard "Open" dialog for Library.musicdb. Returns the chosen path.
fn choose_library_file(current: Option<&std::path::Path>) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let filter: Vec<u16> =
        "Apple Music library (Library.musicdb)\0Library.musicdb;*.musicdb\0All files\0*.*\0\0"
            .encode_utf16()
            .collect();
    let mut file = [0u16; 1024];
    let dir = current
        .and_then(|p| p.parent())
        .map(|d| HSTRING::from(d.as_os_str()))
        .unwrap_or_default();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd(),
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrInitialDir: if dir.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(dir.as_ptr())
        },
        lpstrTitle: w!("Choose Apple Music's Library.musicdb"),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        return None;
    }
    let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
    Some(String::from_utf16_lossy(&file[..len]))
}

fn open(target: &str) {
    unsafe {
        ShellExecuteW(
            hwnd(),
            w!("open"),
            &HSTRING::from(target),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

fn copy_to_clipboard(text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if OpenClipboard(hwnd()).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let ptr = GlobalLock(mem) as *mut u16;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                let _ = GlobalUnlock(mem);
                let _ = SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(mem.0));
            }
        }
        let _ = CloseClipboard();
    }
}
