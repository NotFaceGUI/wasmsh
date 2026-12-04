use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex, MutexGuard};

use wasmsh_fs::{
    DirEntry, FileHandle, FsError, HostFsBridge, MemoryFs, Metadata, MountVfs, OpenOptions, Vfs,
};

#[derive(Default)]
struct State {
    nodes: BTreeMap<String, (Option<Vec<u8>>, u32)>,
    calls: Vec<String>,
}

struct Host {
    state: Mutex<State>,
    error: Option<FsError>,
}

impl Host {
    fn new() -> Self {
        let mut state = State::default();
        state.nodes.insert("/".into(), (None, 0o755));
        state.nodes.insert("/workspace".into(), (None, 0o755));
        Self {
            state: Mutex::new(state),
            error: None,
        }
    }

    fn state(&self, op: &str, path: &str) -> Result<MutexGuard<'_, State>, FsError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("{op} {path}"));
        Ok(state)
    }

    fn meta(&self, op: &str, path: &str) -> Result<Metadata, FsError> {
        let state = self.state(op, path)?;
        let (data, mode) = state
            .nodes
            .get(path)
            .ok_or_else(|| FsError::NotFound(path.into()))?;
        Ok(Metadata {
            is_dir: data.is_none(),
            is_symlink: false,
            size: data.as_ref().map_or(0, |bytes| bytes.len() as u64),
            mode: *mode,
        })
    }
}

impl HostFsBridge for Host {
    fn stat(&self, path: &str) -> Result<Metadata, FsError> {
        self.meta("stat", path)
    }
    fn lstat(&self, path: &str) -> Result<Metadata, FsError> {
        self.meta("lstat", path)
    }
    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        let state = self.state("read_dir", path)?;
        if !state.nodes.contains_key(path) {
            return Err(FsError::NotFound(path.into()));
        }
        let prefix = format!("{}/", path.trim_end_matches('/'));
        Ok(state
            .nodes
            .iter()
            .filter_map(|(name, (data, _))| {
                let rest = name.strip_prefix(&prefix)?;
                if rest.is_empty() || rest.contains('/') {
                    return None;
                }
                Some(DirEntry {
                    name: rest.into(),
                    is_dir: data.is_none(),
                    is_symlink: false,
                })
            })
            .collect())
    }
    fn read_file(&self, path: &str) -> Result<Vec<u8>, FsError> {
        let state = self.state("read_file", path)?;
        let (data, _) = state
            .nodes
            .get(path)
            .ok_or_else(|| FsError::NotFound(path.into()))?;
        data.clone()
            .ok_or_else(|| FsError::IsADirectory(path.into()))
    }
    fn write_file(&self, path: &str, data: &[u8], create_new: bool) -> Result<(), FsError> {
        let mut state = self.state(
            if create_new {
                "create_new"
            } else {
                "write_file"
            },
            path,
        )?;
        if create_new && state.nodes.contains_key(path) {
            return Err(FsError::AlreadyExists(path.into()));
        }
        state
            .nodes
            .insert(path.into(), (Some(data.to_vec()), 0o644));
        Ok(())
    }
    fn append_file(&self, path: &str, data: &[u8]) -> Result<(), FsError> {
        let mut state = self.state("append_file", path)?;
        let (bytes, _) = state
            .nodes
            .get_mut(path)
            .ok_or_else(|| FsError::NotFound(path.into()))?;
        bytes
            .as_mut()
            .ok_or_else(|| FsError::IsADirectory(path.into()))?
            .extend_from_slice(data);
        Ok(())
    }
    fn create_dir(&self, path: &str) -> Result<(), FsError> {
        let mut state = self.state("create_dir", path)?;
        if state.nodes.contains_key(path) {
            return Err(FsError::AlreadyExists(path.into()));
        }
        state.nodes.insert(path.into(), (None, 0o755));
        Ok(())
    }
    fn remove_file(&self, path: &str) -> Result<(), FsError> {
        let mut state = self.state("remove_file", path)?;
        state
            .nodes
            .remove(path)
            .ok_or_else(|| FsError::NotFound(path.into()))?;
        Ok(())
    }
    fn remove_dir(&self, path: &str) -> Result<(), FsError> {
        let mut state = self.state("remove_dir", path)?;
        state
            .nodes
            .remove(path)
            .ok_or_else(|| FsError::NotFound(path.into()))?;
        Ok(())
    }
    fn set_mode(&self, path: &str, mode: u32) -> Result<(), FsError> {
        let mut state = self.state("set_mode", path)?;
        let (_, current) = state
            .nodes
            .get_mut(path)
            .ok_or_else(|| FsError::NotFound(path.into()))?;
        *current = mode;
        Ok(())
    }
}

