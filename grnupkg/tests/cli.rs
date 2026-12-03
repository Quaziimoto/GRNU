//! Runs the built grnupkg binary and checks its output and exit code.
//! None of these tests touch the network: each one points HOME at its own
//! empty temp folder, so the backends find no package list or installed files.

use std::path::PathBuf;
use std::process::{Command, Output};

/// A fresh, empty folder for one test to use as HOME.
fn fake_home(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("grnupkg-cli-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs grnupkg from the crate folder with HOME set to a fresh folder.
fn grnupkg(test: &str, args: &[&str]) -> Output {
    let home = fake_home(test);
    Command::new(env!("CARGO_BIN_EXE_grnupkg"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .expect("failed to start grnupkg")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn no_args_prints_full_usage_and_fails() {
    let out = grnupkg("no-args", &[]);
    assert!(!out.status.success());
    let err = stderr(&out);
    for line in ["grnupkg apt update", "grnupkg dnf update", "grnupkg aur update", "grnupkg index"] {
        assert!(err.contains(line), "usage is missing {line:?}:\n{err}");
    }
}

#[test]
fn unknown_backend_prints_usage_and_fails() {
    let out = grnupkg("unknown", &["pacman", "install", "vim"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("usage:"));
}

#[test]
fn backend_without_command_prints_only_its_usage() {
    for (backend, other) in [("apt", "dnf"), ("dnf", "aur"), ("aur", "apt")] {
        let out = grnupkg(&format!("bare-{backend}"), &[backend]);
        assert!(!out.status.success(), "{backend} with no command should fail");
        let err = stderr(&out);
        assert!(err.contains(&format!("grnupkg {backend} install")), "{err}");
        assert!(!err.contains(&format!("grnupkg {other} ")), "{backend} usage mentions {other}:\n{err}");
    }
}

#[test]
fn install_and_remove_need_package_names() {
    for backend in ["apt", "dnf", "aur"] {
        for command in ["install", "remove"] {
            let out = grnupkg(&format!("{backend}-{command}-empty"), &[backend, command]);
            assert!(!out.status.success(), "{backend} {command} with no names should fail");
            assert!(stderr(&out).contains("usage:"));
        }
    }
}

#[test]
fn list_with_nothing_installed_succeeds_and_prints_nothing() {
    for backend in ["apt", "dnf", "aur"] {
        let out = grnupkg(&format!("{backend}-list"), &[backend, "list"]);
        assert!(out.status.success(), "{backend} list failed: {}", stderr(&out));
        assert_eq!(stdout(&out), "", "{backend} list printed something");
    }
}

#[test]
fn apt_run_of_missing_program_reports_error() {
    let out = grnupkg("apt-run-missing", &["apt", "run", "no-such-program"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("error:") && err.contains("no-such-program isn't installed"), "{err}");
}

#[test]
fn index_prints_test_repo_packages() {
    let out = grnupkg("index", &["index"]);
    assert!(out.status.success(), "index failed: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("\"rls\""), "{text}");
    assert!(text.contains("\"rcat\""), "{text}");
}

#[test]
fn index_from_another_folder_reports_error() {
    let home = fake_home("index-elsewhere");
    let out = Command::new(env!("CARGO_BIN_EXE_grnupkg"))
        .arg("index")
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).starts_with("error:"));
}
