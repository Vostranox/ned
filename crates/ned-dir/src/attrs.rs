// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::LocalBoxFuture;
use ned_base::{CancelToken, CpuPool, Prio};
use ned_complete::session::{self, Choice, SessionSpec};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, Category};
use ned_core::command::{Args, CmdResult, Invocation, StaticPlace};
use ned_core::prompt::{Asker, ask_text_with_suggestion};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_platform::fs::ops::{HAS_TOUCH, set_file_time};
use ned_platform::fs::{Attributes, ModeBits, Vfs};
use ned_platform::time::{civil_from_days, days_from_civil};
use ned_platform::users;
use ned_proc::{
    Capture, ChildContext, EnvPolicy, ExitStatus, JobIo, JobSpec, Jobs, KillPolicy, Owner, Session,
};

use crate::buffer;
use crate::listing_format::Stamp;
use crate::marks;
use crate::ops::{self, Item, Kind, Op};

const OUTPUT_LIMIT: usize = 64 << 10;

#[derive(Clone)]
pub(crate) struct Tools {
    pub vfs: Arc<dyn Vfs>,
    pub hosts: Option<Arc<ned_platform::fs::ssh::SshVfs>>,
    pub jobs: Jobs,
    pub env: Arc<EnvPolicy>,
    pub cpu: CpuPool,
    pub cancel: CancelToken,
}

impl Tools {
    pub(crate) fn of(core: &AsyncCx, cancel: &CancelToken) -> Tools {
        let services = core.services();
        Tools {
            vfs: Arc::clone(&services.vfs),
            hosts: core
                .read(|r| ned_core::files::remote::hosts(r.editor()).cloned())
                .ok()
                .flatten(),
            jobs: services.jobs.clone(),
            env: Arc::clone(&services.env),
            cpu: services.cpu.clone(),
            cancel: cancel.clone(),
        }
    }

    pub(crate) async fn run(&self, program: &str, args: Vec<OsString>, dir: &Path) -> io::Result<()> {
        self.run_with_input(program, args, dir, None).await
    }

    pub(crate) async fn set_modified(&self, path: &Path, time: SystemTime) -> io::Result<()> {
        if ned_platform::fs::ssh::is_remote(path) {
            let home = crate::jobs::home(self.hosts.as_deref(), path);
            let file = crate::jobs::operand(path, home.as_deref())?;
            let stamp = touch_digits(ned_platform::time::unix_seconds(time));
            let dir = ned_platform::fs::ssh::parent(path).ok_or(io::ErrorKind::InvalidInput)?;
            let mut args = vec!["TZ=UTC0".into(), "touch".into(), "-mhct".into(), stamp.into()];
            args.push(file);
            return self.run("env", args, &dir).await;
        }
        let file = path.to_owned();
        self.cpu
            .run(Prio::Io, self.cancel.clone(), move |_| {
                ned_platform::fs::ops::set_modified(&file, time)
            })
            .await
            .map_err(|_| io::ErrorKind::Interrupted)?
    }

    pub(crate) async fn run_with_input(
        &self,
        program: &str,
        args: Vec<OsString>,
        dir: &Path,
        input: Option<ned_platform::fs::Bytes>,
    ) -> io::Result<()> {
        self.run_program(program, self.env.program(program.as_ref()), args, dir, input)
            .await
    }

