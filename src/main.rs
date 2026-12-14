#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::Duration;

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    RedrawWindow, ScreenToClient, RDW_ALLCHILDREN, RDW_INVALIDATE, RDW_UPDATENOW,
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
    GetSystemMetrics, LoadCursorW, LoadIconW, MessageBoxW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, TrackPopupMenu,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDI_APPLICATION, MB_ICONERROR, MB_OK,
    MF_STRING, MSG, SMTO_NORMAL, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_COMMAND, WM_DESTROY, WM_NULL,
    WM_RBUTTONUP, WM_USER, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_VISIBLE,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const ID_MENU_PAUSE: usize = 1001;
const ID_MENU_EXIT: usize = 1002;
const MPV_PIPE: &str = r"\\.\pipe\rust_wp_mpv_ipc";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn show_error(msg: &str) {
    let text: Vec<u16> = msg.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = "动态壁纸 - 提示".encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// 弹出 Windows 原生文件选择框（双击运行程序时触发）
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

/// 采用 mpv 官方一致的桌面 WorkerW 查找逻辑，同时兼容 Win10 与 Win11 24H2+
unsafe fn find_workerw() -> Option<HWND> {
    let progman = FindWindowW(w!("Progman"), null());
    if progman.is_null() {
        return None;
    }

    // 使用 (0x0D, 1) 唤醒桌面分离出壁纸专用 WorkerW
    let mut result: usize = 0;
    SendMessageTimeoutW(progman, 0x052C, 0x0D, 1, SMTO_NORMAL, 1000, &mut result);

    // 1) Windows 11 24H2+：WorkerW 直接作为 Progman 的子窗口存在（位于图标层下方）
    let workerw_in_progman = FindWindowExW(progman, null_mut(), w!("WorkerW"), null());
    if !workerw_in_progman.is_null() {
        return Some(workerw_in_progman);
    }

    // 2) Windows 10 / Windows 11 23H2 及更早版本：找包含 SHELLDLL_DefView 的窗口后面的兄弟 WorkerW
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
                if let Ok(mut pipe) = OpenOptions::new().write(true).open(MPV_PIPE) {
                    let _ = pipe.write_all(b"cycle pause\n");
                }
            } else if cmd == ID_MENU_EXIT {
                DestroyWindow(hwnd);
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

fn spawn_mpv(hwnd: HWND, video_path: &str) -> Result<Child, String> {
    // 优先使用同目录 mpv.exe，其次尝试系统 PATH 中的 mpv.exe
    let mpv_path = find_mpv_exe().unwrap_or_else(|| PathBuf::from("mpv.exe"));
    let wid_arg = format!("--wid={}", hwnd as usize);
    let ipc_arg = format!("--input-ipc-server={MPV_PIPE}");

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
            "无法启动 mpv.exe！\n\n请确认已下载 Windows 版 mpv，并将 mpv.exe（及压缩包内附带的 dll）放到与本程序相同的文件夹中。\n\n尝试路径: {}\n系统错误: {e}",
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
            None => return, // 用户取消选择
        },
    };

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let Some(parent_hwnd) = find_workerw() else {
            show_error("未能定位到 Windows 桌面窗口（Progman/WorkerW）。");
            return;
        };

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

        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);

        let mut origin = POINT { x: 0, y: 0 };
        ScreenToClient(parent_hwnd, &mut origin);

        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW,
            class_name,
            w!("RustVideoWallpaper"),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            origin.x,
            origin.y,
            screen_w,
            screen_h,
            parent_hwnd,
            null_mut(),
            hinstance,
            null(),
        );

        if hwnd.is_null() {
            show_error("创建壁纸宿主窗口失败。");
            return;
        }

        SetWindowPos(
            hwnd,
            null_mut(),
            origin.x,
            origin.y,
            screen_w,
            screen_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        let tip: Vec<u16> = "Rust 动态壁纸 (右键菜单)".encode_utf16().collect();
        let copy_len = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
        Shell_NotifyIconW(NIM_ADD, &mut nid);

        let mut mpv_child = match spawn_mpv(hwnd, &video_path) {
            Ok(child) => child,
            Err(err_msg) => {
                Shell_NotifyIconW(NIM_DELETE, &mut nid);
                DestroyWindow(hwnd);
                show_error(&err_msg);
                return;
            }
        };

        // 检测 mpv 是否在启动瞬间崩溃退出
        thread::sleep(Duration::from_millis(600));
        if let Ok(Some(status)) = mpv_child.try_wait() {
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            DestroyWindow(hwnd);
            show_error(&format!(
                "mpv.exe 启动后立即异常退出（退出码: {status}）。\n\n请检查视频文件是否损坏，或在终端手动运行 mpv.exe \"{video_path}\" 查看具体报错。"
            ));
            return;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = mpv_child.kill();
        let _ = mpv_child.wait();
        Shell_NotifyIconW(NIM_DELETE, &mut nid);
        RedrawWindow(
            parent_hwnd,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
}
