#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::Duration;

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, RedrawWindow, ScreenToClient, HDC, HMONITOR, RDW_ALLCHILDREN,
    RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EnumWindows, FindWindowExW, FindWindowW, GetCursorPos, GetMessageW,
    KillTimer, LoadCursorW, LoadIconW, MessageBoxW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SendMessageTimeoutW, SetForegroundWindow, SetTimer, SetWindowPos,
    TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDI_APPLICATION,
    MB_ICONERROR, MB_OK, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SMTO_NORMAL,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_COMMAND,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_NULL, WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSEXW,
    WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const ID_MENU_CHANGE: usize = 1001;
const ID_MENU_PAUSE: usize = 1002;
const ID_MENU_AUTOSTART: usize = 1003;
const ID_MENU_FIT_COVER: usize = 1004;
const ID_MENU_FIT_CONTAIN: usize = 1005;
const ID_MENU_FIT_STRETCH: usize = 1006;
const ID_MENU_EXIT: usize = 1007;

const TIMER_REBUILD_DISPLAY: usize = 1;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitMode {
    Cover,   // 铺满裁切（无黑边，不变形）
    Contain, // 完整显示（不裁切，可能有黑边）
    Stretch, // 拉伸铺满（无黑边，不裁切，轻微改变比例）
}

impl FitMode {
    fn to_str(self) -> &'static str {
        match self {
            FitMode::Cover => "cover",
            FitMode::Contain => "contain",
            FitMode::Stretch => "stretch",
        }
    }

    fn from_str(s: &str) -> Self {
        match s.trim() {
            "contain" => FitMode::Contain,
            "stretch" => FitMode::Stretch,
            _ => FitMode::Cover,
        }
    }
}

struct AppState {
    video_path: String,
    fit_mode: FitMode,
    is_paused: bool,
    parent_hwnd: HWND,
    wallpapers: Vec<(HWND, Child)>,
}

