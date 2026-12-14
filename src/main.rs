#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    RedrawWindow, ScreenToClient, RDW_ALLCHILDREN, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EnumWindows, FindWindowExW, FindWindowW, GetCursorPos, GetMessageW,
    GetSystemMetrics, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SendMessageTimeoutW, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowPos,
    TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, IDC_ARROW, IDI_APPLICATION,
    LWA_ALPHA, MF_STRING, MSG, SMTO_NORMAL, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_COMMAND, WM_DESTROY,
    WM_NULL, WM_RBUTTONUP, WM_USER, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_VISIBLE,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const ID_MENU_PAUSE: usize = 1001;
const ID_MENU_EXIT: usize = 1002;
const MPV_PIPE: &str = r"\\.\pipe\rust_wp_mpv_ipc";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct DesktopHost {
    parent: HWND,
    insert_after: HWND,
    is_raised_desktop: bool,
}

/// 查找桌面壁纸挂载点：同时兼容 Win10 / Win11 <24H2 与 Win11 24H2+
unsafe fn find_desktop_host() -> Option<DesktopHost> {
    let progman = FindWindowW(w!("Progman"), null());
    if progman.is_null() {
        return None;
    }

    // 向 Progman 发送 0x052C，促使资源管理器分离出 WorkerW 壁纸层
    let mut result: usize = 0;
    SendMessageTimeoutW(progman, 0x052C, 0, 0, SMTO_NORMAL, 1000, &mut result);

    // 1) Win11 24H2+ (Raised Desktop): SHELLDLL_DefView 直接在 Progman 下
    let def_view_in_progman = FindWindowExW(progman, null_mut(), w!("SHELLDLL_DefView"), null());
    if !def_view_in_progman.is_null() {
        return Some(DesktopHost {
            parent: progman,
            insert_after: def_view_in_progman, // 放在图标层(SHELLDLL_DefView)的正下方
            is_raised_desktop: true,
        });
    }

    // 2) Win10 & Win11 23H2 及更早版本: 找到包含 SHELLDLL_DefView 的 WorkerW，再找其后的兄弟 WorkerW
    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        let def_view = FindWindowExW(hwnd, null_mut(), w!("SHELLDLL_DefView"), null());
        if !def_view.is_null() {
            let workerw = FindWindowExW(null_mut(), hwnd, w!("WorkerW"), null());
            if !workerw.is_null() {
                let out = &mut *(lparam as *mut HWND);
                *out = workerw;
                return 0; // 找到即停止枚举
            }
        }
        1
    }

    let mut workerw: HWND = null_mut();
    EnumWindows(Some(enum_windows_proc), &mut workerw as *mut HWND as LPARAM);

    if !workerw.is_null() {
        Some(DesktopHost {
            parent: workerw,
            insert_after: null_mut(),
            is_raised_desktop: false,
        })
    } else {
        Some(DesktopHost {
            parent: progman,
            insert_after: null_mut(),
            is_raised_desktop: false,
        })
    }
}

/// 窗口过程：处理托盘菜单和退出消息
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
                // 通过 Named Pipe 控制 mpv 暂停/继续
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

/// 查找同目录或 PATH 中的 mpv.exe
fn find_mpv_exe() -> PathBuf {
    if let Ok(exe_path) = env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            let local_mpv = dir.join("mpv.exe");
            if local_mpv.exists() {
                return local_mpv;
            }
        }
    }
    PathBuf::from("mpv.exe")
}

/// 启动 mpv 并将其画面嵌入到指定的 HWND 中
fn spawn_mpv(hwnd: HWND, video_path: &str, is_raised_desktop: bool) -> std::io::Result<Child> {
    let mpv = find_mpv_exe();
    let wid_arg = format!("--wid={}", hwnd as usize);
    let ipc_arg = format!("--input-ipc-server={MPV_PIPE}");

    let mut cmd = Command::new(mpv);
    cmd.args([
        &wid_arg,
        "--no-config",                  // 不受本地 mpv 配置干扰
        "--loop-file=inf",              // 无限无缝循环
        "--no-audio",                   // 静音且不初始化音频设备（省资源）
        "--hwdec=auto-safe",            // 开启 GPU 硬件解码
        "--vo=gpu",                     // GPU 渲染
        "--gpu-api=d3d11",              // Windows D3D11 后端
        "--panscan=1.0",                // 自动裁切铺满屏幕不留黑边（如需完整显示可改为 0.0）
        "--no-osc",                     // 禁用控制条
        "--no-osd-bar",                 // 禁用 OSD
        "--no-input-default-bindings",  // 禁用按键
        "--input-vo-keyboard=no",
        "--keep-open=no",
        &ipc_arg,
    ]);

    // Win11 24H2+ 的 WS_EX_LAYERED 子窗口需要关闭 D3D11 Flip 模式改用 BitBlt 提交，避免黑屏/闪烁
    if is_raised_desktop {
        cmd.arg("--d3d11-flip=no");
    }

    cmd.arg(video_path);
    cmd.creation_flags(CREATE_NO_WINDOW); // 不弹出黑框
    cmd.spawn()
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let Some(video_path) = args.get(1) else {
        eprintln!("用法: 将视频文件拖放到本程序上，或运行: {} <视频路径>", args[0]);
        return;
    };

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let Some(host) = find_desktop_host() else {
            eprintln!("未能定位到 Windows 桌面窗口");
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

        // 计算主屏幕左上角 (0, 0) 在父窗口客户区中的相对坐标（兼容多屏负坐标）
        let mut origin = POINT { x: 0, y: 0 };
        ScreenToClient(host.parent, &mut origin);

        let ex_style = WS_EX_NOACTIVATE
            | WS_EX_TRANSPARENT
            | WS_EX_TOOLWINDOW
            | if host.is_raised_desktop { WS_EX_LAYERED } else { 0 };

        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            w!("RustVideoWallpaper"),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            origin.x,
            origin.y,
            screen_w,
            screen_h,
            host.parent,
            null_mut(),
            hinstance,
            null(),
        );

        if hwnd.is_null() {
            eprintln!("创建壁纸窗口失败");
            return;
        }

        if host.is_raised_desktop {
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        }

        SetWindowPos(
            hwnd,
            host.insert_after,
            origin.x,
            origin.y,
            screen_w,
            screen_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        // 添加系统托盘图标，方便右键退出/暂停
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

        // 启动 mpv 渲染视频
        let mut mpv_child = match spawn_mpv(hwnd, video_path, host.is_raised_desktop) {
            Ok(child) => child,
            Err(err) => {
                eprintln!("启动 mpv.exe 失败 ({err})，请确保 mpv.exe 与本程序在同一目录或 PATH 中");
                Shell_NotifyIconW(NIM_DELETE, &mut nid);
                DestroyWindow(hwnd);
                return;
            }
        };

        // Win32 消息循环
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 退出清理：结束 mpv、移除托盘图标、刷新还原桌面壁纸
        let _ = mpv_child.kill();
        let _ = mpv_child.wait();
        Shell_NotifyIconW(NIM_DELETE, &mut nid);
        RedrawWindow(
            host.parent,
            null(),
            null_mut(),
            RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
}
