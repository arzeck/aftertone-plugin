//! Windows System Tray (Hidden App Icons) & Run-on-Startup Registry Integration

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

/// Thread-safe handle used by the background updater to display notifications or trigger a restart.
#[derive(Clone, Default)]
pub struct TrayController {
    hwnd: Arc<AtomicIsize>,
    pending_balloon: Arc<Mutex<Option<(String, String)>>>,
    restart_requested: Arc<AtomicBool>,
}

impl TrayController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn should_restart(&self) -> bool {
        self.restart_requested.load(Ordering::SeqCst)
    }

    #[cfg(windows)]
    pub fn show_balloon(&self, title: &str, body: &str) {
        if let Ok(mut slot) = self.pending_balloon.lock() {
            *slot = Some((title.to_string(), body.to_string()));
        }
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win::post_balloon_msg(hwnd);
        }
    }

    #[cfg(not(windows))]
    pub fn show_balloon(&self, _title: &str, _body: &str) {}

    #[cfg(windows)]
    pub fn request_restart(&self) {
        self.restart_requested.store(true, Ordering::SeqCst);
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win::post_restart_msg(hwnd);
        }
    }

    #[cfg(not(windows))]
    pub fn request_restart(&self) {
        self.restart_requested.store(true, Ordering::SeqCst);
    }

    #[cfg(windows)]
    pub fn refresh_status(&self) {
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            win::post_refresh_msg(hwnd);
        }
    }

    #[cfg(not(windows))]
    pub fn refresh_status(&self) {}
}

/// Parses an `.ico` buffer and returns the slice for the best matching entry (preferring 32x32).
pub fn select_best_ico_image(ico: &[u8]) -> Option<(&[u8], i32, i32)> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }

    let mut best: Option<(usize, i32, i32, i32)> = None; // (index, score, w, h)
    for i in 0..count {
        let base = 6 + i * 16;
        let w = if ico[base] == 0 {
            256
        } else {
            ico[base] as i32
        };
        let h = if ico[base + 1] == 0 {
            256
        } else {
            ico[base + 1] as i32
        };
        let bytes_in_res =
            u32::from_le_bytes([ico[base + 8], ico[base + 9], ico[base + 10], ico[base + 11]])
                as usize;
        let image_offset = u32::from_le_bytes([
            ico[base + 12],
            ico[base + 13],
            ico[base + 14],
            ico[base + 15],
        ]) as usize;

        if image_offset
            .checked_add(bytes_in_res)
            .is_none_or(|end| end > ico.len())
        {
            continue;
        }

        // Prefer 32x32 for standard system tray DPI, otherwise smallest size >= 32, else largest.
        let diff = (w - 32).abs();
        let penalty = if w < 32 { 1000 + diff } else { diff };
        if best.is_none_or(|(_, best_pen, _, _)| penalty < best_pen) {
            best = Some((i, penalty, w, h));
        }
    }

    let (idx, _, w, h) = best?;
    let base = 6 + idx * 16;
    let bytes_in_res =
        u32::from_le_bytes([ico[base + 8], ico[base + 9], ico[base + 10], ico[base + 11]]) as usize;
    let image_offset = u32::from_le_bytes([
        ico[base + 12],
        ico[base + 13],
        ico[base + 14],
        ico[base + 15],
    ]) as usize;
    Some((&ico[image_offset..image_offset + bytes_in_res], w, h))
}

/// Formats a quoted command line for the Windows Run registry value.
pub fn format_startup_command(exe_path: &std::path::Path) -> String {
    format!("\"{}\"", exe_path.display())
}

/// Returns true if Tailscale access is enabled in `aftertone-plugin.json` (or legacy `tailscale.enabled`).
pub fn is_tailscale_pref_enabled() -> bool {
    crate::settings::load_settings().tailscale_enabled
}

/// Persists the Tailscale access toggle in `aftertone-plugin.json`.
pub fn set_tailscale_pref_enabled(enable: bool) -> bool {
    let mut settings = crate::settings::load_settings();
    settings.tailscale_enabled = enable;
    crate::settings::save_settings(&settings).is_ok()
}

