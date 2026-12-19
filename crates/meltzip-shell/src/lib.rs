//! Windows 11 File Explorer top-level context menu extension (`IExplorerCommand`).
//!
//! Hosted via an MSIX sparse package (`installer/win11/AppxManifest.xml`) pointing
//! to the installation folder containing both `meltzip_shell.dll` and `meltzip-gui.exe`.
//! Always launches `meltzip-gui.exe` (never deletes an archive silently).

#[cfg(windows)]
mod imp {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY,
        HINSTANCE, HMODULE, S_FALSE, S_OK,
    };
    use windows::Win32::System::Com::{
        CoTaskMemAlloc, CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl,
    };
    use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
    use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
    use windows::Win32::UI::Shell::{
        ECF_HASSUBCOMMANDS, ECS_ENABLED, ECS_HIDDEN, IEnumExplorerCommand,
        IEnumExplorerCommand_Impl, IExplorerCommand, IExplorerCommand_Impl, IShellItemArray,
        SIGDN_FILESYSPATH,
    };
    use windows::core::{BOOL, GUID, HRESULT, IUnknown, Interface, PWSTR, Ref, Result, implement};

    /// `{6C9A4F20-1E3B-4D78-9A51-2B8F0E3C7D14}` — must match `installer/win11/AppxManifest.xml`.
    const CLSID_MELTZIP_COMMAND: GUID = GUID::from_u128(0x6c9a4f20_1e3b_4d78_9a51_2b8f0e3c7d14);

    const CLSID_CMD_HERE: GUID = GUID::from_u128(0x6c9a4f20_1e3b_4d78_9a51_2b8f0e3c7d15);
    const CLSID_CMD_FOLDER: GUID = GUID::from_u128(0x6c9a4f20_1e3b_4d78_9a51_2b8f0e3c7d16);
    const CLSID_CMD_OPEN: GUID = GUID::from_u128(0x6c9a4f20_1e3b_4d78_9a51_2b8f0e3c7d17);

    const EXTENSIONS: &[&str] = &[
        "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "tbz2", "tbz", "xz", "txz", "zst", "tzst",
        "001", "r00",
    ];

    static MODULE_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
    static LIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);

    #[inline]
    fn add_live() {
        LIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    fn release_live() {
        LIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }

    fn alloc_pwstr(s: &str) -> Result<PWSTR> {
        let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * std::mem::size_of::<u16>();
        // SAFETY: `CoTaskMemAlloc` allocates COM task memory owned and freed by the Explorer caller.
        let mem = unsafe { CoTaskMemAlloc(byte_len) }.cast::<u16>();
        if mem.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        // SAFETY: `mem` has room for `wide.len()` `u16` elements.
        unsafe {
            ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len());
        }
        Ok(PWSTR(mem))
    }

    fn module_dir() -> Option<PathBuf> {
        let raw = MODULE_HANDLE.load(Ordering::Acquire);
        if raw.is_null() {
            return None;
        }
        let hmod = HMODULE(raw);
        let mut buf = vec![0u16; 1024];
        loop {
            // SAFETY: `hmod` is our loaded DLL handle and `buf` is writable for `buf.len()` `u16`s.
            let len = unsafe { GetModuleFileNameW(Some(hmod), &mut buf) } as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                buf.truncate(len);
                let path = PathBuf::from(OsString::from_wide(&buf));
                return path.parent().map(Path::to_path_buf);
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    fn gui_exe_path() -> Option<PathBuf> {
        module_dir().map(|d| d.join("meltzip-gui.exe"))
    }

    fn first_selected_path(items: &Ref<IShellItemArray>) -> Option<PathBuf> {
        let arr = items.as_ref()?;
        // SAFETY: Standard COM call on `IShellItemArray`.
        let count = unsafe { arr.GetCount() }.ok()?;
        if count != 1 {
            return None;
        }
        // SAFETY: `count == 1`, so index 0 is valid.
        let item = unsafe { arr.GetItemAt(0) }.ok()?;
        // SAFETY: `GetDisplayName` returns a `CoTaskMemAlloc`-allocated UTF-16 string.
        let pwstr = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
        let s = unsafe { pwstr.to_string() }.ok();
        // SAFETY: Free memory returned by `GetDisplayName`.
        unsafe {
            CoTaskMemFree(Some(pwstr.0.cast()));
        }
        s.map(PathBuf::from)
    }

    fn is_supported_archive(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        let lower = ext.to_ascii_lowercase();
        EXTENSIONS.contains(&lower.as_str())
    }

    fn launch_gui(archive: &Path, extra_flag: Option<&str>) -> Result<()> {
        let Some(exe) = gui_exe_path() else {
            return Err(E_NOTIMPL.into());
        };
        let mut cmd = Command::new(exe);
        cmd.arg(archive);
        if let Some(flag) = extra_flag {
            cmd.arg(flag);
        }
        let _ = cmd.spawn();
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum LeafKind {
        Here,
        ToFolder,
        Open,
    }

    #[implement(IExplorerCommand)]
    struct MeltZipLeafCommand(LeafKind);

    impl MeltZipLeafCommand {
        fn new(kind: LeafKind) -> Self {
            add_live();
            Self(kind)
        }
    }

    impl Drop for MeltZipLeafCommand {
        fn drop(&mut self) {
            release_live();
        }
    }

    impl IExplorerCommand_Impl for MeltZipLeafCommand_Impl {
        fn GetTitle(&self, _items: Ref<IShellItemArray>) -> Result<PWSTR> {
            let label = match self.0 {
                LeafKind::Here => "Ekstrak di sini...",
                LeafKind::ToFolder => "Ekstrak ke folder...",
                LeafKind::Open => "Buka di MeltZip...",
            };
            alloc_pwstr(label)
        }

        fn GetIcon(&self, _items: Ref<IShellItemArray>) -> Result<PWSTR> {
            let Some(exe) = gui_exe_path() else {
                return Err(E_NOTIMPL.into());
            };
            alloc_pwstr(&format!("{},0", exe.display()))
        }

        fn GetToolTip(&self, _items: Ref<IShellItemArray>) -> Result<PWSTR> {
            let tip = match self.0 {
                LeafKind::Here => "Buka MeltZip untuk mengekstrak langsung di folder ini",
                LeafKind::ToFolder => "Buka MeltZip untuk mengekstrak ke subfolder baru",
                LeafKind::Open => "Buka arsip di jendela MeltZip",
            };
            alloc_pwstr(tip)
        }

        fn GetCanonicalName(&self) -> Result<GUID> {
            Ok(match self.0 {
                LeafKind::Here => CLSID_CMD_HERE,
                LeafKind::ToFolder => CLSID_CMD_FOLDER,
                LeafKind::Open => CLSID_CMD_OPEN,
            })
        }

        fn GetState(&self, _items: Ref<IShellItemArray>, _ok_to_be_slow: BOOL) -> Result<u32> {
            Ok(ECS_ENABLED.0 as u32)
        }

        fn Invoke(&self, items: Ref<IShellItemArray>, _bc: Ref<IBindCtx>) -> Result<()> {
            let Some(path) = first_selected_path(&items) else {
                return Ok(());
            };
            let flag = match self.0 {
                LeafKind::Here => Some("--here"),
                LeafKind::ToFolder => Some("--to-folder"),
                LeafKind::Open => None,
            };
            launch_gui(&path, flag)
        }

        fn GetFlags(&self) -> Result<u32> {
            Ok(0)
        }

        fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
            Err(E_NOTIMPL.into())
        }
    }

    #[implement(IEnumExplorerCommand)]
    struct MeltZipSubCommandEnum {
        index: AtomicUsize,
    }

    const LEAF_ITEMS: [LeafKind; 3] = [LeafKind::Here, LeafKind::ToFolder, LeafKind::Open];

    impl MeltZipSubCommandEnum {
        fn new(start: usize) -> Self {
            add_live();
            Self {
                index: AtomicUsize::new(start.min(LEAF_ITEMS.len())),
            }
        }
    }

    impl Drop for MeltZipSubCommandEnum {
        fn drop(&mut self) {
            release_live();
        }
    }

    impl IEnumExplorerCommand_Impl for MeltZipSubCommandEnum_Impl {
        fn Next(
            &self,
            celt: u32,
            puicommand: *mut Option<IExplorerCommand>,
            pceltfetched: *mut u32,
        ) -> HRESULT {
            if puicommand.is_null() || (celt > 1 && pceltfetched.is_null()) {
                return E_INVALIDARG;
            }
            let want = celt as usize;
            let mut fetched = 0usize;
            while fetched < want {
                let cur = self.index.load(Ordering::Acquire);
                if cur >= LEAF_ITEMS.len() {
                    break;
                }
                if self
                    .index
                    .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let cmd: IExplorerCommand = MeltZipLeafCommand::new(LEAF_ITEMS[cur]).into();
                    // SAFETY: Caller allocated an array of `celt` `IExplorerCommand*` slots.
                    unsafe {
                        puicommand.add(fetched).write(Some(cmd));
                    }
                    fetched += 1;
                }
            }
            if !pceltfetched.is_null() {
                // SAFETY: Caller passed a valid non-null `pceltfetched` pointer.
                unsafe {
                    pceltfetched.write(fetched as u32);
                }
            }
            if fetched == want { S_OK } else { S_FALSE }
        }

        fn Skip(&self, celt: u32) -> Result<()> {
            let cur = self.index.load(Ordering::Acquire);
            let next = cur.saturating_add(celt as usize).min(LEAF_ITEMS.len());
            self.index.store(next, Ordering::Release);
            if next - cur == celt as usize {
                Ok(())
            } else {
                Err(S_FALSE.into())
            }
        }

        fn Reset(&self) -> Result<()> {
            self.index.store(0, Ordering::Release);
            Ok(())
        }

        fn Clone(&self) -> Result<IEnumExplorerCommand> {
            Ok(MeltZipSubCommandEnum::new(self.index.load(Ordering::Acquire)).into())
        }
    }

    #[implement(IExplorerCommand)]
    struct MeltZipRootCommand;

    impl MeltZipRootCommand {
        fn new() -> Self {
            add_live();
            Self
        }
    }

    impl Drop for MeltZipRootCommand {
        fn drop(&mut self) {
            release_live();
        }
    }

    impl IExplorerCommand_Impl for MeltZipRootCommand_Impl {
        fn GetTitle(&self, _items: Ref<IShellItemArray>) -> Result<PWSTR> {
            alloc_pwstr("MeltZip (In-Place)")
        }

        fn GetIcon(&self, _items: Ref<IShellItemArray>) -> Result<PWSTR> {
            let Some(exe) = gui_exe_path() else {
                return Err(E_NOTIMPL.into());
            };
            alloc_pwstr(&format!("{},0", exe.display()))
        }

        fn GetToolTip(&self, _items: Ref<IShellItemArray>) -> Result<PWSTR> {
            alloc_pwstr("Ekstrak arsip in-place dengan MeltZip")
        }

        fn GetCanonicalName(&self) -> Result<GUID> {
            Ok(CLSID_MELTZIP_COMMAND)
        }

        fn GetState(&self, items: Ref<IShellItemArray>, _ok_to_be_slow: BOOL) -> Result<u32> {
            let visible = first_selected_path(&items).is_some_and(|p| is_supported_archive(&p));
            Ok(if visible {
                ECS_ENABLED.0 as u32
            } else {
                ECS_HIDDEN.0 as u32
            })
        }

        fn Invoke(&self, _items: Ref<IShellItemArray>, _bc: Ref<IBindCtx>) -> Result<()> {
            Ok(())
        }

        fn GetFlags(&self) -> Result<u32> {
            Ok(ECF_HASSUBCOMMANDS.0 as u32)
        }

        fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
            Ok(MeltZipSubCommandEnum::new(0).into())
        }
    }

    #[implement(IClassFactory)]
    struct MeltZipClassFactory;

    impl MeltZipClassFactory {
        fn new() -> Self {
            add_live();
            Self
        }
    }

    impl Drop for MeltZipClassFactory {
        fn drop(&mut self) {
            release_live();
        }
    }

    impl IClassFactory_Impl for MeltZipClassFactory_Impl {
        fn CreateInstance(
            &self,
            punkouter: Ref<IUnknown>,
            riid: *const GUID,
            ppvobject: *mut *mut c_void,
        ) -> Result<()> {
            if punkouter.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            if riid.is_null() || ppvobject.is_null() {
                return Err(E_INVALIDARG.into());
            }
            let cmd: IExplorerCommand = MeltZipRootCommand::new().into();
            // SAFETY: Pointers validated non-null; `query` transfers an owning ref on success.
            unsafe { cmd.query(riid, ppvobject).ok() }
        }

        fn LockServer(&self, flock: BOOL) -> Result<()> {
            if flock.as_bool() {
                add_live();
            } else {
                release_live();
            }
            Ok(())
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn DllMain(
        hinst: HINSTANCE,
        reason: u32,
        _reserved: *mut c_void,
    ) -> BOOL {
        if reason == DLL_PROCESS_ATTACH {
            MODULE_HANDLE.store(hinst.0, Ordering::Release);
            // SAFETY: Standard Win32 optimization — we don't need thread attach/detach calls.
            let _ = unsafe { DisableThreadLibraryCalls(HMODULE(hinst.0)) };
        }
        BOOL(1)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn DllGetClassObject(
        rclsid: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: Caller passes valid pointers for COM class lookup.
        unsafe {
            *ppv = ptr::null_mut();
            if *rclsid != CLSID_MELTZIP_COMMAND {
                return CLASS_E_CLASSNOTAVAILABLE;
            }
            let factory: IClassFactory = MeltZipClassFactory::new().into();
            factory.query(riid, ppv)
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn DllCanUnloadNow() -> HRESULT {
        if LIVE_OBJECTS.load(Ordering::Acquire) == 0 {
            S_OK
        } else {
            S_FALSE
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn extension_filter_matches_expected_archives() {
            assert!(is_supported_archive(Path::new("file.zip")));
            assert!(is_supported_archive(Path::new("FILE.TAR.GZ")));
            assert!(is_supported_archive(Path::new("part1.rar")));
            assert!(is_supported_archive(Path::new("split.7z.001")));
            assert!(is_supported_archive(Path::new("old.r00")));
            assert!(!is_supported_archive(Path::new("notes.txt")));
            assert!(!is_supported_archive(Path::new("photo.png")));
        }

        #[test]
        fn enum_yields_three_commands_and_resets() {
            let e: IEnumExplorerCommand = MeltZipSubCommandEnum::new(0).into();
            let mut out: [Option<IExplorerCommand>; 4] = [None, None, None, None];
            let mut fetched = 0u32;
            let hr = unsafe { e.Next(&mut out, Some(&mut fetched)) };
            assert_eq!(hr, S_FALSE);
            assert_eq!(fetched, 3);
            assert!(out[0].is_some() && out[1].is_some() && out[2].is_some() && out[3].is_none());
            unsafe { e.Reset() }.unwrap();
            let mut one: [Option<IExplorerCommand>; 1] = [None];
            let hr2 = unsafe { e.Next(&mut one, None) };
            assert_eq!(hr2, S_OK);
            assert!(one[0].is_some());
        }
    }
}
