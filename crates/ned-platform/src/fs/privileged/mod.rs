// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run `sudo -A` in a new session so it uses `SUDO_ASKPASS` without a terminal.
//! Saves require Perl to recheck the file after authorization. The `cat` fallback
//! for reads can block on a FIFO.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::atomic::Astray;
use super::save_copies;
use super::vfs::{ChangedOnDisk, Expect, FileId, Revision, Stat};
use crate::env::shell::ShellKind;

pub mod macos;

pub const SUDO: &str = "sudo";

pub const ASKPASS_VAR: &str = "SUDO_ASKPASS";

/// The target directory may be inaccessible before elevation.
pub const RUN_DIR: &str = "/";

fn as_root(command: &str, path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-A", "--", command, "--"].map(OsString::from).into();
    args.push(path.as_os_str().to_owned());
    args
}

/// Check the opened handle before reading. A FIFO swapped into the path cannot block the open.
const READ_REGULAR: &str = r#"
sysopen(my $file, $ARGV[0], O_RDONLY | O_NONBLOCK | O_NOCTTY) or do {
    die "No such file or directory\n" if $!{ENOENT};
    die "$!\n";
};
-f $file or die "not a regular file\n";
my $left = $ARGV[1];
while (!defined($left) || $left > 0) {
    my $read = sysread($file, my $bytes, defined($left) && $left < 65536 ? $left : 65536);
    $left -= $read if defined($left) && defined($read);
    defined($read) or die "$!\n";
    last unless $read;
    print STDOUT $bytes or die "$!\n";
}
close STDOUT or die "$!\n";
"#;

const PERLS: [&str; 3] = [
    "/usr/bin/perl",
    "/usr/local/bin/perl",
    "/run/current-system/sw/bin/perl",
];

/// A retry must never start a lookup, even on a machine without Perl.
static PERL: std::sync::OnceLock<Option<&str>> = std::sync::OnceLock::new();

fn perl() -> Option<&'static str> {
    *PERL.get_or_init(|| PERLS.into_iter().find(|perl| Path::new(perl).is_file()))
}

fn require_perl(program: Option<&'static str>) -> io::Result<&'static str> {
    program.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Perl is required to open or create a file as root",
        )
    })
}

/// Probes for Perl on disk. Run off the core.
pub fn read_args(path: &Path) -> Vec<OsString> {
    reader(path, perl())
}

fn reader(path: &Path, program: Option<&str>) -> Vec<OsString> {
    match program {
        Some(program) => perl_args(program, READ_REGULAR, &[], path),
        None => as_root("cat", path),
    }
}

/// Retry only when sudo refused the interpreter found by [`read_args`].
pub fn read_retry(path: &Path, said: &str) -> Option<Vec<OsString>> {
    PERL.get()?.as_ref()?;
    refused_program(said).then(|| as_root("cat", path))
}

fn refused_program(said: &str) -> bool {
    said.lines().any(|line| {
        (line.starts_with("sudo:") && line.contains("command not found"))
            || (line.starts_with("Sorry, user ") && line.contains(" is not allowed to execute "))
    })
}

pub fn read_error_kind(reason: &str) -> io::ErrorKind {
    if reason == "No such file or directory" || reason.ends_with(": No such file or directory") {
        io::ErrorKind::NotFound
    } else {
        io::ErrorKind::PermissionDenied
    }
}

