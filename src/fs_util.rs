use crate::error::RexipeError;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn find_bin_in_path(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|path| path.is_file())
}

#[derive(Debug)]
pub struct ProcessLock {
    _file: File,
}

impl ProcessLock {
    fn open_lock_file(data_dir: &Path) -> Result<(PathBuf, File), RexipeError> {
        fs::create_dir_all(data_dir).map_err(|source| RexipeError::Io {
            path: data_dir.to_path_buf(),
            source,
        })?;
        let lock_path = data_dir.join(".lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| RexipeError::Io {
                path: lock_path.clone(),
                source,
            })?;
        Ok((lock_path, file))
    }

    pub fn acquire(data_dir: &Path) -> Result<Self, RexipeError> {
        let (lock_path, file) = Self::open_lock_file(data_dir)?;
        file.lock().map_err(|source| RexipeError::Io {
            path: lock_path,
            source,
        })?;
        Ok(Self { _file: file })
    }

    pub fn try_acquire(data_dir: &Path) -> Result<Self, RexipeError> {
        let (lock_path, file) = Self::open_lock_file(data_dir)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(RexipeError::Runtime(format!(
                "another rexipe operation is already in progress ({})",
                lock_path.display()
            ))),
            Err(TryLockError::Error(source)) => Err(RexipeError::Io {
                path: lock_path,
                source,
            }),
        }
    }
}

pub fn unique_temp_path(target: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_name = format!(".{name}.rexipe-{pid}-{seq}.tmp");
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

pub fn write_file_atomic(path: &Path, content: &str) -> Result<(), RexipeError> {
    write_bytes_atomic(path, content.as_bytes())
}

pub fn write_bytes_atomic(path: &Path, content: &[u8]) -> Result<(), RexipeError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| RexipeError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let tmp = unique_temp_path(path);
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(content)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(RexipeError::Io { path: tmp, source });
    }
    if let Err(source) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(RexipeError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}
