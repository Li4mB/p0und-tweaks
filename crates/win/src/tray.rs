//! Notification-area ("tray") icon for the agent.
//!
//! Thin Win32 glue: one hidden window, one icon (the stock application
//! icon), a right-click menu with Open UI / Revert all / Quit. The chosen
//! command is handed to a callback; the agent decides what it means. Nothing
//! here touches any other process.
//!
//! The window is a hidden TOP-LEVEL window, not a message-only
//! (`HWND_MESSAGE`) one: message-only windows do not receive broadcast
//! messages, and the shell's `TaskbarCreated` broadcast (sent when Explorer
//! restarts) is how the icon gets re-added. The window is never shown and has
//! the tool-window style, so it never appears on the taskbar or in Alt-Tab.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    LoadIconW, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage, UnregisterClassW, GWLP_USERDATA, HICON, IDI_APPLICATION, MF_SEPARATOR,
    MF_STRING, MSG, MSGFLT_ALLOW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_STYLE,
    WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_NULL, WM_QUIT, WM_RBUTTONUP, WNDCLASSW,
    WS_EX_TOOLWINDOW,
};

/// What the user picked in the tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    OpenUi,
    RevertAll,
    Quit,
}

/// File name of the UI executable, installed next to the agent.
pub const UI_EXE_NAME: &str = "p0und-ui.exe";

const TOOLTIP: &str = "p0undUI";
/// Callback message the shell sends for icon mouse events.
const WM_TRAY: u32 = WM_APP + 1;
const ICON_ID: u32 = 1;
const ID_OPEN_UI: usize = 1;
const ID_REVERT_ALL: usize = 2;
const ID_QUIT: usize = 3;

/// The UI executable that sits next to `agent_exe` (`p0und-ui.exe`).
pub fn ui_exe_path(agent_exe: &Path) -> PathBuf {
    agent_exe.with_file_name(UI_EXE_NAME)
}

/// How the UI is started: the program and its arguments.
///
/// An elevated agent must not hand its administrator token to the UI (a UI
/// bug or a hijacked UI would then run elevated). A well-known workaround
/// (not a documented Windows API) for starting a program NOT elevated from an
/// elevated process is to ask the desktop shell: `explorer.exe <path>` makes
/// the shell start the target with the interactive user's normal token. A
/// non-elevated agent starts the UI directly. `windows_dir` is the Windows
/// folder (parent of the system directory). `None` means an elevated agent
/// that cannot name the shell: the UI is NOT started, never silently elevated.
pub fn ui_launch_command(
    agent_exe: &Path,
    elevated: bool,
    windows_dir: Option<&Path>,
) -> Option<(PathBuf, Vec<PathBuf>)> {
    let exe = ui_exe_path(agent_exe);
    match (elevated, windows_dir) {
        (true, Some(win)) => Some((win.join("explorer.exe"), vec![exe])),
        (true, None) => None,
        (false, _) => Some((exe, Vec::new())),
    }
}

/// Start the UI next to `agent_exe` (no shell string; see
/// [`ui_launch_command`]): not elevated when the agent is. The child is not
/// waited for; its handle is closed right away. If the shell route cannot be
/// started the error is returned ("UI not started: ...") and the UI is NOT
/// started directly, because it would inherit the agent's administrator token.
pub fn launch_ui(agent_exe: &Path) -> io::Result<()> {
    let elevated = crate::elevation::is_elevated();
    let windows_dir = crate::paths::system_directory()
        .ok()
        .and_then(|s| s.parent().map(Path::to_path_buf));
    let Some((program, args)) = ui_launch_command(agent_exe, elevated, windows_dir.as_deref())
    else {
        return Err(io::Error::other(
            "UI not started: the Windows folder is unknown, so it cannot be started without \
             administrator rights",
        ));
    };
    let mut cmd = Command::new(&program);
    cmd.args(&args);
    if args.is_empty() {
        if let Some(dir) = program.parent().filter(|d| !d.as_os_str().is_empty()) {
            cmd.current_dir(dir);
        }
    }
    match cmd.spawn() {
        Ok(child) => {
            drop(child);
            Ok(())
        }
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!(
                "UI not started: {} could not be run: {e}",
                program.display()
            ),
        )),
    }
}

/// Id of the calling thread, for [`post_quit`].
pub fn current_thread_id() -> u32 {
    // SAFETY: plain call.
    unsafe { GetCurrentThreadId() }
}

