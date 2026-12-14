#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    LoadCursorW, LoadIconW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, TrackPopupMenu, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDI_APPLICATION, MB_ICONERROR, MB_OK, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SMTO_NORMAL, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_COMMAND, WM_DESTROY, WM_NULL,
    WM_RBUTTONUP, WM_USER, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_VISIBLE,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const ID_MENU_CHANGE: usize = 1001;
const ID_MENU_PAUSE: usize = 1002;
const ID_MENU_AUTOSTART: usize = 1003;
const ID_MENU_EXIT: usize = 1004;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static MONITOR_COUNT: AtomicUsize = AtomicUsize::new(0);
static IS_PAUSED: AtomicBool = AtomicBool::new(false);

fn show_error(msg: &str) {
    let text: Vec<u16> = msg.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = "动态壁纸 - 提示".encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn config_path() -> Option<PathBuf> {
    env::current_exe()
        .ok()?
        .parent()
        .map(|dir| dir.join("last_video.txt"))
}

fn save_last_video(path: &str) {
    if let Some(cfg) = config_path() {
        let _ = fs::write(cfg, path);
    }
}

fn load_last_video() -> Option<String> {
    let cfg = config_path()?;
    let content = fs::read_to_string(cfg).ok()?;
    let trimmed = content.trim().to_string();
    if !trimmed.is_empty() && Path::new(&trimmed).exists() {
        Some(trimmed)
    } else {
        None
    }
}

/// 检查当前是否已设置开机自启动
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

/// 开启或关闭开机自启动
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
            // 2 = ERROR_FILE_NOT_FOUND（本来就不存在也算关闭成功）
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

fn send_ipc_to_all(cmd_bytes: &[u8]) {
    let count = MONITOR_COUNT.load(Ordering::Relaxed);
    for idx in 0..count {
        let pipe_name = format!(r"\\.\pipe\rust_wp_mpv_ipc_{idx}");
        if let Ok(mut pipe) = OpenOptions::new().write(true).open(&pipe_name) {
            let _ = pipe.write_all(cmd_bytes);
        }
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

    // Win11 24H2+
    let workerw_in_progman = FindWindowExW(progman, null_mut(), w!("WorkerW"), null());
    if !workerw_in_progman.is_null() {
        return Some(workerw_in_progman);
    }

    // Win10 / Win11 <24H2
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

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAYICON => {
            if (lparam as u32) == WM_RBUTTONUP {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                let hmenu = CreatePopupMenu();

                AppendMenuW(hmenu, MF_STRING, ID_MENU_CHANGE, w!("更换视频..."));

                let pause_flag = if IS_PAUSED.load(Ordering::Relaxed) {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING | MF_UNCHECKED
                };
                AppendMenuW(hmenu, pause_flag, ID_MENU_PAUSE, w!("暂停播放"));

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
            if cmd == ID_MENU_CHANGE {
                if let Some(new_path) = pick_video_file() {
                    save_last_video(&new_path);
                    let load_cmd = format!(
                        "{{\"command\":[\"loadfile\",\"{}\",\"replace\"]}}\n",
                        json_escape(&new_path)
                    );
                    send_ipc_to_all(load_cmd.as_bytes());
                    IS_PAUSED.store(false, Ordering::Relaxed);
                    send_ipc_to_all(b"set pause no\n");
                }
            } else if cmd == ID_MENU_PAUSE {
                let now_paused = !IS_PAUSED.load(Ordering::Relaxed);
                IS_PAUSED.store(now_paused, Ordering::Relaxed);
                let ipc_cmd: &[u8] = if now_paused {
                    b"set pause yes\n"
                } else {
                    b"set pause no\n"
                };
                send_ipc_to_all(ipc_cmd);
            } else if cmd == ID_MENU_AUTOSTART {
                let target = !is_autostart_enabled();
                if let Err(err) = set_autostart(target) {
                    show_error(&err);
                }
            } else if cmd == ID_MENU_EXIT {
                PostQuitMessage(0);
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

fn spawn_mpv(hwnd: HWND, video_path: &str, pipe_name: &str) -> Result<Child, String> {
    let mpv_path = find_mpv_exe().unwrap_or_else(|| PathBuf::from("mpv.exe"));
    let wid_arg = format!("--wid={}", hwnd as usize);
    let ipc_arg = format!("--input-ipc-server={pipe_name}");

    let mut cmd = Command::new(&mpv_path);
    cmd.args([
        &wid_arg,
        "--no-config",
        "--loop-file=inf",
        "--no-audio",
        "--hwdec=auto-safe",
        "--vo=gpu",
        "--gpu-api=d3d11",
        "--panscan=1.0",
        "--no-osc",
        "--no-osd-bar",
        "--no-input-default-bindings",
        "--input-vo-keyboard=no",
        "--keep-open=no",
        &ipc_arg,
        video_path,
    ]);
    cmd.creation_flags(CREATE_NO_WINDOW);

    cmd.spawn().map_err(|e| {
        format!(
            "无法启动 mpv.exe！\n\n尝试路径: {}\n系统错误: {e}",
            mpv_path.display()
        )
    })
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let is_autostart = args.iter().any(|a| a == "--autostart");

    let video_path = if is_autostart {
        // 开机自启模式：读取上次记忆的视频；如果文件不存在了则静默退出，避免开机弹窗打扰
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

        // 开机自启时，资源管理器桌面可能还在初始化，最多重试等待 10 秒
        let max_tries = if is_autostart { 20 } else { 1 };
        let mut parent_hwnd = None;
        for _ in 0..max_tries {
            if let Some(h) = find_workerw() {
                parent_hwnd = Some(h);
                break;
            }
            if is_autostart {
                thread::sleep(Duration::from_millis(500));
            }
        }

        let Some(parent_hwnd) = parent_hwnd.or_else(|| {
            let p = FindWindowW(w!("Progman"), null());
            if p.is_null() { None } else { Some(p) }
        }) else {
            if !is_autostart {
                show_error("未能定位到 Windows 桌面窗口（Progman/WorkerW）。");
            }
            return;
        };

        let monitors = enum_monitors();
        if monitors.is_empty() {
            if !is_autostart {
                show_error("未检测到可用的显示器。");
            }
            return;
        }

        let hinstance = GetModuleHandleW(null());
        let class_name = w!("RustVideoWallpaperClass");

        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = hinstance;
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        wc.lpszClassName = class_name;
        RegisterClassExW(&wc);

        let mut wallpapers: Vec<(HWND, Child)> = Vec::with_capacity(monitors.len());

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
                w!("RustVideoWallpaper"),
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
            match spawn_mpv(hwnd, &video_path, &pipe_name) {
                Ok(child) => wallpapers.push((hwnd, child)),
                Err(err_msg) => {
                    DestroyWindow(hwnd);
                    for (h_old, mut c_old) in wallpapers {
                        let _ = c_old.kill();
                        let _ = c_old.wait();
                        DestroyWindow(h_old);
                    }
                    show_error(&err_msg);
                    return;
                }
            }
        }

        if wallpapers.is_empty() {
            show_error("未能创建任何显示器壁纸窗口。");
            return;
        }

        MONITOR_COUNT.store(wallpapers.len(), Ordering::Relaxed);

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = wallpapers[0].0;
        nid.uID = 1;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        let tip: Vec<u16> = "Rust 动态壁纸 (右键菜单)".encode_utf16().collect();
        let copy_len = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
        Shell_NotifyIconW(NIM_ADD, &mut nid);

        thread::sleep(Duration::from_millis(600));
        if let Ok(Some(status)) = wallpapers[0].1.try_wait() {
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            for (hwnd, mut child) in wallpapers {
                let _ = child.kill();
                let _ = child.wait();
                DestroyWindow(hwnd);
            }
            show_error(&format!("mpv.exe 启动后立即异常退出（退出码: {status}）。"));
            return;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        Shell_NotifyIconW(NIM_DELETE, &mut nid);
        for (hwnd, mut child) in wallpapers {
            let _ = child.kill();
            let _ = child.wait();
            DestroyWindow(hwnd);
        }
        RedrawWindow(
            parent_hwnd,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
}