    pub(crate) async fn run_program(
        &self,
        label: &str,
        program: OsString,
        args: Vec<OsString>,
        dir: &Path,
        input: Option<ned_platform::fs::Bytes>,
    ) -> io::Result<()> {
        let spec = JobSpec {
            program,
            args,
            cwd: dir.to_path_buf(),
            context: ChildContext::Job,
            extra_env: Vec::new(),
            io: JobIo::Pipes {
                stdin: input.is_some(),
                stdout: Capture::Collect { limit: OUTPUT_LIMIT },
                stderr: Capture::MergeIntoStdout,
            },
            input,
            label: label.to_owned(),
            session: Session::Group,
            owner: Owner::Feature("dir"),
            kill: KillPolicy::immediate(),
            cancel: self.cancel.clone(),
            query_on_exit: false,
        };
        let finished = self.jobs.run(spec).await.map_err(|err| match err {
            ned_proc::JobError::Cancelled => io::Error::from(io::ErrorKind::Interrupted),
            err => io::Error::other(err),
        })?;
        match finished.exit.status {
            ExitStatus::Code(0) => Ok(()),
            status => {
                let output = String::from_utf8_lossy(&finished.stdout);
                let said = output.trim();
                Err(io::Error::other(if said.is_empty() {
                    format!("{label} failed ({status:?})")
                } else {
                    said.lines().last().unwrap_or(said).to_owned()
                }))
            }
        }
    }
}