thread_local! {
    static STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

fn show_error(msg: &str) {
    let text: Vec<u16> = msg.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = "动态壁纸 - 提示".encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn app_dir_file(name: &str) -> Option<PathBuf> {
    env::current_exe().ok()?.parent().map(|d| d.join(name))
}

fn save_last_video(path: &str) {
    if let Some(p) = app_dir_file("last_video.txt") {
        let _ = fs::write(p, path);
    }
}

fn load_last_video() -> Option<String> {
    let p = app_dir_file("last_video.txt")?;
    let content = fs::read_to_string(p).ok()?;
    let trimmed = content.trim().to_string();
    if !trimmed.is_empty() && Path::new(&trimmed).exists() {
        Some(trimmed)
    } else {
        None
    }
}

fn save_fit_mode(mode: FitMode) {
    if let Some(p) = app_dir_file("fit_mode.txt") {
        let _ = fs::write(p, mode.to_str());
    }
}

fn load_fit_mode() -> FitMode {
    app_dir_file("fit_mode.txt")
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| FitMode::from_str(&s))
        .unwrap_or(FitMode::Cover)
}

unsafe fn is_autostart_enabled() -> bool {
    let subkey = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value_name = w!("RustVideoWallpaper");
    let mut hkey: HKEY = null_mut();
    if RegOpenKeyExW(HKEY_CURRENT_USER, subkey, 0, KEY_READ, &mut hkey) != 0 {
        return false;
    }
    let exists = RegQueryValueExW(hkey, value_name, null(), null_mut(), null_mut(), null_mut()) == 0;
    RegCloseKey(hkey);
    exists
}

unsafe fn set_autostart(enable: bool) -> Result<(), String> {
    let subkey = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value_name = w!("RustVideoWallpaper");
    let mut hkey: HKEY = null_mut();

    let err = RegOpenKeyExW(HKEY_CURRENT_USER, subkey, 0, KEY_WRITE, &mut hkey);
    if err != 0 {
        return Err(format!("打开注册表失败，错误码: {err}"));
    }

    let res = if enable {
        let exe = env::current_exe().map_err(|e| e.to_string())?;
        let cmd_str = format!("\"{}\" --autostart", exe.display());
        let wide: Vec<u16> = cmd_str.encode_utf16().chain(Some(0)).collect();
        let set_err = RegSetValueExW(
            hkey,
            value_name,
            0,
            REG_SZ,
            wide.as_ptr() as *const u8,
            (wide.len() * 2) as u32,
        );
        if set_err == 0 {
            Ok(())
        } else {
            Err(format!("写入开机自启注册表失败，错误码: {set_err}"))
        }
    } else {
        let del_err = RegDeleteValueW(hkey, value_name);
        if del_err == 0 || del_err == 2 {
            Ok(())
        } else {
            Err(format!("移除开机自启失败，错误码: {del_err}"))
        }
    };

    RegCloseKey(hkey);
    res
}

fn pick_video_file() -> Option<String> {
    let mut file_buf = vec![0u16; 4096];
    let filter = w!(
        "视频文件 (*.mp4;*.mkv;*.mov;*.webm;*.avi;*.gif)\0*.mp4;*.mkv;*.mov;*.webm;*.avi;*.gif\0所有文件 (*.*)\0*.*\0\0"
    );

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter;
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = w!("选择要设为动态壁纸的视频");
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }

    let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    Some(String::from_utf16_lossy(&file_buf[..len]))
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

fn send_ipc_to_all(count: usize, cmd_bytes: &[u8]) {
    for idx in 0..count {
        let pipe_name = format!(r"\\.\pipe\rust_wp_mpv_ipc_{idx}");
        if let Ok(mut pipe) = OpenOptions::new().write(true).open(&pipe_name) {
            let _ = pipe.write_all(cmd_bytes);
        }
    }
}

fn apply_fit_mode_ipc(count: usize, mode: FitMode) {
    match mode {
        FitMode::Cover => send_ipc_to_all(count, b"set keepaspect yes\nset panscan 1.0\n"),
        FitMode::Contain => send_ipc_to_all(count, b"set keepaspect yes\nset panscan 0.0\n"),
        FitMode::Stretch => send_ipc_to_all(count, b"set keepaspect no\nset panscan 0.0\n"),
    }
}

unsafe fn enum_monitors() -> Vec<RECT> {
    unsafe extern "system" fn enum_monitors_proc(
        _hmonitor: HMONITOR,
        _hdc: HDC,
        lprc_monitor: *mut RECT,
        lparam: LPARAM,
    ) -> i32 {
        if !lprc_monitor.is_null() {
            let list = &mut *(lparam as *mut Vec<RECT>);
            list.push(*lprc_monitor);
        }
        1
    }

    let mut monitors: Vec<RECT> = Vec::new();
    EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(enum_monitors_proc),
        &mut monitors as *mut Vec<RECT> as LPARAM,
    );
    monitors
}

unsafe fn find_workerw() -> Option<HWND> {
    let progman = FindWindowW(w!("Progman"), null());
    if progman.is_null() {
        return None;
    }

    let mut result: usize = 0;
    SendMessageTimeoutW(progman, 0x052C, 0x0D, 1, SMTO_NORMAL, 1000, &mut result);

    let workerw_in_progman = FindWindowExW(progman, null_mut(), w!("WorkerW"), null());
    if !workerw_in_progman.is_null() {
        return Some(workerw_in_progman);
    }

    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        let def_view = FindWindowExW(hwnd, null_mut(), w!("SHELLDLL_DefView"), null());
        if !def_view.is_null() {
            let workerw = FindWindowExW(null_mut(), hwnd, w!("WorkerW"), null());
            if !workerw.is_null() {
                let out = &mut *(lparam as *mut HWND);
                *out = workerw;
                return 0;
            }
        }
        1
    }

    let mut workerw: HWND = null_mut();
    EnumWindows(Some(enum_windows_proc), &mut workerw as *mut HWND as LPARAM);
    if !workerw.is_null() {
        return Some(workerw);
    }

    None
}

fn find_mpv_exe() -> Option<PathBuf> {
    if let Ok(exe_path) = env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            let local_mpv = dir.join("mpv.exe");
            if local_mpv.exists() {
                return Some(local_mpv);
            }
        }
    }
    None
}