fn perl_args(perl: &str, script: &str, args: &[OsString], path: &Path) -> Vec<OsString> {
    let mut words: Vec<OsString> = ["-A", "--", perl, "-T", "-MFcntl=:DEFAULT", "-e", script, "--"]
        .map(OsString::from)
        .into();
    words.extend_from_slice(args);
    words.push(path.into());
    words
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootSave {
    pub expect: Expect,
    /// When present, the first bytes of the input are the old contents to check before writing the rest.
    pub prior_len: Option<usize>,
    /// The user's directory of safety copies ([`save_copies::dir`]), which must exist. Without one no
    /// existing file is written.
    pub copies: Option<PathBuf>,
}

impl RootSave {
    /// An empty UID makes `sudo` saves check link ownership against `SUDO_UID`.
    fn script_args(&self, path: &Path, len: usize, uid: Option<u32>) -> [OsString; 5] {
        let id = match self.expect {
            Expect::Present(revision) => revision.id,
            Expect::Absent | Expect::Any => None,
        };
        [
            expect_word(self.expect).into(),
            self.prior_len
                .map_or_else(|| len.to_string(), |old| format!("{len}:{old}"))
                .into(),
            self.copies
                .as_ref()
                .map_or_else(OsString::new, |dir| dir.as_os_str().to_owned()),
            save_copies::name(path, id).into(),
            uid.map(|uid| uid.to_string()).unwrap_or_default().into(),
        ]
    }
}

fn expect_word(expect: Expect) -> String {
    match expect {
        Expect::Absent => "absent".to_owned(),
        Expect::Any => "any".to_owned(),
        Expect::Present(revision) => revision_word(&revision),
    }
}

/// `revision` as one word, `DEV:INO,LINKS,LENGTH,MTIME`, with `-` for what is unknown.
fn revision_word(revision: &Revision) -> String {
    revision.words().join(",")
}

fn revision(word: &str) -> Option<Revision> {
    let [id, links, len, mtime] = word.split(',').collect::<Vec<_>>()[..] else {
        return None;
    };
    let known = |text: &str| text != "-";
    let mtime = if known(mtime) {
        let (secs, nanos) = mtime.split_once('.').unwrap_or((mtime, ""));
        let nanos = format!("{nanos:0<9}").get(..9)?.parse().ok()?;
        let since_epoch = Duration::new(secs.parse().ok()?, nanos);
        Some(SystemTime::UNIX_EPOCH.checked_add(since_epoch)?)
    } else {
        None
    };
    Some(Revision {
        id: if known(id) { Some(file_id(id)?) } else { None },
        links: if known(links) { links.parse().ok()? } else { 0 },
        len: len.parse().ok()?,
        mtime,
    })
}

fn file_id(word: &str) -> Option<FileId> {
    let (dev, ino) = word.split_once(':')?;
    Some(FileId {
        dev: dev.parse().ok()?,
        ino: ino.parse().ok()?,
    })
}

fn expected(word: &str) -> Option<Expect> {
    Some(match word {
        "absent" => Expect::Absent,
        "any" => Expect::Any,
        word => Expect::Present(revision(word)?),
    })
}

/// Keep argument order in sync with `RootSave::script_args` and output with `saved_file`.
/// Stay in the checked directory so parent renames cannot redirect the write.
/// Capture the revision before comparing bytes to detect intervening writes.
/// Check the full input length before touching the target. In `total:old`, `old` counts
/// the leading bytes to compare after authorization.
const ROOT_SAVE: &str = r#"
use strict;
use IO::Handle;
my ($expect, $size, $copies, $copy, $uid, $path) = map { m{\A(.*)\z}s ? $1 : '' } @ARGV;
$path =~ m{\A/} or die "expected an absolute path\n";
if ($uid eq '') { $uid = ($ENV{SUDO_UID} // '') =~ m{\A(\d+)\z} ? $1 : $< }
my $changed = "the file changed on disk\n";
my $kept = '';
sub failed { die "$_[0]$kept\n" }

binmode STDIN;
my $text = '';
while (1) {
    my $read = sysread(STDIN, $text, 65536, length $text);
    defined($read) or failed($!);
    last unless $read;
}
my ($total, $old) = split /:/, $size;
length($text) == $total or failed('the text did not arrive whole');
my $prior = defined($old) ? substr($text, 0, $old, '') : undef;
# truncate needs the checked argument lengths. The bytes read from stdin are tainted.
$size = $total - ($old // 0);

# The working directory is the directory the name led to so far. It is entered through an open directory
# that is not a link.
my $hops = 0;
sub enter {
    sysopen(my $dir, $_[0], O_RDONLY | O_DIRECTORY | O_NOFOLLOW) or return 0;
    chdir($dir) or failed($!);
}
sub follow {
    my ($name) = @_;
    ++$hops <= 16 or failed("$path: more than 16 symbolic links");
    my @link = lstat("./$name") or failed($!);
    my @dir = stat('.') or failed($!);
    if (($dir[2] & 01002) == 01002 && !grep { $_ == $link[4] } 0, $uid, $dir[4]) {
        failed("Not following $name: a link another user owns in a shared directory");
    }
    my $to = readlink("./$name");
    defined($to) or failed($!);
    my @now = lstat("./$name");
    "@now[0, 1, 10]" eq "@link[0, 1, 10]" or die $changed;
    $to =~ m{\A(.+)\z}s or failed('No such file or directory');
    return $1;
}
sub directory {
    my ($to) = @_;
    enter('/') or failed($!) if $to =~ m{\A/};
    step($_) for grep { length } split m{/}, $to;
}
sub step {
    my ($name) = @_;
    return if $name eq '.' || enter("./$name");
    my $why = "$!";
    -l "./$name" ? directory(follow($name)) : failed($why);
}
sub place {
    my ($to) = @_;
    while (1) {
        $to !~ m{(?:\A|/)\.{0,2}\z} or failed('Is a directory');
        my ($dirs, $name) = $to =~ m{\A(.*/)?([^/]+)\z}s;
        directory($dirs) if defined $dirs;
        return $name unless -l "./$name";
        $to = follow($name);
    }
}
sub id { return @_ ? "$_[0]:$_[1]" : '' }
# Without the module the modification times are in whole seconds.
my $fine = eval { require Time::HiRes; 1 };
sub facts {
    my @now = $fine ? Time::HiRes::stat($_[0]) : stat($_[0]) or failed($!);
    return (id(@now), @now[3, 7, 9]);
}
# Dies unless the name still leads to the open file and that is the revision expected, or for a caller that
# expects nothing in particular the file and the names found first.
sub check {
    my ($file, $name, @first) = @_;
    my ($id, $links, $len, $at) = facts($file);
    my @want = $expect eq 'any' ? ('-', $first[3], '-', '-') : split(m{,}, $expect);
    id(lstat("./$name")) eq $id
        && $id eq ($want[0] eq '-' ? id(@first) : $want[0])
        && ($want[1] eq '-' || $want[1] == $links)
        && ($want[2] eq '-' || $want[2] == $len)
        && ($want[3] eq '-' || ($fine ? abs($want[3] - $at) < 0.000001 : int($want[3]) == $at))
        or die $changed;
}
sub put {
    my ($file, $bytes) = @_;
    my $at = 0;
    while ($at < length $bytes) {
        my $n = syswrite($file, $bytes, length($bytes) - $at, $at);
        defined($n) or failed($!);
        $at += $n;
    }
}

my $name = place($path);
sysopen(my $here, '.', O_RDONLY | O_DIRECTORY) or failed($!);
my @there = lstat("./$name");
@there || $!{ENOENT} or failed($!);
my $file;
my @wrote;
my $differs;
if (!@there) {
    !defined($prior) && ($expect eq 'absent' || $expect eq 'any') or die $changed;
    sysopen($file, "./$name", O_RDWR | O_CREAT | O_EXCL | O_NOFOLLOW, 0666) or failed($!);
    eval { put($file, $text); $file->sync or failed($!); @wrote = facts($file); 1 } or do {
        my $why = $@;
        unlink("./$name") if id(lstat("./$name")) eq id(stat($file));
        die $why;
    };
} else {
    $expect ne 'absent' or failed('File exists');
    !-d _ or failed('Is a directory');
    -f _ or failed('not a regular file');
    sysopen($file, "./$name", O_RDWR | O_NOFOLLOW | O_NONBLOCK) or failed($!);
    check($file, $name, @there);
    # The directory is the user's, the copy root's: the old text may be secret.
    my $cannot = sub { failed("cannot keep a safety copy in $copies: $_[0]") };
    eval { directory($copies); 1 } or do { chomp(my $why = $@); $cannot->($why) };
    (stat('.'))[4] == $uid or $cannot->('it belongs to someone else');
    umask 077;
    my $held = 0;
    sysopen(my $old, ".$copy.part", O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600) or $cannot->($!);
    eval {
        while (1) {
            my $n = sysread($file, my $bytes, 65536);
            defined($n) or failed($!);
            last unless $n;
            $held += $n;
            put($old, $bytes);
        }
        $old->sync && close($old) or failed($!);
        sysopen(my $about, "./$copy.path", O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0600) or failed($!);
        chdir($here) or failed($!);
        require Cwd;
        put($about, time() . "000\n" . id(@there) . "\n" . Cwd::getcwd() . "/$name");
        # By the open file: the directory is the user's, who can put a link at the name.
        chown($uid, -1, $about);
        $about->sync && close($about) or failed($!);
        directory($copies);
        rename("./.$copy.part", "./$copy") or failed($!);
        my $dir;
        sysopen($dir, '.', O_RDONLY | O_DIRECTORY) && $dir->sync or failed($!);
        1;
    } or do { chomp(my $why = $@); directory($copies); unlink("./.$copy.part", "./$copy", "./$copy.path"); $cannot->($why) };
    sysopen(my $safe, '.', O_RDONLY | O_DIRECTORY) or $cannot->($!);
    my $discard = sub { chdir($safe) && unlink("./$copy", "./$copy.path"); chdir($here) or failed($!) };
    chdir($here) or failed($!);
    eval {
        if (defined $prior) {
            sysseek($file, 0, 0) or failed($!);
            my $at = 0;
            while (1) {
                my $n = sysread($file, my $part, 65536);
                defined($n) or failed($!);
                last unless $n;
                $part eq substr($prior, $at, $n) or die $changed;
                $at += $n;
            }
            $at == length($prior) or die $changed;
        }
        check($file, $name, @there);
        1;
    } or do { my $why = $@; $discard->(); die $why };
    # A file of the kernel's, such as a setting in /proc or /sys, does not tell the length it holds. The kernel
    # takes a text whole or refuses it, so there is nothing to keep, and it can have no sync.
    my $told = (stat($file))[7];
    my $kernel = $told == $there[7] && $told != $held;
    $kernel ? $discard->() : ($kept = "; the old text is at $copies/$copy");
    sysseek($file, 0, 0) or failed($!);
    put($file, $text);
    truncate($file, $size) or $kernel or failed($!);
    $file->sync or $kernel ||= $!{EINVAL} or failed($!);
    # Before the comparison: a write in between shows as a change later.
    @wrote = facts($file);
    sysseek($file, 0, 0) or failed($!);
    my $now = '';
    while (1) {
        my $n = sysread($file, $now, 65536, length $now);
        defined($n) or $kernel or failed($!);
        last unless $n && length($now) <= length($text);
    }
    $differs = $now ne $text;
    $kernel ||= length($now) && !(stat($file))[7];
    !$differs or $kernel or failed('another program wrote to the file during the save');
    $kept = '';
    $discard->();
}
my @written = stat($file) or failed($!);
my $time = $wrote[3] < 0 ? '-' : sprintf($fine ? '%.6f' : '%d', $wrote[3]);
require Cwd;
my $at = Cwd::getcwd() . "/$name";
$hops = 0;
my $found = eval { my $leaf = place($path); id(lstat("./$leaf")) };
printf "written %s,%d,%d,%s\n", @wrote[0 .. 2], $time;
print "differs 1\n" if $differs;
printf "links %d\nname %s\nat %s", $written[3], $found // '-', $at;
close(STDOUT) or failed($!);
"#;

pub fn write_args(path: &Path, save: &RootSave, len: usize) -> io::Result<Vec<OsString>> {
    writer(path, save, len, perl())
}

fn writer(
    path: &Path,
    save: &RootSave,
    len: usize,
    program: Option<&'static str>,
) -> io::Result<Vec<OsString>> {
    let args = save.script_args(path, len, None);
    Ok(perl_args(require_perl(program)?, ROOT_SAVE, &args, path))
}

pub fn save_error(reason: &str) -> io::Error {
    if reason == ChangedOnDisk.to_string() {
        return ChangedOnDisk.into();
    }
    let kind = if reason == "File exists" {
        io::ErrorKind::AlreadyExists
    } else {
        io::ErrorKind::PermissionDenied
    };
    io::Error::new(kind, reason)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedAsRoot {
    revision: Revision,
    /// How far the modification time can be off: Perl tells whole seconds or a rounded fraction.
    rounding: Duration,
    /// The kernel transformed the written text.
    differs: bool,
}

impl SavedAsRoot {
    fn read(word: &str) -> Option<Self> {
        Some(Self {
            revision: revision(word)?,
            rounding: if word.contains('.') {
                Duration::from_micros(1)
            } else {
                Duration::from_secs(1)
            },
            differs: false,
        })
    }

    /// A matching revision can still hide text rewritten by the kernel.
    pub fn is(&self, stat: &Stat) -> bool {
        let mut now = Revision::from(stat);
        if let Some((written, seen)) = self.revision.mtime.zip(now.mtime) {
            let apart = seen
                .duration_since(written)
                .unwrap_or_else(|earlier| earlier.duration());
            if apart < self.rounding {
                now.mtime = Some(written);
            }
        }
        !self.differs && self.revision.is_still(&now)
    }
}

/// Returns [`Astray`] if the path no longer leads to the file written.
pub fn saved_file(path: &Path, printed: &[u8]) -> io::Result<Option<SavedAsRoot>> {
    // AppleScript ends its lines with a return.
    let printed = String::from_utf8_lossy(printed);
    let field = |name: &str| {
        printed
            .split(['\n', '\r'])
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
    };
    let Some(mut written) = field("written").and_then(SavedAsRoot::read) else {
        return Ok(None);
    };
    written.differs = field("differs").is_some();
    let name = field("name").unwrap_or_default();
    if file_id(name) != written.revision.id && field("links") != Some("0") {
        let removed = name.is_empty();
        return Err(io::Error::other(Astray::new(
            path,
            field("at").map(PathBuf::from),
            removed,
        )));
    }
    Ok(Some(written))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    SudoAskpass,
    Osascript,
    UacHelper,
}

impl Method {
    pub const fn native() -> Method {
        if cfg!(target_os = "macos") {
            Method::Osascript
        } else if cfg!(windows) {
            Method::UacHelper
        } else {
            Method::SudoAskpass
        }
    }

    pub fn named(name: &str) -> Option<Method> {
        match name {
            "sudo" => Some(Method::SudoAskpass),
            "osascript" => Some(Method::Osascript),
            "uac" => Some(Method::UacHelper),
            _ => None,
        }
    }

    pub const fn program(self) -> Option<&'static str> {
        match self {
            Method::SudoAskpass => Some(SUDO),
            Method::Osascript => Some(OSASCRIPT),
            Method::UacHelper => None,
        }
    }

    /// AppleScript and UAC helpers cannot use the editor's standard streams.
    pub const fn stages(self) -> bool {
        !matches!(self, Method::SudoAskpass)
    }

    /// Windows sudo lacks askpass and osascript requires a POSIX shell.
    pub fn runs_here(self) -> io::Result<()> {
        if cfg!(windows) && self != Method::UacHelper {
            let name = if self == Method::SudoAskpass {
                "sudo"
            } else {
                "osascript"
            };
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "files.root_helper `{name}` runs a Unix shell as root, which Windows has not: `uac` elevates here"
                ),
            ));
        }
        Ok(())
    }
}

pub const OSASCRIPT: &str = "osascript";

/// AppleScript strings require UTF-8 paths.
pub fn osascript_read_args(path: &Path, staged: &Path, limit: u64) -> io::Result<Vec<OsString>> {
    let script = administrator_script(&[
        "/bin/sh",
        "-c",
        concat!(
            r#"if [ -x /usr/bin/perl ]; then exec /usr/bin/perl -T -MFcntl=:DEFAULT -e "$1" -- "$3" "$2" > "$4"; fi; "#,
            r#"exec /usr/bin/head -c "$2" < "$3" > "$4""#,
        ),
        "sh",
        READ_REGULAR,
        &limit.saturating_add(1).to_string(),
        utf8(path)?,
        utf8(staged)?,
    ]);
    Ok(vec!["-e".into(), script.into()])
}

/// Probes for Perl on macOS. Run off the core.
pub fn osascript_write_args(
    path: &Path,
    staged: &Path,
    save: &RootSave,
    len: usize,
) -> io::Result<Vec<OsString>> {
    #[cfg(target_os = "macos")]
    require_perl(Path::new(PERLS[0]).is_file().then_some(PERLS[0]))?;
    let args = save.script_args(path, len, Some(crate::dirs::user_id()));
    let mut words = vec![
        "/bin/sh",
        "-c",
        r#"exec /usr/bin/perl -T -MFcntl=:DEFAULT -e "$1" -- "$2" "$3" "$4" "$5" "$6" "$8" < "$7""#,
        "sh",
        ROOT_SAVE,
    ];
    for arg in &args {
        words.push(utf8(Path::new(arg))?);
    }
    words.extend([utf8(staged)?, utf8(path)?]);
    Ok(vec!["-e".into(), administrator_script(&words).into()])
}

fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the file's name is not UTF-8"))
}

