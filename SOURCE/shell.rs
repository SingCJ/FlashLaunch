use std::ffi::c_void;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HDC};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Ole::*;
use windows_sys::Win32::System::SystemServices::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::*;

pub(crate) fn shell_open_path_result(hwnd: HWND, path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("Target path does not exist.".to_string());
    }
    let target = os_wide(path.as_os_str());
    shell_open_wide(hwnd, &target).map_err(|error| shell_execute_error_message(error, Some(path)))
}

pub(crate) fn shell_explore_path_result(hwnd: HWND, path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        return Err("Target directory does not exist.".to_string());
    }
    shell_explore_directory(hwnd, path)
        .map_err(|error| shell_execute_error_message(error, Some(path)))
}

pub(crate) fn shell_launch_path_result(hwnd: HWND, path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("Target path does not exist.".to_string());
    }
    let working_directory = launch_working_directory(path, path.is_dir());
    let use_default_verb = launch_uses_default_shell_verb(path);
    if is_current_process_elevated() {
        let operation = if use_default_verb { None } else { Some("open") };
        if shell_launch_non_elevated_via_explorer(path, operation, working_directory).is_ok() {
            return Ok(());
        }
    }
    let target = os_wide(path.as_os_str());
    let result = if use_default_verb {
        shell_default_wide_with_working_directory(hwnd, &target, working_directory)
    } else {
        shell_open_wide_with_working_directory(hwnd, &target, working_directory)
    };
    result.map_err(|error| shell_execute_error_message(error, Some(path)))
}

fn is_current_process_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_len,
        ) != 0;
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

#[repr(C)]
struct RawVariant {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    data: [usize; 2],
}

impl RawVariant {
    fn empty() -> Self {
        Self {
            vt: 0, // VT_EMPTY
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data: [0, 0],
        }
    }

    fn i4(value: i32) -> Self {
        Self {
            vt: 3, // VT_I4
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data: [value as u32 as usize, 0],
        }
    }

    fn bstr(bstr: *const u16) -> Self {
        Self {
            vt: 8, // VT_BSTR
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data: [bstr as usize, 0],
        }
    }
}

#[repr(C)]
struct RawDispParams {
    rgvarg: *mut RawVariant,
    rgdispid_named_args: *mut i32,
    c_args: u32,
    c_named_args: u32,
}

#[repr(C)]
struct IDispatchVTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_type_info_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    get_type_info: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32,
    get_ids_of_names: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        *const *const u16,
        u32,
        u32,
        *mut i32,
    ) -> i32,
    invoke: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *const GUID,
        u32,
        u16,
        *const RawDispParams,
        *mut RawVariant,
        *mut c_void,
        *mut u32,
    ) -> i32,
}

#[repr(C)]
struct IShellWindowsVTable {
    _dispatch: IDispatchVTable,
    get_count: *const c_void,
    item: *const c_void,
    _new_enum: *const c_void,
    register: *const c_void,
    register_pending: *const c_void,
    revoke: *const c_void,
    on_navigate: *const c_void,
    on_activated: *const c_void,
    find_window_sw: unsafe extern "system" fn(
        *mut c_void,
        *const RawVariant,
        *const RawVariant,
        i32,
        *mut i32,
        i32,
        *mut *mut c_void,
    ) -> i32,
}

#[repr(C)]
struct IServiceProviderVTable {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    query_service:
        unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> i32,
}

#[repr(C)]
struct IShellBrowserVTable {
    _unknown: [*const c_void; 3],
    _ole_window: [*const c_void; 2],
    _methods: [*const c_void; 10],
    query_active_shell_view: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
}

#[repr(C)]
struct IShellViewVTable {
    _unknown: [*const c_void; 3],
    _ole_window: [*const c_void; 2],
    _methods: [*const c_void; 10],
    get_item_object:
        unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> i32,
}

#[repr(C)]
struct IShellFolderViewDualVTable {
    _dispatch: IDispatchVTable,
    get_application: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
}

const CLSID_SHELL_WINDOWS: GUID = GUID::from_u128(0x9BA05972_F6A8_11CF_A442_00A0C90A8F39);
const IID_I_SHELL_WINDOWS: GUID = GUID::from_u128(0x85CB6900_4D95_11CF_960C_0080C7F4EE85);
const IID_I_SERVICE_PROVIDER: GUID = GUID::from_u128(0x6D5140C1_7436_11CE_8034_00AA006009FA);
const SID_TOP_LEVEL_BROWSER: GUID = GUID::from_u128(0x4C96BE40_915C_11CF_99D3_00AA004AE837);
const IID_I_SHELL_BROWSER: GUID = GUID::from_u128(0x000214E2_0000_0000_C000_000000000046);
const IID_I_DISPATCH: GUID = GUID::from_u128(0x00020400_0000_0000_C000_000000000046);
const IID_I_SHELL_FOLDER_VIEW_DUAL: GUID = GUID::from_u128(0xE7A1AF80_4D96_11CF_960C_0080C7F4EE85);
const GUID_NULL: GUID = GUID::from_u128(0);

