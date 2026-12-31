// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The administrator dialog needs a local macOS session. Set `NED_ROOT_DIALOG_CHECK_DIR`
//! to a scratch directory where the test can create a root-owned file.
//! macOS may reuse the first authorization for the remaining calls.

#![cfg(all(target_os = "macos", feature = "sys"))]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use ned_platform::fs::Expect;
use ned_platform::fs::privileged::macos::Staged;
use ned_platform::fs::privileged::{
    RootSave, administrator_script, osascript_read_args, osascript_write_args,
};

fn osascript(args: Vec<OsString>) -> Result<(), String> {
    let out = Command::new("/usr/bin/osascript")
        .args(args)
        .output()
        .expect("osascript runs");
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

fn as_root(words: &[&str]) {
    osascript(vec!["-e".into(), administrator_script(words).into()]).expect("run as root");
}

fn read(path: &Path) -> String {
    let staged = Staged::new().expect("staged");
    osascript(osascript_read_args(path, staged.path(), 1 << 20).expect("UTF-8")).expect("read as root");
    String::from_utf8(staged.read(1 << 20).expect("staged read").0).expect("UTF-8 text")
}

#[test]
#[ignore = "shows macOS's administrator dialog: the user runs it by hand with NED_ROOT_DIALOG_CHECK_DIR"]
fn the_dialog_reads_and_saves_a_root_file_through_a_staged_copy() {
    let Some(dir) = std::env::var_os("NED_ROOT_DIALOG_CHECK_DIR").map(PathBuf::from) else {
        println!("NED_ROOT_DIALOG_CHECK_DIR is not set: nothing run");
        return;
    };
    use std::os::unix::fs::DirBuilderExt;
    struct Private(PathBuf);
    impl Drop for Private {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = dir.join(format!("root-check-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .expect("new private directory");
    let _cleanup = Private(dir.clone());
    let file = dir.join("ned root's \"check\".conf");
    std::fs::write(&file, "port = 1\n").expect("written");
    let name = file.to_str().expect("UTF-8");
    as_root(&[
        "/bin/sh",
        "-c",
        r#"chown root:wheel "$1" && chmod 600 "$1""#,
        "sh",
        name,
    ]);
    assert!(std::fs::read(&file).is_err(), "only root reads it now");
    assert_eq!(read(&file), "port = 1\n", "read as root");
    let staged = Staged::new().expect("staged");
    let text = b"port = 2\n";
    staged.fill(text).expect("filled");
    let copies = dir.join("copies");
    std::fs::create_dir(&copies).expect("the directory of safety copies");
    let save = RootSave {
        prior_len: None,
        expect: Expect::Any,
        copies: Some(copies.clone()),
    };
    osascript(osascript_write_args(&file, staged.path(), &save, text.len()).expect("UTF-8"))
        .expect("saved as root");
    assert_eq!(
        std::fs::read_dir(&copies).expect("listed").count(),
        0,
        "no copy stays"
    );
    assert_eq!(read(&file), "port = 2\n", "saved as root");
    let meta = std::fs::metadata(&file).expect("its metadata");
    assert_eq!(
        (meta.uid(), meta.mode() & 0o777),
        (0, 0o600),
        "still root's, its mode kept"
    );
    as_root(&["/bin/rm", "-f", "--", name]);
    assert!(!file.exists());
    println!("the dialog's read and save as root work");
}