/// The permission bits for each class (user, group, others), including its special bit.
const WHO_BITS: [u32; 3] = [0o4700, 0o2070, 0o1007];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Clause {
    /// Bit 0 is user, 1 group, 2 others. Zero means no class was specified (`+x`).
    who: u8,
    actions: Vec<(char, Perms)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Perms {
    Letters(String),
    /// Another class's bits (`g=u`), by its index.
    Copy(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModeSpec {
    Octal { op: Option<char>, bits: u32 },
    Symbolic(Vec<ModeClause>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeClause(Clause);

impl ModeSpec {
    pub fn parse(text: &str) -> Result<ModeSpec, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("No file mode specified".to_owned());
        }
        let (op, digits) = match text.as_bytes()[0] {
            op @ (b'+' | b'-' | b'=') => (Some(char::from(op)), &text[1..]),
            _ => ((text.len() >= 5).then_some('='), text),
        };
        if !digits.is_empty() && digits.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return u32::from_str_radix(digits, 8)
                .ok()
                .filter(|m| *m <= 0o7777)
                .map(|bits| ModeSpec::Octal { op, bits })
                .ok_or_else(|| format!("Invalid mode: {text}"));
        }
        text.split(',')
            .map(|clause| parse_clause(clause).map(ModeClause))
            .collect::<Result<Vec<_>, _>>()
            .map(ModeSpec::Symbolic)
            .map_err(|()| format!("Invalid mode: {text}"))
    }

    pub fn apply(&self, mode: u32, is_dir: bool, umask: u32) -> u32 {
        match self {
            ModeSpec::Octal { op, bits } => match op {
                Some('+') => mode | bits,
                Some('-') => mode & !bits,
                // A short octal mode leaves directory set-ID bits implicit.
                None if is_dir => (mode & !0o1777) | bits,
                _ => (mode & !0o7777) | bits,
            },
            ModeSpec::Symbolic(clauses) => clauses
                .iter()
                .fold(mode, |mode, clause| apply_clause(&clause.0, mode, is_dir, umask)),
        }
    }
}

/// Reads one clause: `[ugoa]*` then one or more `[-+=]` actions with `[rwxXst]*` or one of `ugo`.
fn parse_clause(text: &str) -> Result<Clause, ()> {
    let mut chars = text.chars().peekable();
    let mut who = 0u8;
    while let Some(&c) = chars.peek() {
        who |= match c {
            'u' => 1,
            'g' => 2,
            'o' => 4,
            'a' => 7,
            _ => break,
        };
        chars.next();
    }
    let mut actions = Vec::new();
    while let Some(op) = chars.next() {
        if !matches!(op, '+' | '-' | '=') {
            return Err(());
        }
        let mut letters = String::new();
        let mut copy = None;
        while let Some(&c) = chars.peek() {
            match c {
                'r' | 'w' | 'x' | 'X' | 's' | 't' if copy.is_none() => letters.push(c),
                'u' | 'g' | 'o' if letters.is_empty() && copy.is_none() => {
                    copy = Some(usize::from(c == 'g') + 2 * usize::from(c == 'o'));
                }
                _ => break,
            }
            chars.next();
        }
        actions.push((op, copy.map_or(Perms::Letters(letters), Perms::Copy)));
    }
    if actions.is_empty() {
        return Err(());
    }
    Ok(Clause { who, actions })
}

fn class_bits(perms: &Perms, class: usize, mode: u32, is_dir: bool) -> u32 {
    let shift = 6 - 3 * class as u32;
    match perms {
        Perms::Copy(from) => ((mode >> (6 - 3 * *from as u32)) & 0o7) << shift,
        Perms::Letters(letters) => letters.chars().fold(0, |bits, c| {
            bits | match c {
                'r' => 0o4 << shift,
                'w' => 0o2 << shift,
                'x' => 0o1 << shift,
                'X' if is_dir || mode & 0o111 != 0 => 0o1 << shift,
                's' if class == 0 => 0o4000,
                's' if class == 1 => 0o2000,
                't' if class == 2 => 0o1000,
                _ => 0,
            }
        }),
    }
}

/// With no class specified, `umask` applies only to ordinary permission bits.
fn who_mask(clause: &Clause, umask: u32) -> u32 {
    if clause.who == 0 {
        return 0o7000 | (0o777 & !umask);
    }
    (0..3)
        .filter(|class| clause.who & (1 << class) != 0)
        .fold(0, |mask, class| mask | WHO_BITS[class])
}

/// Each action reads the mode left by the previous action, even within one clause.
fn apply_clause(clause: &Clause, mode: u32, is_dir: bool, umask: u32) -> u32 {
    let mask = who_mask(clause, umask);
    clause.actions.iter().fold(mode, |mode, (op, perms)| {
        let bits = (0..3).fold(0, |bits, class| bits | class_bits(perms, class, mode, is_dir)) & mask;
        match op {
            '+' => mode | bits,
            '-' => mode & !bits,
            // The umask limits what '=' grants, never what it clears.
            _ => {
                let clear = who_mask(clause, 0) & if is_dir { 0o1777 } else { 0o7777 };
                (mode & !clear) | bits
            }
        }
    })
}

pub fn symbolic(mode: u32) -> String {
    let class = |shift: u32| {
        let bits = mode >> shift;
        let mut s = String::new();
        for (bit, c) in [(0o4, 'r'), (0o2, 'w'), (0o1, 'x')] {
            if bits & bit != 0 {
                s.push(c);
            }
        }
        let (bit, special) = match shift {
            6 => (0o4000, 's'),
            3 => (0o2000, 's'),
            _ => (0o1000, 't'),
        };
        if mode & bit != 0 {
            s.push(special);
        }
        s
    };
    format!("u={},g={},o={}", class(6), class(3), class(0))
}

/// Only the owner's write bit is stored. Execute depends on file type. All classes mirror the owner.
fn read_only_kept(new: u32, old: u32) -> u32 {
    let owner = 0o400 | (new & 0o200) | (old & 0o100);
    owner | (owner >> 3) | (owner >> 6)
}

/// The permission bits read from disk and the mode passed to the successful write.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModeChange {
    before: u32,
    after: u32,
}

pub(crate) fn mode_message(vfs: &dyn Vfs, op: &Op, modes: &[ModeChange]) -> Option<String> {
    let kept_only = |item: &Item| vfs.attributes(&item.from).modes == ModeBits::ReadOnly;
    let first = op.items.iter().find(|item| kept_only(item))?;
    let attrs = vfs.attributes(&first.from);
    let names: Vec<_> = op
        .items
        .iter()
        .map(|item| item.from.file_name().unwrap_or_default().to_string_lossy())
        .collect();
    let mut kept = Vec::new();
    let mut others = Vec::new();
    for ((item, change), name) in op.items.iter().zip(modes).zip(&names) {
        if kept_only(item) {
            kept.push((name.as_ref(), *change));
        } else {
            others.push(name.as_ref());
        }
    }
    Some(read_only_message(attrs, &kept, &others))
}

fn read_only_message(attrs: Attributes, files: &[(&str, ModeChange)], others: &[&str]) -> String {
    let mut read_only = Vec::new();
    let mut writable = Vec::new();
    let mut lost = false;
    for &(
        name,
        ModeChange {
            before: mode,
            after: new,
        },
    ) in files
    {
        // Report loss only for bits the user tried to change.
        lost |= (new ^ read_only_kept(new, mode)) & (new ^ mode) != 0;
        if new & 0o200 == 0 {
            read_only.push(name);
        } else {
            writable.push(name);
        }
    }
    let named = |names: &[&str]| match names {
        [one] => (*one).to_owned(),
        many => format!("{} files", many.len()),
    };
    let mut parts = Vec::new();
    if !read_only.is_empty() {
        parts.push(format!("{}: now read-only", named(&read_only)));
    }
    if !writable.is_empty() {
        parts.push(format!("{}: now writable", named(&writable)));
    }
    let mut message = parts.join("; ");
    if lost {
        message.push_str(&format!(
            " ({} keeps only read-only; x comes from the file type)",
            attrs.system
        ));
    }
    if !others.is_empty() {
        message.push_str(&format!("; changed the mode of {}", named(others)));
    }
    message
}

fn owners_elsewhere(what: What, attrs: Attributes) -> String {
    match what {
        What::Group => format!(
            "{} files have no group to change (their permissions are in the file's Security settings)",
            attrs.system
        ),
        _ => format!(
            "{} changes a file's owner in its Security settings, not here",
            attrs.system
        ),
    }
}

fn touch_stamp(stamp: &Stamp) -> String {
    touch_digits(stamp.secs + local_offset(stamp.secs))
}

pub(crate) fn touch_digits(t: i64) -> String {
    let (secs, (y, m, d)) = (t.rem_euclid(86_400), civil_from_days(t.div_euclid(86_400)));
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}.{:02}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

#[derive(Clone, Copy)]
enum What {
    Mode,
    Group,
    Owner,
    Timestamp,
}

impl What {
    fn kind(self) -> Kind {
        match self {
            What::Mode => Kind::Chmod,
            What::Group => Kind::Chgrp,
            What::Owner => Kind::Chown,
            What::Timestamp => Kind::Touch,
        }
    }

    fn prompt(self, files: &str) -> String {
        match self {
            What::Mode => format!("Change mode of {files} to: "),
            What::Group => format!("Change Group of {files} to: "),
            What::Owner => format!("Change Owner of {files} to: "),
            What::Timestamp => format!("Change Timestamp of {files} to (default now): "),
        }
    }

    fn attribute(self) -> &'static str {
        match self {
            What::Mode => "Mode",
            What::Group => "Group",
            What::Owner => "Owner",
            What::Timestamp => "Timestamp",
        }
    }

    fn history(self) -> &'static str {
        match self {
            What::Mode => "dired-chmod",
            What::Group => "dired-chgrp",
            What::Owner => "dired-chown",
            What::Timestamp => "dired-touch",
        }
    }
}

