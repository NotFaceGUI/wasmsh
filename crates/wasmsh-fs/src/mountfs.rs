//! Direct host filesystem operations with private in-memory temporary paths.

use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};
use std::sync::Arc;

use crate::{
    normalize_path, DirEntry, FileHandle, FsError, MemoryFs, Metadata, OpenOptions, Vfs,
    VfsWriteSink,
};

/// The host owns path authorization, mount routing, and filesystem errors.
pub trait HostFsBridge: Send + Sync {
    /// Read metadata, following links when the host permits them.
    fn stat(&self, path: &str) -> Result<Metadata, FsError>;
    /// Read metadata without following the final link.
    fn lstat(&self, path: &str) -> Result<Metadata, FsError>;
    /// List immediate children.
    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, FsError>;
    /// Read file bytes.
    fn read_file(&self, path: &str) -> Result<Vec<u8>, FsError>;
    /// Replace file bytes, optionally requiring a new file.
    fn write_file(&self, path: &str, data: &[u8], create_new: bool) -> Result<(), FsError>;
    /// Append bytes to a file.
    fn append_file(&self, path: &str, data: &[u8]) -> Result<(), FsError>;
    /// Create one directory.
    fn create_dir(&self, path: &str) -> Result<(), FsError>;
    /// Remove one file.
    fn remove_file(&self, path: &str) -> Result<(), FsError>;
    /// Remove an empty directory.
    fn remove_dir(&self, path: &str) -> Result<(), FsError>;
    /// Set permission bits.
    fn set_mode(&self, path: &str, mode: u32) -> Result<(), FsError>;
}

#[derive(Debug, Clone)]
struct HostOpenFile {
    path: String,
    opts: OpenOptions,
}

const HOST_HANDLE: u64 = 1 << 63;
const PRIVATE_ROOTS: &[&str] = &["/tmp", "/dev", "/proc"];
const PRIVATE_ROOT_NAMES: &[&str] = &["tmp", "dev", "proc"];

/// A memory filesystem with an optional direct host bridge.
///
/// With a bridge installed, only `/tmp`, `/dev`, and `/proc` remain in memory.
/// File contents are never cached or copied into a workspace tree.
#[derive(Clone)]
pub struct MountVfs {
    mem: MemoryFs,
    bridge: Option<Arc<dyn HostFsBridge>>,
    handles: HashMap<FileHandle, HostOpenFile>,
    next_handle: u64,
}

impl std::fmt::Debug for MountVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountVfs")
            .field("mem", &self.mem)
            .field("has_host_bridge", &self.bridge.is_some())
            .field("handles", &self.handles)
            .field("next_handle", &self.next_handle)
            .finish()
    }
}

impl Default for MountVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl MountVfs {
    /// Create the same empty filesystem as `MemoryFs::new`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            mem: MemoryFs::new(),
            bridge: None,
            handles: HashMap::new(),
            next_handle: HOST_HANDLE,
        }
    }

    /// Route non-temporary paths to the supplied host.
    pub fn set_host_bridge(&mut self, bridge: Arc<dyn HostFsBridge>) {
        self.handles.clear();
        for path in PRIVATE_ROOTS {
            let _ = self.mem.create_dir(path);
        }
        self.bridge = Some(bridge);
    }

    /// Stop routing paths to the host and invalidate its open handles.
    pub fn clear_host_bridge(&mut self) {
        self.handles.clear();
        self.bridge = None;
    }

    fn host_path(&self, path: &str) -> Option<String> {
        self.bridge.as_ref()?;
        let path = normalize_path(path);
        if PRIVATE_ROOTS.iter().any(|root| {
            path == *root
                || path
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('/'))
        }) {
            None
        } else {
            Some(path)
        }
    }

    fn host_handle(
        &self,
        handle: FileHandle,
    ) -> Result<(&dyn HostFsBridge, &HostOpenFile), FsError> {
        let file = self
            .handles
            .get(&handle)
            .ok_or_else(|| FsError::Io("invalid handle".into()))?;
        let bridge = self
            .bridge
            .as_deref()
            .ok_or_else(|| FsError::Io("host bridge was cleared".into()))?;
        Ok((bridge, file))
    }

    fn root_metadata() -> Metadata {
        Metadata {
            is_dir: true,
            is_symlink: false,
            size: 0,
            mode: 0o555,
        }
    }
}

struct HostWriteSink {
    bridge: Arc<dyn HostFsBridge>,
    path: String,
}

impl VfsWriteSink for HostWriteSink {
    fn write(&mut self, data: &[u8]) -> Result<(), FsError> {
        self.bridge.append_file(&self.path, data)
    }
}