fn shell_launch_non_elevated_via_explorer(
    path: &Path,
    operation: Option<&str>,
    working_directory: Option<&Path>,
) -> Result<(), String> {
    unsafe {
        let mut shell_windows: *mut c_void = null_mut();
        let hr = CoCreateInstance(
            &CLSID_SHELL_WINDOWS,
            null_mut(),
            CLSCTX_LOCAL_SERVER,
            &IID_I_SHELL_WINDOWS,
            &mut shell_windows,
        );
        if failed(hr) || shell_windows.is_null() {
            return Err(format_hresult("CoCreateInstance(ShellWindows)", hr));
        }

        let mut desktop_disp: *mut c_void = null_mut();
        let empty = RawVariant::empty();
        let mut hwnd_out: i32 = 0;
        let sw_vtbl = *(shell_windows as *mut *mut IShellWindowsVTable);
        let hr = ((*sw_vtbl).find_window_sw)(
            shell_windows,
            &empty,
            &empty,
            SWC_DESKTOP,
            &mut hwnd_out,
            SWFO_NEEDDISPATCH,
            &mut desktop_disp,
        );
        release_com(shell_windows);
        if failed(hr) || desktop_disp.is_null() {
            return Err(format_hresult("IShellWindows::FindWindowSW", hr));
        }

        let mut service_provider: *mut c_void = null_mut();
        let disp_vtbl = *(desktop_disp as *mut *mut IDispatchVTable);
        let hr = ((*disp_vtbl).query_interface)(
            desktop_disp,
            &IID_I_SERVICE_PROVIDER,
            &mut service_provider,
        );
        release_com(desktop_disp);
        if failed(hr) || service_provider.is_null() {
            return Err(format_hresult("QueryInterface(IServiceProvider)", hr));
        }

        let mut shell_browser: *mut c_void = null_mut();
        let sp_vtbl = *(service_provider as *mut *mut IServiceProviderVTable);
        let hr = ((*sp_vtbl).query_service)(
            service_provider,
            &SID_TOP_LEVEL_BROWSER,
            &IID_I_SHELL_BROWSER,
            &mut shell_browser,
        );
        release_com(service_provider);
        if failed(hr) || shell_browser.is_null() {
            return Err(format_hresult("IServiceProvider::QueryService", hr));
        }

        let mut shell_view: *mut c_void = null_mut();
        let sb_vtbl = *(shell_browser as *mut *mut IShellBrowserVTable);
        let hr = ((*sb_vtbl).query_active_shell_view)(shell_browser, &mut shell_view);
        release_com(shell_browser);
        if failed(hr) || shell_view.is_null() {
            return Err(format_hresult("IShellBrowser::QueryActiveShellView", hr));
        }

        let mut bg_disp: *mut c_void = null_mut();
        let sv_vtbl = *(shell_view as *mut *mut IShellViewVTable);
        let hr = ((*sv_vtbl).get_item_object)(shell_view, 0, &IID_I_DISPATCH, &mut bg_disp);
        release_com(shell_view);
        if failed(hr) || bg_disp.is_null() {
            return Err(format_hresult("IShellView::GetItemObject", hr));
        }

        let mut folder_view: *mut c_void = null_mut();
        let bg_vtbl = *(bg_disp as *mut *mut IDispatchVTable);
        let hr = ((*bg_vtbl).query_interface)(
            bg_disp,
            &IID_I_SHELL_FOLDER_VIEW_DUAL,
            &mut folder_view,
        );
        release_com(bg_disp);
        if failed(hr) || folder_view.is_null() {
            return Err(format_hresult("QueryInterface(IShellFolderViewDual)", hr));
        }

        let mut app_disp: *mut c_void = null_mut();
        let fv_vtbl = *(folder_view as *mut *mut IShellFolderViewDualVTable);
        let hr = ((*fv_vtbl).get_application)(folder_view, &mut app_disp);
        release_com(folder_view);
        if failed(hr) || app_disp.is_null() {
            return Err(format_hresult("IShellFolderViewDual::get_Application", hr));
        }

        let method_name = wide("ShellExecute");
        let name_ptr = method_name.as_ptr();
        let mut dispid: i32 = 0;
        let app_vtbl = *(app_disp as *mut *mut IDispatchVTable);
        let hr = ((*app_vtbl).get_ids_of_names)(
            app_disp,
            &GUID_NULL,
            &name_ptr,
            1,
            0x0400, // LOCALE_USER_DEFAULT
            &mut dispid,
        );
        if failed(hr) {
            release_com(app_disp);
            return Err(format_hresult("IDispatch::GetIDsOfNames(ShellExecute)", hr));
        }

        let file_wide = os_wide(path.as_os_str());
        let file_bstr = SysAllocString(file_wide.as_ptr());
        let dir_bstr = working_directory.map(|dir| {
            let dir_wide = os_wide(dir.as_os_str());
            SysAllocString(dir_wide.as_ptr())
        });
        let op_bstr = operation.map(|op| {
            let op_wide = wide(op);
            SysAllocString(op_wide.as_ptr())
        });

        // IDispatch::Invoke arguments are passed in reverse order:
        // (vShow, vOperation, vDirectory, vArguments, File)
        let mut args = [
            RawVariant::i4(SW_SHOWNORMAL),
            op_bstr.map_or_else(RawVariant::empty, RawVariant::bstr),
            dir_bstr.map_or_else(RawVariant::empty, RawVariant::bstr),
            RawVariant::empty(),
            RawVariant::bstr(file_bstr),
        ];
        let params = RawDispParams {
            rgvarg: args.as_mut_ptr(),
            rgdispid_named_args: null_mut(),
            c_args: args.len() as u32,
            c_named_args: 0,
        };
        let hr = ((*app_vtbl).invoke)(
            app_disp,
            dispid,
            &GUID_NULL,
            0x0400, // LOCALE_USER_DEFAULT
            1,      // DISPATCH_METHOD
            &params,
            null_mut(),
            null_mut(),
            null_mut(),
        );

        SysFreeString(file_bstr);
        if let Some(bstr) = dir_bstr {
            SysFreeString(bstr);
        }
        if let Some(bstr) = op_bstr {
            SysFreeString(bstr);
        }
        release_com(app_disp);

        if failed(hr) {
            return Err(format_hresult("IShellDispatch2::ShellExecute", hr));
        }
        Ok(())
    }
}

