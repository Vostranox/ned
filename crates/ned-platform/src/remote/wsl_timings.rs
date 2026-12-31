// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare `/wsl:`, the Windows share (9P) and local NTFS. The test copies `crates` from
//! `NED_WSL_TIMINGS_TREE` into the distribution named by `NED_TEST_WSL_DISTRO`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{CpuPool, PoolConfig};

use crate::fs::ssh::{RemoteName, SshCommand, SshConfig, SshVfs};
use crate::fs::{Bytes, FileKind, LocalVfs, SaveRequest, Vfs};

const RUNS: usize = 7;

const ENTRIES: usize = 2000;

/// Exclude the first run so each sample sees warm caches.
fn median(mut f: impl FnMut()) -> Duration {
    f();
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .collect();
    times.sort();
    times[RUNS / 2]
}

fn ms(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64() * 1000.0)
}

fn run_lines(program: &OsString, args: &[OsString], env: &[(OsString, OsString)]) -> usize {
    use std::os::windows::process::CommandExt as _;
    let out = Command::new(program)
        .args(args)
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .output()
        .expect("the program runs");
    assert!(
        out.status.success(),
        "timing command failed: {program:?} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout.iter().filter(|&&b| b == b'\n').count()
}

fn run_job(command: &SshCommand) -> usize {
    run_lines(&command.program, &command.args, &command.env)
}

#[test]
#[ignore = "timings on a real distribution, run by hand on Windows"]
#[expect(clippy::too_many_lines, reason = "one table, row after row")]
fn wsl_timings() {
    let (Some(distro), Some(tree)) = (
        std::env::var("NED_TEST_WSL_DISTRO")
            .ok()
            .filter(|d| !d.is_empty()),
        std::env::var_os("NED_WSL_TIMINGS_TREE").map(PathBuf::from),
    ) else {
        eprintln!("NED_TEST_WSL_DISTRO or NED_WSL_TIMINGS_TREE is not set: no timings");
        return;
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("a runtime");
    let vfs = SshVfs::new(SshConfig {
        rt: rt.handle().clone(),
        env: Arc::new(|| std::env::vars_os().collect()),
        control_dir: std::env::temp_dir().join("ned-wsltimings-unused"),
        events: Arc::new(|_| {}),
    });
    let local = LocalVfs::new(CpuPool::new(PoolConfig {
        cpu_permits: 2,
        io_workers: 2,
    }));
    let name = format!("wsl-timings-{}", std::process::id());
    let at = |rest: &str| PathBuf::from(format!("/wsl:{distro}:~/{name}{rest}"));
    let conn = vfs.connection(&RemoteName::parse(&at("")).expect("a name"));
    let opened = Instant::now();
    let probe = rt.block_on(conn.open()).expect("the distribution opens");
    let open_ms = opened.elapsed();
    let home = probe.home.to_string_lossy().into_owned();
    let windows_tree = tree.to_string_lossy().replace('\\', "/");
    let share = PathBuf::from(format!(
        r"\\wsl.localhost\{distro}{}\{name}",
        home.replace('/', r"\")
    ));
    let _remote = super::Fixture::claim(share.clone()).expect("exclusive WSL workspace");
    let ntfs = std::env::temp_dir().join(&name);
    let _local = super::Fixture::claim(ntfs.clone()).expect("exclusive NTFS workspace");
    let setup = format!(
        r#"set -e
        cd "$1"
        mkdir big
        i=0; while [ $i -lt {ENTRIES} ]; do : > "big/f$i"; i=$((i+1)); done
        src=$(wslpath -u "$2")
        cp -r "$src/crates" repo
        head -c 45000 /dev/urandom | base64 > file.txt"#
    );
    let root = format!("{home}/{name}");
    let made = rt
        .block_on(conn.exec(
            &[
                "sh".into(),
                "-c".into(),
                setup.into(),
                "sh".into(),
                root.clone().into(),
                windows_tree.into(),
            ],
            None,
            &[],
        ))
        .expect("setup");
    assert!(made.success(), "{}", String::from_utf8_lossy(&made.stderr));
    std::fs::create_dir(ntfs.join("big")).expect("the NTFS folder");
    for i in 0..ENTRIES {
        std::fs::write(ntfs.join("big").join(format!("f{i}")), "").expect("a file");
    }
    std::fs::write(ntfs.join("file.txt"), vec![b'x'; 60_000]).expect("a file");
    let mut rows: Vec<(String, String, String, String)> = Vec::new();
    let mut row = |what: &str, wsl: Option<Duration>, nine_p: Option<Duration>, disk: Option<Duration>| {
        let show = |d: Option<Duration>| d.map_or_else(|| "-".to_owned(), ms);
        rows.push((what.to_owned(), show(wsl), show(nine_p), show(disk)));
    };
    row("open the connection (first access)", Some(open_ms), None, None);

    let dir_buffer_read = |vfs: &dyn Vfs, dir: &Path| {
        rt.block_on(async {
            let (listed, own, up, free) = futures_util::join!(
                vfs.list_dir(dir),
                vfs.stat(dir),
                vfs.stat(&dir.join("..")),
                vfs.free_space(dir)
            );
            assert_eq!(listed.expect("a listing").len(), ENTRIES);
            own.expect("a stat");
            up.expect("a stat");
            let _ = free;
        });
    };
    let list = |vfs: &dyn Vfs, dir: &Path| {
        assert_eq!(rt.block_on(vfs.list_dir(dir)).expect("a listing").len(), ENTRIES);
    };
    row(
        "list a 2k folder",
        Some(median(|| list(&vfs, &at("/big")))),
        Some(median(|| list(&local, &share.join("big")))),
        Some(median(|| list(&local, &ntfs.join("big")))),
    );
    row(
        "dir buffer listing of a 2k folder",
        Some(median(|| dir_buffer_read(&vfs, &at("/big")))),
        Some(median(|| dir_buffer_read(&local, &share.join("big")))),
        Some(median(|| dir_buffer_read(&local, &ntfs.join("big")))),
    );
    // Directory buffers list subdirectories to dim empty ones. Root may see more devices.
    let dev = |vfs: &dyn Vfs, dir: &Path| {
        rt.block_on(async {
            let (listed, _, _, _) = futures_util::join!(
                vfs.list_dir(dir),
                vfs.stat(dir),
                vfs.stat(&dir.join("..")),
                vfs.free_space(dir)
            );
            let listed = listed.expect("a listing");
            assert!(listed.len() > 10, "a /dev of {} entries", listed.len());
            let of_kind = |kind: FileKind| -> Vec<PathBuf> {
                listed
                    .iter()
                    .filter(|e| e.stat.kind == kind)
                    .map(|e| dir.join(&e.name))
                    .collect()
            };
            let (links, dirs) = (of_kind(FileKind::Symlink), of_kind(FileKind::Dir));
            let _ = vfs.stat_many(links).await;
            let _ = futures_util::future::join_all(dirs.iter().map(|d| vfs.list_dir(d))).await;
        });
    };
    for (user, who) in [("", "the default user"), ("root@", "root")] {
        let dir = PathBuf::from(format!("/wsl:{user}{distro}:/dev"));
        row(
            &format!("dir buffer of /dev as {who}"),
            Some(median(|| dev(&vfs, &dir))),
            None,
            None,
        );
    }
    let open = |vfs: &dyn Vfs, file: &Path| {
        rt.block_on(async {
            vfs.stat(file).await.expect("a stat");
            vfs.read(file).await.expect("a read");
        });
    };
    row(
        "open a 60 KB file (stat, read)",
        Some(median(|| open(&vfs, &at("/file.txt")))),
        Some(median(|| open(&local, &share.join("file.txt")))),
        Some(median(|| open(&local, &ntfs.join("file.txt")))),
    );
    let data = Bytes::from(vec![b'y'; 60_000]);
    let save = |vfs: &dyn Vfs, file: &Path| {
        rt.block_on(vfs.save(file, data.clone(), &SaveRequest::default()))
            .expect("a save");
    };
    row(
        "save a 60 KB file",
        Some(median(|| save(&vfs, &at("/file.txt")))),
        Some(median(|| save(&local, &share.join("file.txt")))),
        Some(median(|| save(&local, &ntfs.join("file.txt")))),
    );
    let files: Vec<PathBuf> = (0..50).map(|i| at(&format!("/big/f{i}"))).collect();
    // Poll all files at once so the connection can batch the requests.
    let stats = |vfs: &dyn Vfs, files: &[PathBuf]| {
        let found = rt.block_on(futures_util::future::join_all(files.iter().map(|f| vfs.stat(f))));
        assert!(found.iter().all(Result::is_ok));
    };
    let share_files: Vec<PathBuf> = (0..50).map(|i| share.join("big").join(format!("f{i}"))).collect();
    let ntfs_files: Vec<PathBuf> = (0..50).map(|i| ntfs.join("big").join(format!("f{i}"))).collect();
    row(
        "stat 50 files (one poll of open files)",
        Some(median(|| stats(&vfs, &files))),
        Some(median(|| stats(&local, &share_files))),
        Some(median(|| stats(&local, &ntfs_files))),
    );

    let repo = PathBuf::from(format!("{root}/repo"));
    let job = |argv: &[&str]| {
        let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
        conn.command(&argv, Some(&repo), &[], false)
    };
    let has = |tool: &str| {
        let out = rt
            .block_on(conn.exec(
                &["sh".into(), "-c".into(), format!("command -v {tool}").into()],
                None,
                &[],
            ))
            .expect("a run");
        out.success()
    };
    let (fd, rg, git) = (has("fd") || has("fdfind"), has("rg"), has("git"));
    let local_tool = |program: &str, args: &[&str], dir: &Path| {
        let mut argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        argv.push(dir.as_os_str().to_owned());
        run_lines(&OsString::from(program), &argv, &[])
    };
    let find_wsl = job(&["find", ".", "-type", "f"]);
    row(
        "list the project's files (wsl: find; 9P, disk: fd)",
        Some(median(|| assert!(run_job(&find_wsl) > 1000))),
        Some(median(|| {
            assert!(local_tool("fd", &["--type", "f", "-u", "."], &share.join("repo")) > 1000);
        })),
        Some(median(|| {
            assert!(local_tool("fd", &["--type", "f", "-u", "."], &tree.join("crates")) > 1000);
        })),
    );
    if fd {
        let fd_wsl = job(&[
            "sh",
            "-c",
            "exec $(command -v fd || command -v fdfind) --type f -u .",
        ]);
        row(
            "list the project's files (wsl: fd)",
            Some(median(|| assert!(run_job(&fd_wsl) > 1000))),
            None,
            None,
        );
    }
    let grep_wsl = job(&["grep", "-rn", "fn main", "."]);
    row(
        "search the project (wsl: grep -rn; 9P, disk: rg)",
        Some(median(|| assert!(run_job(&grep_wsl) > 0))),
        Some(median(|| {
            assert!(local_tool("rg", &["-n", "-uu", "fn main"], &share.join("repo")) > 0);
        })),
        Some(median(|| {
            assert!(local_tool("rg", &["-n", "-uu", "fn main"], &tree.join("crates")) > 0);
        })),
    );
    if rg {
        let rg_wsl = job(&["rg", "-n", "-uu", "fn main", "."]);
        row(
            "search the project (wsl: rg)",
            Some(median(|| assert!(run_job(&rg_wsl) > 0))),
            None,
            None,
        );
    }
    let true_wsl = job(&["true"]);
    row(
        "a job that does nothing (wsl.exe's start)",
        Some(median(|| {
            run_job(&true_wsl);
        })),
        None,
        None,
    );
    if git {
        let init = job(&[
            "sh",
            "-c",
            "git init -q && git add -A && git -c user.name=t -c user.email=t@t commit -qm t",
        ]);
        run_job(&init);
        let status = job(&["git", "status", "--porcelain=v2", "--branch"]);
        let log = job(&["git", "log", "-n", "256", "--format=%H %s"]);
        row(
            "git status",
            Some(median(|| {
                run_job(&status);
            })),
            None,
            None,
        );
        row(
            "git log -n 256",
            Some(median(|| {
                run_job(&log);
            })),
            None,
            None,
        );
    }

    eprintln!("tools in {distro}: fd {fd}, rg {rg}, git {git}");
    eprintln!("| operation | /wsl: (\\\\wsl.localhost) | share as a Windows folder (9P) | NTFS |");
    eprintln!("|---|---|---|---|");
    for (what, wsl, nine_p, disk) in rows {
        eprintln!("| {what} | {wsl} | {nine_p} | {disk} |");
    }
}
