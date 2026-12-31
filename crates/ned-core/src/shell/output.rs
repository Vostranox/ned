// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Infer the directory of relative diagnostics without executing the command.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ned_platform::env::shell::program_name;
use ned_platform::fs::ssh;
use ned_platform::remote::names;

use crate::project::root::normalize;

type Environment<'a> = &'a [(OsString, OsString)];

#[derive(Clone, Copy)]
enum Expansion<'a> {
    /// Recognize words without substituting a value for an unknown variable.
    Syntax,
    Job(Environment<'a>),
    Terminal,
}

/// Skip a leading `cd` and variable assignments to find the program's base name.
pub fn first_word(command: &str) -> &str {
    after_cd(command)
        .split_whitespace()
        .find(|word| !is_assignment(word))
        .map(|word| word.rsplit(['/', '\\']).next().unwrap_or(word))
        .filter(|word| !word.is_empty())
        .unwrap_or("compile")
}

fn body(command: &str) -> &str {
    let command = command.trim();
    command
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .filter(|s| !s.contains(['(', ')']))
        .unwrap_or(command)
}

pub fn after_cd(command: &str) -> &str {
    let mut rest = body(command);
    while let Some(cd) = leading_cd(rest, Expansion::Syntax) {
        rest = cd.rest;
    }
    rest
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

struct LeadingCd<'a> {
    target: PathBuf,
    glob: bool,
    rest: &'a str,
}

const SEPARATORS: [char; 3] = [';', '&', '\n'];
const GLOB_CHARS: [char; 3] = ['*', '?', '['];

/// A backslash before ordinary text stays in double quotes and in native paths such as `..\src`.
fn escapes(next: char, double: bool) -> bool {
    if double {
        return matches!(next, '"' | '\\' | '$' | '`' | '\n');
    }
    !ned_platform::path::Style::HOST.is_separator('\\')
        || next.is_whitespace()
        || SEPARATORS.contains(&next)
        || GLOB_CHARS.contains(&next)
        || matches!(next, '"' | '\'' | '$' | '`')
}

/// After the drive switch, cmd takes a single path up to the command separator.
/// Backslashes, dollar signs and brackets are literal even outside double quotes.
fn cmd_cd(operand: &str) -> Option<LeadingCd<'_>> {
    let mut chars = operand.chars();
    let mut quoted = false;
    let mut path = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '^' if !quoted => path.push(chars.next()?),
            '&' | '\n' if !quoted => {
                return Some(LeadingCd {
                    target: PathBuf::from(path.trim_end_matches([' ', '\t', '\r'])),
                    glob: false,
                    rest: chars.as_str().trim_start_matches('&'),
                });
            }
            _ => path.push(c),
        }
    }
    None
}

/// Quotes and backslashes in a variable's value must not affect parsing of the remaining word.
fn leading_cd<'a>(command: &'a str, env: Expansion<'_>) -> Option<LeadingCd<'a>> {
    let after = command.trim_start().strip_prefix("cd")?;
    let start = after.trim_start_matches([' ', '\t']);
    if !start.starts_with(SEPARATORS) && start.len() == after.len() {
        return None;
    }
    // cmd.exe's /d switch needs another word. In `cd /d && make`, /d is the directory.
    if let Some(("/d" | "/D", tail)) = start.split_once([' ', '\t']) {
        let operand = tail.trim_start_matches([' ', '\t']);
        if !operand.is_empty() && !operand.starts_with(SEPARATORS) {
            return cmd_cd(operand);
        }
    }
    let (start, options_done) = match start.strip_prefix("--") {
        Some(tail) if tail.starts_with([' ', '\t']) || tail.starts_with(SEPARATORS) => {
            (tail.trim_start_matches([' ', '\t']), true)
        }
        _ => (start, false),
    };
    let bare = start.starts_with(SEPARATORS);
    let (word, glob, rest) = shell_word(start, env)?;
    if !rest.starts_with(SEPARATORS) || (!options_done && word.starts_with('-')) {
        return None;
    }
    Some(LeadingCd {
        target: if bare { home(env) } else { PathBuf::from(word) },
        glob,
        rest: rest.trim_start_matches(SEPARATORS),
    })
}

