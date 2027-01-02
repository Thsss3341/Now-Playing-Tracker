//! The tray icon, its menu, and the hidden window that receives shutdown notices.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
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
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_LARGE_ICON,
    NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::settings::{self, Settings};
use crate::store::Store;
use crate::tracker::{Core, Ev, Shared};
use crate::util::{lock, log_error, truncate_utf16};
use crate::{autostart, model, tracker, util};

const WM_TRAY: u32 = WM_APP + 1;
const WM_STATE_CHANGED: u32 = WM_APP + 2;
const PBT_APMSUSPEND: usize = 0x4;
const TIMER_TRAY_RETRY: usize = 1;
/// At sign-in the taskbar may not be ready yet: keep trying for ~2 minutes.
const TRAY_RETRIES: u32 = 40;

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
const ID_STARTUP_NOTE: usize = 36;
const ID_EXIT: usize = 99;

struct App {
    shared: Shared,
    tx: Sender<Ev>,
    dir: PathBuf,
    exe: PathBuf,
    icon: HICON,
    big_icon: HICON,
    taskbar_created: u32,
}

// HICON is a plain handle value; it's only used from the UI thread.
unsafe impl Send for App {}
unsafe impl Sync for App {}

static APP: OnceLock<App> = OnceLock::new();
static HWND_VALUE: AtomicUsize = AtomicUsize::new(0);
/// The start-up "last played" notification is still to be shown.
static NOTE_PENDING: AtomicBool = AtomicBool::new(false);
static TRAY_TRIES: AtomicU32 = AtomicU32::new(0);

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
    let icon = load_icon(hinstance.into(), SM_CXSMICON, SM_CYSMICON);
    let big_icon = load_icon(hinstance.into(), SM_CXICON, SM_CYICON);
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let _ = APP.set(App {
        shared: shared.clone(),
        tx: tx.clone(),
        dir,
        exe,
        icon,
        big_icon,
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
    {
        let core = lock(&shared);
        let show = core.last_from_file && core.settings.startup_notification;
        NOTE_PENDING.store(show, Ordering::Relaxed);
    }
    add_tray_icon();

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

fn load_icon(
    hinstance: windows::Win32::Foundation::HINSTANCE,
    w: SYSTEM_METRICS_INDEX,
    h: SYSTEM_METRICS_INDEX,
) -> HICON {
    unsafe {
        let cx = GetSystemMetrics(w);
        let cy = GetSystemMetrics(h);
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

/// The last played song, ready to show: used by the tooltip, the menu and the notification.
struct Glance {
    /// Set when the song comes from before a restart: "saved 2027-01-01 22:44".
    saved: Option<String>,
    mark: &'static str,
    summary: String,
    details: String,
    /// "Stopped at 2:31 / 4:05", or "playing · 2:31 / 4:05" for this session's song.
    position: String,
}

fn glance(core: &Core) -> Option<Glance> {
    let np = core.last.as_ref()?;
    let pos = core.last_position_line().unwrap_or_default();
    let live = !core.last_from_file;
    let mark = match np.state {
        model::PlayState::Playing if live => "\u{266A}",
        model::PlayState::Paused if live => "\u{23F8}",
        _ if live => "\u{25A0}",
        _ => "\u{266A}",
    };
    let saved = np.updated_at.get(..16).unwrap_or(&np.updated_at);
    Some(Glance {
        saved: (!live).then(|| format!("saved {saved}")),
        mark,
        summary: np.summary(),
        details: np.details_line(),
        position: if live {
            format!("{} \u{00B7} {pos}", np.state.label())
        } else {
            format!("Stopped at {pos}")
        },
    })
}

fn join_lines(lines: impl IntoIterator<Item = String>) -> String {
    lines
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tooltip_text() -> String {
    let core = lock(&app().shared);
    let prefix = if core.tracking_paused {
        "(tracking paused) "
    } else {
        ""
    };
    let Some(g) = glance(&core) else {
        return format!("{prefix}Now Playing Tracker\nNo song played yet");
    };
    let first = if g.saved.is_some() {
        format!("{prefix}Last played: {}", g.summary)
    } else {
        format!("{prefix}{} {}", g.mark, g.summary)
    };
    join_lines([first, g.details, g.position])
}

fn base_nid() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd(),
        uID: 1,
        ..Default::default()
    }
}

fn tray(action: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) -> bool {
    let mut nid = base_nid();
    if action != NIM_DELETE {
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = app().icon;
        let tip = truncate_utf16(&tooltip_text(), nid.szTip.len() - 1);
        nid.szTip[..tip.len()].copy_from_slice(&tip);
    }
    unsafe { Shell_NotifyIconW(action, &nid) }.as_bool()
}

/// Add the tray icon; if the taskbar isn't ready (early at sign-in), retry on a timer.
fn add_tray_icon() {
    if tray(NIM_ADD) {
        unsafe {
            let _ = KillTimer(hwnd(), TIMER_TRAY_RETRY);
        }
        show_startup_note();
    } else if TRAY_TRIES.fetch_add(1, Ordering::Relaxed) < TRAY_RETRIES {
        unsafe { SetTimer(hwnd(), TIMER_TRAY_RETRY, 3000, None) };
    } else {
        log_error("could not add the tray icon");
        unsafe {
            let _ = KillTimer(hwnd(), TIMER_TRAY_RETRY);
        }
    }
}

/// Windows notification with the song from before the restart, shown once at start-up.
fn show_startup_note() {
    if !NOTE_PENDING.swap(false, Ordering::Relaxed) {
        return;
    }
    let Some(g) = glance(&lock(&app().shared)) else {
        return;
    };
    let mut nid = base_nid();
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
    nid.hBalloonIcon = app().big_icon;
    let title = truncate_utf16("Last played song", nid.szInfoTitle.len() - 1);
    nid.szInfoTitle[..title.len()].copy_from_slice(&title);
    let when = format!("{} \u{00B7} {}", g.position, g.saved.unwrap_or_default());
    let body = truncate_utf16(
        &join_lines([g.summary, g.details, when]),
        nid.szInfo.len() - 1,
    );
    nid.szInfo[..body.len()].copy_from_slice(&body);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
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
        WM_TIMER if wparam.0 == TIMER_TRAY_RETRY => {
            add_tray_icon();
            LRESULT(0)
        }
        m if m == a.taskbar_created && m != 0 => {
            // Explorer restarted (or just became ready): the tray icon must be added again.
            add_tray_icon();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn show_menu() {
    let a = app();
    let (song, has_link, lookup_on, paused, debug_on, library_on, library_status, note_on) = {
        let core = lock(&a.shared);
        (
            glance(&core),
            core.last
                .as_ref()
                .is_some_and(|np| np.track.apple_music_url.is_some()),
            core.settings.online_lookup,
            core.tracking_paused,
            core.settings.debug_log,
            core.settings.read_library,
            core.library_status.clone(),
            core.settings.startup_notification,
        )
    };

    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let text = HSTRING::from(text.replace('&', "&&"));
            let _ = AppendMenuW(menu, flags, id, &text);
        };
        let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
        match &song {
            None => add(MF_STRING | MF_DISABLED, 0, "No song played yet"),
            Some(g) => {
                if let Some(saved) = &g.saved {
                    add(
                        MF_STRING | MF_DISABLED,
                        0,
                        &format!("Last played before restart ({saved})"),
                    );
                }
                add(
                    MF_STRING | MF_DISABLED,
                    0,
                    &format!("{}  {}", g.mark, g.summary),
                );
                for line in [&g.details, &g.position] {
                    if !line.is_empty() {
                        add(MF_STRING | MF_DISABLED, 0, &format!("      {line}"));
                    }
                }
            }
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
            MF_STRING | check(note_on),
            ID_STARTUP_NOTE,
            "Show last song at startup",
        );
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
                .last
                .as_ref()
                .map(|np| np.track.search_text());
            if let Some(t) = text {
                copy_to_clipboard(&t);
            }
        }
        ID_OPEN_LINK => {
            let url = lock(&a.shared)
                .last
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
        ID_STARTUP_NOTE => {
            let mut core = lock(&a.shared);
            core.settings.startup_notification = !core.settings.startup_notification;
            core.settings.save(&core.settings_path);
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