/// Quote each shell word first, then escape the entire command for AppleScript.
pub fn administrator_script(words: &[&str]) -> String {
    let line = words
        .iter()
        .map(|word| ShellKind::Posix.quote(word))
        .collect::<Vec<_>>()
        .join(" ");
    let mut script = String::from("do shell script \"");
    for c in line.chars() {
        match c {
            '\\' => script.push_str("\\\\"),
            '"' => script.push_str("\\\""),
            '\n' => script.push_str("\\n"),
            '\r' => script.push_str("\\r"),
            '\t' => script.push_str("\\t"),
            c => script.push(c),
        }
    }
    script.push_str("\" with administrator privileges");
    script
}

pub const SUPERUSER: &str = if cfg!(windows) { "administrator" } else { "root" };

/// Internal UAC helper flag, deliberately omitted from usage.
pub const ELEVATED_COPY: &str = "--elevated-copy";

/// Look up the adjacent `ned.exe` off the core.
pub fn helper_program() -> io::Result<std::path::PathBuf> {
    if !crate::RUNNING_ON_WINDOWS {
        return Err(not_windows());
    }
    let exe = crate::autostart::own_program()?;
    let name = format!("ned{}", std::env::consts::EXE_SUFFIX);
    helper_candidate(&exe, &name)
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no {name} beside {}", exe.display()),
            )
        })
}