fn id_text(name: Option<&str>, id: Option<u32>) -> String {
    name.map(str::to_owned)
        .or_else(|| id.map(|id| id.to_string()))
        .unwrap_or_default()
}

/// The default comes from the file at point, even when other files are marked.
async fn change(core: AsyncCx, inv: Invocation, what: What) -> CmdResult {
    let (buf, files, at_point) = core.update(|cx| {
        let (buf, files) = marks::chosen(cx, &inv)?;
        let (_, at) = buffer::here(cx, &inv)?;
        let at_point = buffer::entry_at(cx.editor(), buf, at)
            .map(|(_, tag)| Arc::clone(&tag.entry))
            .filter(|e| !e.is_dots());
        Ok::<_, CmdError>((buf, files, at_point))
    })??;
    let shown = ops::describe(&files);
    let vfs = Arc::clone(&core.services().vfs);
    // A file list can span hosts.
    let each: Vec<Attributes> = files.iter().map(|f| vfs.attributes(&f.path)).collect();
    if matches!(what, What::Group | What::Owner)
        && let Some(without) = each.iter().find(|a| !a.owners)
    {
        return Err(CmdError::user(owners_elsewhere(what, *without)));
    }
    let kept_only = |a: &Attributes| a.modes == ModeBits::ReadOnly;
    let read_only = each.iter().find(|a| kept_only(a)).copied();
    let all_read_only = read_only.is_some() && each.iter().all(kept_only);
    // chmod follows the final link. A listing may also predate a permission change.
    let current = match (what, at_point) {
        (What::Mode, Some(entry)) => {
            let activity = ned_core::redisplay::modeline::RunningActivity::begin(
                &core,
                "dir",
                format!("Reading permissions of {shown}"),
            )?;
            activity
                .wait(&inv, vfs.stat(&entry.path))
                .await?
                .map(|stat| symbolic(stat.mode))
                .unwrap_or_default()
        }
        (What::Group, Some(entry)) => id_text(entry.ls.group.as_deref(), entry.ls.gid),
        (What::Owner, Some(entry)) => id_text(entry.ls.owner.as_deref(), entry.ls.uid),
        (What::Timestamp, Some(entry)) => entry.ls.mtime.map(|t| touch_stamp(&t)).unwrap_or_default(),
        (_, None) => String::new(),
    };
    let typed = match what {
        What::Group | What::Owner => read_name(&core, &inv, what, &shown, current).await?,
        What::Mode | What::Timestamp => {
            let mut prompt = what.prompt(&shown);
            if let (What::Mode, Some(attrs), true) = (what, read_only, all_read_only) {
                prompt = format!(
                    "{} ({} keeps only read-only): ",
                    prompt.trim_end_matches(": "),
                    attrs.system
                );
            }
            ask_text_with_suggestion(&core, Asker::of(&inv), &prompt, what.history(), &current)
                .await?
                .trim()
                .to_owned()
        }
    };
    let arg = match what {
        What::Timestamp => typed,
        What::Mode => {
            ModeSpec::parse(&typed).map_err(CmdError::user)?;
            typed
        }
        What::Group | What::Owner if typed.is_empty() => {
            return Err(CmdError::user(format!("No {} specified", what.attribute())));
        }
        What::Group | What::Owner => typed,
    };
    let items = files
        .iter()
        .map(|f| Item {
            from: f.path.clone(),
            to: None,
        })
        .collect();
    let kind = what.kind();
    let label = format!(
        "{} {shown} to {}",
        kind.verb(),
        if arg.is_empty() { "now" } else { &arg }
    );
    core.update(|cx| {
        ops::enqueue(
            cx,
            Op {
                arg: Some(Arc::from(arg)),
                sources: files,
                ..Op::new(kind, items, Some(buf), label)
            },
        )
    })?;
    Ok(())
}

