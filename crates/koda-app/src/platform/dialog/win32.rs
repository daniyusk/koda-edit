//! Native non-blocking Windows file dialogs via COM `IFileOpenDialog` / `IFileSaveDialog`
//! executed on a dedicated STA worker thread (`windows-sys 0.61`).
//!
//! Safety and modality invariants (ADR-013):
//! - Parent `HWND` is disabled via `EnableWindow(parent_hwnd, FALSE)` on the UI thread
//!   before spawning the STA thread, and `WS_DISABLED` is re-asserted if `winit`'s
//!   `WindowFlags::apply_diff` strips it while the modal is open.
//! - The STA thread initializes COM with `COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE`,
//!   configures `FOS_DONTADDTORECENT | FOS_NOCHANGEDIR`, and calls `Show(0)`.
//! - An RAII [`Win32ParentEnableGuard`] guarantees `EnableWindow(parent_hwnd, TRUE)` runs
//!   before closing the dialog resources or sending the completion event (including on unwind).

#[cfg(any(target_os = "windows", test))]
use std::path::PathBuf;

#[cfg(any(target_os = "windows", test))]
use koda_core::FileDialogKind;

/// Mandatory Win32 `FILEOPENDIALOGOPTIONS` base flags (`FOS_DONTADDTORECENT | FOS_NOCHANGEDIR`).
#[cfg(any(target_os = "windows", test))]
pub(crate) const WIN32_BASE_DIALOG_OPTIONS: u32 = 0x0200_0000 | 0x0000_0008;
/// `FOS_PICKFOLDERS` (`0x0000_0020`).
#[cfg(any(target_os = "windows", test))]
pub(crate) const WIN32_FOS_PICKFOLDERS: u32 = 0x0000_0020;
/// `FOS_ALLOWMULTISELECT` (`0x0000_0200`).
#[cfg(any(target_os = "windows", test))]
pub(crate) const WIN32_FOS_ALLOWMULTISELECT: u32 = 0x0000_0200;
/// `FOS_OVERWRITEPROMPT` (`0x0000_0002`) | `FOS_PATHMUSTEXIST` (`0x0000_0800`).
#[cfg(any(target_os = "windows", test))]
pub(crate) const WIN32_FOS_SAVE_FLAGS: u32 = 0x0000_0002 | 0x0000_0800;
/// `FOS_FILEMUSTEXIST` (`0x0000_1000`) | `FOS_PATHMUSTEXIST` (`0x0000_0800`).
#[cfg(any(target_os = "windows", test))]
pub(crate) const WIN32_FOS_OPEN_FLAGS: u32 = 0x0000_1000 | 0x0000_0800;

/// Computes exact `FILEOPENDIALOGOPTIONS` bitmask for a [`FileDialogKind`].
#[cfg(any(target_os = "windows", test))]
#[inline]
#[must_use]
pub(crate) const fn build_file_dialog_options(kind: &FileDialogKind) -> u32 {
    let extra = match kind {
        FileDialogKind::OpenFile { allow_multiple } => {
            if *allow_multiple {
                WIN32_FOS_OPEN_FLAGS | WIN32_FOS_ALLOWMULTISELECT
            } else {
                WIN32_FOS_OPEN_FLAGS
            }
        }
        FileDialogKind::OpenFolder => WIN32_FOS_OPEN_FLAGS | WIN32_FOS_PICKFOLDERS,
        FileDialogKind::SaveAs => WIN32_FOS_SAVE_FLAGS,
    };
    WIN32_BASE_DIALOG_OPTIONS | extra
}

/// Encodes a Rust string into null-terminated UTF-16 for Win32 wide APIs.
#[cfg(any(target_os = "windows", test))]
#[must_use]
pub(crate) fn encode_wide_nul(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Preserves `WS_DISABLED` (`0x0800_0000`) when a modal dialog is active against external
/// style rewrites such as `winit`'s `WindowFlags::apply_diff`.
#[cfg(any(target_os = "windows", test))]
#[inline]
#[must_use]
pub(crate) const fn preserve_ws_disabled_style(style: isize, modal_active: bool) -> isize {
    const WS_DISABLED_BITS: isize = 0x0800_0000;
    if modal_active {
        style | WS_DISABLED_BITS
    } else {
        style
    }
}

/// Normalizes a filesystem path into a canonical Win32 display string for `SHCreateItemFromParsingName`.
#[cfg(any(target_os = "windows", test))]
#[must_use]
pub(crate) fn path_to_wide_nul(path: &std::path::Path) -> Vec<u16> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        wide
    }
    #[cfg(not(windows))]
    {
        encode_wide_nul(&path.to_string_lossy())
    }
}

