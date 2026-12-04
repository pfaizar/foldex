use std::path::Path;

const CLASS: &str = "Foldex.WinEHook.v1";
const TITLE: &str = "Foldex Win+E helper";

#[cfg(windows)]
pub(super) fn start(executable: &Path) -> Result<(), String> {
    use std::process::Command;

    if !find_window().is_null() {
        return Ok(());
    }
    Command::new(executable)
        .arg("--win-e-hook")
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Couldn't start the Win+E helper: {error}"))
}

#[cfg(not(windows))]
pub(super) fn start(_: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
pub(super) fn stop() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let window = find_window();
    if !window.is_null() {
        unsafe {
            PostMessageW(window, WM_CLOSE, 0, 0);
        }
    }
}

#[cfg(not(windows))]
pub(super) fn stop() {}

#[cfg(windows)]
pub(super) fn run() -> Result<(), String> {
    use std::{cell::Cell, ffi::c_void, ptr};
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
                SendInput, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
            },
            WindowsAndMessaging::{
                CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, PostMessageW, PostQuitMessage,
                RegisterClassW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
                WH_KEYBOARD_LL, WM_APP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_SYSKEYDOWN, WNDCLASSW,
                WS_EX_TOOLWINDOW,
            },
        },
    };

    const OPEN_FOLDEX: u32 = WM_APP + 0x468;
    const MARKER: usize = 0x464f_4c59;
    const MUTEX: &str = "Local\\Foldex.WinEHook.v1";

    thread_local! {
        static WINDOW: Cell<HWND> = const { Cell::new(ptr::null_mut()) };
        static TRIGGER_DOWN: Cell<bool> = const { Cell::new(false) };
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn held(vk: u16) -> bool {
        (unsafe { GetAsyncKeyState(vk as i32) }) < 0
    }

    fn mask_start_menu() {
        let key = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0xe8,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: MARKER,
                },
            },
        };
        let inputs = [key(0), key(KEYEVENTF_KEYUP)];
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            );
        }
    }

    unsafe extern "system" fn keyboard_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 && data != 0 {
            let key = unsafe { &*(data as *const KBDLLHOOKSTRUCT) };
            if key.vkCode == b'E' as u32 && key.dwExtraInfo != MARKER {
                let pressed = matches!(message as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                if pressed
                    && (held(VK_LWIN) || held(VK_RWIN))
                    && !held(VK_CONTROL)
                    && !held(VK_MENU)
                    && !held(VK_SHIFT)
                {
                    if !TRIGGER_DOWN.replace(true) {
                        mask_start_menu();
                        WINDOW.with(|window| unsafe {
                            PostMessageW(window.get(), OPEN_FOLDEX, 0, 0);
                        });
                    }
                    return 1;
                }
                if !pressed && TRIGGER_DOWN.replace(false) {
                    return 1;
                }
                if pressed {
                    TRIGGER_DOWN.set(false);
                }
            }
        }
        unsafe { CallNextHookEx(ptr::null_mut(), code, message, data) }
    }

    unsafe extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            OPEN_FOLDEX => {
                if let Ok(executable) = std::env::current_exe() {
                    let _ = std::process::Command::new(executable)
                        .arg("--shell-home")
                        .spawn();
                }
                0
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(window) };
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
        }
    }

    let mutex_name = wide(MUTEX);
    let mutex: HANDLE = unsafe { CreateMutexW(ptr::null(), 1, mutex_name.as_ptr()) };
    if mutex.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(mutex) };
        return Ok(());
    }

    let class_name = wide(CLASS);
    let title = wide(TITLE);
    let instance = unsafe { GetModuleHandleW(ptr::null()) };
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: class_name.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        unsafe { CloseHandle(mutex) };
        return Err(std::io::Error::last_os_error().to_string());
    }

    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null::<c_void>(),
        )
    };
    if window.is_null() {
        unsafe { CloseHandle(mutex) };
        return Err(std::io::Error::last_os_error().to_string());
    }
    WINDOW.with(|slot| slot.set(window));

    match super::win_e_hook_enabled() {
        Ok(true) => {}
        Ok(false) => {
            unsafe {
                DestroyWindow(window);
                CloseHandle(mutex);
            }
            return Ok(());
        }
        Err(error) => {
            unsafe {
                DestroyWindow(window);
                CloseHandle(mutex);
            }
            return Err(error);
        }
    }

    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), instance, 0) };
    if hook.is_null() {
        unsafe {
            DestroyWindow(window);
            CloseHandle(mutex);
        }
        return Err(std::io::Error::last_os_error().to_string());
    }

    let mut message = MSG::default();
    let loop_result = loop {
        let result = unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) };
        if result == 0 {
            break Ok(());
        }
        if result < 0 {
            break Err(std::io::Error::last_os_error().to_string());
        }
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    };

    unsafe {
        UnhookWindowsHookEx(hook);
        if !window.is_null() {
            DestroyWindow(window);
        }
        CloseHandle(mutex);
    }
    loop_result
}

#[cfg(not(windows))]
pub(super) fn run() -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn find_window() -> windows_sys::Win32::Foundation::HWND {
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
    let class: Vec<_> = CLASS.encode_utf16().chain(Some(0)).collect();
    unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) }
}