pub(crate) fn shell_launch_path_as_admin_result(hwnd: HWND, path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("Target path does not exist.".to_string());
    }
    if path.is_dir() {
        return shell_launch_path_result(hwnd, path);
    }
    let target = os_wide(path.as_os_str());
    let working_directory = launch_working_directory(path, false);
    if is_current_process_elevated() {
        let result = if launch_uses_default_shell_verb(path) {
            shell_default_wide_with_working_directory(hwnd, &target, working_directory)
        } else {
            shell_open_wide_with_working_directory(hwnd, &target, working_directory)
        };
        return result.map_err(|error| shell_execute_error_message(error, Some(path)));
    }
    let operation = wide("runas");
    match shell_execute_wide(hwnd, Some(&operation), &target, working_directory) {
        Ok(()) => Ok(()),
        Err(31) => {
            // SE_ERR_NOASSOC: file type has no registered "runas" verb (e.g. .vbs, .url, documents).
            if is_wscript_file(path) {
                let wscript = wide("wscript.exe");
                let parameters = explorer_directory_parameters(path);
                let result = shell_execute_wide_with_parameters(
                    hwnd,
                    Some(&operation),
                    &wscript,
                    Some(&parameters),
                    working_directory,
                );
                return result.map_err(|error| shell_execute_error_message(error, Some(path)));
            }
            let result = if launch_uses_default_shell_verb(path) {
                shell_default_wide_with_working_directory(hwnd, &target, working_directory)
            } else {
                shell_open_wide_with_working_directory(hwnd, &target, working_directory)
            };
            result.map_err(|error| shell_execute_error_message(error, Some(path)))
        }
        Err(error) => Err(shell_execute_error_message(error, Some(path))),
    }
}

fn is_wscript_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some("vbs" | "vbe" | "js" | "jse" | "wsf")
    )
}