fn spawn_mpv(
    hwnd: HWND,
    video_path: &str,
    pipe_name: &str,
    fit_mode: FitMode,
    is_paused: bool,
) -> Result<Child, String> {
    let mpv_path = find_mpv_exe().unwrap_or_else(|| PathBuf::from("mpv.exe"));
    let wid_arg = format!("--wid={}", hwnd as usize);
    let ipc_arg = format!("--input-ipc-server={pipe_name}");

    let (aspect_arg, panscan_arg) = match fit_mode {
        FitMode::Cover => ("--keepaspect=yes", "--panscan=1.0"),
        FitMode::Contain => ("--keepaspect=yes", "--panscan=0.0"),
        FitMode::Stretch => ("--keepaspect=no", "--panscan=0.0"),
    };

    let mut cmd = Command::new(&mpv_path);
    cmd.args([
        &wid_arg,
        "--no-config",
        "--loop-file=inf",
        "--no-audio",
        "--hwdec=auto-safe",
        "--vo=gpu",
        "--gpu-api=d3d11",
        aspect_arg,
        panscan_arg,
        "--no-osc",
        "--no-osd-bar",
        "--no-input-default-bindings",
        "--input-vo-keyboard=no",
        "--keep-open=no",
        &ipc_arg,
    ]);
    if is_paused {
        cmd.arg("--pause");
    }
    cmd.arg(video_path);
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn().map_err(|e| {
        format!(
            "无法启动 mpv.exe！\n\n尝试路径: {}\n系统错误: {e}",
            mpv_path.display()
        )
    })
}