/// Normalizes selected paths, discarding empty entries.
#[cfg(any(target_os = "windows", test))]
#[must_use]
pub(crate) fn normalize_selected_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub(crate) mod native {
    use core::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;

    use koda_core::{FileDialogKind, FileDialogOutcome, FileDialogRequest};
    use koda_runtime::CoalescedWaker;
    use windows_sys::Win32::Foundation::{HWND, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows_sys::Win32::UI::Shell::{
        FileOpenDialog, FileSaveDialog, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongPtrW, IsWindow, SetForegroundWindow,
    };
    use windows_sys::core::{GUID, HRESULT, PCWSTR, PWSTR};

    use super::super::DialogCompletion;
    use super::{
        build_file_dialog_options, encode_wide_nul, normalize_selected_paths, path_to_wide_nul,
        preserve_ws_disabled_style,
    };

    const ERROR_CANCELLED_HRESULT: HRESULT = 0x8007_04C7_u32 as i32;
    const IID_IFILE_OPEN_DIALOG: GUID = GUID::from_u128(0xd57c_7288_d4ad_4768_be02_9d96_9532_d960);
    const IID_IFILE_SAVE_DIALOG: GUID = GUID::from_u128(0x84bc_cd23_5fde_4cdb_aea4_af64_b83d_78ab);
    const IID_ISHELL_ITEM: GUID = GUID::from_u128(0x4382_6d1e_e718_42ee_bc55_a1e2_61c3_7bfe);

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IShellItemVtbl {
        base: IUnknownVtbl,
        bind_to_handler: *const c_void,
        get_parent: *const c_void,
        get_display_name: unsafe extern "system" fn(*mut c_void, i32, *mut PWSTR) -> HRESULT,
        get_attributes: *const c_void,
        compare: *const c_void,
    }

    #[repr(C)]
    struct IShellItemArrayVtbl {
        base: IUnknownVtbl,
        bind_to_handler: *const c_void,
        get_property_store: *const c_void,
        get_property_description_list: *const c_void,
        get_attributes: *const c_void,
        get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        get_item_at: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
    }

    #[repr(C)]
    struct IFileDialogVtbl {
        base: IUnknownVtbl,
        show: unsafe extern "system" fn(*mut c_void, HWND) -> HRESULT,
        set_file_types: *const c_void,
        set_file_type_index: *const c_void,
        get_file_type_index: *const c_void,
        advise: *const c_void,
        unadvise: *const c_void,
        set_options: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
        get_options: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        set_default_folder: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
        set_folder: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
        get_folder: *const c_void,
        get_current_selection: *const c_void,
        set_file_name: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
        get_file_name: *const c_void,
        set_title: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
        set_ok_button_label: *const c_void,
        set_file_name_label: *const c_void,
        get_result: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
        add_place: *const c_void,
        set_default_extension: *const c_void,
        close: *const c_void,
        set_client_guid: *const c_void,
        clear_client_data: *const c_void,
        set_filter: *const c_void,
        get_results: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
        get_selected_items: *const c_void,
    }

    struct ComObject(*mut c_void);

    impl Drop for ComObject {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` points to a live COM interface whose vtable starts with `IUnknown`.
                unsafe {
                    let vtbl = *(self.0 as *const *const IUnknownVtbl);
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }

    struct StaComGuard {
        should_uninit: bool,
    }

    impl Drop for StaComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Paired with a successful `CoInitializeEx` on this exact STA worker thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    struct CoTaskWideStr(PWSTR);

    impl Drop for CoTaskWideStr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Pointer was allocated by COM shell allocator in `GetDisplayName`.
                unsafe { CoTaskMemFree(self.0.cast()) };
            }
        }
    }

    /// RAII guard restoring `EnableWindow(parent_hwnd, TRUE)` before dialog dismissal or unwind.
    pub(crate) struct Win32ParentEnableGuard {
        hwnd_raw: isize,
    }

    impl Win32ParentEnableGuard {
        pub(crate) fn from_raw(hwnd_raw: isize) -> Self {
            Self { hwnd_raw }
        }
    }

    impl Drop for Win32ParentEnableGuard {
        fn drop(&mut self) {
            if self.hwnd_raw != 0 {
                let hwnd = self.hwnd_raw as HWND;
                // SAFETY: Verifies `IsWindow` before restoring enabled state and foreground focus.
                unsafe {
                    if IsWindow(hwnd) != 0 {
                        EnableWindow(hwnd, 1);
                        let _ = SetForegroundWindow(hwnd);
                    }
                }
            }
        }
    }

    /// Disables the parent HWND on the UI thread immediately before opening the STA modal.
    pub(crate) fn disable_parent_window(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        let hwnd = hwnd_raw as HWND;
        // SAFETY: Called on the UI thread owning `hwnd` after checking `IsWindow`.
        unsafe {
            if IsWindow(hwnd) != 0 {
                EnableWindow(hwnd, 0);
            }
        }
    }

    /// Re-applies `WS_DISABLED` if `winit`'s `WindowFlags::apply_diff` cleared it while modal is open.
    pub(crate) fn reassert_ws_disabled_if_cleared(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        let hwnd = hwnd_raw as HWND;
        // SAFETY: Reads `GWL_STYLE` on owning UI thread and re-disables if `WS_DISABLED` dropped.
        unsafe {
            if IsWindow(hwnd) != 0 {
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                if preserve_ws_disabled_style(style, true) != style {
                    EnableWindow(hwnd, 0);
                }
            }
        }
    }

    /// Spawns the Win32 STA worker thread and posts [`DialogCompletion`] back via channel + waker.
    pub(crate) fn spawn_dialog(
        hwnd_raw: isize,
        req: FileDialogRequest,
        reply_tx: Sender<DialogCompletion>,
        wake: CoalescedWaker,
    ) {
        disable_parent_window(hwnd_raw);
        let req_id = req.req_id;
        let _ = std::thread::Builder::new()
            .name(format!("koda-win32-dlg-{req_id}"))
            .spawn(move || {
                let outcome = {
                    let _enable_guard = Win32ParentEnableGuard::from_raw(hwnd_raw);
                    run_com_dialog_sta(&req)
                    // `_enable_guard` drops right here BEFORE dialog result triggers any follow-up prompt.
                };
                let _ = reply_tx.send(DialogCompletion { req_id, outcome });
                wake.wake();
            });
    }

    fn run_com_dialog_sta(req: &FileDialogRequest) -> FileDialogOutcome {
        // SAFETY: Single-threaded STA apartment initialization scoped cleanly to this worker thread.
        let hr_init = unsafe {
            CoInitializeEx(
                core::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        let _com_guard = StaComGuard {
            should_uninit: hr_init == S_OK || hr_init == S_FALSE,
        };
        if hr_init < 0 && hr_init != S_FALSE {
            // RPC_E_CHANGED_MODE (`0x80010106`) keeps COM usable without `CoUninitialize`.
            if hr_init != 0x8001_0106_u32 as i32 {
                return FileDialogOutcome::Unavailable;
            }
        }

        let is_save = matches!(req.kind, FileDialogKind::SaveAs);
        let (clsid, iid) = if is_save {
            (&FileSaveDialog, &IID_IFILE_SAVE_DIALOG)
        } else {
            (&FileOpenDialog, &IID_IFILE_OPEN_DIALOG)
        };

        let mut dlg_raw: *mut c_void = core::ptr::null_mut();
        // SAFETY: Valid CLSID/IID pair; result pointer is wrapped immediately in `ComObject`.
        let hr_create = unsafe {
            CoCreateInstance(clsid, core::ptr::null_mut(), CLSCTX_ALL, iid, &mut dlg_raw)
        };
        if hr_create < 0 || dlg_raw.is_null() {
            return FileDialogOutcome::Unavailable;
        }
        let dlg = ComObject(dlg_raw);

        // SAFETY: `dlg.0` is a valid `IFileDialog` pointer (`IFileOpenDialog` / `IFileSaveDialog`).
        let vtbl = unsafe { &**(dlg.0 as *const *const IFileDialogVtbl) };

        let mut existing_opts: u32 = 0;
        // SAFETY: Standard `IFileDialog::GetOptions`/`SetOptions` calls preserving default flags.
        unsafe {
            let _ = (vtbl.get_options)(dlg.0, &mut existing_opts);
            let _ = (vtbl.set_options)(dlg.0, existing_opts | build_file_dialog_options(&req.kind));
        }

        let title_w = encode_wide_nul(&req.title);
        // SAFETY: Null-terminated UTF-16 string remains alive for duration of call.
        unsafe {
            let _ = (vtbl.set_title)(dlg.0, title_w.as_ptr());
        }

        if let Some(ref initial_dir) = req.initial_dir
            && initial_dir.exists()
        {
            let dir_w = path_to_wide_nul(initial_dir);
            let mut folder_raw: *mut c_void = core::ptr::null_mut();
            // SAFETY: Valid parsing path + `IID_ISHELL_ITEM`; wrapped in `ComObject` for release.
            let hr_item = unsafe {
                SHCreateItemFromParsingName(
                    dir_w.as_ptr(),
                    core::ptr::null_mut(),
                    &IID_ISHELL_ITEM,
                    &mut folder_raw,
                )
            };
            if hr_item >= 0 && !folder_raw.is_null() {
                let folder = ComObject(folder_raw);
                // SAFETY: `folder.0` is a valid `IShellItem`.
                unsafe {
                    let _ = (vtbl.set_folder)(dlg.0, folder.0);
                }
            }
        }

        if is_save
            && let Some(ref name) = req.default_name
            && !name.is_empty()
        {
            let name_w = encode_wide_nul(name);
            // SAFETY: Null-terminated UTF-16 string passed to `SetFileName`.
            unsafe {
                let _ = (vtbl.set_file_name)(dlg.0, name_w.as_ptr());
            }
        }

        // SAFETY: Runs modal message loop cleanly on dedicated STA thread with owner `0`
        // while parent HWND stays disabled via `EnableWindow(parent_hwnd, FALSE)`.
        let hr_show = unsafe { (vtbl.show)(dlg.0, core::ptr::null_mut()) };
        if hr_show == ERROR_CANCELLED_HRESULT {
            return FileDialogOutcome::Cancelled;
        }
        if hr_show < 0 {
            return FileDialogOutcome::Unavailable;
        }

        let outcome = if matches!(
            req.kind,
            FileDialogKind::OpenFile {
                allow_multiple: true
            }
        ) {
            extract_multiple_results(dlg.0, vtbl)
        } else {
            extract_single_result(dlg.0, vtbl)
        };
        match outcome {
            FileDialogOutcome::Selected(paths) => {
                let cleaned = normalize_selected_paths(paths);
                if cleaned.is_empty() {
                    FileDialogOutcome::Cancelled
                } else {
                    FileDialogOutcome::Selected(cleaned)
                }
            }
            other => other,
        }
    }

    fn extract_single_result(dlg: *mut c_void, vtbl: &IFileDialogVtbl) -> FileDialogOutcome {
        let mut item_raw: *mut c_void = core::ptr::null_mut();
        // SAFETY: `dlg` is a live `IFileDialog`; `item_raw` is wrapped in `ComObject`.
        let hr = unsafe { (vtbl.get_result)(dlg, &mut item_raw) };
        if hr < 0 || item_raw.is_null() {
            return FileDialogOutcome::Cancelled;
        }
        let item = ComObject(item_raw);
        match shell_item_path(item.0) {
            Some(p) => FileDialogOutcome::Selected(vec![p]),
            None => FileDialogOutcome::Cancelled,
        }
    }

    fn extract_multiple_results(dlg: *mut c_void, vtbl: &IFileDialogVtbl) -> FileDialogOutcome {
        let mut array_raw: *mut c_void = core::ptr::null_mut();
        // SAFETY: `dlg` is an `IFileOpenDialog`; `GetResults` occupies vtable slot 27.
        let hr = unsafe { (vtbl.get_results)(dlg, &mut array_raw) };
        if hr < 0 || array_raw.is_null() {
            return extract_single_result(dlg, vtbl);
        }
        let array = ComObject(array_raw);
        // SAFETY: `array.0` is a valid `IShellItemArray`.
        let arr_vtbl = unsafe { &**(array.0 as *const *const IShellItemArrayVtbl) };
        let mut count: u32 = 0;
        // SAFETY: Reads item count from `IShellItemArray`.
        if unsafe { (arr_vtbl.get_count)(array.0, &mut count) } < 0 {
            return FileDialogOutcome::Cancelled;
        }
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let mut item_raw: *mut c_void = core::ptr::null_mut();
            // SAFETY: Fetches `IShellItem` at `idx < count`; wrapped in `ComObject`.
            if unsafe { (arr_vtbl.get_item_at)(array.0, idx, &mut item_raw) } >= 0
                && !item_raw.is_null()
            {
                let item = ComObject(item_raw);
                if let Some(path) = shell_item_path(item.0) {
                    out.push(path);
                }
            }
        }
        if out.is_empty() {
            FileDialogOutcome::Cancelled
        } else {
            FileDialogOutcome::Selected(out)
        }
    }

    fn shell_item_path(item_raw: *mut c_void) -> Option<PathBuf> {
        use std::os::windows::ffi::OsStringExt;

        // SAFETY: `item_raw` points to a valid `IShellItem`.
        let vtbl = unsafe { &**(item_raw as *const *const IShellItemVtbl) };
        let mut psz: PWSTR = core::ptr::null_mut();
        // SAFETY: `SIGDN_FILESYSPATH` returns a CoTaskMem-allocated UTF-16 string freed on drop.
        let hr = unsafe { (vtbl.get_display_name)(item_raw, SIGDN_FILESYSPATH, &mut psz) };
        if hr < 0 || psz.is_null() {
            return None;
        }
        let _guard = CoTaskWideStr(psz);
        let mut len = 0usize;
        // SAFETY: Null-terminated UTF-16 string returned by Shell.
        unsafe {
            while *psz.add(len) != 0 {
                len += 1;
            }
            let slice = core::slice::from_raw_parts(psz, len);
            Some(PathBuf::from(std::ffi::OsString::from_wide(slice)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_dialog_options_always_set_privacy_and_cwd_guards() {
        let open_multi = build_file_dialog_options(&FileDialogKind::OpenFile {
            allow_multiple: true,
        });
        assert_ne!(open_multi & WIN32_BASE_DIALOG_OPTIONS, 0);
        assert_eq!(
            open_multi & WIN32_BASE_DIALOG_OPTIONS,
            WIN32_BASE_DIALOG_OPTIONS
        );
        assert_ne!(open_multi & WIN32_FOS_ALLOWMULTISELECT, 0);
        assert_eq!(open_multi & WIN32_FOS_PICKFOLDERS, 0);

        let folder = build_file_dialog_options(&FileDialogKind::OpenFolder);
        assert_eq!(
            folder & WIN32_BASE_DIALOG_OPTIONS,
            WIN32_BASE_DIALOG_OPTIONS
        );
        assert_ne!(folder & WIN32_FOS_PICKFOLDERS, 0);

        let save = build_file_dialog_options(&FileDialogKind::SaveAs);
        assert_eq!(save & WIN32_BASE_DIALOG_OPTIONS, WIN32_BASE_DIALOG_OPTIONS);
        assert_eq!(save & WIN32_FOS_ALLOWMULTISELECT, 0);
    }

    #[test]
    fn win32_ws_disabled_preservation_retains_disabled_flag_under_modal() {
        let base_style: isize = 0x14CF_0000;
        let guarded = preserve_ws_disabled_style(base_style, true);
        assert_ne!(guarded & 0x0800_0000, 0);
        assert_eq!(preserve_ws_disabled_style(base_style, false), base_style);
        assert_eq!(encode_wide_nul("Koda"), vec![75, 111, 100, 97, 0]);
        assert_eq!(
            path_to_wide_nul(std::path::Path::new("a.rs")),
            vec![97, 46, 114, 115, 0]
        );
        assert_eq!(
            normalize_selected_paths(vec![PathBuf::new(), PathBuf::from("main.rs")]),
            vec![PathBuf::from("main.rs")]
        );
    }
}