fn launch_working_directory(path: &Path, is_directory: bool) -> Option<&Path> {
    if is_lnk_file(path) {
        return None;
    }
    if is_directory {
        return Some(path);
    }
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

fn launch_uses_default_shell_verb(path: &Path) -> bool {
    is_lnk_file(path)
}

pub(crate) fn shell_open_wide(hwnd: HWND, target: &[u16]) -> Result<(), isize> {
    shell_open_wide_with_working_directory(hwnd, target, None)
}

fn explorer_directory_parameters(path: &Path) -> Vec<u16> {
    let mut parameters = Vec::with_capacity(path.as_os_str().len() + 3);
    parameters.push(u16::from(b'"'));
    parameters.extend(path.as_os_str().encode_wide());
    parameters.push(u16::from(b'"'));
    parameters.push(0);
    parameters
}

fn shell_explore_directory(hwnd: HWND, path: &Path) -> Result<(), isize> {
    let explorer = wide("explorer.exe");
    let parameters = explorer_directory_parameters(path);
    unsafe {
        let result = ShellExecuteW(
            hwnd,
            null(),
            explorer.as_ptr(),
            parameters.as_ptr(),
            null(),
            SW_SHOWNORMAL,
        ) as isize;
        if result > 32 {
            Ok(())
        } else {
            Err(result)
        }
    }
}

fn shell_open_wide_with_working_directory(
    hwnd: HWND,
    target: &[u16],
    working_directory: Option<&Path>,
) -> Result<(), isize> {
    let operation = wide("open");
    shell_execute_wide(hwnd, Some(&operation), target, working_directory)
}

fn shell_default_wide_with_working_directory(
    hwnd: HWND,
    target: &[u16],
    working_directory: Option<&Path>,
) -> Result<(), isize> {
    shell_execute_wide(hwnd, None, target, working_directory)
}

fn shell_execute_wide(
    hwnd: HWND,
    operation: Option<&[u16]>,
    target: &[u16],
    working_directory: Option<&Path>,
) -> Result<(), isize> {
    shell_execute_wide_with_parameters(hwnd, operation, target, None, working_directory)
}

fn shell_execute_wide_with_parameters(
    hwnd: HWND,
    operation: Option<&[u16]>,
    target: &[u16],
    parameters: Option<&[u16]>,
    working_directory: Option<&Path>,
) -> Result<(), isize> {
    let operation_ptr = operation.map_or(null(), |value| value.as_ptr());
    let parameters_ptr = parameters.map_or(null(), |value| value.as_ptr());
    let working_directory_wide = working_directory.map(|path| os_wide(path.as_os_str()));
    let working_directory_ptr = working_directory_wide
        .as_ref()
        .map_or(null(), |path| path.as_ptr());
    unsafe {
        let result = ShellExecuteW(
            hwnd,
            operation_ptr,
            target.as_ptr(),
            parameters_ptr,
            working_directory_ptr,
            SW_SHOWNORMAL,
        ) as isize;
        if result > 32 {
            Ok(())
        } else {
            Err(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_folder_is_real_target_folder_not_shortcut_parent() {
        let root = std::env::current_dir().unwrap().join("TEMP").join(format!(
            "linked-folder-test-{}",
            std::process::id()
        ));
        let target_dir = root.join("Dữ liệu thật");
        let shortcut_dir = root.join("Lối tắt");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&shortcut_dir).unwrap();
        let target = target_dir.join("tệp.txt");
        fs::write(&target, b"test").unwrap();
        let shortcut = shortcut_dir.join("tệp.LNK");
        unsafe {
            assert!(CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0);
            create_shortcut_with_shell_link(&shortcut, &target).unwrap();
            assert_eq!(linked_target_folder(&shortcut), Some(target_dir.clone()));
            assert_ne!(linked_target_folder(&shortcut), Some(shortcut_dir.clone()));
            let folder_shortcut = shortcut_dir.join("folder.lnk");
            create_shortcut_with_shell_link(&folder_shortcut, &target_dir).unwrap();
            assert_eq!(linked_target_folder(&folder_shortcut), Some(target_dir));
            fs::remove_file(&target).unwrap();
            assert_eq!(linked_target_folder(&shortcut), None);
            CoUninitialize();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explorer_directory_parameters_quote_spaces_and_unicode() {
        let parameters = explorer_directory_parameters(Path::new(r"C:\Dữ liệu\Firefox Portable"));
        assert_eq!(parameters, wide(r#""C:\Dữ liệu\Firefox Portable""#));
    }

    #[test]
    fn launch_working_directory_uses_file_parent() {
        let path = Path::new(r"C:\Projects\Tools\launch.bat");
        assert_eq!(
            launch_working_directory(path, false),
            Some(Path::new(r"C:\Projects\Tools"))
        );
    }

    #[test]
    fn launch_working_directory_uses_directory_itself() {
        let path = Path::new(r"C:\Projects\Tools");
        assert_eq!(launch_working_directory(path, true), Some(path));
    }

    #[test]
    fn launch_working_directory_does_not_override_shortcut() {
        let path = Path::new(r"C:\Shortcuts\Tool.lnk");
        assert_eq!(launch_working_directory(path, false), None);
    }

    #[test]
    fn launch_uses_default_shell_verb_for_lnk_only() {
        assert!(launch_uses_default_shell_verb(Path::new(
            r"C:\Shortcuts\Control Panel.LNK"
        )));
        assert!(!launch_uses_default_shell_verb(Path::new(
            r"C:\Shortcuts\Website.url"
        )));
        assert!(!launch_uses_default_shell_verb(Path::new(
            r"C:\Tools\Tool.exe"
        )));
    }

    #[test]
    fn launch_working_directory_preserves_unicode_parent() {
        let path = Path::new(r"C:\Dữ liệu\Ứng dụng\công cụ.exe");
        assert_eq!(
            launch_working_directory(path, false),
            Some(Path::new(r"C:\Dữ liệu\Ứng dụng"))
        );
    }

    #[test]
    fn launch_working_directory_ignores_parentless_path() {
        assert_eq!(
            launch_working_directory(Path::new("launch.bat"), false),
            None
        );
    }
}

pub(crate) fn begin_shell_shortcut_drag(
    _hwnd: HWND,
    target: &Path,
    title: &str,
) -> Result<(), String> {
    let shortcut_path = if is_shortcut_file(target) {
        target.to_path_buf()
    } else {
        create_drag_shortcut(target, title)?
    };

    let data_object = create_hdrop_data_object(shortcut_path);
    let drop_source = create_drop_source();
    unsafe {
        let mut effect: DROPEFFECT = 0;
        let drag_hr = DoDragDrop(data_object, drop_source, DROPEFFECT_COPY, &mut effect);
        release_com(drop_source);
        release_com(data_object);
        if failed(drag_hr) {
            return Err(format_hresult("DoDragDrop", drag_hr));
        }
    }
    Ok(())
}

pub(crate) fn create_drag_shortcut(target: &Path, title: &str) -> Result<PathBuf, String> {
    if !target.exists() {
        return Err("Target path does not exist.".to_string());
    }
    let drag_dir = app_config_dir().join("drag");
    fs::create_dir_all(&drag_dir)
        .map_err(|error| format!("Could not create drag folder: {error}"))?;
    cleanup_old_drag_shortcuts(&drag_dir);

    let shortcut_name = unique_shortcut_name(title, target);
    let shortcut_path = drag_dir.join(shortcut_name);
    unsafe { create_shortcut_with_shell_link(&shortcut_path, target)? };
    Ok(shortcut_path)
}

pub(crate) unsafe fn create_shortcut_with_shell_link(
    shortcut_path: &Path,
    target: &Path,
) -> Result<(), String> {
    let mut shell_link: *mut c_void = null_mut();
    let hr = CoCreateInstance(
        &ShellLink,
        null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID_I_SHELL_LINK_W,
        &mut shell_link,
    );
    if failed(hr) || shell_link.is_null() {
        return Err(format_hresult("CoCreateInstance(IShellLinkW)", hr));
    }

    let result = create_shortcut_from_shell_link(shell_link, shortcut_path, target);
    release_com(shell_link);
    result
}

pub(crate) unsafe fn create_shortcut_from_shell_link(
    shell_link: *mut c_void,
    shortcut_path: &Path,
    target: &Path,
) -> Result<(), String> {
    let shell_vtbl = *(shell_link as *mut *mut IShellLinkWVTable);
    let target_text = os_wide(target.as_os_str());
    let hr = ((*shell_vtbl).set_path)(shell_link, target_text.as_ptr());
    if failed(hr) {
        return Err(format_hresult("IShellLinkW::SetPath", hr));
    }

    let working_dir = shortcut_working_directory(target);
    if !working_dir.is_empty() {
        let working_dir = wide(&working_dir);
        let hr = ((*shell_vtbl).set_working_directory)(shell_link, working_dir.as_ptr());
        if failed(hr) {
            return Err(format_hresult("IShellLinkW::SetWorkingDirectory", hr));
        }
    }

    let mut persist_file: *mut c_void = null_mut();
    let hr = ((*shell_vtbl).query_interface)(shell_link, &IID_I_PERSIST_FILE, &mut persist_file);
    if failed(hr) || persist_file.is_null() {
        return Err(format_hresult("QueryInterface(IPersistFile)", hr));
    }

    let persist_vtbl = *(persist_file as *mut *mut IPersistFileVTable);
    let shortcut_text = os_wide(shortcut_path.as_os_str());
    let hr = ((*persist_vtbl).save)(persist_file, shortcut_text.as_ptr(), TRUE);
    release_com(persist_file);
    if failed(hr) {
        return Err(format_hresult("IPersistFile::Save", hr));
    }
    if !shortcut_path.exists() {
        return Err("ShellLink did not create the shortcut.".to_string());
    }
    Ok(())
}

pub(crate) fn create_hdrop_data_object(path: PathBuf) -> *mut c_void {
    Box::into_raw(Box::new(HdropDataObject {
        vtbl: &HDROP_DATA_OBJECT_VTABLE,
        refs: AtomicU32::new(1),
        path,
    })) as *mut c_void
}

pub(crate) fn create_drop_source() -> *mut c_void {
    Box::into_raw(Box::new(DropSource {
        vtbl: &DROP_SOURCE_VTABLE,
        refs: AtomicU32::new(1),
    })) as *mut c_void
}

pub(crate) static HDROP_DATA_OBJECT_VTABLE: HdropDataObjectVTable = HdropDataObjectVTable {
    query_interface: hdrop_query_interface,
    add_ref: hdrop_add_ref,
    release: hdrop_release,
    get_data: hdrop_get_data,
    get_data_here: hdrop_get_data_here,
    query_get_data: hdrop_query_get_data,
    get_canonical_format_etc: hdrop_get_canonical_format_etc,
    set_data: hdrop_set_data,
    enum_format_etc: hdrop_enum_format_etc,
    d_advise: hdrop_d_advise,
    d_unadvise: hdrop_d_unadvise,
    enum_d_advise: hdrop_enum_d_advise,
};

pub(crate) static DROP_SOURCE_VTABLE: DropSourceVTable = DropSourceVTable {
    query_interface: drop_source_query_interface,
    add_ref: drop_source_add_ref,
    release: drop_source_release,
    query_continue_drag: drop_source_query_continue_drag,
    give_feedback: drop_source_give_feedback,
};

pub(crate) unsafe extern "system" fn hdrop_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    *out = null_mut();
    if !iid.is_null() && (guid_eq(&*iid, &IID_I_UNKNOWN) || guid_eq(&*iid, &IID_I_DATA_OBJECT)) {
        *out = this;
        hdrop_add_ref(this);
        return S_OK;
    }
    E_NOINTERFACE
}

pub(crate) unsafe extern "system" fn hdrop_add_ref(this: *mut c_void) -> u32 {
    let object = this as *mut HdropDataObject;
    (*object).refs.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) unsafe extern "system" fn hdrop_release(this: *mut c_void) -> u32 {
    let object = this as *mut HdropDataObject;
    let refs = (*object).refs.fetch_sub(1, Ordering::Release) - 1;
    if refs == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(object));
    }
    refs
}

pub(crate) unsafe extern "system" fn hdrop_get_data(
    this: *mut c_void,
    format: *const FORMATETC,
    medium: *mut STGMEDIUM,
) -> i32 {
    if medium.is_null() {
        return E_INVALIDARG;
    }
    *medium = std::mem::zeroed();
    let status = hdrop_query_get_data(this, format);
    if status != S_OK {
        return status;
    }
    let object = &*(this as *mut HdropDataObject);
    let Some(hglobal) = create_hdrop_global(&object.path) else {
        return E_INVALIDARG;
    };
    (*medium).tymed = TYMED_HGLOBAL as u32;
    (*medium).u = STGMEDIUM_0 { hGlobal: hglobal };
    (*medium).pUnkForRelease = null_mut();
    S_OK
}

pub(crate) unsafe extern "system" fn hdrop_get_data_here(
    _this: *mut c_void,
    _format: *const FORMATETC,
    _medium: *mut STGMEDIUM,
) -> i32 {
    E_NOTIMPL
}

pub(crate) unsafe extern "system" fn hdrop_query_get_data(
    _this: *mut c_void,
    format: *const FORMATETC,
) -> i32 {
    if format.is_null() {
        return E_INVALIDARG;
    }
    let format = &*format;
    if format.cfFormat != CF_HDROP {
        return DV_E_FORMATETC;
    }
    if format.dwAspect != DVASPECT_CONTENT {
        return DV_E_FORMATETC;
    }
    if (format.tymed & TYMED_HGLOBAL as u32) == 0 {
        return DV_E_FORMATETC;
    }
    S_OK
}

pub(crate) unsafe extern "system" fn hdrop_get_canonical_format_etc(
    _this: *mut c_void,
    _input: *const FORMATETC,
    output: *mut FORMATETC,
) -> i32 {
    if !output.is_null() {
        (*output).ptd = null_mut();
    }
    E_NOTIMPL
}

pub(crate) unsafe extern "system" fn hdrop_set_data(
    _this: *mut c_void,
    _format: *const FORMATETC,
    _medium: *const STGMEDIUM,
    _release: i32,
) -> i32 {
    E_NOTIMPL
}

pub(crate) unsafe extern "system" fn hdrop_enum_format_etc(
    _this: *mut c_void,
    direction: u32,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    *out = null_mut();
    if direction != DATADIR_GET as u32 {
        return E_NOTIMPL;
    }
    let format = FORMATETC {
        cfFormat: CF_HDROP,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    };
    SHCreateStdEnumFmtEtc(1, &format, out)
}

pub(crate) unsafe extern "system" fn hdrop_d_advise(
    _this: *mut c_void,
    _format: *const FORMATETC,
    _flags: u32,
    _sink: *mut c_void,
    _connection: *mut u32,
) -> i32 {
    OLE_E_ADVISENOTSUPPORTED
}

pub(crate) unsafe extern "system" fn hdrop_d_unadvise(_this: *mut c_void, _connection: u32) -> i32 {
    OLE_E_ADVISENOTSUPPORTED
}

pub(crate) unsafe extern "system" fn hdrop_enum_d_advise(
    _this: *mut c_void,
    out: *mut *mut c_void,
) -> i32 {
    if !out.is_null() {
        *out = null_mut();
    }
    OLE_E_ADVISENOTSUPPORTED
}

pub(crate) unsafe extern "system" fn drop_source_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    *out = null_mut();
    if !iid.is_null() && (guid_eq(&*iid, &IID_I_UNKNOWN) || guid_eq(&*iid, &IID_I_DROP_SOURCE)) {
        *out = this;
        drop_source_add_ref(this);
        return S_OK;
    }
    E_NOINTERFACE
}

pub(crate) unsafe extern "system" fn drop_source_add_ref(this: *mut c_void) -> u32 {
    let object = this as *mut DropSource;
    (*object).refs.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) unsafe extern "system" fn drop_source_release(this: *mut c_void) -> u32 {
    let object = this as *mut DropSource;
    let refs = (*object).refs.fetch_sub(1, Ordering::Release) - 1;
    if refs == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(object));
    }
    refs
}

pub(crate) unsafe extern "system" fn drop_source_query_continue_drag(
    _this: *mut c_void,
    escape_pressed: i32,
    key_state: u32,
) -> i32 {
    if escape_pressed != 0 {
        return DRAGDROP_S_CANCEL;
    }
    if (key_state & MK_LBUTTON) == 0 {
        return DRAGDROP_S_DROP;
    }
    S_OK
}

pub(crate) unsafe extern "system" fn drop_source_give_feedback(
    _this: *mut c_void,
    _effect: DROPEFFECT,
) -> i32 {
    DRAGDROP_S_USEDEFAULTCURSORS
}

pub(crate) fn create_hdrop_global(path: &Path) -> Option<HGLOBAL> {
    let mut file_units: Vec<u16> = os_wide(path.as_os_str());
    file_units.push(0);
    let header_size = std::mem::size_of::<DROPFILES>();
    let bytes = header_size + file_units.len() * std::mem::size_of::<u16>();
    unsafe {
        let hglobal = GlobalAlloc(GHND, bytes);
        if hglobal.is_null() {
            return None;
        }
        let data = GlobalLock(hglobal) as *mut u8;
        if data.is_null() {
            GlobalFree(hglobal);
            return None;
        }
        let dropfiles = DROPFILES {
            pFiles: header_size as u32,
            pt: POINT { x: 0, y: 0 },
            fNC: 0,
            fWide: TRUE,
        };
        (data as *mut DROPFILES).write(dropfiles);
        copy_nonoverlapping(
            file_units.as_ptr(),
            data.add(header_size) as *mut u16,
            file_units.len(),
        );
        GlobalUnlock(hglobal);
        Some(hglobal)
    }
}

pub(crate) fn guid_eq(left: &GUID, right: &GUID) -> bool {
    left.data1 == right.data1
        && left.data2 == right.data2
        && left.data3 == right.data3
        && left.data4 == right.data4
}

pub(crate) fn is_shortcut_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some("lnk" | "url")
    )
}