/// 销毁旧壁纸实例，并根据当前显示器布局重新创建
unsafe fn rebuild_wallpapers(state: &mut AppState) -> Result<(), String> {
    for (hwnd, mut child) in state.wallpapers.drain(..) {
        let _ = child.kill();
        let _ = child.wait();
        DestroyWindow(hwnd);
    }

    if !state.parent_hwnd.is_null() {
        RedrawWindow(
            state.parent_hwnd,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }

    let parent_hwnd = find_workerw()
        .or_else(|| {
            let p = FindWindowW(w!("Progman"), null());
            if p.is_null() { None } else { Some(p) }
        })
        .ok_or_else(|| "未能定位到 Windows 桌面窗口（Progman/WorkerW）。".to_string())?;

    state.parent_hwnd = parent_hwnd;

    let monitors = enum_monitors();
    if monitors.is_empty() {
        return Err("未检测到可用的显示器。".to_string());
    }

    let hinstance = GetModuleHandleW(null());
    let class_name = w!("RustVideoWallpaperSurface");

    for (idx, rect) in monitors.iter().enumerate() {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;

        let mut origin = POINT {
            x: rect.left,
            y: rect.top,
        };
        ScreenToClient(parent_hwnd, &mut origin);

        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW,
            class_name,
            w!("RustVideoWallpaperSurface"),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            origin.x,
            origin.y,
            w,
            h,
            parent_hwnd,
            null_mut(),
            hinstance,
            null(),
        );

        if hwnd.is_null() {
            continue;
        }

        SetWindowPos(
            hwnd,
            null_mut(),
            origin.x,
            origin.y,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        let pipe_name = format!(r"\\.\pipe\rust_wp_mpv_ipc_{idx}");
        match spawn_mpv(hwnd, &state.video_path, &pipe_name, state.fit_mode, state.is_paused) {
            Ok(child) => state.wallpapers.push((hwnd, child)),
            Err(err) => {
                DestroyWindow(hwnd);
                for (h_old, mut c_old) in state.wallpapers.drain(..) {
                    let _ = c_old.kill();
                    let _ = c_old.wait();
                    DestroyWindow(h_old);
                }
                return Err(err);
            }
        }
    }

    if state.wallpapers.is_empty() {
        return Err("未能创建任何显示器壁纸窗口。".to_string());
    }

    Ok(())
}

unsafe extern "system" fn surface_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn controller_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE => {
            // 屏幕数量、开关或分辨率变化时，延迟 500ms 等待 Windows 桌面重排完成后重建壁纸
            SetTimer(hwnd, TIMER_REBUILD_DISPLAY, 500, None);
            0
        }
        WM_TIMER => {
            if wparam == TIMER_REBUILD_DISPLAY {
                KillTimer(hwnd, TIMER_REBUILD_DISPLAY);
                STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        let _ = rebuild_wallpapers(state);
                    }
                });
            }
            0
        }
        WM_TRAYICON => {
            if (lparam as u32) == WM_RBUTTONUP {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                let hmenu = CreatePopupMenu();

                AppendMenuW(hmenu, MF_STRING, ID_MENU_CHANGE, w!("更换视频..."));

                let (is_paused, fit_mode) = STATE.with(|cell| {
                    let guard = cell.borrow();
                    guard
                        .as_ref()
                        .map(|s| (s.is_paused, s.fit_mode))
                        .unwrap_or((false, FitMode::Cover))
                });

                let pause_flag = if is_paused {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING | MF_UNCHECKED
                };
                AppendMenuW(hmenu, pause_flag, ID_MENU_PAUSE, w!("暂停播放"));

                AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
                AppendMenuW(
                    hmenu,
                    MF_STRING | if fit_mode == FitMode::Cover { MF_CHECKED } else { MF_UNCHECKED },
                    ID_MENU_FIT_COVER,
                    w!("画面比例：铺满裁切 (无黑边)"),
                );
                AppendMenuW(
                    hmenu,
                    MF_STRING | if fit_mode == FitMode::Contain { MF_CHECKED } else { MF_UNCHECKED },
                    ID_MENU_FIT_CONTAIN,
                    w!("画面比例：完整居中 (保留全部)"),
                );
                AppendMenuW(
                    hmenu,
                    MF_STRING | if fit_mode == FitMode::Stretch { MF_CHECKED } else { MF_UNCHECKED },
                    ID_MENU_FIT_STRETCH,
                    w!("画面比例：拉伸贴合 (强行铺满)"),
                );

                AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
                let autostart_flag = if is_autostart_enabled() {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING | MF_UNCHECKED
                };
                AppendMenuW(hmenu, autostart_flag, ID_MENU_AUTOSTART, w!("开机自启动"));

                AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
                AppendMenuW(hmenu, MF_STRING, ID_MENU_EXIT, w!("退出壁纸"));

                SetForegroundWindow(hwnd);
                TrackPopupMenu(
                    hmenu,
                    TPM_BOTTOMALIGN | TPM_LEFTALIGN | TPM_RIGHTBUTTON,
                    pt.x,
                    pt.y,
                    0,
                    hwnd,
                    null(),
                );
                PostMessageW(hwnd, WM_NULL, 0, 0);
                DestroyMenu(hmenu);
            }
            0
        }
        WM_COMMAND => {
            let cmd = wparam & 0xFFFF;
            match cmd {
                ID_MENU_CHANGE => {
                    if let Some(new_path) = pick_video_file() {
                        save_last_video(&new_path);
                        STATE.with(|cell| {
                            if let Some(state) = cell.borrow_mut().as_mut() {
                                state.video_path = new_path.clone();
                                state.is_paused = false;
                                let count = state.wallpapers.len();
                                let load_cmd = format!(
                                    "{{\"command\":[\"loadfile\",\"{}\",\"replace\"]}}\n",
                                    json_escape(&new_path)
                                );
                                send_ipc_to_all(count, load_cmd.as_bytes());
                                send_ipc_to_all(count, b"set pause no\n");
                            }
                        });
                    }
                }
                ID_MENU_PAUSE => {
                    STATE.with(|cell| {
                        if let Some(state) = cell.borrow_mut().as_mut() {
                            state.is_paused = !state.is_paused;
                            let cmd_bytes: &[u8] = if state.is_paused {
                                b"set pause yes\n"
                            } else {
                                b"set pause no\n"
                            };
                            send_ipc_to_all(state.wallpapers.len(), cmd_bytes);
                        }
                    });
                }
                ID_MENU_FIT_COVER | ID_MENU_FIT_CONTAIN | ID_MENU_FIT_STRETCH => {
                    let new_mode = match cmd {
                        ID_MENU_FIT_CONTAIN => FitMode::Contain,
                        ID_MENU_FIT_STRETCH => FitMode::Stretch,
                        _ => FitMode::Cover,
                    };
                    save_fit_mode(new_mode);
                    STATE.with(|cell| {
                        if let Some(state) = cell.borrow_mut().as_mut() {
                            state.fit_mode = new_mode;
                            apply_fit_mode_ipc(state.wallpapers.len(), new_mode);
                        }
                    });
                }
                ID_MENU_AUTOSTART => {
                    let target = !is_autostart_enabled();
                    if let Err(err) = set_autostart(target) {
                        show_error(&err);
                    }
                }
                ID_MENU_EXIT => {
                    PostQuitMessage(0);
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let is_autostart = args.iter().any(|a| a == "--autostart");

    let video_path = if is_autostart {
        match load_last_video() {
            Some(p) => p,
            None => return,
        }
    } else if let Some(p) = args.get(1) {
        save_last_video(p);
        p.clone()
    } else {
        match pick_video_file() {
            Some(p) => {
                save_last_video(&p);
                p
            }
            None => return,
        }
    };

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        if is_autostart {
            for _ in 0..20 {
                if find_workerw().is_some() && !enum_monitors().is_empty() {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }
        }

        let hinstance = GetModuleHandleW(null());

        // 注册壁纸子窗口类
        let surface_class = w!("RustVideoWallpaperSurface");
        let mut wc_surface: WNDCLASSEXW = std::mem::zeroed();
        wc_surface.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
        wc_surface.style = CS_HREDRAW | CS_VREDRAW;
        wc_surface.lpfnWndProc = Some(surface_wnd_proc);
        wc_surface.hInstance = hinstance;
        wc_surface.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc_surface.lpszClassName = surface_class;
        RegisterClassExW(&wc_surface);

        // 注册隐藏的顶级控制窗口类（专门接收 WM_DISPLAYCHANGE 与托盘消息）
        let ctrl_class = w!("RustVideoWallpaperController");
        let mut wc_ctrl: WNDCLASSEXW = std::mem::zeroed();
        wc_ctrl.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
        wc_ctrl.lpfnWndProc = Some(controller_wnd_proc);
        wc_ctrl.hInstance = hinstance;
        wc_ctrl.lpszClassName = ctrl_class;
        RegisterClassExW(&wc_ctrl);

        let ctrl_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            ctrl_class,
            w!("RustVideoWallpaperController"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );

        if ctrl_hwnd.is_null() {
            if !is_autostart {
                show_error("创建控制窗口失败。");
            }
            return;
        }

        let mut init_state = AppState {
            video_path,
            fit_mode: load_fit_mode(),
            is_paused: false,
            parent_hwnd: null_mut(),
            wallpapers: Vec::new(),
        };

        if let Err(err) = rebuild_wallpapers(&mut init_state) {
            DestroyWindow(ctrl_hwnd);
            if !is_autostart {
                show_error(&err);
            }
            return;
        }

        // 检查首个 mpv 是否启动即崩溃
        thread::sleep(Duration::from_millis(600));
        if let Some((_, first_child)) = init_state.wallpapers.first_mut() {
            if let Ok(Some(status)) = first_child.try_wait() {
                for (hwnd, mut child) in init_state.wallpapers.drain(..) {
                    let _ = child.kill();
                    let _ = child.wait();
                    DestroyWindow(hwnd);
                }
                DestroyWindow(ctrl_hwnd);
                if !is_autostart {
                    show_error(&format!("mpv.exe 启动后立即异常退出（退出码: {status}）。"));
                }
                return;
            }
        }

        STATE.with(|cell| {
            *cell.borrow_mut() = Some(init_state);
        });

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = ctrl_hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        let tip: Vec<u16> = "Rust 动态壁纸 (右键菜单)".encode_utf16().collect();
        let copy_len = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
        Shell_NotifyIconW(NIM_ADD, &mut nid);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        Shell_NotifyIconW(NIM_DELETE, &mut nid);
        STATE.with(|cell| {
            if let Some(mut state) = cell.borrow_mut().take() {
                for (hwnd, mut child) in state.wallpapers.drain(..) {
                    let _ = child.kill();
                    let _ = child.wait();
                    DestroyWindow(hwnd);
                }
                if !state.parent_hwnd.is_null() {
                    RedrawWindow(
                        state.parent_hwnd,
                        null(),
                        null_mut(),
                        RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
                    );
                }
            }
        });
        DestroyWindow(ctrl_hwnd);
    }
}
