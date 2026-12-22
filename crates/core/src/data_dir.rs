//! 数据目录的打开：创建目录、独占 `LOCK`。collection 的格式在首次访问时校验。

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

pub const LOCK_FILENAME: &str = "LOCK";

/// 创建与删除数据库、集合以及清空时使用的 staging 目录，位于数据根；打开时清空。
pub(crate) const STAGING_DIR: &str = ".database-staging";

/// 数据库根目录中经 `replace_file` 写入的共享文件与私有意图文件；默认库在 `DataDir::open` 清扫，
/// 其余数据库在 `Db::new` 枚举时清扫（0007「文件替换的残留」）。
pub(crate) const DATABASE_ROOT_REPLACE_FILES: &[&str] = &[
    "aliases.json",
    crate::storage::rename_intent::INTENT_FILE,
    "database_properties.json",
];

/// 库内单元测试派生子进程时，子进程在 fork 与 exec 之间继承此刻打开的全部描述符。裸 `DataDir` 析构只关闭
/// 自身描述符，被继承的那份仍持有 flock，紧接着的重开会得到 Locked。派生子进程只在写锁内调用 `spawn()`；
/// 依赖裸句柄析构释放锁、随后重开的用例，从首次打开到最后一次重开持读锁。见
/// docs/testing/process-test-isolation.md。
#[cfg(test)]
pub(crate) static SUBPROCESS_SPAWN: parking_lot::RwLock<()> = parking_lot::RwLock::new(());

#[cfg(any(test, feature = "fault-injection"))]
thread_local! { static UNLOCK_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
#[cfg(any(test, feature = "fault-injection"))]
pub fn inject_unlock_failure_for_next_open() {
    UNLOCK_FAILURE.with(|slot| slot.set(true));
}

#[cfg(feature = "fault-injection")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagingFault {
    EntryTypeAfter(usize),
    Remove,
    Sync,
}
#[cfg(feature = "fault-injection")]
thread_local! { static STAGING_FAULT: std::cell::Cell<Option<StagingFault>> = const { std::cell::Cell::new(None) }; }
#[cfg(feature = "fault-injection")]
pub fn inject_staging_failure_once(fault: StagingFault) {
    STAGING_FAULT.with(|slot| slot.set(Some(fault)));
}

#[derive(Debug, thiserror::Error)]
pub enum DataDirError {
    #[error("failed to open data directory {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("another process holds the lock on {path:?}")]
    Locked { path: PathBuf },
}

/// 持有期间独占数据目录；Db 排空后显式解锁，裸句柄析构只关闭自身描述符。
///
/// 永不删除或重建 `LOCK` 文件：否则两个进程会锁在不同的 inode 上（0002 约束 10）。
#[derive(Debug)]
pub struct DataDir {
    path: PathBuf,
    lock: File,
    #[cfg(any(test, feature = "fault-injection"))]
    fail_unlock: bool,
}