pub(crate) fn linked_target_folder(path: &Path) -> Option<PathBuf> {
    let target = resolve_shortcut_target(path)?;
    if target.is_dir() {
        Some(target)
    } else if target.is_file() {
        target.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

pub(crate) fn resolve_shortcut_target(path: &Path) -> Option<PathBuf> {
    if !is_lnk_file(path) {
        return None;
    }
    unsafe { resolve_lnk_target(path) }
}

pub(crate) fn is_lnk_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|value| value.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false)
}

pub(crate) unsafe fn resolve_lnk_target(path: &Path) -> Option<PathBuf> {
    let mut shell_link: *mut c_void = null_mut();
    if CoCreateInstance(
        &ShellLink,
        null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID_I_SHELL_LINK_W,
        &mut shell_link,
    ) < 0
        || shell_link.is_null()
    {
        return None;
    }

    let result = resolve_lnk_target_from_shell_link(shell_link, path);
    release_com(shell_link);
    result
}

pub(crate) unsafe fn resolve_lnk_target_from_shell_link(
    shell_link: *mut c_void,
    path: &Path,
) -> Option<PathBuf> {
    let shell_vtbl = *(shell_link as *mut *mut IShellLinkWVTable);
    let mut persist_file: *mut c_void = null_mut();
    if ((*shell_vtbl).query_interface)(shell_link, &IID_I_PERSIST_FILE, &mut persist_file) < 0
        || persist_file.is_null()
    {
        return None;
    }

    let persist_vtbl = *(persist_file as *mut *mut IPersistFileVTable);
    let file = os_wide(path.as_os_str());
    let loaded = ((*persist_vtbl).load)(persist_file, file.as_ptr(), STGM_READ) >= 0;
    release_com(persist_file);
    if !loaded {
        return None;
    }

    let mut buffer = vec![0u16; 32_768];
    if ((*shell_vtbl).get_path)(
        shell_link,
        buffer.as_mut_ptr(),
        buffer.len() as i32,
        null_mut(),
        0,
    ) < 0
    {
        return None;
    }
    path_from_wide_buffer(&buffer)
}

