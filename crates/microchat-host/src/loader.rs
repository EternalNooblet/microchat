//! Dynamic loading of native plugin libraries (Unix dlopen/dlsym/dlclose,
//! Windows LoadLibraryW/GetProcAddress/FreeLibrary).

use microchat_api::{
    PluginCreateFn, PluginDestroyFn, PluginFreeBufferFn, PluginInvokeFn, SYM_CREATE, SYM_DESTROY,
    SYM_FREE_BUFFER, SYM_INVOKE,
};
use std::ffi::c_void;
use std::path::{Path, PathBuf};

#[cfg(any(unix, windows))]
use std::ffi::CString;

#[cfg(unix)]
use std::ffi::{c_char, c_int};

#[cfg(windows)]
use std::ffi::{c_char, OsStr};
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[cfg(unix)]
#[link(name = "dl")]
extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *const c_char;
}

#[cfg(target_os = "linux")]
const RTLD_NOW: c_int = 2;
#[cfg(target_os = "linux")]
const RTLD_LOCAL: c_int = 0;
#[cfg(target_os = "macos")]
const RTLD_NOW: c_int = 2;
#[cfg(target_os = "macos")]
const RTLD_LOCAL: c_int = 4;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const RTLD_NOW: c_int = 2;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const RTLD_LOCAL: c_int = 0;

#[cfg(unix)]
fn last_dl_error() -> String {
    unsafe {
        let ptr = dlerror();
        if ptr.is_null() {
            "unknown dynamic loader error".to_string()
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, proc_name: *const c_char) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

#[cfg(windows)]
fn last_os_error_string(code: u32) -> String {
    std::io::Error::from_raw_os_error(code as i32).to_string()
}

pub struct NativeLibrary {
    handle: *mut c_void,
    path: PathBuf,
}

// dlopen handles are safe to move between host threads; callers serialize all
// plugin entry point calls through PluginInstance.
unsafe impl Send for NativeLibrary {}
unsafe impl Sync for NativeLibrary {}

impl NativeLibrary {
    #[cfg(unix)]
    pub fn open(path: &Path) -> Result<Self, String> {
        let cpath = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| "library path contains NUL byte".to_string())?;
        unsafe {
            let _ = dlerror();
            let handle = dlopen(cpath.as_ptr(), RTLD_NOW | RTLD_LOCAL);
            if handle.is_null() {
                return Err(format!(
                    "dlopen({}) failed: {}",
                    path.display(),
                    last_dl_error()
                ));
            }
            Ok(Self {
                handle,
                path: path.to_path_buf(),
            })
        }
    }

    #[cfg(unix)]
    pub fn symbol<T: Copy>(&self, name: &str) -> Result<T, String> {
        let cname = CString::new(name).map_err(|_| "symbol contains NUL".to_string())?;
        unsafe {
            let _ = dlerror();
            let sym = dlsym(self.handle, cname.as_ptr());
            let err = dlerror();
            if sym.is_null() || !err.is_null() {
                return Err(format!(
                    "missing symbol {name} in {}: {}",
                    self.path.display(),
                    last_dl_error()
                ));
            }
            Ok(std::mem::transmute_copy(&sym))
        }
    }

    #[cfg(windows)]
    pub fn open(path: &Path) -> Result<Self, String> {
        let abs = std::fs::canonicalize(path)
            .map_err(|e| format!("canonicalize {}: {e}", path.display()))?;
        let wide: Vec<u16> = OsStr::new(&abs)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let handle = LoadLibraryW(wide.as_ptr());
            if handle.is_null() {
                let code = GetLastError();
                return Err(format!(
                    "LoadLibraryW({}) failed with error {}: {}",
                    path.display(),
                    code,
                    last_os_error_string(code)
                ));
            }
            Ok(Self {
                handle,
                path: path.to_path_buf(),
            })
        }
    }

    #[cfg(windows)]
    pub fn symbol<T: Copy>(&self, name: &str) -> Result<T, String> {
        let cname = CString::new(name).map_err(|_| "symbol contains NUL".to_string())?;
        unsafe {
            let sym = GetProcAddress(self.handle, cname.as_ptr());
            if sym.is_null() {
                let code = GetLastError();
                return Err(format!(
                    "missing symbol {name} in {}: GetProcAddress failed with error {}: {}",
                    self.path.display(),
                    code,
                    last_os_error_string(code)
                ));
            }
            Ok(std::mem::transmute_copy(&sym))
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub fn open(path: &Path) -> Result<Self, String> {
        Err(format!(
            "native plugin loading is unsupported on this platform ({})",
            path.display()
        ))
    }

    #[cfg(not(any(unix, windows)))]
    pub fn symbol<T: Copy>(&self, name: &str) -> Result<T, String> {
        Err(format!("native symbol resolution is unsupported ({name})"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for NativeLibrary {
    #[cfg(unix)]
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = dlclose(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }

    #[cfg(windows)]
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = FreeLibrary(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn drop(&mut self) {
        self.handle = std::ptr::null_mut();
    }
}

pub struct EntryPoints {
    pub create: PluginCreateFn,
    pub invoke: PluginInvokeFn,
    pub destroy: PluginDestroyFn,
    pub free_buffer: PluginFreeBufferFn,
}

impl EntryPoints {
    pub fn resolve(lib: &NativeLibrary) -> Result<Self, String> {
        let create = lib.symbol(
            std::str::from_utf8(SYM_CREATE).map_err(|e| e.to_string())?,
        )?;
        let invoke = lib.symbol(
            std::str::from_utf8(SYM_INVOKE).map_err(|e| e.to_string())?,
        )?;
        let destroy = lib.symbol(
            std::str::from_utf8(SYM_DESTROY).map_err(|e| e.to_string())?,
        )?;
        let free_buffer = lib.symbol(
            std::str::from_utf8(SYM_FREE_BUFFER).map_err(|e| e.to_string())?,
        )?;
        Ok(Self {
            create,
            invoke,
            destroy,
            free_buffer,
        })
    }
}