fn write(fs: &mut dyn Vfs, path: &str, bytes: &[u8]) -> FileHandle {
    let handle = fs.open(path, OpenOptions::write()).unwrap();
    fs.write_file(handle, bytes).unwrap();
    fs.close(handle);
    fs.open(path, OpenOptions::read()).unwrap()
}

fn memory_behaviour(fs: &mut dyn Vfs) -> (Vec<u8>, Metadata, Vec<DirEntry>, String) {
    let handle = write(fs, "/dir/file", b"original");
    assert_eq!(fs.read_file(handle).unwrap(), b"original");
    fs.close(handle);
    let append = fs.open("/dir/file", OpenOptions::append()).unwrap();
    fs.write_file(append, b"+append").unwrap();
    fs.close(append);
    fs.set_mode("/dir/file", 0o600).unwrap();
    fs.symlink("/dir/file", "/link").unwrap();
    let read = fs.open("/link", OpenOptions::read()).unwrap();
    let mut stream = fs.stream_file(read).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    (
        bytes,
        fs.stat("/dir/file").unwrap(),
        fs.read_dir("/dir").unwrap(),
        fs.read_link("/link").unwrap(),
    )
}

#[test]
fn without_bridge_matches_memory_filesystem() {
    assert_eq!(
        memory_behaviour(&mut MountVfs::new()),
        memory_behaviour(&mut MemoryFs::new())
    );
    let mut fs = MountVfs::new();
    fs.install_stream_reader("/stream", Box::new(Cursor::new(b"stream".to_vec())))
        .unwrap();
    let handle = fs.open("/stream", OpenOptions::read()).unwrap();
    assert_eq!(fs.read_file(handle).unwrap(), b"stream");
}

#[test]
fn host_operations_are_direct_and_normalized() {
    let host = Arc::new(Host::new());
    let mut fs = MountVfs::new();
    fs.set_host_bridge(host.clone());
    fs.create_dir("/workspace/dir").unwrap();
    let handle = write(&mut fs, "/workspace/./dir/../dir/file", b"one");
    assert_eq!(fs.read_file(handle).unwrap(), b"one");
    // A host-side update is visible through the existing handle: no cache.
    host.write_file("/workspace/dir/file", b"changed", false)
        .unwrap();
    assert_eq!(fs.read_file(handle).unwrap(), b"changed");
    let mut stream = fs.stream_file(handle).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"changed");
    fs.close(handle);
    let append = fs
        .open("/workspace/dir/file", OpenOptions::append())
        .unwrap();
    fs.write_file(append, b"+two").unwrap();
    fs.close(append);
    assert_eq!(fs.stat("/workspace/dir/file").unwrap().size, 11);
    assert_eq!(fs.lstat("/workspace/dir/file").unwrap().size, 11);
    assert_eq!(fs.read_dir("/workspace/dir").unwrap()[0].name, "file");
    fs.set_mode("/workspace/dir/file", 0o600).unwrap();
    assert_eq!(host.stat("/workspace/dir/file").unwrap().mode, 0o600);
    fs.remove_file("/workspace/dir/file").unwrap();
    fs.remove_dir("/workspace/dir").unwrap();
    let calls = &host.state.lock().unwrap().calls;
    for op in [
        "stat",
        "lstat",
        "read_dir",
        "read_file",
        "write_file",
        "append_file",
        "create_dir",
        "remove_file",
        "remove_dir",
        "set_mode",
    ] {
        assert!(
            calls.iter().any(|call| call.starts_with(&format!("{op} "))),
            "{op}: {calls:?}"
        );
    }
}

#[test]
fn temporary_devices_and_process_paths_stay_in_memory() {
    let host = Arc::new(Host::new());
    let mut fs = MountVfs::new();
    fs.set_host_bridge(host.clone());
    for path in [
        "/tmp/file",
        "/dev/null",
        "/proc/status",
        "/workspace/../tmp/normalized",
    ] {
        let handle = write(&mut fs, path, b"private");
        assert_eq!(fs.read_file(handle).unwrap(), b"private");
        fs.close(handle);
    }
    assert!(host.state.lock().unwrap().calls.is_empty());
    // Similar prefixes are not private roots.
    assert!(matches!(fs.stat("/tmp-other"), Err(FsError::NotFound(_))));
}

#[test]
fn root_lists_both_sides_sorted_without_duplicates() {
    let host = Arc::new(Host::new());
    host.create_dir("/tmp").unwrap();
    let mut fs = MountVfs::new();
    fs.set_host_bridge(host);
    let names: Vec<_> = fs
        .read_dir("/")
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["dev", "proc", "tmp", "workspace"]);
    assert_eq!(fs.stat("/").unwrap().mode, 0o555);
    assert!(fs.lstat("/").unwrap().is_dir);
}