/// An installed directory can itself be named `deps`. Only trust the adjacent client.
fn helper_candidate(exe: &Path, name: &str) -> Option<std::path::PathBuf> {
    Some(exe.parent()?.join(name))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyMode {
    /// Stages a read of at most one byte past this limit.
    Read(u64),
    Write(RootSave),
}

/// Keep in sync with `copy_arguments`, which distinguishes reads from saves by argument count.
pub fn uac_args(job: OsString, from: &Path, to: &Path, result: &Path, mode: &CopyMode) -> Vec<OsString> {
    let mut args = vec![
        OsString::from(ELEVATED_COPY),
        job,
        from.as_os_str().to_owned(),
        to.as_os_str().to_owned(),
        result.as_os_str().to_owned(),
    ];
    match mode {
        CopyMode::Read(limit) => args.push(limit.to_string().into()),
        CopyMode::Write(save) => {
            args.push(expect_word(save.expect).into());
            args.push(save.prior_len.map(|n| n.to_string()).unwrap_or_default().into());
            args.push(
                save.copies
                    .as_ref()
                    .map_or_else(OsString::new, |dir| dir.as_os_str().to_owned()),
            );
        }
    }
    args
}

fn copy_file(from: &Path, to: &Path, mode: CopyMode) -> io::Result<String> {
    use std::io::Read as _;
    match mode {
        CopyMode::Read(limit) => {
            let mut source = std::fs::File::open(from)?.take(limit.saturating_add(1));
            let mut file = std::fs::File::create(to)?;
            io::copy(&mut source, &mut file)?;
            file.sync_all()?;
            Ok(String::new())
        }
        CopyMode::Write(save) => {
            let input = std::fs::read(from)?;
            let (prior, bytes) = input
                .split_at_checked(save.prior_len.unwrap_or(0))
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            let request = super::SaveRequest {
                expect: save.expect,
                expected_hash: save.prior_len.map(|_| xxhash_rust::xxh3::xxh3_128(prior)),
                copies: save.copies,
                ..super::SaveRequest::default()
            };
            let saved = super::atomic::save_named(to, bytes, &request)?;
            Ok(revision_word(&(&saved.stat).into()))
        }
    }
}

/// The caller must create RESULT because the elevated account may lack directory access.
/// Join JOB before copying so a cancelled request cannot start late.
pub fn elevated_copy_main(args: &[OsString]) -> i32 {
    let Some((_job, args)) = args.split_first() else {
        return 2;
    };
    #[cfg(windows)]
    if let Err(err) = windows::join_copy_job(_job) {
        eprintln!("cannot join elevated copy job: {err}");
        return 1;
    }
    copy_arguments(args)
}

fn copy_arguments(args: &[OsString]) -> i32 {
    let (from, to, result, mode) = match args {
        [from, to, result, limit] => {
            let limit = limit.to_str().and_then(|limit| limit.parse().ok());
            (from, to, result, limit.map(CopyMode::Read))
        }
        [from, to, result, expect, prior, copies] => {
            let prior_len = if prior.is_empty() {
                None
            } else if let Some(n) = prior.to_str().and_then(|s| s.parse().ok()) {
                Some(n)
            } else {
                return 2;
            };
            let save = expect.to_str().and_then(expected).map(|expect| {
                CopyMode::Write(RootSave {
                    expect,
                    prior_len,
                    copies: (!copies.is_empty()).then(|| copies.into()),
                })
            });
            (from, to, result, save)
        }
        _ => return 2,
    };
    let Some(mode) = mode else {
        return 2;
    };
    let (status, told) = match copy_file(Path::new(from), Path::new(to), mode) {
        Ok(told) => (0, told),
        Err(err) => (
            1,
            err.raw_os_error()
                .map_or_else(|| err.to_string(), |code| code.to_string()),
        ),
    };
    // Truncated and written, never made: its DACL is the one ned gave it.
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(result)
        .and_then(|mut file| io::Write::write_all(&mut file, told.as_bytes()));
    status
}

/// The Windows read-only attribute blocks administrators too.
pub fn elevation_helps(path: &Path) -> bool {
    #[cfg(windows)]
    return !std::fs::metadata(path).is_ok_and(|meta| meta.permissions().readonly());
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

/// Run off the core. Cancellation is safe only before the helper starts.
pub fn write_elevated(
    program: &Path,
    path: &Path,
    bytes: &[u8],
    save: &RootSave,
    cancel: &ned_base::CancelToken,
) -> io::Result<Option<SavedAsRoot>> {
    #[cfg(windows)]
    return windows::write_elevated(program, path, bytes, save, windows::RUNAS, cancel);
    #[cfg(not(windows))]
    {
        let _ = (program, path, bytes, save, cancel);
        Err(not_windows())
    }
}

/// Blocks as [`write_elevated`] does. Oversized reads return `FileTooLarge`.
pub fn read_elevated(
    program: &Path,
    path: &Path,
    limit: u64,
    cancel: &ned_base::CancelToken,
) -> io::Result<Vec<u8>> {
    #[cfg(windows)]
    return windows::read_elevated(program, path, limit, windows::RUNAS, cancel);
    #[cfg(not(windows))]
    {
        let _ = (program, path, limit, cancel);
        Err(not_windows())
    }
}

fn not_windows() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "files.root_helper `uac` asks Windows' consent prompt, which this system has not",
    )
}

