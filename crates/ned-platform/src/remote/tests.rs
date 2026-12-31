// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#[cfg(unix)]
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::{Arc, LazyLock};

#[cfg(unix)]
use crate::fs::ssh::{RemoteName, SshConfig, SshVfs};
use crate::fs::vfs::Bytes;
#[cfg(unix)]
use crate::fs::vfs::Vfs;
#[cfg(unix)]
use crate::remote::host;
use crate::remote::names::stays_on_host_in;
#[cfg(unix)]
use crate::remote::process;
use crate::remote::process::{Fed, Preamble};

#[cfg(unix)]
const FAKE_SSH: &str = r#"#!/bin/sh
batch=no; ctl=
while [ $# -gt 0 ]; do
  case $1 in
    -o) case $2 in BatchMode=yes) batch=yes ;; ControlPath=*) socket=${2##*/} ;; esac; shift 2 ;;
    -O) ctl=$2; shift 2 ;;
    -J|-p|-l) shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
host=$1; shift
master=${FAKE_SSH_STATE:?}/${socket:?}
export SSH_CONNECTION="$socket"
if [ -n "$ctl" ]; then echo "$ctl $host" >> "$FAKE_SSH_LOG"; rm -f -- "$master"; exit 0; fi
if [ -e "$master" ]; then echo "mux $host" >> "$FAKE_SSH_LOG"
elif [ $batch = yes ]; then
  echo "refused $host" >> "$FAKE_SSH_LOG"; echo "Permission denied (publickey,password)." >&2; exit 255
else
  echo "open $host" >> "$FAKE_SSH_LOG"; : > "$master"
fi
echo "Welcome to $host"
if [ -f "$master.fail" ]; then exit 7; fi
exec /bin/sh -c "$1"
"#;

#[cfg(unix)]
const FAKE_SUDO: &str = r#"#!/bin/sh
echo "sudo $*" >> "$FAKE_SSH_LOG"
while [ $# -gt 0 ]; do case $1 in --) shift; break ;; -u) shift 2 ;; *) shift ;; esac; done
exec "$@"
"#;

#[cfg(unix)]
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
    });
    &RT
}

#[cfg(unix)]
struct Fake {
    dir: PathBuf,
    env: Vec<(OsString, OsString)>,
    vfs: SshVfs,
}

