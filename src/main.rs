#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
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
    CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDI_APPLICATION, MB_ICONERROR, MB_OK, MF_STRING, MSG,
    SMTO_NORMAL, SWP_NOACTIVATE, SWP_SHOWWINDOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON,
    WM_COMMAND, WM_DESTROY, WM_NULL, WM_RBUTTONUP, WM_USER, WNDCLASSEXW, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_VISIBLE,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const ID_MENU_PAUSE: usize = 1001;
const ID_MENU_EXIT: usize = 1002;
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

/// 枚举所有连接中的显示器区域（虚拟桌面坐标）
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

    Some(progman)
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
                AppendMenuW(hmenu, MF_STRING, ID_MENU_PAUSE, w!("暂停 / 继续"));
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
            if cmd == ID_MENU_PAUSE {
                // 同步控制所有屏幕暂停/继续
                let now_paused = !IS_PAUSED.load(Ordering::Relaxed);
                IS_PAUSED.store(now_paused, Ordering::Relaxed);
                let ipc_cmd: &[u8] = if now_paused {
                    b"set pause yes\n"
                } else {
                    b"set pause no\n"
                };

                let count = MONITOR_COUNT.load(Ordering::Relaxed);
                for idx in 0..count {
                    let pipe_name = format!(r"\\.\pipe\rust_wp_mpv_ipc_{idx}");
                    if let Ok(mut pipe) = OpenOptions::new().write(true).open(&pipe_name) {
                        let _ = pipe.write_all(ipc_cmd);
                    }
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
    let video_path = match args.get(1) {
        Some(p) => p.clone(),
        None => match pick_video_file() {
            Some(p) => p,
            None => return,
        },
    };

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let Some(parent_hwnd) = find_workerw() else {
            show_error("未能定位到 Windows 桌面窗口（Progman/WorkerW）。");
            return;
        };

        let monitors = enum_monitors();
        if monitors.is_empty() {
            show_error("未检测到可用的显示器。");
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

        // 为每一块显示器创建独立窗口并启动对应渲染实例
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

        // 在第一个显示器窗口上挂接系统托盘图标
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

        // 检查首个 mpv 是否瞬间崩溃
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

        // 退出时统一清理所有屏幕的 mpv 和窗口，并刷新还原原壁纸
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