fn shell_word<'a>(start: &'a str, env: Expansion<'_>) -> Option<(String, bool, &'a str)> {
    let mut rest = start;
    let mut word = String::new();
    let mut double = false;
    let mut glob = false;
    while let Some(c) = rest.chars().next() {
        if !double && (c.is_whitespace() || SEPARATORS.contains(&c) || c == '|') {
            break;
        }
        rest = &rest[c.len_utf8()..];
        match c {
            '\'' if !double => {
                let (literal, tail) = rest.split_once('\'')?;
                word.push_str(literal);
                rest = tail;
            }
            '"' => double = !double,
            // The ampersand in a descriptor redirection does not start a command.
            '>' | '<' if !double && rest.starts_with('&') => {
                word.push(c);
                word.push('&');
                rest = &rest[1..];
            }
            '\\' => {
                let next = rest.chars().next()?;
                if !escapes(next, double) {
                    word.push('\\');
                    continue;
                }
                rest = &rest[next.len_utf8()..];
                if next != '\n' {
                    word.push(next);
                }
            }
            '`' => return None,
            '$' if !matches!(env, Expansion::Syntax) => {
                let Expansion::Job(vars) = env else { return None };
                let at = word.len();
                rest = expand_variable(rest, vars, &mut word)?;
                glob |= !double && is_glob(&word[at..]);
            }
            _ => {
                glob |= !double && GLOB_CHARS.contains(&c);
                word.push(c);
            }
        }
    }
    if double {
        return None;
    }
    if start.starts_with('~')
        && let Ok(path) = Path::new(&word).strip_prefix("~")
    {
        word = home(env).join(path).to_string_lossy().into_owned();
    }
    Some((
        word,
        glob,
        rest.trim_start_matches(|c: char| c != '\n' && c.is_whitespace()),
    ))
}

pub fn starts_with_cd(command: &str) -> bool {
    leading_cd(body(command), Expansion::Syntax).is_some()
}

pub fn changes_directory(command: &str) -> bool {
    starts_with_cd(command) || make_args(body(command)).is_some()
}

pub fn cd_target(command: &str, dir: &Path, env: Environment<'_>) -> Option<PathBuf> {
    output_dir(command, dir, Expansion::Job(env))
}

/// A command printed in a terminal has no trustworthy environment. Keep the
/// shell's directory for anything we cannot resolve on that host.
pub fn terminal_dir(command: &str, dir: &Path) -> PathBuf {
    output_dir(command, dir, Expansion::Terminal)
        .filter(|path| names::stays_on_host(path, dir))
        .unwrap_or_else(|| dir.to_owned())
}

fn output_dir(command: &str, dir: &Path, env: Expansion<'_>) -> Option<PathBuf> {
    let mut rest = body(command);
    let mut changed = None;
    while let Some(cd) = leading_cd(rest, env) {
        if cd.glob && (matches!(env, Expansion::Terminal) || changed.is_some() || starts_with_cd(cd.rest)) {
            return changed;
        }
        changed = Some(resolve(changed.as_deref().unwrap_or(dir), &cd.target, env)?);
        rest = cd.rest;
    }
    make_args(rest)
        .and_then(|args| quiet_make(args, changed.as_deref().unwrap_or(dir), env))
        .or(changed)
}

/// Only a single leading cd can be expanded asynchronously before a build.
pub fn cd_glob(command: &str, dir: &Path, env: Environment<'_>) -> Option<PathBuf> {
    let env = Expansion::Job(env);
    let cd = leading_cd(body(command), env)?;
    if !cd.glob || starts_with_cd(cd.rest) {
        return None;
    }
    resolve(dir, &cd.target, env)
}

fn make_args(command: &str) -> Option<&str> {
    let mut rest = command.trim_start();
    loop {
        let (word, tail) = rest.split_once([' ', '\t'])?;
        if word.contains(SEPARATORS) {
            return None;
        }
        rest = tail.trim_start_matches([' ', '\t']);
        if !is_assignment(word) {
            return matches!(program_name(word), "make" | "gmake" | "mingw32-make").then_some(rest);
        }
    }
}

