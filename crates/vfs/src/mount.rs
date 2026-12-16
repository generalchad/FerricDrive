use anyhow::{ensure, Context, Result};
use std::{
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use tracing::info;

/// Ensure the mountpoint directory exists and is empty.
/// Back up pre-existing contents only after checking mount ownership again.
pub fn prepare_mountpoint(path: &Path) -> Result<()> {
    let target = mount_target(path)?;
    ensure!(
        current_mount(&target)?.is_none(),
        "mountpoint became occupied"
    );
    check_directory(&target)?;
    if !path.try_exists()? {
        std::fs::create_dir_all(path).with_context(|| format!("create mountpoint {path:?}"))?;
        info!("Created mountpoint");
        return Ok(());
    }

    // Real files/dirs here block FUSE from mounting. They can be left over if
    // the daemon previously ran without on_demand mode — in which case they are
    // the user's synced files, possibly with local-only edits. Move them aside
    // instead of deleting so nothing is ever lost.
    let entries: Vec<_> = std::fs::read_dir(path)
        .with_context(|| format!("read mountpoint {path:?}"))?
        .collect::<std::io::Result<_>>()?;

    if !entries.is_empty() {
        let backup = backup_dir_for(path);
        std::fs::create_dir(&backup).with_context(|| format!("create backup dir {backup:?}"))?;
        info!(
            "Backing up {} pre-existing mountpoint entries",
            entries.len()
        );
        for entry in entries {
            let src = entry.path();
            let dest = backup.join(entry.file_name());
            std::fs::rename(&src, &dest).with_context(|| format!("move {src:?} to {dest:?}"))?;
        }
    }

    Ok(())
}

/// Sibling directory the pre-FUSE contents are moved into, e.g.
/// `~/OneDrive` → `~/OneDrive.pre-fuse-backup` (numbered if already present).
fn backup_dir_for(path: &Path) -> std::path::PathBuf {
    let base = path.with_extension("pre-fuse-backup");
    if !base.exists() {
        return base;
    }
    for i in 1.. {
        let candidate = path.with_extension(format!("pre-fuse-backup.{i}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

const SOURCE: &str = "ferricdrive";

pub fn mount_options() -> fuse3::MountOptions {
    let mut options = fuse3::MountOptions::default();
    options.fs_name(SOURCE);
    options
}

/// Resolve parent aliases without following a symlink at the mountpoint or
/// requiring the final component of a disconnected mount to answer getattr.
fn mount_target(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .context("expected a dedicated sync directory")?;
    let parent = path.parent().context("missing mount parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = match fs::canonicalize(parent) {
        Ok(parent) => parent,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(parent)?;
            fs::canonicalize(parent)?
        }
        Err(e) => return Err(e.into()),
    };
    Ok(parent.join(name))
}

fn check_directory(target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(m) => ensure!(
            m.is_dir(),
            "sync directory must be a directory, check for a symlink"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

// mountinfo escapes these four bytes in the path field. Match the exact
// kernel representation, including non-UTF-8 bytes.
fn escaped(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in path.as_os_str().as_bytes() {
        match b {
            b' ' => out.extend_from_slice(br"\040"),
            b'\t' => out.extend_from_slice(br"\011"),
            b'\n' => out.extend_from_slice(br"\012"),
            b'\\' => out.extend_from_slice(br"\134"),
            _ => out.push(b),
        }
    }
    out
}

/// The mount ID must still match immediately before invoking fusermount3.
/// A legacy generic FUSE mount, a bind mount, or stacked mounts require
/// operator inspection even if they happen to cover the configured path.
fn owned_mount(table: &[u8], path: &Path, uid: u32) -> Result<Option<u64>> {
    let target = escaped(path);
    let owner = format!("user_id={uid}");
    let mut found = None;
    for line in table.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.split(|&b| b == b' ').collect();
        ensure!(fields.len() >= 10, "incomplete mount table");
        if fields[4] != target {
            ensure!(
                !fields[4]
                    .strip_prefix(target.as_slice())
                    .is_some_and(|tail| tail.starts_with(b"/")),
                "nested mount inside sync directory, inspect before starting"
            );
            continue;
        }
        ensure!(
            found.is_none(),
            "stacked mounts on sync directory, inspect before starting"
        );
        let sep = fields
            .iter()
            .position(|&field| field == b"-")
            .context("invalid mount table")?;
        ensure!(
            sep >= 6
                && fields.len() == sep + 4
                && fields[3] == b"/"
                && fields[sep + 1] == b"fuse"
                && fields[sep + 2] == SOURCE.as_bytes()
                && fields[sep + 3]
                    .split(|&b| b == b',')
                    .any(|opt| opt == owner.as_bytes()),
            "cannot establish FerricDrive ownership of mount, inspect with findmnt"
        );
        found = Some(std::str::from_utf8(fields[0])?.parse()?);
    }
    Ok(found)
}

fn current_mount(path: &Path) -> Result<Option<u64>> {
    let table = fs::read("/proc/self/mountinfo").context("read mount table")?;
    // SAFETY: getuid has no arguments and cannot fail.
    owned_mount(&table, path, unsafe { libc::getuid() })
}

pub fn recover_stale_mount(path: &Path) -> Result<()> {
    let target = mount_target(path)?;
    let Some(id) = current_mount(&target)? else {
        return check_directory(&target);
    };
    // Linux may cache an unsupported FUSE opendir and let it succeed even
    // after the server died. Force one readdir before deciding it is live.
    match fs::read_dir(&target).and_then(|mut dir| dir.next().transpose()) {
        Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => (),
        Ok(_) => anyhow::bail!("FerricDrive mount is still active, check for a running daemon"),
        Err(e) => return Err(e).context("cannot confirm the mount is disconnected"),
    }
    ensure!(
        current_mount(&target)? == Some(id),
        "mount changed during recovery"
    );
    let status = std::process::Command::new("fusermount3")
        .args(["-uz", "--"])
        .arg(&target)
        .status()
        .context("run fusermount3")?;
    ensure!(
        status.success() && current_mount(&target)?.is_none(),
        "stale mount recovery failed, inspect with findmnt"
    );
    info!("Recovered disconnected FerricDrive mount");
    check_directory(&target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_requires_an_exact_unambiguous_user_mount() {
        let path = Path::new("/tmp/a b\tc\\d\ne");
        let owned = r"71 4 0:55 / /tmp/a\040b\011c\134d\012e rw shared:4 - fuse ferricdrive rw,user_id=12,group_id=12";
        assert_eq!(owned_mount(owned.as_bytes(), path, 12).unwrap(), Some(71));
        assert_eq!(
            owned_mount(owned.as_bytes(), Path::new("/tmp/a"), 12).unwrap(),
            None
        );
        for table in [
            owned.replace("user_id=12", "user_id=123"),
            owned.replace("ferricdrive", "fuse"),
            owned.replace(" - fuse ", " - ext4 "),
            owned.replace(" / /tmp", " /sub /tmp"),
            format!("{owned}\n{owned}"),
            owned.replace("012e ", "012e/nested "),
            "partial".into(),
        ] {
            assert!(owned_mount(table.as_bytes(), path, 12).is_err());
        }
    }

    #[test]
    fn backup_preserves_previous_contents_and_refuses_symlink_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let mount = tmp.path().join("sync");
        let link = tmp.path().join("alias");
        fs::create_dir(&mount).unwrap();
        fs::write(mount.join("file"), b"local").unwrap();
        std::os::unix::fs::symlink(&mount, &link).unwrap();
        assert!(prepare_mountpoint(&link).is_err());
        let old = tmp.path().join("sync.pre-fuse-backup");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("file"), b"old").unwrap();
        prepare_mountpoint(&mount).unwrap();
        assert_eq!(fs::read(old.join("file")).unwrap(), b"old");
        assert_eq!(
            fs::read(tmp.path().join("sync.pre-fuse-backup.1/file")).unwrap(),
            b"local"
        );
    }
}
