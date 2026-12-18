//! Dynamic loading of native plugin libraries (Unix dlopen/dlsym/dlclose).

use microchat_api::{
    PluginCreateFn, PluginDestroyFn, PluginFreeBufferFn, PluginInvokeFn, SYM_CREATE, SYM_DESTROY,
    SYM_FREE_BUFFER, SYM_INVOKE,
};
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};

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

pub struct NativeLibrary {
    handle: *mut c_void,
    path: PathBuf,
}

// dlopen handles are safe to move between host threads; callers serialize all
// plugin entry point calls through PluginInstance.
unsafe impl Send for NativeLibrary {}
unsafe impl Sync for NativeLibrary {}

impl NativeLibrary {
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

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for NativeLibrary {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = dlclose(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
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