/// Post `WM_QUIT` to `thread_id`, ending a [`run_tray`] running there.
/// Fails if that thread has no message queue (yet).
pub fn post_quit(thread_id: u32) -> io::Result<()> {
    // SAFETY: plain call; posting to a thread is harmless if it ignores it.
    unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
        .map_err(io::Error::other)
}

/// Best effort: attach to the parent process's console so a GUI-subsystem
/// binary started from a terminal can print there. Redirected standard
/// handles are unaffected; failure (no parent console) is ignored.
pub fn attach_parent_console() {
    // SAFETY: plain call.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// Per-window state, reachable from the window procedure through
/// `GWLP_USERDATA`.
struct TrayState {
    on_command: Box<dyn Fn(TrayCommand)>,
    taskbar_created: u32,
    icon: HICON,
}

/// Undoes everything `run_tray` set up, on every return path: removes the
/// icon, detaches and frees the state, destroys the window, unregisters the
/// class.
struct Cleanup {
    hinstance: HINSTANCE,
    class: PCWSTR,
    hwnd: Option<HWND>,
    state: *mut TrayState,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(hwnd) = self.hwnd {
            let nid = icon_data(hwnd, HICON::default());
            // SAFETY: plain calls on our own window; failures are harmless
            // (for example the icon was never added).
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
            }
        }
        if !self.state.is_null() {
            // SAFETY: created by Box::into_raw in run_tray and detached from
            // the window above, so nothing can reach it any more.
            drop(unsafe { Box::from_raw(self.state) });
        }
        // SAFETY: `class` points at a 'static wide string. Fails harmlessly if
        // another tray window of this class still exists.
        let _ = unsafe { UnregisterClassW(self.class, Some(self.hinstance)) };
    }
}

fn icon_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    for (dst, src) in nid.szTip.iter_mut().zip(TOOLTIP.encode_utf16()) {
        *dst = src;
    }
    nid
}

/// Add the icon. `false` if the shell refused (for example Explorer is not
/// running yet); the `TaskbarCreated` handler retries later.
fn add_icon(hwnd: HWND, icon: HICON) -> bool {
    let nid = icon_data(hwnd, icon);
    // SAFETY: `nid` is a fully initialised NOTIFYICONDATAW for our window.
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool()
}

/// Run the tray on the calling thread until the user picks Quit or the
/// thread receives `WM_QUIT` (for example via `PostThreadMessageW`).
///
/// `on_command` is called on this thread for every menu choice (and Open UI
/// for a double-click on the icon); for Quit it is called before the loop
/// ends. A panic inside it is caught and ignored. If the shell is not ready
/// when the tray starts, the icon appears once Explorer broadcasts
/// `TaskbarCreated`; the same broadcast re-adds it after an Explorer restart.
/// The icon is removed and the window destroyed on every return path.
pub fn run_tray(on_command: impl Fn(TrayCommand) + Send + 'static) -> io::Result<()> {
    let class = w!("p0und-tray-window");
    // SAFETY: plain calls; the module handle of the running exe needs no
    // release, and the stock icon is shared and must not be destroyed.
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None) }
        .map_err(io::Error::other)?
        .into();
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }.map_err(io::Error::other)?;

    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance,
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `wc` is fully initialised and its strings are 'static.
    if unsafe { RegisterClassW(&wc) } == 0 {
        // SAFETY: plain call.
        let err = unsafe { GetLastError() };
        if err != ERROR_CLASS_ALREADY_EXISTS {
            return Err(io::Error::from_raw_os_error(err.0 as i32));
        }
    }
    let mut cleanup = Cleanup {
        hinstance,
        class,
        hwnd: None,
        state: std::ptr::null_mut(),
    };

    // SAFETY: the class is registered; no parent, never shown.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            w!("p0und tweaks"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(io::Error::other)?;
    cleanup.hwnd = Some(hwnd);

    // SAFETY: plain calls with a 'static string / our own window.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    if taskbar_created != 0 {
        // An elevated agent would otherwise never see the broadcast from the
        // unelevated shell (UIPI). Best effort.
        let _ = unsafe { ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, None) };
    }

    let state = Box::into_raw(Box::new(TrayState {
        on_command: Box::new(on_command),
        taskbar_created,
        icon,
    }));
    cleanup.state = state;
    // SAFETY: `state` stays valid until `cleanup` detaches it from the window
    // and frees it; the window procedure only reads it on this thread.
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize) };

    // Not fatal: Explorer may not be up yet; TaskbarCreated retries.
    add_icon(hwnd, icon);

    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a valid MSG to fill; all windows of this thread.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        match r.0 {
            0 => return Ok(()), // WM_QUIT
            -1 => return Err(io::Error::last_os_error()),
            _ => {
                // SAFETY: `msg` was just filled by GetMessageW.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

fn dispatch(state: &TrayState, cmd: TrayCommand) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (state.on_command)(cmd)));
}