#[test]
fn host_open_modes_sinks_and_handles() {
    let host = Arc::new(Host::new());
    let mut fs = MountVfs::new();
    let memory = write(&mut fs, "/tmp/memory", b"memory");
    fs.set_host_bridge(host.clone());
    let read = write(&mut fs, "/workspace/host", b"host");
    assert_ne!(memory, read);
    assert_eq!(fs.read_file(memory).unwrap(), b"memory");
    assert!(matches!(
        fs.write_file(read, b"no"),
        Err(FsError::PermissionDenied(_))
    ));
    assert!(matches!(
        fs.open("/workspace", OpenOptions::read()),
        Err(FsError::IsADirectory(_))
    ));
    assert!(matches!(
        fs.open("/missing", OpenOptions::read()),
        Err(FsError::NotFound(_))
    ));
    let mut sink = fs.open_write_sink("/workspace/host", false).unwrap();
    sink.write(b"a").unwrap();
    sink.write(b"b").unwrap();
    assert_eq!(host.read_file("/workspace/host").unwrap(), b"ab");
    let mut append = fs.open_write_sink("/workspace/host", true).unwrap();
    append.write(b"c").unwrap();
    assert_eq!(host.read_file("/workspace/host").unwrap(), b"abc");
    host.set_mode("/workspace/host", 0o400).unwrap();
    assert!(matches!(
        fs.open("/workspace/host", OpenOptions::write()),
        Err(FsError::PermissionDenied(_))
    ));
    assert!(matches!(
        fs.symlink("/workspace/host", "/workspace/link"),
        Err(FsError::NotSupported(_))
    ));
    assert!(matches!(
        fs.read_link("/workspace/link"),
        Err(FsError::NotSupported(_))
    ));
    fs.clear_host_bridge();
    assert!(matches!(fs.read_file(read), Err(FsError::Io(_))));
    let calls = host.state.lock().unwrap().calls.len();
    let handle = write(&mut fs, "/fresh", b"memory");
    assert_eq!(fs.read_file(handle).unwrap(), b"memory");
    assert_eq!(host.state.lock().unwrap().calls.len(), calls);
}

#[test]
fn host_errors_are_preserved() {
    for error in [
        FsError::NotFound("a".into()),
        FsError::AlreadyExists("b".into()),
        FsError::NotADirectory("c".into()),
        FsError::IsADirectory("d".into()),
        FsError::PermissionDenied("e".into()),
        FsError::NotSupported("f".into()),
        FsError::Io("g".into()),
    ] {
        let host = Arc::new(Host {
            state: Mutex::new(State::default()),
            error: Some(error.clone()),
        });
        let mut fs = MountVfs::new();
        fs.set_host_bridge(host);
        assert_eq!(fs.stat("/host"), Err(error.clone()));
        assert_eq!(fs.lstat("/host"), Err(error.clone()));
        assert_eq!(fs.read_dir("/host"), Err(error.clone()));
        assert_eq!(fs.create_dir("/host"), Err(error.clone()));
        assert_eq!(fs.remove_file("/host"), Err(error.clone()));
        assert_eq!(fs.remove_dir("/host"), Err(error.clone()));
        assert_eq!(fs.set_mode("/host", 0o600), Err(error));
    }
}

#[test]
fn unicode_paths_and_entries_roundtrip_without_phantom_memory_roots() {
    let host = Arc::new(Host::new());
    let mut fs = MountVfs::new();
    // Simulate pre-bridge directories created during shell initialization (e.g. /home).
    fs.create_dir("/home").unwrap();
    fs.create_dir("/home/user").unwrap();

    fs.set_host_bridge(host.clone());

    let root_names: Vec<_> = fs
        .read_dir("/")
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(root_names, ["dev", "proc", "tmp", "workspace"]);

    let dir = "/workspace/中文 目录";
    let file = "/workspace/中文 目录/Y3xP8BW1-模板审计工作方案 (终稿).docx";
    fs.create_dir(dir).unwrap();
    let h = write(&mut fs, file, "审计内容".as_bytes());
    assert_eq!(fs.read_file(h).unwrap(), "审计内容".as_bytes());
    fs.close(h);

    let entries = fs.read_dir(dir).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "Y3xP8BW1-模板审计工作方案 (终稿).docx");
    assert!(!entries[0].is_dir);
    assert_eq!(fs.stat(file).unwrap().size, "审计内容".len() as u64);

    fs.remove_file(file).unwrap();
    fs.remove_dir(dir).unwrap();
}