impl DataDir {
    pub fn open(path: &Path) -> Result<Self, DataDirError> {
        let io_err = |source| DataDirError::Io {
            path: path.to_path_buf(),
            source,
        };
        fs::create_dir_all(path).map_err(io_err)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.join(LOCK_FILENAME))
            .map_err(io_err)?;
        // std 在 Unix 上用 flock、在 Windows 上用覆盖第 0 字节的 LockFileEx，
        // 与 3.x 的 fcntl.flock / msvcrt.locking 互斥（0002 约束 10）。
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(DataDirError::Locked {
                    path: path.to_path_buf(),
                });
            }
            Err(TryLockError::Error(e)) => return Err(io_err(e)),
        }
        cleanup_staging(path).map_err(io_err)?;
        // 数据库根目录的 `replace_file` 临时文件（0007「文件替换的残留」）。
        for warning in
            crate::storage::fs_commit::cleanup_replace_temps(path, DATABASE_ROOT_REPLACE_FILES)
                .map_err(io_err)?
        {
            eprintln!("{warning}");
        }
        Ok(Self {
            path: path.to_path_buf(),
            lock,
            #[cfg(any(test, feature = "fault-injection"))]
            fail_unlock: UNLOCK_FAILURE.with(|slot| slot.replace(false)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    // 只有已排空的 Db 收尾调用；不能放进 DataDir::drop，否则 fork 子进程关闭
    // 继承句柄也会解开父进程的共享 flock（0003「fork」）。
    pub(crate) fn unlock(&self) -> io::Result<()> {
        #[cfg(any(test, feature = "fault-injection"))]
        if self.fail_unlock {
            return Err(io::Error::other("injected LOCK unlock failure"));
        }
        self.lock.unlock()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn duplicate_lock_for_test(&self) -> io::Result<File> {
        self.lock.try_clone()
    }
}

fn cleanup_staging(data_dir: &Path) -> io::Result<()> {
    let staging = data_dir.join(STAGING_DIR);
    match fs::symlink_metadata(&staging) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "database staging path is not a directory",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    // 先完整判定；只有已确认残留的删除与后续同步属于非阻断清理。
    let entries = fs::read_dir(&staging)?
        .map(|entry| {
            let entry = entry?;
            #[cfg(feature = "fault-injection")]
            if STAGING_FAULT.with(|slot| match slot.get() {
                Some(StagingFault::EntryTypeAfter(0)) => {
                    slot.set(None);
                    true
                }
                Some(StagingFault::EntryTypeAfter(left)) => {
                    slot.set(Some(StagingFault::EntryTypeAfter(left - 1)));
                    false
                }
                _ => false,
            }) {
                return Err(io::Error::other("injected staging entry type failure"));
            }
            Ok((entry.path(), entry.file_type()?.is_dir()))
        })
        .collect::<io::Result<Vec<_>>>()?;
    for (path, directory) in entries {
        #[cfg(feature = "fault-injection")]
        let injected = STAGING_FAULT.with(|slot| {
            if slot.get() == Some(StagingFault::Remove) {
                slot.set(None);
                true
            } else {
                false
            }
        });
        #[cfg(not(feature = "fault-injection"))]
        let injected = false;
        let result = if injected {
            Err(io::Error::other("injected staging removal failure"))
        } else if directory {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(error) = result {
            eprintln!("database staging cleanup deferred for {path:?}: {error}");
        }
    }
    let sync = || {
        #[cfg(feature = "fault-injection")]
        if STAGING_FAULT.with(|slot| {
            if slot.get() == Some(StagingFault::Sync) {
                slot.set(None);
                true
            } else {
                false
            }
        }) {
            return Err(io::Error::other("injected staging sync failure"));
        }
        crate::storage::fs_commit::sync_dir(&staging)
    };
    if let Err(error) = sync() {
        eprintln!("cannot sync database staging cleanup {staging:?}: {error}");
    }
    Ok(())
}

/// 测试等待落盘操作（写入、关闭）完成的上限，只用来发现挂死：它们要逐个 fsync，磁盘写回拥塞时单次 fsync
/// 可达数十秒，时限不能当作性能断言。
#[cfg(all(test, feature = "fault-injection"))]
pub(crate) const CLOSE_HANG_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn creates_missing_dir_with_only_lock() {
        let root = tmp();
        let path = root.path().join("x.db");
        let dir = DataDir::open(&path).unwrap();
        assert_eq!(dir.path(), path);
        let names: Vec<_> = fs::read_dir(&path)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [LOCK_FILENAME]);
    }

    #[test]
    fn accepts_empty_dir_left_by_3x() {
        let root = tmp();
        for d in ["collections", "databases", ".database-staging"] {
            fs::create_dir(root.path().join(d)).unwrap();
        }
        File::create(root.path().join(LOCK_FILENAME)).unwrap();
        DataDir::open(root.path()).unwrap();
    }

    #[test]
    fn removes_replace_temp_residue_only_after_taking_the_lock() {
        let _spawn = SUBPROCESS_SPAWN.read();
        let root = tmp();
        let residue = [
            "aliases.json.tmp.7.1",
            "milvus-lite-rust.rename-intent.json.tmp.7.2",
            "database_properties.json.tmp.7.4",
        ];
        let kept = ["aliases.json.tmp", "aliases.json", "schema.json.tmp.7.3"];
        for name in residue.iter().chain(&kept) {
            fs::write(root.path().join(name), b"x").unwrap();
        }
        let holder = DataDir::open(root.path()).unwrap();
        // 第二次打开拿不到锁，不能动对方可能正在写的文件。
        for name in residue {
            fs::write(root.path().join(name), b"x").unwrap();
        }
        assert!(matches!(
            DataDir::open(root.path()),
            Err(DataDirError::Locked { .. })
        ));
        assert!(residue.iter().all(|name| root.path().join(name).exists()));
        drop(holder);
        DataDir::open(root.path()).unwrap();
        assert!(residue.iter().all(|name| !root.path().join(name).exists()));
        assert!(kept.iter().all(|name| root.path().join(name).exists()));
    }

    #[test]
    fn removes_staging_crash_residue_after_taking_lock() {
        let root = tmp();
        let staging = root.path().join(".database-staging");
        fs::create_dir_all(staging.join("database-x/collections")).unwrap();
        File::create(staging.join("orphan.tmp")).unwrap();
        DataDir::open(root.path()).unwrap();
        assert!(fs::read_dir(&staging).unwrap().next().is_none());
    }

    #[test]
    fn rejects_staging_path_that_is_not_a_directory() {
        let root = tmp();
        File::create(root.path().join(".database-staging")).unwrap();
        assert!(matches!(
            DataDir::open(root.path()),
            Err(DataDirError::Io { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn staging_cleanup_unlinks_symlinks_without_touching_their_targets() {
        let root = tmp();
        let outside = tmp();
        let sentinel = outside.path().join("keep");
        File::create(&sentinel).unwrap();
        let staging = root.path().join(".database-staging");
        fs::create_dir(&staging).unwrap();
        std::os::unix::fs::symlink(outside.path(), staging.join("link")).unwrap();
        DataDir::open(root.path()).unwrap();
        assert!(sentinel.exists());
        assert!(fs::read_dir(&staging).unwrap().next().is_none());
    }

    #[test]
    fn existing_entries_are_left_for_lazy_collection_validation() {
        let root = tmp();
        File::create(root.path().join("aliases.json")).unwrap();
        File::create(root.path().join("collections")).unwrap();
        DataDir::open(root.path()).unwrap();
        assert!(root.path().join("aliases.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn leaves_symlinked_entries_untouched() {
        let root = tmp();
        let target = tmp();
        std::os::unix::fs::symlink(target.path(), root.path().join("collections")).unwrap();
        DataDir::open(root.path()).unwrap();
        assert!(
            fs::symlink_metadata(root.path().join("collections"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn second_open_in_same_process_is_locked_until_first_dropped() {
        let _spawn = SUBPROCESS_SPAWN.read();
        let root = tmp();
        let first = DataDir::open(root.path()).unwrap();
        let err = DataDir::open(root.path()).unwrap_err();
        assert!(matches!(err, DataDirError::Locked { .. }), "{err}");
        drop(first);
        DataDir::open(root.path()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_bare_handle_does_not_unlock_a_shared_description() {
        let _spawn = SUBPROCESS_SPAWN.read();
        let root = tmp();
        let dir = DataDir::open(root.path()).unwrap();
        let inherited = dir.duplicate_lock_for_test().unwrap();
        drop(dir);
        assert!(matches!(
            DataDir::open(root.path()),
            Err(DataDirError::Locked { .. })
        ));
        drop(inherited);
        DataDir::open(root.path()).unwrap();
    }

    #[test]
    fn lock_release_does_not_depend_on_existing_entries() {
        let _spawn = SUBPROCESS_SPAWN.read();
        let root = tmp();
        File::create(root.path().join("schema.json")).unwrap();
        drop(DataDir::open(root.path()).unwrap());
        let lock = File::open(root.path().join(LOCK_FILENAME)).unwrap();
        lock.try_lock().unwrap();
    }

    #[test]
    fn path_is_a_file() {
        let root = tmp();
        let file = root.path().join("x.db");
        File::create(&file).unwrap();
        let err = DataDir::open(&file).unwrap_err();
        assert!(matches!(err, DataDirError::Io { .. }), "{err}");
    }
    #[cfg(unix)]
    #[test]
    fn staging_root_symlink_is_rejected_without_deleting_external_residue() {
        let root = tmp();
        let outside = tmp();
        let sentinel = outside.path().join("keep");
        fs::write(&sentinel, b"keep").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join(".database-staging")).unwrap();
        assert!(DataDir::open(root.path()).is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_staging_scan_fails_before_deleting_residue() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp();
        let staging = root.path().join(".database-staging");
        fs::create_dir(&staging).unwrap();
        let sentinel = staging.join("keep");
        fs::write(&sentinel, b"keep").unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o000)).unwrap();
        let result = DataDir::open(root.path());
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"keep");
    }
}