async fn read_name(
    core: &AsyncCx,
    inv: &Invocation,
    what: What,
    shown: &str,
    current: String,
) -> Result<String, CmdError> {
    let cpu = core.services().cpu.clone();
    let names = cpu
        .run(Prio::Io, CancelToken::detached(), move |_| match what {
            What::Group => users::group_names(),
            _ => users::user_names(),
        })
        .await
        .unwrap_or_default();
    let candidates = names.into_iter().map(Candidate::new).collect();
    let source = Rc::new(StaticSource::new(what.history(), Category::Text, candidates));
    let current = (!current.is_empty()).then(|| Arc::<str>::from(current));
    let spec = SessionSpec {
        history: Some(Arc::from(what.history())),
        future: current.iter().cloned().collect(),
        // Without a default, an empty answer must not select the first name.
        starts_unselected: current.is_none(),
        default: current,
        ..SessionSpec::new(what.prompt(shown), source)
    };
    let text = match session::pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(candidate) => candidate.text,
        Choice::Input(text) => text,
    };
    Ok(text.trim().to_owned())
}

/// The byte limit for file names in one run of `chgrp`, `chown` or `touch`.
pub(crate) const BUNCH_BYTES: usize = 10_000;

fn program(
    kind: Kind,
    arg: &str,
    items: &[Item],
    home: Option<&Path>,
) -> io::Result<(&'static str, Vec<OsString>)> {
    let (name, mut args): (&str, Vec<OsString>) = match kind {
        Kind::Chgrp => ("chgrp", vec!["--".into(), arg.into()]),
        Kind::Chown => ("chown", vec!["--".into(), arg.into()]),
        Kind::Touch if !HAS_TOUCH && !items.iter().any(|i| ned_platform::fs::ssh::is_remote(&i.from)) => {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Kind::Touch if arg.is_empty() => ("touch", vec!["--".into()]),
        Kind::Touch => ("touch", vec!["-t".into(), arg.into(), "--".into()]),
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    for item in items {
        args.push(crate::jobs::operand(&item.from, home)?);
    }
    Ok((name, args))
}

/// The queue retries failed batches one file at a time for individual errors and cancellation.
pub(crate) async fn apply_bunch(tools: &Tools, kind: Kind, arg: &str, items: &[Item]) -> io::Result<()> {
    let first = &items[0].from;
    let home = crate::jobs::home(tools.hosts.as_deref(), first);
    let (name, args) = program(kind, arg, items, home.as_deref())?;
    let dir = ned_platform::fs::ssh::parent(first).ok_or(io::ErrorKind::InvalidInput)?;
    tools.run(name, args, &dir).await
}

pub(crate) async fn change_mode(tools: &Tools, arg: &str, file: &Path) -> io::Result<ModeChange> {
    let spec = ModeSpec::parse(arg).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let stat = tools.vfs.stat(file).await?;
    let is_dir = stat.kind == ned_platform::fs::FileKind::Dir;
    let after = spec.apply(stat.mode, is_dir, ned_platform::umask()) & 0o7777;
    tools.cancel.check().map_err(|_| io::ErrorKind::Interrupted)?;
    tools.vfs.set_permissions(file, after).await?;
    Ok(ModeChange {
        before: stat.mode,
        after,
    })
}

pub(crate) async fn apply(tools: &Tools, kind: Kind, arg: &str, item: &Item) -> io::Result<()> {
    let file = &item.from;
    if kind == Kind::Touch && !HAS_TOUCH && !ned_platform::fs::ssh::is_remote(file) {
        let time = touch_time(arg)?;
        let file = file.clone();
        return tools
            .cpu
            .run(Prio::Interactive, tools.cancel.clone(), move |_| {
                set_file_time(&file, time)
            })
            .await
            .map_err(|cancelled| io::Error::new(io::ErrorKind::Interrupted, cancelled.to_string()))?;
    }
    apply_bunch(tools, kind, arg, std::slice::from_ref(item)).await
}

/// `touch -t` uses local time (`[[CC]YY]MMDDhhmm[.ss]`) with a two-digit year cutoff of 69.
fn touch_time(stamp: &str) -> io::Result<SystemTime> {
    if stamp.is_empty() {
        return Ok(SystemTime::now());
    }
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid date format '{stamp}'"),
        )
    };
    let (digits, secs) = stamp.split_once('.').unwrap_or((stamp, "00"));
    if !digits.bytes().chain(secs.bytes()).all(|b| b.is_ascii_digit()) || secs.len() != 2 {
        return Err(invalid());
    }
    let num = |s: &str| s.parse::<i64>().map_err(|_| invalid());
    let (year, rest) = match digits.len() {
        8 => (local_year()?, digits),
        10 => {
            let yy = num(&digits[..2])?;
            (if yy >= 69 { 1900 + yy } else { 2000 + yy }, &digits[2..])
        }
        12 => (num(&digits[..4])?, &digits[4..]),
        _ => return Err(invalid()),
    };
    let (month, day, hour, minute, second) = (
        num(&rest[..2])?,
        num(&rest[2..4])?,
        num(&rest[4..6])?,
        num(&rest[6..8])?,
        num(secs)?,
    );
    let days = days_from_civil(year, month, day);
    if civil_from_days(days) != (year, month, day) || hour > 23 || minute > 59 || second > 60 {
        return Err(invalid());
    }
    let local = days * 86_400 + hour * 3600 + minute * 60 + second;
    let utc = local - local_offset(local - local_offset(local));
    from_seconds(utc).ok_or_else(invalid)
}