impl Vfs for MountVfs {
    fn open(&mut self, path: &str, opts: OpenOptions) -> Result<FileHandle, FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.open(path, opts);
        };
        let bridge = self.bridge.as_ref().expect("host route has bridge");
        match bridge.stat(&path) {
            Ok(meta) => {
                if meta.is_dir {
                    return Err(FsError::IsADirectory(path));
                }
                if (opts.read && !meta.is_readable())
                    || ((opts.write || opts.append || opts.truncate) && !meta.is_writable())
                {
                    return Err(FsError::PermissionDenied(path));
                }
                if opts.write && opts.truncate && !opts.append {
                    bridge.write_file(&path, &[], false)?;
                }
            }
            Err(FsError::NotFound(_)) if opts.create => bridge.write_file(&path, &[], true)?,
            Err(error) => return Err(error),
        }
        let handle = FileHandle(self.next_handle);
        self.next_handle = self
            .next_handle
            .checked_add(1)
            .expect("file handle counter overflow");
        self.handles.insert(handle, HostOpenFile { path, opts });
        Ok(handle)
    }

    fn read_file(&self, handle: FileHandle) -> Result<Vec<u8>, FsError> {
        if handle.0 & HOST_HANDLE == 0 {
            return self.mem.read_file(handle);
        }
        let (bridge, file) = self.host_handle(handle)?;
        if !file.opts.read {
            return Err(FsError::PermissionDenied("not opened for reading".into()));
        }
        bridge.read_file(&file.path)
    }

    fn stream_file(&self, handle: FileHandle) -> Result<Box<dyn Read>, FsError> {
        if handle.0 & HOST_HANDLE == 0 {
            return self.mem.stream_file(handle);
        }
        Ok(Box::new(Cursor::new(self.read_file(handle)?)))
    }

    fn write_file(&mut self, handle: FileHandle, data: &[u8]) -> Result<(), FsError> {
        if handle.0 & HOST_HANDLE == 0 {
            return self.mem.write_file(handle, data);
        }
        let (bridge, file) = self.host_handle(handle)?;
        if !file.opts.write {
            return Err(FsError::PermissionDenied("not opened for writing".into()));
        }
        if file.opts.append {
            bridge.append_file(&file.path, data)
        } else {
            bridge.write_file(&file.path, data, false)
        }
    }

    fn open_write_sink(
        &mut self,
        path: &str,
        append: bool,
    ) -> Result<Box<dyn VfsWriteSink>, FsError> {
        let Some(host_path) = self.host_path(path) else {
            return self.mem.open_write_sink(path, append);
        };
        let handle = self.open(
            &host_path,
            if append {
                OpenOptions::append()
            } else {
                OpenOptions::write()
            },
        )?;
        self.close(handle);
        Ok(Box::new(HostWriteSink {
            bridge: Arc::clone(self.bridge.as_ref().expect("host route has bridge")),
            path: host_path,
        }))
    }

    fn install_stream_reader(&mut self, path: &str, reader: Box<dyn Read>) -> Result<(), FsError> {
        if self.host_path(path).is_some() {
            return Err(FsError::NotSupported(
                "stream readers must use /tmp, /dev, or /proc".into(),
            ));
        }
        self.mem.install_stream_reader(path, reader)
    }

    fn close(&mut self, handle: FileHandle) {
        if handle.0 & HOST_HANDLE == 0 {
            self.mem.close(handle);
        } else {
            self.handles.remove(&handle);
        }
    }

    fn stat(&self, path: &str) -> Result<Metadata, FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.stat(path);
        };
        if path == "/" {
            return Ok(Self::root_metadata());
        }
        self.bridge
            .as_ref()
            .expect("host route has bridge")
            .stat(&path)
    }

    fn lstat(&self, path: &str) -> Result<Metadata, FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.lstat(path);
        };
        if path == "/" {
            return Ok(Self::root_metadata());
        }
        self.bridge
            .as_ref()
            .expect("host route has bridge")
            .lstat(&path)
    }

    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.read_dir(path);
        };
        let entries = self
            .bridge
            .as_ref()
            .expect("host route has bridge")
            .read_dir(&path)?;
        if path != "/" {
            return Ok(entries);
        }
        let mut merged: BTreeMap<String, DirEntry> = entries
            .into_iter()
            .map(|entry| (entry.name.clone(), entry))
            .collect();
        for entry in self.mem.read_dir("/")? {
            if PRIVATE_ROOT_NAMES.contains(&entry.name.as_str()) {
                merged.insert(entry.name.clone(), entry);
            }
        }
        Ok(merged.into_values().collect())
    }

    fn create_dir(&mut self, path: &str) -> Result<(), FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.create_dir(path);
        };
        self.bridge
            .as_ref()
            .expect("host route has bridge")
            .create_dir(&path)
    }

    fn remove_file(&mut self, path: &str) -> Result<(), FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.remove_file(path);
        };
        self.bridge
            .as_ref()
            .expect("host route has bridge")
            .remove_file(&path)
    }

    fn remove_dir(&mut self, path: &str) -> Result<(), FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.remove_dir(path);
        };
        self.bridge
            .as_ref()
            .expect("host route has bridge")
            .remove_dir(&path)
    }

    fn set_mode(&mut self, path: &str, mode: u32) -> Result<(), FsError> {
        let Some(path) = self.host_path(path) else {
            return self.mem.set_mode(path, mode);
        };
        self.bridge
            .as_ref()
            .expect("host route has bridge")
            .set_mode(&path, mode & crate::MODE_PERM_MASK)
    }

    fn symlink(&mut self, target: &str, link_path: &str) -> Result<(), FsError> {
        if self.host_path(link_path).is_some() {
            return Err(FsError::NotSupported(format!("symlink: {link_path}")));
        }
        self.mem.symlink(target, link_path)
    }

    fn read_link(&self, path: &str) -> Result<String, FsError> {
        if self.host_path(path).is_some() {
            return Err(FsError::NotSupported(format!("symlink: {path}")));
        }
        self.mem.read_link(path)
    }
}