pub(crate) fn path_from_wide_buffer(buffer: &[u16]) -> Option<PathBuf> {
    let length = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    if length == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buffer[..length])))
}

pub(crate) fn folder_menu_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().to_string();
    if !text.ends_with(['\\', '/']) {
        text.push('\\');
    }
    text
}

pub(crate) fn cleanup_old_drag_shortcuts(drag_dir: &Path) {
    let Ok(entries) = fs::read_dir(drag_dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("lnk") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .map(|age| age > Duration::from_secs(3600))
            .unwrap_or(false)
        {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn unique_shortcut_name(title: &str, target: &Path) -> String {
    let fallback;
    let source = if title.trim().is_empty() {
        fallback = path_display_name(target);
        fallback.as_str()
    } else {
        title
    };
    let base = sanitize_shortcut_stem(source);
    format!("{base}.lnk")
}

pub(crate) fn sanitize_shortcut_stem(value: &str) -> String {
    let mut output = String::new();
    for ch in value.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control() {
            output.push(' ');
        } else {
            output.push(ch);
        }
    }
    let output = output.split_whitespace().collect::<Vec<_>>().join(" ");
    if output.is_empty() {
        "Shortcut".to_string()
    } else {
        output.chars().take(80).collect()
    }
}

pub(crate) fn path_display_name(path: &Path) -> String {
    path.file_name()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "Shortcut".to_string())
}

pub(crate) fn shortcut_working_directory(target: &Path) -> String {
    if target.is_dir() {
        target.to_string_lossy().to_string()
    } else {
        target
            .parent()
            .map(|parent| parent.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

pub(crate) fn failed(hr: i32) -> bool {
    hr < 0
}

pub(crate) fn format_hresult(operation: &str, hr: i32) -> String {
    format!("{operation} failed: 0x{:08X}", hr as u32)
}

pub(crate) unsafe fn release_com(value: *mut c_void) {
    if !value.is_null() {
        let vtbl = *(value as *mut *mut IUnknownVTable);
        ((*vtbl).release)(value);
    }
}

pub(crate) fn shell_execute_error_message(code: isize, path: Option<&Path>) -> String {
    let base = match code {
        0 => "Out of memory or resources.",
        2 => "File was not found.",
        3 => "Path was not found.",
        5 => "Access denied.",
        8 => "Not enough memory.",
        11 => "Invalid executable file.",
        26 => "A sharing violation occurred.",
        27 => "File association is incomplete or invalid.",
        28 => "DDE transaction timed out.",
        29 => "DDE transaction failed.",
        30 => "DDE is busy.",
        31 => "No application is associated with this file type.",
        32 => "Dynamic-link library was not found.",
        _ => "Windows ShellExecute failed.",
    };
    let mut message = format!("{base} ShellExecute code: {code}.");
    if let Some(path) = path {
        if path.is_file() {
            if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
                message.push_str(&format!(" File extension: .{extension}."));
            }
        }
    }
    message
}

pub(crate) fn shell_properties_path(hwnd: HWND, path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("Target path does not exist.".to_string());
    }
    let operation = wide("properties");
    let target = os_wide(path.as_os_str());
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC;
        info.hwnd = hwnd;
        info.lpVerb = operation.as_ptr();
        info.lpFile = target.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        if ShellExecuteExW(&mut info) != 0 {
            return Ok(());
        }

        let result = ShellExecuteW(
            hwnd,
            operation.as_ptr(),
            target.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        ) as isize;
        if result > 32 {
            Ok(())
        } else {
            Err(shell_execute_error_message(result, Some(path)))
        }
    }
}

pub(crate) fn icon_cache_key(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "dir".to_string();
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "exe" | "lnk" | "ico" | "url" | "appref-ms"
    ) {
        return format!("path:{}", fold_text(&path.to_string_lossy()));
    }
    if extension.is_empty() {
        format!("path:{}", fold_text(&path.to_string_lossy()))
    } else {
        format!("ext:{extension}")
    }
}