#[cfg(unix)]
impl Fake {
    fn new(label: &str) -> Fake {
        let dir = std::env::temp_dir().join(format!("ned-remote-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["bin", "state", "home", "tools", "system"] {
            std::fs::create_dir_all(dir.join(sub)).expect("a directory");
        }
        for (program, text) in [
            ("bin/ssh", FAKE_SSH),
            ("bin/sudo", FAKE_SUDO),
            ("tools/rg", "#!/bin/sh\n"),
            ("tools/fdfind", "#!/bin/sh\n"),
        ] {
            crate::test_tools::write_tool(&dir, program, text);
        }
        // Keep local installations of probed tools off the fake host's PATH.
        for program in ["sh", "uname", "tr", "locale", "sleep", "ps"] {
            let found = ["/usr/bin", "/bin"]
                .iter()
                .map(|d| Path::new(d).join(program))
                .find(|p| p.exists())
                .expect("a system program");
            std::os::unix::fs::symlink(found, dir.join("system").join(program)).expect("a link");
        }
        std::fs::write(
            dir.join("home/.profile"),
            format!(
                "echo profile-greeting\nPATH={}:{}\n",
                dir.join("tools").display(),
                dir.join("system").display()
            ),
        )
        .expect("a profile");
        let env: Vec<(OsString, OsString)> = [
            ("PATH", format!("{}:/usr/bin:/bin", dir.join("bin").display())),
            ("HOME", dir.join("home").display().to_string()),
            ("TMPDIR", dir.join("home").display().to_string()),
            ("SHELL", "/bin/bash".to_owned()),
            ("FAKE_SSH_LOG", dir.join("log").display().to_string()),
            ("FAKE_SSH_STATE", dir.join("state").display().to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
        let source = env.clone();
        let vfs = SshVfs::new(SshConfig {
            rt: runtime().handle().clone(),
            env: Arc::new(move || source.clone()),
            control_dir: dir.join("sockets"),
            events: Arc::new(|_| {}),
        });
        Fake { dir, env, vfs }
    }

    fn name(&self, host: &str, local: &str) -> RemoteName {
        let text = format!("/ssh:{host}:{}", self.dir.join(local).display());
        RemoteName::parse(Path::new(&text)).expect("a remote name")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }

    fn spawn(&self, cmd: &crate::fs::ssh::SshCommand) -> Command {
        let mut local = Command::new(&cmd.program);
        local
            .args(&cmd.args)
            .env_clear()
            .envs(self.env.iter().cloned())
            .envs(cmd.env.iter().cloned())
            .stdin(Stdio::null());
        // sshd starts a session's command as the leader of a group of its own.
        std::os::unix::process::CommandExt::process_group(&mut local, 0);
        local
    }
}

#[cfg(unix)]
impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(unix)]
fn after_preamble(out: &[u8]) -> (Option<u32>, Vec<u8>) {
    let mut preamble = Preamble::new();
    match preamble.feed(Bytes::copy_from_slice(out)) {
        Fed::Output { group, rest } => (group, rest.to_vec()),
        Fed::Held => panic!("no preamble's end in {:?}", String::from_utf8_lossy(out)),
    }
}

/// Empty `PATH` entries would let a job run a program from its working directory.
#[cfg(unix)]
#[test]
fn an_empty_path_entry_on_the_host_names_no_directory() {
    let mut fake = Fake::new("empty-entry");
    let marker = fake.dir.join("planted-ran");
    let folder = fake.dir.join("home/folder");
    std::fs::create_dir_all(&folder).expect("a directory");
    let planted = format!("#!/bin/sh\necho ran >> '{}'\n", marker.display());
    for program in ["home/ned-planted", "home/folder/ned-planted", "home/folder/env"] {
        crate::test_tools::write_tool(&fake.dir, program, &planted);
    }
    let (tools, system) = (fake.dir.join("tools"), fake.dir.join("system"));
    let clean = format!("{}:{}", tools.display(), system.display());
    std::fs::write(
        fake.dir.join("home/.profile"),
        format!("PATH=:{}::{}:\n", tools.display(), system.display()),
    )
    .expect("a profile");
    let name = fake.name("emptyhost", "home/folder");
    let conn = fake.vfs.connection(&name);
    let info = runtime().block_on(host::info(&conn)).expect("a probe");
    assert_eq!(info.path, OsStr::new(&clean));
    let found = runtime().block_on(info.find(&conn, "ned-planted"));
    assert_eq!(found.expect("a lookup"), None, "not in the home directory either");

    let session = format!(":{}:/usr/bin:/bin:", fake.dir.join("bin").display());
    fake.env.push(("PATH".into(), session.into()));
    let run = |argv: &[&str]| {
        let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
        let cmd = process::command(&conn, &info, &folder, &argv, &[], false);
        fake.spawn(&cmd).output().expect("ssh ran")
    };
    assert_eq!(run(&["ned-planted"]).status.code(), Some(127));
    assert!(
        run(&["/bin/sh", "-c", "exit 0"]).status.success(),
        "the host's own `env`"
    );
    assert!(!marker.exists(), "a program of the folder ran");
    assert_eq!(run(&["./ned-planted"]).status.code(), Some(0));
    assert!(marker.exists(), "a path still names it");
}

#[cfg(unix)]
#[test]
fn a_signal_reaches_the_process_group_on_the_host() {
    let fake = Fake::new("signal");
    let name = fake.name("killhost", "home");
    let conn = fake.vfs.connection(&name);
    let info = runtime().block_on(host::info(&conn)).expect("a probe");
    // Each shell waits for its foreground child before handling TERM. The leader reaps its
    // child before it dies, so the group check cannot race the host's orphan reaper.
    let script = r#"
        trap 'trap - TERM; kill -s TERM "$$"' TERM
        sh -c 'trap "echo caught; exit" TERM; printf ready!; sleep 30'
    "#;
    let argv = ["/bin/sh", "-c", script].map(OsString::from);
    let cmd = process::command(&conn, &info, &info.home, &argv, &[], false);
    let mut child = fake
        .spawn(&cmd)
        .stdout(Stdio::piped())
        .spawn()
        .expect("ssh started");
    let mut stdout = BufReader::new(child.stdout.take().expect("its output"));
    let mut start = Vec::new();
    stdout.read_until(b'!', &mut start).expect("output");
    let (group, ready) = after_preamble(&start);
    let group = group.expect("the group's id");
    assert_eq!(ready, b"ready!", "the child has installed its trap");
    let gone = || {
        runtime()
            .block_on(process::stop_group(&conn, &info, group, std::iter::empty()))
            .expect("checked the group without sending a signal")
    };
    assert!(!gone(), "the host still has the group");
    host::forget(&conn);
    runtime().block_on(fake.vfs.forget(conn.key())).expect("cleanup");
    assert!(
        !fake.log().contains("stop killhost"),
        "the job still needs its master"
    );
    let next = fake.vfs.connection(&name);
    runtime().block_on(host::ready(&next)).expect("reconnected");
    assert_eq!(fake.log().matches("open killhost").count(), 2);
    assert!(!gone(), "cleanup left the job running");
    runtime()
        .block_on(process::signal_group(&conn, &info, group, "TERM"))
        .expect("signalled");
    let status = child.wait().expect("ended");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(15),
        "the group's leader got TERM"
    );
    let mut reply = String::new();
    stdout.read_line(&mut reply).expect("the child's reply");
    assert_eq!(reply, "caught\n", "the group's child got TERM");
    assert!(gone(), "the host confirmed the group ended");
    let left = Command::new("pgrep")
        .args(["-g", &group.to_string()])
        .output()
        .expect("pgrep");
    assert!(
        left.stdout.is_empty(),
        "{:?}",
        String::from_utf8_lossy(&left.stdout)
    );
}

#[test]
fn a_preamble_reads_its_end_across_any_cut() {
    let out = b"Welcome\r\nmotd \x1ened\x1e4242\r\nfirst line\nsecond";
    for cut in 0..out.len() {
        let mut preamble = Preamble::new();
        let mut shown = Vec::new();
        let mut group = None;
        for piece in [&out[..cut], &out[cut..]] {
            if let Fed::Output { group: g, rest } = preamble.feed(Bytes::copy_from_slice(piece)) {
                group = group.or(g);
                shown.extend_from_slice(&rest);
            }
        }
        assert_eq!(group, Some(4242), "cut at {cut}");
        assert_eq!(shown, b"first line\nsecond", "cut at {cut}");
    }
    let mut refused = Preamble::new();
    assert_eq!(
        refused.feed(Bytes::from_static(b"Permission denied\n")),
        Fed::Held
    );
    assert_eq!(
        refused.flush(),
        "Permission denied\n",
        "shown when the output ends"
    );
}

#[test]
fn a_path_that_names_another_machine_does_not_stay_on_the_host() {
    use crate::path::Style::{Unix, Windows};
    let stays = |path: &str, dir: &str, style| stays_on_host_in(Path::new(path), Path::new(dir), style);
    for style in [Unix, Windows] {
        for local in [
            "/home/me/x",
            "src/x.rs",
            "../x",
            "C:/src/x",
            "/ssh:box/x",
            "/ssh:box:",
        ] {
            assert_eq!(stays(local, "/work", style), local != "/ssh:box:", "{local}");
        }
        for remote in [
            "/ssh:box:/x",
            "/ssh:me@box#22:~/x",
            "/work/../ssh:box:/x",
            "/./ssh:box:/x",
            "//ssh:box:/x",
            "/.//ssh:box:/x",
            "///ssh:box:/x",
            "/././ssh:gate|ssh:box:/x",
        ] {
            assert!(!stays(remote, "/work", style), "{remote}");
        }
        assert!(stays("/ssh:me@box:/srv/x", "/ssh:me@box:/home", style));
        assert!(stays("/ssh:me@box:/srv//./x/", "/ssh:me@box:/home", style));
        assert!(!stays("/ssh:me@other:/srv/x", "/ssh:me@box:/home", style));
        assert!(
            stays("/work/x", "/ssh:me@box:/home", style),
            "this machine's file"
        );
    }
    assert!(stays("//server/share", "/work", Unix), "a local path there");

    for local in [
        r"C:\src\x",
        "z:/src/x",
        r"\src\x",
        r"\\?\C:\src\x",
        "//?/c:/src/x",
        r"\\wsl.localhost\Debian\home",
        "//WSL$/Debian/home",
        r"\\?\UNC\wsl.localhost\Debian",
    ] {
        assert!(stays(local, "C:/work", Windows), "{local}");
    }
    let foreign = [
        r"\\server\share\x",
        "//server/share",
        r"/\server/share",
        "//server",
        "///server/share",
        r"\\?\UNC\server\share",
        "//?/unc/server/share",
        r"\\.\UNC\server\share",
        r"\??\UNC\server\share",
        "//?/C:/../UNC/server/share",
        r"\\?\GLOBALROOT\Device\Mup\server\share",
        r"\\.\pipe\x",
        r"\\server@80\share",
        r"\\wsl.localhost.example\share",
        r"\\wsl$\..\server\share",
        r"\ssh:box:\x",
    ];
    for path in foreign {
        assert!(!stays(path, r"C:\work", Windows), "{path}");
        assert!(!stays(path, r"\\nas\work", Windows), "{path} from another share");
    }
    for path in [r"\\Server\other\x", "//server/share", r"\\?\UNC\SERVER\share"] {
        assert!(stays(path, r"\\server\share\dir", Windows), "{path}");
    }
}

#[cfg(unix)]
#[test]
fn a_signal_never_opens_a_closed_connection() {
    let fake = Fake::new("closed");
    let name = fake.name("closedhost", "home");
    let conn = fake.vfs.connection(&name);
    let info = runtime().block_on(host::info(&conn)).expect("a probe");
    for group in [0, 1] {
        assert_eq!(
            runtime()
                .block_on(process::signal_group(&conn, &info, group, "TERM"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    runtime().block_on(conn.close()).expect("closed");
    let stop = || {
        runtime()
            .block_on(process::stop_group(&conn, &info, 4242, std::iter::empty()))
            .expect("a reply or a closed session")
    };
    assert!(!stop(), "a closed session cannot confirm a stop");
    runtime()
        .block_on(process::signal_group(&conn, &info, 4242, "TERM"))
        .expect("nothing to do");
    let log = fake.log();
    assert_eq!(log.matches("open closedhost").count(), 1, "{log}");
    runtime().block_on(conn.open()).unwrap();
    let before = fake.log();
    assert!(!stop(), "a replacement session cannot confirm an old group");
    runtime()
        .block_on(process::signal_group(&conn, &info, u32::MAX, "TERM"))
        .unwrap();
    assert_eq!(before, fake.log());
}

#[cfg(unix)]
#[test]
fn a_sudo_hop_runs_the_hosts_lines_through_sudo() {
    super::sudo::register();
    let fake = Fake::new("sudo");
    std::fs::write(fake.dir.join("home/secret"), "root's\n").expect("a file");
    let text = format!(
        "/ssh:sudohost|sudo:sudohost:{}",
        fake.dir.join("home/secret").display()
    );
    let read = runtime()
        .block_on(fake.vfs.read(Path::new(&text)))
        .expect("a read as root");
    assert_eq!(read, "root's\n");
    let log = fake.log();
    assert!(log.contains("sudo -n -H -u root -- /bin/sh -c"), "{log}");
    let name = RemoteName::parse(Path::new(&text)).expect("a remote name");
    let conn = fake.vfs.connection(&name);
    let info = runtime()
        .block_on(host::info(&conn))
        .expect("a probe through sudo");
    assert_eq!(
        info.home,
        fake.dir.join("home"),
        "the fake sudo keeps the caller's home"
    );
}
