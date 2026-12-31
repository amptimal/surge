// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Keep one idle session per model type and solver. A simultaneous caller gets its own
//! model. No lock spans a foreign call or delays concurrent dispatch.
use super::{Library, Request, Response};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;

type Create = unsafe extern "C" fn(*const Request) -> *mut c_void;
type Reload = unsafe extern "C" fn(*mut c_void, *const Request) -> i32;
type Solve = unsafe extern "C" fn(*mut c_void, *mut Response) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);

#[derive(Debug)]
struct Owner {
    handle: NonNull<c_void>,
    destroy: Destroy,
}

// SAFETY: The v1 session contract permits transfer between calls. Owner is
// exclusive and non-clonable. No callback or external array survives a
// call. The library remains resident in the process-wide OnceLock.
unsafe impl Send for Owner {}

impl Drop for Owner {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.handle.as_ptr()) }
    }
}

#[derive(Debug)]
pub(super) struct Cache {
    idle: Mutex<Option<Owner>>,
    create: Create,
    reload: Reload,
    solve: Solve,
    destroy: Destroy,
}

impl Cache {
    pub(super) fn load(lib: &'static Library) -> Result<Self, String> {
        // The exact v1 types are part of the opt-in backend contract.
        unsafe {
            Ok(Self {
                idle: Mutex::new(None),
                create: *lib
                    .get::<Create>(b"xepa_lp_create_v1\0")
                    .map_err(|e| e.to_string())?,
                reload: *lib
                    .get::<Reload>(b"xepa_lp_reload_v1\0")
                    .map_err(|e| e.to_string())?,
                solve: *lib
                    .get::<Solve>(b"xepa_lp_solve_v1\0")
                    .map_err(|e| e.to_string())?,
                destroy: *lib
                    .get::<Destroy>(b"xepa_lp_destroy_v1\0")
                    .map_err(|e| e.to_string())?,
            })
        }
    }

    /// SAFETY: input and output buffers must satisfy the same requirements
    /// as xepa_solve_v1, with a continuous model and no start or callback.
    pub(super) unsafe fn solve(&self, req: &Request, out: &mut Response) -> Result<i32, String> {
        let previous = self
            .idle
            .lock()
            .map_err(|_| "Xepa session lock poisoned")?
            .take();
        let owner = if let Some(owner) = previous {
            let status = unsafe { (self.reload)(owner.handle.as_ptr(), req) };
            if status < 0 {
                return Err(format!("Xepa rejected an LP reload ({status})"));
            }
            owner
        } else {
            let handle =
                NonNull::new(unsafe { (self.create)(req) }).ok_or("Xepa rejected LP model")?;
            Owner {
                handle,
                destroy: self.destroy,
            }
        };
        let code = unsafe { (self.solve)(owner.handle.as_ptr(), out) };
        if code == 0 {
            let mut idle = self.idle.lock().map_err(|_| "Xepa session lock poisoned")?;
            if idle.is_none() {
                *idle = Some(owner);
            }
        }
        Ok(code)
    }
}

type Commit = unsafe extern "C" fn(*mut *mut c_void, *const Request, *mut Response) -> i32;

#[derive(Debug)]
pub(super) struct CommitmentCache {
    idle: Mutex<Option<Owner>>,
    solve: Commit,
    destroy: Destroy,
}

impl CommitmentCache {
    pub(super) fn load(lib: &'static Library) -> Result<Self, String> {
        // Resolve both functions before allowing ownership of any handle.
        unsafe {
            Ok(Self {
                idle: Mutex::new(None),
                solve: *lib
                    .get::<Commit>(b"xepa_mip_commitment_v1\0")
                    .map_err(|e| e.to_string())?,
                destroy: *lib
                    .get::<Destroy>(b"xepa_mip_destroy_v1\0")
                    .map_err(|e| e.to_string())?,
            })
        }
    }

    /// SAFETY: the request and output must satisfy xepa_solve_v1. No
    /// callback, context or buffer may be retained by the foreign solver.
    pub(super) unsafe fn solve(&self, req: &Request, out: &mut Response) -> Result<i32, String> {
        let owner = self
            .idle
            .lock()
            .map_err(|_| "Xepa MIP lock poisoned")?
            .take();
        let mut handle = owner
            .as_ref()
            .map_or(std::ptr::null_mut(), |v| v.handle.as_ptr());
        let code = unsafe { (self.solve)(&mut handle, req, out) };
        // A new handle can be returned on a failed solve, too. The ABI
        // never replaces an existing handle.
        let owner = owner.or_else(|| {
            NonNull::new(handle).map(|handle| Owner {
                handle,
                destroy: self.destroy,
            })
        });
        if matches!(code, 0 | 1) {
            let mut idle = self.idle.lock().map_err(|_| "Xepa MIP lock poisoned")?;
            if idle.is_none() {
                *idle = owner;
            }
        }
        Ok(code)
    }
}