/// macOS also returns EPERM for restrictions that apply to the administrator.
pub fn may_be_privacy_denial(err: &io::Error) -> bool {
    #[cfg(target_os = "macos")]
    {
        err.raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = err;
        false
    }
}

pub fn is_refusal(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied && !may_be_privacy_denial(err)
}

#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;

    fn saving(expect: Expect, copies: Option<PathBuf>) -> RootSave {
        RootSave {
            expect,
            copies,
            prior_len: None,
        }
    }

    #[test]
    fn the_uac_helper_saves_in_place_and_says_why_it_failed() {
        let dir = crate::test_tools::Scratch::new("privileged-copy").unwrap();
        let copies = dir.join("copies");
        let (from, to, result) = (dir.join("staged"), dir.join("hosts"), dir.join("result"));
        std::fs::write(&from, "new text\n").unwrap();
        std::fs::write(&to, "an older and longer text\n").unwrap();
        std::fs::hard_link(&to, dir.join("twin")).unwrap();
        let seen = |path: &Path| Expect::of(crate::fs::local::stat_path(path).ok().as_ref());
        let expected = seen(&to);
        let args = |from: &Path, to: &Path, expect| {
            let mode = CopyMode::Write(saving(expect, Some(copies.clone())));
            uac_args("copy job".into(), from, to, &result, &mode)
        };
        let save = args(&from, &to, expected);
        assert_eq!(save[0], ELEVATED_COPY);
        assert_eq!(copy_arguments(&save[2..]), 0);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new text\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("twin")).unwrap(),
            "new text\n",
            "in place: the hard link sees it"
        );
        assert!(!result.exists(), "the helper makes no result file");
        let missing = args(&dir.join("missing"), &to, Expect::Any);
        assert_eq!(copy_arguments(&missing[2..]), 1);
        assert!(!result.exists(), "nor on a failure");

        let told = || std::fs::read_to_string(&result).unwrap();
        std::fs::write(&result, "an older and much longer failure").unwrap();
        assert_eq!(copy_arguments(&missing[2..]), 1);
        let code = told().parse().unwrap();
        assert_eq!(io::Error::from_raw_os_error(code).kind(), io::ErrorKind::NotFound);
        assert_eq!(
            std::fs::read_to_string(&to).unwrap(),
            "new text\n",
            "a missing source leaves the file"
        );
        let new_path = dir.join("new");
        let new = args(&from, &new_path, Expect::Absent);
        assert_eq!(copy_arguments(&new[2..]), 0);
        let written = SavedAsRoot::read(&told()).unwrap();
        assert!(written.is(&crate::fs::local::stat_path(&new_path).unwrap()));
        std::fs::write(&new_path, "competing writer").unwrap();
        assert_eq!(copy_arguments(&new[2..]), 1);
        assert!(!written.is(&crate::fs::local::stat_path(&new_path).unwrap()));
        let other = args(&from, &new_path, expected);
        assert_eq!(copy_arguments(&other[2..]), 1);
        assert!(super::super::not_as_expected(&save_error(&told())));
        assert_eq!(std::fs::read_to_string(&new_path).unwrap(), "competing writer");
        let mut guarded = saving(Expect::Any, Some(copies.clone()));
        guarded.prior_len = Some(3);
        let checked = uac_args("job".into(), &from, &to, &result, &CopyMode::Write(guarded));
        std::fs::write(&from, "oldreplacement").unwrap();
        assert_eq!(copy_arguments(&checked[2..]), 1);
        assert!(super::super::not_as_expected(&save_error(&told())));
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new text\n");
        let (big, copied) = (dir.join("big"), dir.join("copied"));
        std::fs::write(&big, vec![b'x'; 1000]).unwrap();
        let read = uac_args("copy job".into(), &big, &copied, &result, &CopyMode::Read(10));
        assert_eq!(read[5], "10");
        assert_eq!(copy_arguments(&read[2..]), 0);
        assert_eq!(std::fs::metadata(&copied).unwrap().len(), 11);
        assert_eq!(copy_arguments(&save[2..3]), 2, "a wrong command line");
        for wrong in ["ten", "1:x"] {
            let mut odd = save[2..5].to_vec();
            odd.push(wrong.into());
            assert_eq!(copy_arguments(&odd), 2, "{wrong} is no limit");
            odd.push(OsString::new());
            odd.push("copies".into());
            assert_eq!(copy_arguments(&odd), 2, "{wrong} is no file");
        }
    }

    #[test]
    fn osascript_copies_through_the_staged_file_quoted_twice() {
        let target = Path::new("/etc/it's \"x\".conf");
        let staged = Path::new("/var/folders/zz/T/ned-staged");
        let read = osascript_read_args(target, staged, 64).expect("UTF-8 names");
        let command = shell_line(read[1].to_str().unwrap()).expect("a quoted shell line");
        let words = shell_words::split(&command).expect("shell words");
        assert_eq!(words[4], READ_REGULAR);
        assert_eq!(words[5], "65");
        assert_eq!(Path::new(&words[words.len() - 2]), target);
        assert_eq!(Path::new(&words[words.len() - 1]), staged);
        let save = saving(Expect::Any, None);
        let write = osascript_write_args(target, staged, &save, 5).expect("UTF-8 names");
        let line = shell_line(write[1].to_str().unwrap()).expect("a whole string");
        assert!(
            line.ends_with(r#" /var/folders/zz/T/ned-staged '/etc/it'\''s "x".conf'"#),
            "{line}"
        );
    }

    fn shell_line(script: &str) -> Option<String> {
        let body = script
            .strip_prefix("do shell script \"")?
            .strip_suffix("\" with administrator privileges")?;
        let mut line = String::new();
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => line.push(match chars.next()? {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    c => c,
                }),
                '"' => return None,
                c => line.push(c),
            }
        }
        Some(line)
    }

    fn words() -> impl proptest::strategy::Strategy<Value = Vec<String>> {
        proptest::collection::vec("[ -~\n\r\té’ü€😀]{0,12}", 1..6)
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(512))]

        #[test]
        fn the_double_quoting_gives_every_word_back(words in words()) {
            let refs: Vec<&str> = words.iter().map(String::as_str).collect();
            let script = administrator_script(&refs);
            let line = shell_line(&script);
            proptest::prop_assert!(line.is_some(), "the string ends early: {script}");
            let split = shell_words::split(&line.unwrap_or_default());
            proptest::prop_assert_eq!(split.ok(), Some(words));
        }
    }

    #[cfg(unix)]
    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(48))]

        #[test]
        fn a_posix_shell_reads_the_words_back(words in words()) {
            let refs: Vec<&str> = words.iter().map(String::as_str).collect();
            let line = shell_line(&administrator_script(&refs)).unwrap_or_default();
            // A broken quote could execute shell input. Isolate HOME for `~` and use a missing
            // directory for PATH because bash supplies a default when PATH is unset.
            let dir = std::env::temp_dir().join(format!("ned-privileged-sh-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("printf '%s\\0' {line}"))
                .env_clear()
                .env("PATH", dir.join("no-programs"))
                .env("HOME", &dir)
                .current_dir(&dir)
                .output()
                .expect("sh runs");
            let _ = std::fs::remove_dir_all(&dir);
            let mut read: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .split('\0')
                .map(str::to_owned)
                .collect();
            read.pop();
            proptest::prop_assert_eq!(read, words);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unstatted_administrator_read_stages_only_one_extra_byte() {
        let dir = std::env::temp_dir().join(format!("stage-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("source");
        let staged = dir.join("copy");
        std::fs::write(&target, b"123456789").unwrap();
        let args = osascript_read_args(&target, &staged, 3).unwrap();
        let line = shell_line(args[1].to_str().unwrap()).unwrap();
        let without_perl = line.replace(PERLS[0], "/no-such-interpreter");
        for command in [line, without_perl] {
            std::fs::write(&staged, b"").unwrap();
            assert!(
                std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(command)
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(std::fs::read(&staged).unwrap(), b"1234");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Run the privileged script as the test user, without invoking sudo or a system dialog.
    #[cfg(unix)]
    fn run_as_root(
        path: &Path,
        save: &RootSave,
        text: &str,
        mac: bool,
    ) -> Result<io::Result<Option<SavedAsRoot>>, io::Error> {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        static RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staged = crate::test_tools::Scratch::new(&format!("root-staged-{run}; touch pwned")).unwrap();
        let mut cmd = if mac {
            let file = staged.join("staged");
            std::fs::write(&file, text).unwrap();
            let args = osascript_write_args(path, &file, save, text.len()).unwrap();
            let mut sh = Command::new("/bin/sh");
            sh.arg("-c").arg(shell_line(args[1].to_str().unwrap()).unwrap());
            sh
        } else {
            let args = write_args(path, save, text.len()).unwrap();
            let mut perl = Command::new(&args[2]);
            perl.args(&args[3..]);
            perl
        };
        let mut child = cmd
            .current_dir(&*staged)
            .env_remove("SUDO_UID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // A refusal can end the script before it read everything.
        let _ = stdin.write_all(if mac { b"" } else { text.as_bytes() });
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(!staged.join("pwned").exists(), "nothing in a name ran");
        if out.status.success() {
            return Ok(saved_file(path, &out.stdout));
        }
        let said = String::from_utf8_lossy(&out.stderr);
        Err(save_error(said.trim().lines().last().unwrap_or_default()))
    }

    #[cfg(unix)]
    fn helpers() -> Vec<bool> {
        let mut helpers = Vec::new();
        if perl().is_some() {
            helpers.push(false);
        }
        if Path::new(PERLS[0]).is_file() {
            helpers.push(true);
        }
        helpers
    }

    #[cfg(unix)]
    #[test]
    fn a_save_as_root_writes_only_the_file_it_expects() {
        use crate::fs::local::stat_path;
        use crate::fs::not_as_expected;
        fn seen(path: &Path) -> Expect {
            Expect::of(stat_path(path).ok().as_ref())
        }
        fn any_id(path: &Path) -> Expect {
            match seen(path) {
                Expect::Present(revision) => Expect::Present(Revision { id: None, ..revision }),
                expect => expect,
            }
        }
        // A second write within one tick of the clock would look the same.
        let approved = |path: &Path| {
            let past = SystemTime::now() - Duration::from_secs(60);
            crate::test_tools::set_modified(path, past).unwrap();
            seen(path)
        };
        for mac in helpers() {
            let dir = crate::test_tools::Scratch::new(&format!("root-save-{mac}")).unwrap();
            let copies = dir.join("copies");
            std::fs::create_dir(&copies).unwrap();
            let run = |path: &Path, expect, text: &str| {
                run_as_root(path, &saving(expect, Some(copies.clone())), text, mac)
            };
            let path = dir.join("it's \"a\" $(touch pwned) `touch pwned` \\n\n.conf");
            let twin = dir.join("twin");
            std::fs::write(&path, "old").unwrap();
            let mut guarded = saving(Expect::Any, Some(copies.clone()));
            guarded.prior_len = Some(3);
            let denied = run_as_root(&path, &guarded, "badnew", mac).unwrap_err();
            assert!(not_as_expected(&denied));
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            run_as_root(&path, &guarded, "oldnew", mac).unwrap().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            std::fs::write(&path, "an older and longer text").unwrap();
            std::fs::hard_link(&path, &twin).unwrap();
            for (expect, text) in [
                (seen as fn(&Path) -> Expect, "new"),
                (any_id, ""),
                (|_| Expect::Any, "last"),
            ] {
                let written = run(&path, expect(&path), text).unwrap().unwrap();
                assert!(
                    written.unwrap().is(&stat_path(&path).unwrap()),
                    "{mac} {written:?}"
                );
                assert_eq!(std::fs::read_to_string(&twin).unwrap(), text, "in place");
            }
            assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 0, "no copy stays");

            let before = approved(&path);
            std::fs::write(&path, "tsal").unwrap();
            let err = run(&path, before, "ours").unwrap_err();
            assert!(not_as_expected(&err), "{mac}: {err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "tsal");
            let before = approved(&path);
            std::fs::hard_link(&path, dir.join("late")).unwrap();
            let err = run(&path, before, "ours").unwrap_err();
            assert!(not_as_expected(&err), "{mac}: {err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "tsal");
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, "theirs").unwrap();
            for expect in [before, Expect::Absent] {
                let err = run(&path, expect, "ours").unwrap_err();
                assert!(not_as_expected(&err), "{mac} {expect:?}: {err}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
            }
            std::fs::remove_file(&path).unwrap();
            let err = run(&path, before, "ours").unwrap_err();
            assert!(not_as_expected(&err), "{mac}: {err}");
            assert!(!path.exists(), "a file that is gone is not made again");
            assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 0, "nor a copy left");

            std::fs::create_dir_all(dir.join("repo/sub")).unwrap();
            crate::test_tools::symlink("repo/sub", dir.join("jump")).unwrap();
            let link = dir.join("link");
            crate::test_tools::symlink("jump/../notes", &link).unwrap();
            let made = run(&link, Expect::Absent, "deep").unwrap().unwrap().unwrap();
            assert!(made.is(&stat_path(&dir.join("repo/notes")).unwrap()));
            assert!(link.is_symlink());
            assert!(not_as_expected(&run(&link, Expect::Absent, "again").unwrap_err()));
            assert_eq!(std::fs::read_to_string(&link).unwrap(), "deep");

            run(&dir, Expect::Any, "x").unwrap_err();
            std::fs::remove_dir(&copies).unwrap();
            run(&link, Expect::Any, "x").unwrap_err();
            assert_eq!(std::fs::read_to_string(&link).unwrap(), "deep");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_save_as_root_follows_only_the_users_links_in_a_shared_directory() {
        use std::process::{Command, Stdio};
        let Some(perl) = perl() else { return };
        let dir = crate::test_tools::Scratch::new("root-hop").unwrap();
        let target = dir.join("target");
        std::fs::write(&target, "kept").unwrap();
        let link = Path::new("/tmp").join(format!("link-of-root-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        crate::test_tools::symlink(&target, &link).unwrap();
        let save = saving(Expect::Any, Some(dir.to_path_buf()));
        // Use a different UID so the helper sees another user's link in a shared directory.
        let args = save.script_args(&link, 0, Some(crate::dirs::user_id() + 1));
        let words = perl_args(perl, ROOT_SAVE, &args, &link);
        let out = Command::new(&words[2])
            .args(&words[3..])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        std::fs::remove_file(&link).unwrap();
        assert!(!out.status.success());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
    }

    /// The directory of safety copies is the user's, who can put a link where root just made a file.
    #[cfg(unix)]
    #[test]
    fn a_save_as_root_gives_away_only_the_file_it_made() {
        use std::process::Command;
        let Some(perl) = perl() else { return };
        let dir = crate::test_tools::Scratch::new("root-owner").unwrap();
        let [path, copies, text, others, given] =
            ["file", "copies", "text", "others", "given"].map(|name| dir.join(name));
        std::fs::create_dir(&copies).unwrap();
        for file in [&path, &text, &others] {
            std::fs::write(file, "text").unwrap();
        }
        // Intercept chown to swap in a link and record which inode would change owners.
        let swap = format!(
            r#"BEGIN {{ *CORE::GLOBAL::chown = sub {{
                opendir(my $dir, '{copies}') or die;
                my ($name) = map {{ m{{\A(.+\.path)\z}}s }} readdir($dir);
                unlink("{copies}/$name") && symlink('{others}', "{copies}/$name") or die;
                my @given = stat($_[2]);
                open(my $out, '>', '{given}') or die;
                print($out "$given[0]:$given[1]");
            }} }}"#,
            copies = copies.display(),
            others = others.display(),
            given = given.display(),
        );
        let args = saving(Expect::Any, Some(copies)).script_args(&path, 4, None);
        let words = perl_args(perl, &format!("{swap}{ROOT_SAVE}"), &args, &path);
        let out = Command::new(&words[2])
            .args(&words[3..])
            .env_remove("SUDO_UID")
            .stdin(std::fs::File::open(&text).unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let given = file_id(&std::fs::read_to_string(&given).unwrap());
        assert!(given.is_some());
        assert_ne!(given, crate::fs::local::path_id(&others).unwrap());
    }

    #[test]
    fn a_save_as_root_that_went_astray_says_where_the_text_is() {
        let path = Path::new("/etc/link");
        let written = |rest: &str| saved_file(path, format!("written 7:9,1,5,3.5\r{rest}").as_bytes());
        let mut stat = Stat {
            len: 5,
            mtime: Some(SystemTime::UNIX_EPOCH + Duration::new(3, 499_999_900)),
            nlink: 1,
            id: Some(FileId { dev: 7, ino: 9 }),
            ..Stat::default()
        };
        assert!(
            written("links 1\rname 7:9\rat /etc/a")
                .unwrap()
                .unwrap()
                .is(&stat)
        );
        let replaced = written("links 0\nname 7:8\nat /etc/a").unwrap().unwrap();
        assert!(replaced.is(&stat), "a later writer replaced it");
        let seconds = SavedAsRoot::read("7:9,1,5,3").unwrap();
        assert!(seconds.is(&stat), "a Perl that tells whole seconds");
        stat.mtime = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(4));
        assert!(!replaced.is(&stat) && !seconds.is(&stat), "written to since");
        for (name, removed) in [("7:8", false), ("-", false), ("", true)] {
            let err = written(&format!("links 1\nname {name}\nat /etc/a")).unwrap_err();
            let expected = Astray::new(path, Some(PathBuf::from("/etc/a")), removed);
            assert_eq!(Astray::of(&err), Some(&expected));
        }
        assert_eq!(saved_file(path, b"").unwrap(), None, "no revision reported");
    }
}
