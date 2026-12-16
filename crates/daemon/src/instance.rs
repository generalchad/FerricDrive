//! The held lock is authoritative for current builds. Check an existing PID
//! as well because older daemons wrote the same file without taking a lock.
use anyhow::{ensure, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

pub struct Instance(File);

impl Instance {
    pub fn acquire(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
            .context("cannot open daemon PID file")?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_file()
                && metadata.uid() == uid
                && metadata.nlink() == 1
                && metadata.mode() & 0o022 == 0,
            "unsafe daemon PID file, check owner, permissions and links"
        );
        file.try_lock()
            .context("daemon PID file is locked or cannot be locked")?;
        let mut contents = String::new();
        Read::by_ref(&mut file)
            .take(32)
            .read_to_string(&mut contents)?;
        if !contents.is_empty() {
            let pid = contents
                .trim()
                .parse::<i32>()
                .context("invalid daemon PID file, inspect before restarting")?;
            ensure!(contents.len() < 32 && pid > 0, "invalid daemon PID file");
            ensure!(stale_pid(pid),
                "PID {pid} may belong to a running daemon or another process, inspect it before restarting"
            );
        }
        file.set_len(0)?;
        std::io::Seek::rewind(&mut file)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self(file))
    }
}

// A reused PID or invisible process is ambiguous. The comm field can
// contain spaces and closing parentheses, so find the last delimiter.
fn stale_pid(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, tail)| tail.starts_with("Z ")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // SAFETY: pid is positive. Signal zero checks existence without
            // delivering a signal, including when /proc hides other users.
            (unsafe { libc::kill(pid, 0) } == -1)
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
        Err(_) => false,
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // Never unlink a lock file. A second opener could otherwise lock a
        // different inode while the old one is still in use.
        if let Err(e) = self.0.set_len(0) {
            tracing::warn!("Could not clear daemon PID: {e}");
        }
        // A concurrent child launch can keep the open file description alive
        // until exec. Release our lock explicitly after the final PID write.
        if let Err(e) = self.0.unlock() {
            tracing::warn!("Could not release daemon PID lock: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn lock_excludes_competitors_and_survives_path_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        let guard = Instance::acquire(&path).unwrap();
        assert!(Instance::acquire(&path).is_err());
        assert_eq!(
            fs::read_to_string(&path).unwrap().trim(),
            std::process::id().to_string()
        );
        drop(guard);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        let guard = Instance::acquire(&path).unwrap();
        fs::rename(&path, dir.path().join("old")).unwrap();
        fs::write(&path, "replacement").unwrap();
        drop(guard);
        assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
    }

    #[test]
    fn an_inherited_descriptor_does_not_delay_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        let guard = Instance::acquire(&path).unwrap();
        // Like a child between fork and exec, this still references the
        // same open file description when the daemon exits.
        let inherited = guard.0.try_clone().unwrap();
        drop(guard);
        let _restarted = Instance::acquire(&path).unwrap();
        drop(inherited);
        assert!(Instance::acquire(&path).is_err());
    }

    #[test]
    fn stale_pid_recovers_but_live_and_malformed_records_are_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        fs::write(&path, child.id().to_string()).unwrap();
        drop(Instance::acquire(&path).unwrap());
        for content in [
            "0".into(),
            "-1".into(),
            "abc".into(),
            std::process::id().to_string(),
        ] {
            fs::write(&path, &content).unwrap();
            assert!(Instance::acquire(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn links_never_redirect_the_pid_write() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("data");
        fs::write(&target, "1234567").unwrap();
        let link = dir.path().join("symlink");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(Instance::acquire(&link).is_err());
        let hard = dir.path().join("hard");
        fs::hard_link(&target, &hard).unwrap();
        assert!(Instance::acquire(&hard).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "1234567");
    }
}