/// Ordinarily make reports directory changes itself, including nested builds.
/// Only apply its arguments when those messages have been suppressed.
fn quiet_make(mut args: &str, dir: &Path, env: Expansion<'_>) -> Option<PathBuf> {
    let mut quiet = false;
    let mut changed = None;
    let mut options = true;
    while !args.is_empty() && !args.starts_with(SEPARATORS) && !args.starts_with('|') {
        let (word, glob, tail) = shell_word(args, env)?;
        args = tail;
        if !options {
            continue;
        }
        let mut target = None;
        match word.as_str() {
            "--" => options = false,
            "--silent" | "--quiet" | "--no-print-directory" => quiet = true,
            "--directory" => target = Some(""),
            long if long.starts_with("--") => target = long.strip_prefix("--directory="),
            short if short.starts_with('-') => {
                for (i, flag) in short.char_indices().skip(1) {
                    match flag {
                        's' => quiet = true,
                        'C' => {
                            target = Some(&short[i + 1..]);
                            break;
                        }
                        // The rest of this word can be an option argument.
                        'f' | 'I' | 'o' | 'W' | 'j' | 'l' | 'O' | 'E' => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        let Some(target) = target else { continue };
        let (target, glob) = if target.is_empty() {
            let (path, glob, rest) = shell_word(args, env)?;
            args = rest;
            (path, glob)
        } else {
            (target.to_owned(), glob)
        };
        if target.is_empty() || glob {
            return None;
        }
        changed = Some(resolve(
            changed.as_deref().unwrap_or(dir),
            Path::new(&target),
            env,
        )?);
    }
    // The shell stays in its own directory after make. There is no output
    // boundary to distinguish make's diagnostics from a later program's.
    if quiet && args.trim_start_matches(SEPARATORS).trim().is_empty() {
        changed
    } else {
        None
    }
}

pub fn is_glob(s: &str) -> bool {
    s.contains(GLOB_CHARS)
}

/// Resolve `.` and `..` on the host where the command runs.
fn resolve(dir: &Path, target: &Path, env: Expansion<'_>) -> Option<PathBuf> {
    if (target.starts_with("~") || ned_platform::path::is_posix_absolute(target))
        && let Some(host) = ssh::RemoteName::parse(dir)
    {
        return Some(normalize(&host.with_path(target).to_path()));
    }
    if matches!(env, Expansion::Terminal)
        && let Ok(rest) = target.strip_prefix("~")
    {
        return Some(normalize(&ned_platform::dirs::home()?.join(rest)));
    }
    Some(normalize(&names::join_reported(dir, target)))
}

fn home(env: Expansion<'_>) -> PathBuf {
    match env {
        Expansion::Job(vars) => {
            ned_proc::env::var(vars, "HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
        }
        Expansion::Syntax | Expansion::Terminal => PathBuf::from("~"),
    }
}

/// Unset variables give empty text and `$$` gives a dollar.
fn expand_variable<'a>(after: &'a str, env: &[(OsString, OsString)], out: &mut String) -> Option<&'a str> {
    if let Some(rest) = after.strip_prefix('$') {
        out.push('$');
        return Some(rest);
    }
    if after.starts_with('(') {
        return None;
    }
    let end = |s: &str| {
        s.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(s.len())
    };
    let (name, rest) = if let Some(braced) = after.strip_prefix('{') {
        let (name, rest) = braced.split_once('}')?;
        if name.is_empty() || end(name) != name.len() {
            return None;
        }
        (name, rest)
    } else {
        after.split_at(end(after))
    };
    if name.is_empty() {
        out.push('$');
    } else if let Some(value) = ned_proc::env::var(env, name) {
        out.push_str(&value.to_string_lossy());
    }
    Some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_follows_the_chain_but_stops_at_an_unknown_directory() {
        let dir = Path::new("/work");
        for command in ["cd build && cd src; gcc", "(cd build && cd src && gcc)"] {
            assert_eq!(cd_target(command, dir, &env()), Some(dir.join("build/src")));
            assert_eq!(terminal_dir(command, dir), dir.join("build/src"));
            assert_eq!(first_word(command), "gcc");
        }
        assert_eq!(cd_target("cd - && make", dir, &env()), None);
        assert_eq!(
            cd_target("cd -- -src && make", dir, &env()),
            Some(dir.join("-src"))
        );
        assert_eq!(
            cd_target("cd build && cd src-*; make", dir, &env()),
            Some(dir.join("build"))
        );
        assert_eq!(cd_glob("cd build-* && cd src; make", dir, &env()), None);
        for command in ["cd $BUILD/sub && make", "cd build-* && make", "cd - && make"] {
            assert_eq!(terminal_dir(command, dir), dir);
        }
        let mut hosts = vec!["/ssh:h:"];
        if ssh::method(ned_platform::remote::wsl::WSL).is_some() {
            hosts.push("/wsl:Debian:");
        }
        for prefix in hosts {
            let remote = PathBuf::from(format!("{prefix}/app"));
            assert_eq!(
                terminal_dir("cd ~/dir && make", &remote),
                PathBuf::from(format!("{prefix}~/dir"))
            );
        }
    }

    #[test]
    fn only_make_without_directory_reports_needs_its_arguments() {
        let dir = Path::new("/work");
        for command in [
            "make -ks -C build -Csrc",
            "gmake --quiet --directory=build --directory src",
            "mingw32-make -C 'build/src' --no-print-directory",
            "(cd build && make -Csrc --silent)",
            "make -s -C build/src -- 'foo && bar';",
            "make -s -C build/src 2>&1",
        ] {
            assert_eq!(cd_target(command, dir, &env()), Some(dir.join("build/src")));
            assert_eq!(terminal_dir(command, dir), dir.join("build/src"));
        }
        for command in [
            "make -C src",
            "make -C src -f scripts",
            "make -C src; other -s",
            "make -s -C src && cc -c main.c",
            "make -s -C src 2>&1 && cc -c main.c",
            "make -s -C src -- all; cc -c main.c",
            "make -s -C src | other",
            "make -s -C src\ncc -c main.c",
            "echo make -s -C src",
        ] {
            assert_eq!(cd_target(command, dir, &env()), None);
            assert_eq!(terminal_dir(command, dir), dir);
        }
        let command = "cd build && make -s -C lib && cc -c main.c";
        assert_eq!(cd_target(command, dir, &env()), Some(dir.join("build")));
        assert_eq!(terminal_dir(command, dir), dir.join("build"));
    }

    fn env() -> Vec<(OsString, OsString)> {
        vec![
            (OsString::from("HOME"), OsString::from("/home/u")),
            (OsString::from("SUBDIR"), OsString::from("sub")),
        ]
    }

    #[test]
    fn a_leading_cd_moves_the_output_directory() {
        let dir = Path::new("/work/proj");
        let env = env();
        assert_eq!(
            cd_target("cd sub && make", dir, &env),
            Some(PathBuf::from("/work/proj/sub"))
        );
        assert_eq!(
            cd_target("  cd ../other; make", dir, &env),
            Some(PathBuf::from("/work/other"))
        );
        assert_eq!(cd_target("cd '/a b'; ls", dir, &env), Some(PathBuf::from("/a b")));
        assert_eq!(
            cd_target(r#"cd "x\"y"; ls"#, dir, &env),
            Some(PathBuf::from("/work/proj/x\"y"))
        );
        assert_eq!(cd_target("cd;ls", dir, &env), Some(PathBuf::from("/home/u")));
        assert_eq!(
            cd_target("cd ~/src; ls", dir, &env),
            Some(PathBuf::from("/home/u/src"))
        );
        for command in ["cd '中;src'; make", r#"cd "中;src" && make"#] {
            assert_eq!(cd_target(command, dir, &env), Some(dir.join("中;src")));
            assert_eq!(first_word(command), "make");
        }
        for broken in ["cd '中; make", "cd \"中& make"] {
            assert_eq!(cd_target(broken, dir, &env), None);
        }
        assert_eq!(cd_target("make -k", dir, &env), None);
        assert_eq!(cd_target("cdx; make", dir, &env), None);
    }

    #[test]
    fn cd_drive_switch_needs_a_directory_operand() {
        let dir = Path::new("/work/proj");
        let env = env();
        for (command, target) in [
            ("cd /d tests && cl", "tests"),
            (r#"cd /D  "C:\dev\App (2)" && cl"#, r"C:\dev\App (2)"),
            (r"cd /d C:\dev\build[1]\$SUBDIR && cl", r"C:\dev\build[1]\$SUBDIR"),
            (r#"cd /d "a & b\$SUBDIR" && cl"#, r"a & b\$SUBDIR"),
            ("cd /d ~/Jane's build && cl", "~/Jane's build"),
            ("cd /d && cl", "/d"),
            ("cd /dev && cl", "/dev"),
        ] {
            assert_eq!(cd_target(command, dir, &env), Some(dir.join(target)));
            assert_eq!(cd_glob(command, dir, &env), None);
            assert_eq!(first_word(command), "cl");
        }
    }

    #[test]
    fn variables_come_from_the_jobs_environment() {
        let env = env();
        let dir = Path::new("/work/proj");
        for (word, target) in [
            ("$SUBDIR", "sub"),
            ("${SUBDIR}x", "subx"),
            ("a$$b", "a$b"),
            ("no$", "no$"),
            ("$UNSET/x", "/x"),
        ] {
            assert_eq!(
                cd_target(&format!("cd {word}; make"), dir, &env),
                Some(dir.join(target))
            );
        }
        let entries = [
            ("DIR".into(), "a".into()),
            ("DIR".into(), "b".into()),
            ("dir".into(), "c".into()),
        ];
        let last = if ned_platform::RUNNING_ON_WINDOWS {
            "c"
        } else {
            "b"
        };
        assert_eq!(cd_target("cd $DIR; make", dir, &entries), Some(dir.join(last)));
    }

    #[test]
    fn only_bare_words_glob() {
        let env = env();
        let dir = Path::new("/work/proj");
        assert_eq!(
            cd_glob("cd build-*; make", dir, &env),
            Some(PathBuf::from("/work/proj/build-*"))
        );
        assert_eq!(cd_glob("cd 'build-*'; make", dir, &env), None);
        assert_eq!(cd_glob(r"cd build-\*; make", dir, &env), None);
        let pattern = [("BUILD".into(), "build-*".into())];
        assert_eq!(cd_glob(r#"cd "$BUILD"; make"#, dir, &pattern), None);
        assert_eq!(
            cd_glob("cd $BUILD; make", dir, &pattern),
            Some(dir.join("build-*"))
        );
        assert_eq!(cd_glob("cd build; make", dir, &env), None);
        assert_eq!(cd_glob("make *", dir, &env), None);
    }
}