/// Show the popup menu at the cursor and return the chosen item id (0 if
/// dismissed).
fn track_menu(hwnd: HWND) -> usize {
    // SAFETY: the menu is created, used and destroyed here; strings are
    // 'static; `hwnd` is our window.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let built = AppendMenuW(menu, MF_STRING, ID_OPEN_UI, w!("Open UI")).is_ok()
            && AppendMenuW(menu, MF_STRING, ID_REVERT_ALL, w!("Revert all")).is_ok()
            && AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()).is_ok()
            && AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit")).is_ok();
        let mut chosen = 0;
        if built {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // Required so the menu closes when the user clicks elsewhere.
            let _ = SetForegroundWindow(hwnd);
            chosen = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            )
            .0 as usize;
            // Documented workaround so the next menu opens reliably.
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        }
        let _ = DestroyMenu(menu);
        chosen
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: GWLP_USERDATA is either 0 or the TrayState pointer installed by
    // run_tray, which outlives the window's use of it (see Cleanup).
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
    if state.is_null() {
        // SAFETY: default handling for our window.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: see above; only read on the owning thread.
    let state = unsafe { &*state };

    if state.taskbar_created != 0 && msg == state.taskbar_created {
        // Explorer (re)started: the old icon is gone, add it again.
        add_icon(hwnd, state.icon);
        return LRESULT(0);
    }
    if msg == WM_TRAY {
        match (lparam.0 as u32) & 0xFFFF {
            WM_RBUTTONUP | WM_CONTEXTMENU => match track_menu(hwnd) {
                ID_OPEN_UI => dispatch(state, TrayCommand::OpenUi),
                ID_REVERT_ALL => dispatch(state, TrayCommand::RevertAll),
                ID_QUIT => {
                    dispatch(state, TrayCommand::Quit);
                    // SAFETY: plain call; ends the loop in run_tray.
                    unsafe { PostQuitMessage(0) };
                }
                _ => {}
            },
            WM_LBUTTONDBLCLK => dispatch(state, TrayCommand::OpenUi),
            _ => {}
        }
        return LRESULT(0);
    }
    // SAFETY: default handling for our window.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_elevated_agent_starts_the_ui_through_the_shell_and_others_directly() {
        let agent = Path::new(r"C:\Program Files\p0und\p0und-agent.exe");
        let win = Path::new(r"C:\Windows");
        let (prog, args) = ui_launch_command(agent, true, Some(win)).unwrap();
        assert_eq!(prog, PathBuf::from(r"C:\Windows\explorer.exe"));
        assert_eq!(
            args,
            vec![PathBuf::from(r"C:\Program Files\p0und\p0und-ui.exe")]
        );
        let (prog, args) = ui_launch_command(agent, false, Some(win)).unwrap();
        assert_eq!(prog, PathBuf::from(r"C:\Program Files\p0und\p0und-ui.exe"));
        assert!(args.is_empty());
        // Elevated and no Windows folder known: the UI is not started at all.
        assert!(ui_launch_command(agent, true, None).is_none());
        // Not elevated: direct start even without a folder.
        let (prog, _) = ui_launch_command(agent, false, None).unwrap();
        assert_eq!(prog, PathBuf::from(r"C:\Program Files\p0und\p0und-ui.exe"));
    }

    #[test]
    fn ui_exe_is_a_sibling_of_the_agent() {
        assert_eq!(
            ui_exe_path(Path::new(r"C:\Program Files\p0und\p0und-agent.exe")),
            PathBuf::from(r"C:\Program Files\p0und\p0und-ui.exe")
        );
        assert_eq!(
            ui_exe_path(Path::new("p0und-agent.exe")),
            PathBuf::from("p0und-ui.exe")
        );
    }

    #[test]
    fn tooltip_fits_the_shell_buffer_with_a_nul() {
        let nid = icon_data(HWND::default(), HICON::default());
        let n = TOOLTIP.encode_utf16().count();
        assert!(n < nid.szTip.len());
        assert_eq!(String::from_utf16_lossy(&nid.szTip[..n]), TOOLTIP);
        assert_eq!(nid.szTip[n], 0);
    }
}
