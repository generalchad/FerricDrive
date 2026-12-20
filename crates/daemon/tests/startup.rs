//! Run the daemon only up to startup validation, with a private XDG tree.
use std::{fs, process::Command};

#[test]
fn failed_registration_shows_manual_setup_without_echoing_cli_diagnostics() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let az = dir.join("az");
    fs::write(
        &az,
        r#"#!/bin/sh
case "$1 $2 $3" in
    "account show --query") echo test-tenant ;;
    "ad app create") echo private-diagnostic >&2; exit 1 ;;
    *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&az, fs::Permissions::from_mode(0o700)).unwrap();

    // Only the mock CLI is on PATH. EOF cancels setup before any sign-in.
    let output = Command::new(env!("CARGO_BIN_EXE_onedrive-daemon"))
        .env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env("XDG_CONFIG_HOME", dir)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("could not create the app registration"));
    assert!(!stdout.contains("private-diagnostic"));
    assert!(!stderr.contains("private-diagnostic"));
    assert!(stdout.contains("http://localhost"));
    assert!(stdout.contains("device-code sign-in"));
    assert!(!dir.join("onedrive-linux/config.toml").exists());
}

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
