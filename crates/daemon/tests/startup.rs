//! Run the daemon only up to startup validation, with a private XDG tree.
use std::{fs, process::Command};

#[test]
fn startup_checks_the_pid_before_the_mount_and_releases_the_lock_on_error() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let config = dir.join("onedrive-linux");
    fs::create_dir(&config).unwrap();
    let data = dir.join("data");
    fs::create_dir(&data).unwrap();
    fs::write(data.join("file"), b"local").unwrap();
    let mount = dir.join("alias");
    std::os::unix::fs::symlink(&data, &mount).unwrap();
    fs::write(
        config.join("config.toml"),
        format!("client_id = 'test'\nsync_dir = {mount:?}\n"),
    )
    .unwrap();

    let pid = dir.join("onedrive-linux.pid");
    let run = || {
        let result = Command::new(env!("CARGO_BIN_EXE_onedrive-daemon"))
            .env_clear()
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("XDG_CONFIG_HOME", dir)
            .output()
            .unwrap();
        assert!(!result.status.success());
        String::from_utf8(result.stderr).unwrap()
    };
    let live = std::process::id().to_string();
    fs::write(&pid, &live).unwrap();
    let error = run();
    assert!(
        error.contains("inspect") && !error.contains("kill"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(&pid).unwrap(), live);
    let mut stopped = Command::new("true").spawn().unwrap();
    stopped.wait().unwrap();
    fs::write(&pid, stopped.id().to_string()).unwrap();
    for _ in 0..2 {
        let error = run();
        assert!(error.contains("symlink"), "{error}");
        assert_eq!(fs::metadata(&pid).unwrap().len(), 0);
    }
    assert_eq!(fs::read(data.join("file")).unwrap(), b"local");
}