pub(crate) fn from_seconds(utc: i64) -> Option<SystemTime> {
    let duration = std::time::Duration::from_secs(utc.unsigned_abs());
    if utc < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(duration)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(duration)
    }
}

fn local_year() -> io::Result<i64> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let secs = i64::try_from(now.as_secs()).map_err(io::Error::other)?;
    Ok(civil_from_days((secs + local_offset(secs)).div_euclid(86_400)).0)
}

/// Seconds east of UTC, or zero until the local zone is available.
fn local_offset(at: i64) -> i64 {
    ned_platform::time::local().map_or(0, |zone| i64::from(zone.offset_at(at)))
}

fn chmod(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(change(core, inv, What::Mode))
}

fn chgrp(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(change(core, inv, What::Group))
}

fn chown(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(change(core, inv, What::Owner))
}

fn touch(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(change(core, inv, What::Timestamp))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.chmod",
                "In a directory listing (`dir.open`): change the mode of the marked files (or the file at point): octal \
                 or symbolic; where the file system keeps only read-only (Windows), the owner's w sets or clears \
                 it.",
                chmod,
            ),
            (
                "dir.chgrp",
                "In a directory listing (`dir.open`): change the group of the marked files (or the file at point) with \
                 chgrp; refused where the file system has no groups to change (Windows).",
                chgrp,
            ),
            (
                "dir.chown",
                "In a directory listing (`dir.open`): change the owner of the marked files (or the file at point) with \
                 chown; refused where the file system has no owners to change (Windows).",
                chown,
            ),
            (
                "dir.touch",
                "In a directory listing (`dir.open`): change the timestamp of the marked files (or the file at point) \
                 with touch (on Windows, which has none, ned sets it itself); empty: now.",
                touch,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn under(spec: &str, from: u32, umask: u32) -> u32 {
        ModeSpec::parse(spec)
            .map(|s| s.apply(from, false, umask))
            .unwrap_or(u32::MAX)
    }

    #[test]
    fn a_clause_naming_no_class_leaves_the_umask_alone() {
        assert_eq!(
            under("+w", 0o644, 0o022),
            0o644,
            "as chmod and Emacs: not group or world writable"
        );
        assert_eq!(under("+r", 0o600, 0o077), 0o600, "nor readable under 077");
        assert_eq!(under("+x", 0o644, 0o022), 0o755);
        assert_eq!(
            under("-w", 0o666, 0o022),
            0o466,
            "the umask's bits are left as they are, as chmod leaves them"
        );
        assert_eq!(under("=r", 0o666, 0o022), 0o444);
        assert_eq!(under("=rw", 0o666, 0o022), 0o644);
        assert_eq!(
            under("a+w", 0o644, 0o022),
            0o666,
            "a named class ignores the umask"
        );
        assert_eq!(
            under("+t", 0o755, 0o077),
            0o1755,
            "the special bits stay in reach"
        );
    }

    #[test]
    fn numeric_operators_and_directory_inheritance() {
        assert_eq!(under("+111", 0o666, 0o077), 0o777);
        assert_eq!(under("-111", 0o777, 0o077), 0o666);
        assert_eq!(under("=640", 0o777, 0o077), 0o640);
        for (spec, expected) in [
            ("755", 0o2755),
            ("0755", 0o2755),
            ("g=rx", 0o2751),
            ("a=rwX", 0o2777),
            ("00755", 0o755),
            ("g-s", 0o771),
        ] {
            assert_eq!(
                ModeSpec::parse(spec).expect("mode").apply(0o2771, true, 0o022),
                expected,
                "{spec}"
            );
        }
    }

    #[test]
    fn touch_dates_must_exist_in_the_given_month_and_year() {
        for bad in [
            "202602310000",
            "2602290000",
            "210002290000",
            "04310000",
            "202611310000",
        ] {
            assert_eq!(
                touch_time(bad).expect_err(bad).kind(),
                io::ErrorKind::InvalidInput
            );
        }
        for good in ["200002290000", "2402290000", "202604300000", "202601310000"] {
            assert!(touch_time(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn remote_operands_are_paths_on_the_host() {
        let items = [Item {
            from: "/ssh:demo:/src/f".into(),
            to: None,
        }];
        for kind in [Kind::Touch, Kind::Chgrp, Kind::Chown] {
            let (_, args) = program(kind, "123", &items, None).expect("external on the remote");
            assert_eq!(args.last(), Some(&OsString::from("/src/f")));
            let relative = [Item {
                from: "/ssh:demo:src/f".into(),
                to: None,
            }];
            let (_, args) = program(kind, "123", &relative, Some(Path::new("/home/me"))).unwrap();
            assert_eq!(args.last(), Some(&OsString::from("/home/me/src/f")));
            assert!(program(kind, "123", &relative, None).is_err());
        }
    }

    /// A lossy spelling could change a different file.
    #[test]
    fn a_listed_name_with_a_backslash_changes_no_other_file() {
        let name = ned_platform::remote::names::host_path_of_bytes(b"notes\\plan");
        let items = [Item {
            from: Path::new("/ssh:demo:/src").join(name),
            to: None,
        }];
        for kind in [Kind::Touch, Kind::Chgrp, Kind::Chown] {
            let args = program(kind, "123", &items, None).map(|(_, args)| args);
            if ned_platform::RUNNING_ON_WINDOWS {
                assert_eq!(args.unwrap_err().kind(), io::ErrorKind::InvalidInput);
            } else {
                assert_eq!(args.unwrap().last(), Some(&OsString::from("/src/notes\\plan")));
            }
        }
    }

    #[test]
    fn option_terminators_protect_owner_group_and_file_names() {
        let items = ["/d/a", "/d/-b"].map(|path| Item {
            from: path.into(),
            to: None,
        });
        let shown = |kind, arg| {
            program(kind, arg, &items, None).ok().map(|(name, args)| {
                let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
                format!("{name} {}", args.join(" "))
            })
        };
        assert_eq!(
            shown(Kind::Chgrp, "staff").as_deref(),
            Some("chgrp -- staff /d/a /d/-b")
        );
        assert_eq!(
            shown(Kind::Chown, "--help").as_deref(),
            Some("chown -- --help /d/a /d/-b")
        );
        if HAS_TOUCH {
            assert_eq!(shown(Kind::Touch, "").as_deref(), Some("touch -- /d/a /d/-b"));
            assert_eq!(
                shown(Kind::Touch, "200102030405.06").as_deref(),
                Some("touch -t 200102030405.06 -- /d/a /d/-b")
            );
        } else {
            assert_eq!(shown(Kind::Touch, ""), None, "ned sets the time itself");
        }
        assert_eq!(
            shown(Kind::Chmod, "644"),
            None,
            "chmod goes through the file system"
        );
    }
}