#[cfg(windows)]
mod win {
    use super::{select_best_ico_image, TrayController};
    use crate::settings::{load_settings, save_settings, UpdateMode};
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{copy_nonoverlapping, null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT,
        WPARAM,
    };
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE,
        REG_SZ,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
        NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetWindowLongPtrW, LoadIconW,
        PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
        SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, CREATESTRUCTW,
        GWLP_USERDATA, HICON, IDI_APPLICATION, LR_DEFAULTCOLOR, MF_CHECKED, MF_GRAYED, MF_POPUP,
        MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RIGHTBUTTON, WM_COMMAND, WM_CREATE, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
        WM_USER, WNDCLASSEXW,
    };

    const APP_ICON_BYTES: &[u8] = include_bytes!("../assets/aftertone.ico");
    const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_VALUE_NAME: &str = "AfterTonePlugin";
    const TRAY_ICON_ID: u32 = 1;
    const WM_TRAY_CALLBACK: u32 = WM_USER + 1;
    const WM_TRAY_BALLOON: u32 = WM_USER + 2;
    const WM_TRAY_RESTART: u32 = WM_USER + 3;
    const WM_TRAY_REFRESH: u32 = WM_USER + 4;

    const CMD_COPY_LOCAL_URL: usize = 1001;
    const CMD_TOGGLE_STARTUP: usize = 1002;
    const CMD_CHECK_UPDATE: usize = 1003;
    const CMD_EXIT: usize = 1004;
    const CMD_COPY_TS_URL: usize = 1005;
    const CMD_TOGGLE_TAILSCALE: usize = 1006;
    const CMD_TOGGLE_APP_AUTO_UPDATE: usize = 1007;
    const CMD_UPDATE_YTDLP: usize = 1008;
    const CMD_TOGGLE_YTDLP_AUTO_UPDATE: usize = 1009;

    const CF_UNICODETEXT_VAL: u32 = 13;

    pub fn post_balloon_msg(hwnd: HWND) {
        unsafe {
            PostMessageW(hwnd, WM_TRAY_BALLOON, 0, 0);
        }
    }

    pub fn post_restart_msg(hwnd: HWND) {
        unsafe {
            PostMessageW(hwnd, WM_TRAY_RESTART, 0, 0);
        }
    }

    pub fn post_refresh_msg(hwnd: HWND) {
        unsafe {
            PostMessageW(hwnd, WM_TRAY_REFRESH, 0, 0);
        }
    }

    pub struct SingleInstanceGuard(HANDLE);

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
        let name = to_wide("Local\\AfterTonePluginSingleInstance");
        unsafe {
            let handle = CreateMutexW(null(), 0, name.as_ptr());
            if handle == 0 {
                return Some(SingleInstanceGuard(0));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(SingleInstanceGuard(handle))
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn copy_wide_to_buf<const N: usize>(s: &str, buf: &mut [u16; N]) {
        buf.fill(0);
        for (i, ch) in s.encode_utf16().take(N.saturating_sub(1)).enumerate() {
            buf[i] = ch;
        }
    }

    pub fn is_startup_enabled() -> bool {
        let subkey = to_wide(RUN_SUBKEY);
        let value_name = to_wide(RUN_VALUE_NAME);
        unsafe {
            let mut hkey: HKEY = 0;
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
                return false;
            }
            let status = RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            RegCloseKey(hkey);
            status == 0
        }
    }

    pub fn set_startup_enabled(enable: bool) -> bool {
        let subkey = to_wide(RUN_SUBKEY);
        let value_name = to_wide(RUN_VALUE_NAME);
        unsafe {
            let mut hkey: HKEY = 0;
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                null(),
                &mut hkey,
                null_mut(),
            ) != 0
            {
                return false;
            }

            let ok = if enable {
                let Ok(exe_path) = std::env::current_exe() else {
                    RegCloseKey(hkey);
                    return false;
                };
                let cmd_wide = to_wide(&super::format_startup_command(&exe_path));
                let byte_len = (cmd_wide.len() * size_of::<u16>()) as u32;
                RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    cmd_wide.as_ptr() as *const u8,
                    byte_len,
                ) == 0
            } else {
                let res = RegDeleteValueW(hkey, value_name.as_ptr());
                res == 0 || res == 2 // ERROR_FILE_NOT_FOUND
            };

            RegCloseKey(hkey);
            ok
        }
    }

    fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
        let wide = to_wide(text);
        let bytes = wide.len() * size_of::<u16>();
        unsafe {
            if OpenClipboard(hwnd) == 0 {
                return false;
            }
            EmptyClipboard();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if hmem.is_null() {
                CloseClipboard();
                return false;
            }
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                CloseClipboard();
                return false;
            }
            copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
            GlobalUnlock(hmem);
            let set_res = SetClipboardData(CF_UNICODETEXT_VAL, hmem as isize);
            CloseClipboard();
            set_res != 0
        }
    }

    fn load_app_icon() -> HICON {
        unsafe {
            if let Some((slice, w, h)) = select_best_ico_image(APP_ICON_BYTES) {
                let icon = CreateIconFromResourceEx(
                    slice.as_ptr(),
                    slice.len() as u32,
                    1,
                    0x0003_0000,
                    w.min(32),
                    h.min(32),
                    LR_DEFAULTCOLOR,
                );
                if icon != 0 {
                    return icon;
                }
            }
            LoadIconW(0, IDI_APPLICATION)
        }
    }

    pub struct TrayCallbacks {
        pub on_check_update: Arc<dyn Fn() + Send + Sync>,
        pub on_update_ytdlp: Arc<dyn Fn() + Send + Sync>,
        pub on_toggle_tailscale: Arc<dyn Fn(bool) + Send + Sync>,
    }

    struct TrayState {
        local_manifest_url: String,
        local_host: String,
        commit_short: String,
        shared_ts_host: Arc<Mutex<Option<String>>>,
        tailscale_opt_in: Arc<AtomicBool>,
        icon: HICON,
        taskbar_created_msg: u32,
        controller: TrayController,
        callbacks: TrayCallbacks,
    }

    fn current_ts_host(state: &TrayState) -> Option<String> {
        state.shared_ts_host.lock().ok().and_then(|g| g.clone())
    }

    fn format_status_label(state: &TrayState) -> String {
        let ts_enabled = state.tailscale_opt_in.load(Ordering::SeqCst);
        match current_ts_host(state) {
            Some(ts) => format!(
                "AfterTone ({}) — {} + Tailscale ({})",
                state.commit_short, state.local_host, ts
            ),
            None if ts_enabled => format!(
                "AfterTone ({}) — {} (Tailscale offline)",
                state.commit_short, state.local_host
            ),
            None => format!("AfterTone ({}) — {}", state.commit_short, state.local_host),
        }
    }

    fn update_tray_tooltip(hwnd: HWND, state: &TrayState) {
        let label = format_status_label(state);
        unsafe {
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_ICON_ID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            nid.hIcon = state.icon;
            copy_wide_to_buf(&label, &mut nid.szTip);
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn add_tray_icon(hwnd: HWND, state: &TrayState) {
        let label = format_status_label(state);
        unsafe {
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_ICON_ID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            nid.hIcon = state.icon;
            copy_wide_to_buf(&label, &mut nid.szTip);
            Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn show_balloon(hwnd: HWND, state: &TrayState, title: &str, body: &str) {
        let label = format_status_label(state);
        unsafe {
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_ICON_ID;
            nid.uFlags = NIF_MESSAGE | NIF_INFO | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            nid.hIcon = state.icon;
            nid.dwInfoFlags = NIIF_INFO;
            copy_wide_to_buf(&label, &mut nid.szTip);
            copy_wide_to_buf(title, &mut nid.szInfoTitle);
            copy_wide_to_buf(body, &mut nid.szInfo);
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn remove_tray_icon(hwnd: HWND) {
        unsafe {
            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_ICON_ID;
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn show_context_menu(hwnd: HWND, state: &TrayState) {
        unsafe {
            let menu = CreatePopupMenu();
            if menu == 0 {
                return;
            }

            let settings = load_settings();
            let status_label = format_status_label(state);
            let status_w = to_wide(&status_label);
            let copy_local_w = to_wide(&format!("Copy Local URL ({})", state.local_host));
            let ts_toggle_w = to_wide("Enable Tailscale Access");
            let startup_w = to_wide("Run on Startup");
            let updates_w = to_wide("Updates");
            let check_app_w = to_wide("Check for Updates Now");
            let auto_app_w = to_wide("Auto-Update App");
            let update_yt_w = to_wide("Update yt-dlp Now");
            let auto_yt_w = to_wide("Auto-Update yt-dlp");
            let exit_w = to_wide("Exit");

            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, status_w.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, CMD_COPY_LOCAL_URL, copy_local_w.as_ptr());

            if let Some(ts_host) = current_ts_host(state) {
                let copy_ts_w = to_wide(&format!("Copy Tailscale URL ({})", ts_host));
                AppendMenuW(menu, MF_STRING, CMD_COPY_TS_URL, copy_ts_w.as_ptr());
            }

            AppendMenuW(menu, MF_SEPARATOR, 0, null());

            let ts_flags = if state.tailscale_opt_in.load(Ordering::SeqCst) {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            AppendMenuW(menu, ts_flags, CMD_TOGGLE_TAILSCALE, ts_toggle_w.as_ptr());

            let startup_flags = if is_startup_enabled() {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            AppendMenuW(menu, startup_flags, CMD_TOGGLE_STARTUP, startup_w.as_ptr());

            let updates_menu = CreatePopupMenu();
            if updates_menu != 0 {
                AppendMenuW(
                    updates_menu,
                    MF_STRING,
                    CMD_CHECK_UPDATE,
                    check_app_w.as_ptr(),
                );
                let app_auto_flags = if settings.app_update_mode == UpdateMode::AutoUpdate {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING | MF_UNCHECKED
                };
                AppendMenuW(
                    updates_menu,
                    app_auto_flags,
                    CMD_TOGGLE_APP_AUTO_UPDATE,
                    auto_app_w.as_ptr(),
                );
                AppendMenuW(updates_menu, MF_SEPARATOR, 0, null());
                AppendMenuW(
                    updates_menu,
                    MF_STRING,
                    CMD_UPDATE_YTDLP,
                    update_yt_w.as_ptr(),
                );
                let yt_auto_flags = if settings.ytdlp_update_mode == UpdateMode::AutoUpdate {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING | MF_UNCHECKED
                };
                AppendMenuW(
                    updates_menu,
                    yt_auto_flags,
                    CMD_TOGGLE_YTDLP_AUTO_UPDATE,
                    auto_yt_w.as_ptr(),
                );
                AppendMenuW(
                    menu,
                    MF_POPUP | MF_STRING,
                    updates_menu as usize,
                    updates_w.as_ptr(),
                );
            } else {
                AppendMenuW(menu, MF_STRING, CMD_CHECK_UPDATE, check_app_w.as_ptr());
            }

            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, CMD_EXIT, exit_w.as_ptr());

            let mut pt: POINT = zeroed();
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_CREATE {
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            return 0;
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState;
        if !ptr.is_null() {
            let state = &*ptr;

            if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                add_tray_icon(hwnd, state);
                return 0;
            }

            if msg == WM_TRAY_BALLOON {
                let maybe = state
                    .controller
                    .pending_balloon
                    .lock()
                    .ok()
                    .and_then(|mut s| s.take());
                if let Some((title, body)) = maybe {
                    show_balloon(hwnd, state, &title, &body);
                }
                return 0;
            }

            if msg == WM_TRAY_REFRESH {
                update_tray_tooltip(hwnd, state);
                return 0;
            }

            if msg == WM_TRAY_RESTART {
                remove_tray_icon(hwnd);
                PostQuitMessage(0);
                return 0;
            }

            if msg == WM_TRAY_CALLBACK {
                let mouse_msg = (lparam as u32) & 0xFFFF;
                if mouse_msg == WM_RBUTTONUP || mouse_msg == WM_LBUTTONUP {
                    show_context_menu(hwnd, state);
                }
                return 0;
            }

            if msg == WM_COMMAND {
                let cmd_id = wparam & 0xFFFF;
                match cmd_id {
                    CMD_COPY_LOCAL_URL => {
                        if copy_text_to_clipboard(hwnd, &state.local_manifest_url) {
                            show_balloon(
                                hwnd,
                                state,
                                "Local Manifest URL Copied",
                                &format!(
                                    "Paste in BitChord -> Addons:\n{}",
                                    state.local_manifest_url
                                ),
                            );
                        }
                    }
                    CMD_COPY_TS_URL => {
                        if let Some(ts_host) = current_ts_host(state) {
                            let ts_url = format!("http://{}/manifest.json", ts_host);
                            if copy_text_to_clipboard(hwnd, &ts_url) {
                                show_balloon(
                                    hwnd,
                                    state,
                                    "Tailscale Manifest URL Copied",
                                    &format!("Paste in BitChord -> Addons:\n{}", ts_url),
                                );
                            }
                        }
                    }
                    CMD_TOGGLE_TAILSCALE => {
                        let currently = state.tailscale_opt_in.load(Ordering::SeqCst);
                        let next = !currently;
                        if super::set_tailscale_pref_enabled(next) {
                            state.tailscale_opt_in.store(next, Ordering::SeqCst);
                            (state.callbacks.on_toggle_tailscale)(next);
                            let msg = if next {
                                "Tailscale access enabled (attaching listener automatically when connected)."
                            } else {
                                "Tailscale access disabled (listening locally only)."
                            };
                            update_tray_tooltip(hwnd, state);
                            show_balloon(hwnd, state, "Tailscale Access", msg);
                        }
                    }
                    CMD_CHECK_UPDATE => {
                        (state.callbacks.on_check_update)();
                    }
                    CMD_TOGGLE_APP_AUTO_UPDATE => {
                        let mut s = load_settings();
                        s.app_update_mode = match s.app_update_mode {
                            UpdateMode::AutoUpdate => UpdateMode::NotifyOnly,
                            UpdateMode::NotifyOnly => UpdateMode::AutoUpdate,
                        };
                        if save_settings(&s).is_ok() {
                            let msg = match s.app_update_mode {
                                UpdateMode::AutoUpdate => "App auto-update enabled (verified releases install automatically).",
                                UpdateMode::NotifyOnly => "App updates set to notify only.",
                            };
                            show_balloon(hwnd, state, "App Update Mode", msg);
                        }
                    }
                    CMD_UPDATE_YTDLP => {
                        (state.callbacks.on_update_ytdlp)();
                    }
                    CMD_TOGGLE_YTDLP_AUTO_UPDATE => {
                        let mut s = load_settings();
                        s.ytdlp_update_mode = match s.ytdlp_update_mode {
                            UpdateMode::AutoUpdate => UpdateMode::NotifyOnly,
                            UpdateMode::NotifyOnly => UpdateMode::AutoUpdate,
                        };
                        if save_settings(&s).is_ok() {
                            let msg = match s.ytdlp_update_mode {
                                UpdateMode::AutoUpdate => {
                                    "yt-dlp auto-update enabled (runs when >30 days old)."
                                }
                                UpdateMode::NotifyOnly => "yt-dlp updates set to notify only.",
                            };
                            show_balloon(hwnd, state, "yt-dlp Update Mode", msg);
                        }
                    }
                    CMD_TOGGLE_STARTUP => {
                        let currently = is_startup_enabled();
                        if set_startup_enabled(!currently) {
                            let msg = if !currently {
                                "AfterTone Plugin will now start automatically with Windows."
                            } else {
                                "AfterTone Plugin removed from Windows startup."
                            };
                            show_balloon(hwnd, state, "Run on Startup", msg);
                        }
                    }
                    CMD_EXIT => {
                        remove_tray_icon(hwnd);
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
                return 0;
            }
        }

        if msg == WM_DESTROY {
            remove_tray_icon(hwnd);
            PostQuitMessage(0);
            return 0;
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn run_tray_loop(
        local_host: &str,
        shared_ts_host: Arc<Mutex<Option<String>>>,
        tailscale_opt_in: Arc<AtomicBool>,
        commit_short: &str,
        controller: TrayController,
        callbacks: TrayCallbacks,
    ) {
        let local_manifest_url = format!("http://{}/manifest.json", local_host);
        let initial_ts = shared_ts_host.lock().ok().and_then(|g| g.clone());
        let startup_body = match initial_ts {
            Some(ts_host) => format!(
                "Local: {}\nTailscale: http://{}/manifest.json",
                local_manifest_url, ts_host
            ),
            None => format!("BitChord Addon URL:\n{}", local_manifest_url),
        };

        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = to_wide("AfterTonePluginTrayClass");
            let window_name = to_wide("AfterTonePluginTrayWindow");
            let taskbar_msg_name = to_wide("TaskbarCreated");

            let icon = load_app_icon();
            let state = Box::new(TrayState {
                local_manifest_url,
                local_host: local_host.to_string(),
                commit_short: commit_short.to_string(),
                shared_ts_host,
                tailscale_opt_in,
                icon,
                taskbar_created_msg: RegisterWindowMessageW(taskbar_msg_name.as_ptr()),
                controller: controller.clone(),
                callbacks,
            });
            let state_ptr = Box::into_raw(state);

            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: icon,
                hCursor: 0,
                hbrBackground: 0,
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: icon,
            };

            RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                hinstance,
                state_ptr as *const c_void,
            );

            if hwnd != 0 {
                controller.hwnd.store(hwnd, Ordering::SeqCst);
                add_tray_icon(hwnd, &*state_ptr);
                show_balloon(hwnd, &*state_ptr, "AfterTone Plugin Running", &startup_body);

                let mut msg: MSG = zeroed();
                while windows_sys::Win32::UI::WindowsAndMessaging::GetMessageW(&mut msg, 0, 0, 0)
                    > 0
                {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                controller.hwnd.store(0, Ordering::SeqCst);
                remove_tray_icon(hwnd);
            }

            let boxed = Box::from_raw(state_ptr);
            if boxed.icon != 0 {
                DestroyIcon(boxed.icon);
            }
        }
    }
}

#[cfg(windows)]
pub use win::{
    acquire_single_instance, is_startup_enabled, run_tray_loop, set_startup_enabled,
    SingleInstanceGuard, TrayCallbacks,
};

#[cfg(not(windows))]
pub struct SingleInstanceGuard;

#[cfg(not(windows))]
pub struct TrayCallbacks {
    pub on_check_update: Arc<dyn Fn() + Send + Sync>,
    pub on_update_ytdlp: Arc<dyn Fn() + Send + Sync>,
    pub on_toggle_tailscale: Arc<dyn Fn(bool) + Send + Sync>,
}

#[cfg(not(windows))]
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard)
}

#[cfg(not(windows))]
pub fn is_startup_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_startup_enabled(_enable: bool) -> bool {
    false
}

#[cfg(not(windows))]
pub fn run_tray_loop(
    _local_host: &str,
    _shared_ts_host: Arc<Mutex<Option<String>>>,
    _tailscale_opt_in: Arc<std::sync::atomic::AtomicBool>,
    _commit_short: &str,
    _controller: TrayController,
    _callbacks: TrayCallbacks,
) {
}