pub(crate) fn load_path_icon(path: &Path) -> Option<HICON> {
    let target = os_wide(path.as_os_str());
    let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
    unsafe {
        if SHGetFileInfoW(
            target.as_ptr(),
            0,
            &mut info,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON,
        ) == 0
            || info.hIcon.is_null()
        {
            return None;
        }
        Some(info.hIcon)
    }
}

pub(crate) unsafe fn draw_fallback_path_icon(hdc: HDC, x: i32, y: i32, is_dir: bool) {
    let fill = CreateSolidBrush(if is_dir { 0x0066_CCEE } else { 0x00F4_F4F4 });
    let border = CreateSolidBrush(0x0080_7060);
    if fill.is_null() || border.is_null() {
        if !fill.is_null() {
            DeleteObject(fill as _);
        }
        if !border.is_null() {
            DeleteObject(border as _);
        }
        return;
    }
    if is_dir {
        let tab = RECT {
            left: x + 3,
            top: y + 6,
            right: x + 16,
            bottom: y + 12,
        };
        let body = RECT {
            left: x + 2,
            top: y + 10,
            right: x + 30,
            bottom: y + 27,
        };
        FillRect(hdc, &tab, fill);
        FillRect(hdc, &body, fill);
        FrameRect(hdc, &tab, border);
        FrameRect(hdc, &body, border);
    } else {
        let document = RECT {
            left: x + 6,
            top: y + 3,
            right: x + 26,
            bottom: y + 29,
        };
        FillRect(hdc, &document, fill);
        FrameRect(hdc, &document, border);
    }
    DeleteObject(border as _);
    DeleteObject(fill as _);
}

pub(crate) fn result_target_path(result: &SearchResult) -> Option<PathBuf> {
    match &result.target {
        LaunchTarget::Path(path) => Some(path.clone()),
        LaunchTarget::Plugin(_) => None,
    }
}
