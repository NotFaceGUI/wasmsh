//! Synchronous JavaScript implementation of the direct host filesystem protocol.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

use wasm_bindgen::prelude::*;
use wasmsh_fs::{DirEntry, FsError, HostFsBridge, Metadata};

// JavaScript handles stay on their owning worker. The bridge carries only an
// identifier, so the Send + Sync host trait does not require unsafe JS handles.
thread_local! {
    static CALLBACKS: RefCell<HashMap<u32, js_sys::Function>> = RefCell::new(HashMap::new());
}
static NEXT_CALLBACK: AtomicU32 = AtomicU32::new(1);

pub(crate) struct JsHostFsBridge {
    id: u32,
}

impl JsHostFsBridge {
    pub(crate) fn new(callback: js_sys::Function) -> Self {
        let id = NEXT_CALLBACK.fetch_add(1, Ordering::Relaxed);
        CALLBACKS.with(|callbacks| callbacks.borrow_mut().insert(id, callback));
        Self { id }
    }

    fn call(&self, op: &str, path: &str, arg: &str, data: &[u8]) -> Result<JsValue, FsError> {
        let callback = CALLBACKS
            .with(|callbacks| callbacks.borrow().get(&self.id).cloned())
            .ok_or_else(|| {
                FsError::Io("filesystem callback is unavailable on this worker".into())
            })?;
        let bytes = js_sys::Uint8Array::from(data);
        let result = callback
            .call4(
                &JsValue::UNDEFINED,
                &JsValue::from_str(op),
                &JsValue::from_str(path),
                &JsValue::from_str(arg),
                bytes.as_ref(),
            )
            .map_err(|error| {
                FsError::Io(
                    error
                        .as_string()
                        .unwrap_or_else(|| "filesystem callback threw".into()),
                )
            })?;
        if field(&result, "ok")?.as_bool() == Some(true) {
            return Ok(result);
        }
        let kind = field(&result, "error_kind")?
            .as_string()
            .unwrap_or_default();
        let message = field(&result, "error")?
            .as_string()
            .filter(|msg| !msg.is_empty())
            .unwrap_or_else(|| format!("{op}: {path}"));
        Err(match kind.as_str() {
            "not_found" => FsError::NotFound(message),
            "already_exists" => FsError::AlreadyExists(message),
            "not_a_dir" => FsError::NotADirectory(message),
            "is_a_dir" => FsError::IsADirectory(message),
            "permission_denied" => FsError::PermissionDenied(message),
            "not_supported" => FsError::NotSupported(message),
            _ => FsError::Io(message),
        })
    }

    fn metadata(&self, op: &str, path: &str) -> Result<Metadata, FsError> {
        let meta = field(&self.call(op, path, "", &[])?, "meta")?;
        Ok(Metadata {
            is_dir: boolean(&meta, "is_dir")?,
            is_symlink: boolean(&meta, "is_symlink")?,
            size: integer(&meta, "size", 9_007_199_254_740_991.0)?,
            mode: integer(&meta, "mode", f64::from(u32::MAX))? as u32,
        })
    }
}

impl Drop for JsHostFsBridge {
    fn drop(&mut self) {
        CALLBACKS.with(|callbacks| callbacks.borrow_mut().remove(&self.id));
    }
}

fn field(value: &JsValue, name: &str) -> Result<JsValue, FsError> {
    js_sys::Reflect::get(value, &JsValue::from_str(name))
        .map_err(|_| FsError::Io(format!("filesystem result has no readable {name}")))
}

fn boolean(value: &JsValue, name: &str) -> Result<bool, FsError> {
    field(value, name)?
        .as_bool()
        .ok_or_else(|| FsError::Io(format!("filesystem {name} must be a boolean")))
}

fn integer(value: &JsValue, name: &str, max: f64) -> Result<u64, FsError> {
    match field(value, name)?.as_f64() {
        Some(number)
            if number.is_finite() && number.fract() == 0.0 && (0.0..=max).contains(&number) =>
        {
            Ok(number as u64)
        }
        _ => Err(FsError::Io(format!(
            "filesystem {name} must be a non-negative integer"
        ))),
    }
}

impl HostFsBridge for JsHostFsBridge {
    fn stat(&self, path: &str) -> Result<Metadata, FsError> {
        self.metadata("stat", path)
    }

    fn lstat(&self, path: &str) -> Result<Metadata, FsError> {
        self.metadata("lstat", path)
    }

    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        let value = field(&self.call("read_dir", path, "", &[])?, "entries")?;
        if !value.is_instance_of::<js_sys::Array>() {
            return Err(FsError::Io("filesystem entries must be an array".into()));
        }
        let entries = js_sys::Array::from(&value);
        entries
            .iter()
            .map(|entry| {
                let name = field(&entry, "name")?
                    .as_string()
                    .ok_or_else(|| FsError::Io("filesystem entry name must be a string".into()))?;
                if name.is_empty() {
                    return Err(FsError::Io(
                        "filesystem entry name must be non-empty".into(),
                    ));
                }
                Ok(DirEntry {
                    name,
                    is_dir: boolean(&entry, "is_dir")?,
                    is_symlink: boolean(&entry, "is_symlink")?,
                })
            })
            .collect()
    }

    fn read_file(&self, path: &str) -> Result<Vec<u8>, FsError> {
        field(&self.call("read_file", path, "", &[])?, "data")?
            .dyn_into::<js_sys::Uint8Array>()
            .map(|data| data.to_vec())
            .map_err(|_| FsError::Io("filesystem data must be a Uint8Array".into()))
    }

    fn write_file(&self, path: &str, data: &[u8], create_new: bool) -> Result<(), FsError> {
        self.call(
            "write_file",
            path,
            if create_new { "create_new" } else { "truncate" },
            data,
        )
        .map(|_| ())
    }

    fn append_file(&self, path: &str, data: &[u8]) -> Result<(), FsError> {
        self.call("append_file", path, "", data).map(|_| ())
    }

    fn create_dir(&self, path: &str) -> Result<(), FsError> {
        self.call("create_dir", path, "", &[]).map(|_| ())
    }

    fn remove_file(&self, path: &str) -> Result<(), FsError> {
        self.call("remove_file", path, "", &[]).map(|_| ())
    }

    fn remove_dir(&self, path: &str) -> Result<(), FsError> {
        self.call("remove_dir", path, "", &[]).map(|_| ())
    }

    fn set_mode(&self, path: &str, mode: u32) -> Result<(), FsError> {
        self.call("set_mode", path, &mode.to_string(), &[])
            .map(|_| ())
    }
}
