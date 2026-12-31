// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shell selection and quoting. Commands and terminals share the shell variable,
//! but quoting depends on the target shell, even for remote commands.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use crate::path::{Style, has_drive_prefix, is_absolute_in};

pub const COMMAND_SHELL_VAR: &str = if cfg!(windows) { "ComSpec" } else { "SHELL" };

pub const COMMAND_SHELL_FALLBACK: &str = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };

/// PowerShell 7 starts quickly and supports `&&`.
pub fn preferred_command_shell() -> Option<&'static OsStr> {
    installed(&["pwsh"])
}

pub fn preferred_terminal_shell() -> Option<&'static OsStr> {
    installed(&["pwsh", "powershell"])
}

fn installed(names: &[&'static str]) -> Option<&'static OsStr> {
    if !cfg!(windows) {
        return None;
    }
    static FOUND: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    let found = FOUND.get_or_init(|| {
        let path = std::env::var_os("PATH");
        let cwd = crate::dirs::launch_dir().unwrap_or_default();
        ["pwsh", "powershell"]
            .into_iter()
            .filter(|name| crate::proc::find_program(OsStr::new(name), path.as_deref(), &cwd).is_ok())
            .collect()
    });
    names
        .iter()
        .copied()
        .find(|name| found.contains(name))
        .map(OsStr::new)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShellKind {
    Posix,
    Fish,
    Nu,
    PowerShell,
    Pwsh,
    Cmd,
}

/// Accept both separators because the program may run on another host.
pub fn program_name(program: &str) -> &str {
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    match name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => stem,
        _ => name,
    }
}

/// Does this invocation read commands from the terminal after startup?
/// The running shell's arguments can include startup code added by ned.
pub fn interactive_shell(program: &OsStr, args: &[OsString]) -> bool {
    let name = program_name(&program.to_string_lossy())
        .trim_start_matches('-')
        .to_ascii_lowercase();
    let mut words = args.iter().map(|arg| arg.to_string_lossy());
    match name.as_str() {
        "cmd" => {
            for word in words {
                match word.as_bytes() {
                    [b'/', b'k' | b'K', ..] => return true,
                    [b'/', b'c' | b'C' | b'?', ..] => return false,
                    [b'/', ..] => {}
                    _ => return false,
                }
            }
        }
        "powershell" | "pwsh" => {
            let mut no_exit = false;
            while let Some(word) = words.next() {
                match word.to_ascii_lowercase().as_str() {
                    "-noexit" | "-noe" => no_exit = true,
                    "-noninteractive" | "-noni" => return false,
                    "-executionpolicy" | "-ep" | "-workingdirectory" | "-wd" | "-windowstyle" => {
                        if words.next().is_none() {
                            return false;
                        }
                    }
                    "-nologo" | "-nol" | "-noprofile" | "-nop" | "-login" | "-l" | "-interactive"
                    | "-sta" | "-mta" => {}
                    // A command or script owns the remaining arguments, including any -NoExit.
                    _ => return no_exit,
                }
            }
        }
        "wsl" => return wsl_shell(args).is_some(),
        shell if crate::remote::process::SHELLS.contains(&shell) => {
            while let Some(word) = words.next() {
                match word.as_ref() {
                    "--" => return words.next().is_none(),
                    "--rcfile" | "--init-file" | "--init-command" | "-O" | "-o" | "+O" | "+o" => {}
                    "-C" if shell == "fish" => {}
                    "--command" | "--commands" | "--help" | "--version" => return false,
                    s if s.starts_with("--command=") || s.starts_with("--commands=") => return false,
                    s if s.starts_with("--") || (s.starts_with('-') && !s.contains('c')) => continue,
                    _ => return false,
                }
                // The next word is an option value, such as a startup file.
                if words.next().is_none() {
                    return false;
                }
            }
        }
        _ => return false,
    }
    true
}

/// A direct WSL shell has a local working directory but reads paths in the guest.
#[derive(Default)]
pub struct WslShell {
    pub distro: Option<String>,
    pub user: Option<String>,
}

pub fn wsl_shell(args: &[OsString]) -> Option<WslShell> {
    let mut shell = WslShell::default();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.to_str()? {
            "~" => {}
            "-d" | "--distribution" => shell.distro = Some(words.next()?.to_str()?.to_owned()),
            "-u" | "--user" => shell.user = Some(words.next()?.to_str()?.to_owned()),
            "--cd" | "--shell-type" => {
                words.next()?;
            }
            _ => return None,
        }
    }
    Some(shell)
}

/// Skip assignments and PowerShell's call operator. Preserve backslashes in Windows paths.
pub fn command_program(line: &str) -> Option<&str> {
    let mut rest = line;
    loop {
        rest = rest.trim_start();
        let (word, after) = match rest.chars().next()? {
            quote @ ('"' | '\'') => {
                let body = &rest[1..];
                let end = body.find(quote).unwrap_or(body.len());
                (&body[..end], body.get(end + 1..).unwrap_or_default())
            }
            _ => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                rest.split_at(end)
            }
        };
        let quoted = rest.starts_with(['"', '\'']);
        let assignment = !quoted && word.contains('=') && !word.starts_with('-');
        if !(word == "&" || assignment) {
            return Some(word);
        }
        rest = after;
    }
}

impl ShellKind {
    /// Unknown programs use POSIX quoting.
    pub fn of(program: &OsStr) -> ShellKind {
        let program = program.to_string_lossy();
        match program_name(&program).to_ascii_lowercase().as_str() {
            "fish" => ShellKind::Fish,
            "nu" => ShellKind::Nu,
            "powershell" => ShellKind::PowerShell,
            "pwsh" => ShellKind::Pwsh,
            "cmd" => ShellKind::Cmd,
            _ => ShellKind::Posix,
        }
    }

    /// cmd's `/D` disables AutoRun commands that could change the working directory.
    pub fn command_args(self) -> &'static [&'static str] {
        match self {
            ShellKind::Posix | ShellKind::Fish | ShellKind::Nu => &["-c"],
            ShellKind::PowerShell | ShellKind::Pwsh => &["-NoProfile", "-Command"],
            ShellKind::Cmd => &["/D", "/S", "/C"],
        }
    }

    /// cmd's `/S` strips the first and last quote. Wrap the whole line to preserve quoted paths.
    pub fn line_arg(self, line: &OsStr) -> OsString {
        if self == ShellKind::Cmd {
            [OsStr::new("\""), line, OsStr::new("\"")].join(OsStr::new(""))
        } else {
            line.to_owned()
        }
    }

    pub fn is_windows(self) -> bool {
        matches!(self, ShellKind::Cmd | ShellKind::PowerShell | ShellKind::Pwsh)
    }

    /// cmd parses its own command line, so bypass Windows C runtime argument quoting.
    pub fn raw_args(self) -> bool {
        self == ShellKind::Cmd
    }

    /// PowerShell treats `’`, `‘`, `‚` and `‛` as single quotes too.
    /// Nushell has no escapes inside single quotes.
    /// In cmd, a line break ends the command even inside quotes.
    pub fn quote(self, word: &str) -> String {
        // zsh reads a word that starts with `=` as the path of the command after it.
        let expands = self == ShellKind::Posix && word.starts_with('=');
        if !word.is_empty() && !expands && word.chars().all(|c| self.literal(c)) {
            return word.to_owned();
        }
        self.quoted(word)
    }

    /// Force quotes in expression contexts such as PowerShell method arguments.
    pub fn quoted(self, word: &str) -> String {
        match self {
            ShellKind::Posix => format!("'{}'", word.replace('\'', r"'\''")),
            ShellKind::Fish => format!("'{}'", word.replace('\\', r"\\").replace('\'', r"\'")),
            ShellKind::Nu if !word.contains('\'') => format!("'{word}'"),
            ShellKind::Nu => format!("\"{}\"", word.replace('\\', r"\\").replace('"', "\\\"")),
            ShellKind::PowerShell | ShellKind::Pwsh => {
                let mut quoted = String::with_capacity(word.len() + 2);
                quoted.push('\'');
                for c in word.chars() {
                    if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
                        quoted.push(c);
                    }
                    quoted.push(c);
                }
                quoted.push('\'');
                quoted
            }
            ShellKind::Cmd => cmd_quote(word),
        }
    }

    /// PowerShell and nu need a call operator or a quoted program is just a string.
    pub fn command_word(self, program: &str) -> String {
        let quoted = self.quote(program);
        if quoted == program {
            return quoted;
        }
        match self {
            ShellKind::PowerShell | ShellKind::Pwsh => format!("& {quoted}"),
            ShellKind::Nu => format!("^{quoted}"),
            ShellKind::Posix | ShellKind::Fish | ShellKind::Cmd => quoted,
        }
    }

    /// Whether `~/'my tools/fd'` expands the home directory and stays one word.
    pub fn home_prefix(self) -> bool {
        matches!(self, ShellKind::Posix | ShellKind::Fish)
    }

    fn literal(self, c: char) -> bool {
        let others = match self {
            ShellKind::Posix => "_./=:@%+,-",
            ShellKind::Fish => "_./=:@+,-",
            ShellKind::Nu => "_./:+-",
            ShellKind::PowerShell | ShellKind::Pwsh => r"_./\:=+-",
            ShellKind::Cmd => r"_./\:+-",
        };
        c.is_ascii_alphanumeric() || others.contains(c)
    }
}

/// Extract a line a remote host can run with `sh`. Interactive sessions, scripts
/// and encoded commands cannot be forwarded this way.
pub fn windows_command_line(kind: ShellKind, args: &[OsString]) -> Option<String> {
    let rest = |from: usize| {
        args[from..]
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    };
    match kind {
        ShellKind::Cmd => {
            let at = args.iter().position(|arg| arg.eq_ignore_ascii_case("/c"))?;
            if args[..at].iter().any(|arg| arg.eq_ignore_ascii_case("/k")) {
                return None;
            }
            let stripped = args[..at].iter().any(|arg| arg.eq_ignore_ascii_case("/s"));
            let line = rest(at + 1);
            match line.strip_prefix('"').and_then(|inner| inner.strip_suffix('"')) {
                Some(inner) if stripped => Some(inner.to_owned()),
                _ => Some(line),
            }
        }
        ShellKind::PowerShell | ShellKind::Pwsh => {
            let at = args.iter().position(|arg| {
                let arg = arg.to_string_lossy().to_ascii_lowercase();
                arg.strip_prefix('-')
                    .is_some_and(|name| !name.is_empty() && "command".starts_with(name))
            })?;
            if args[..at].iter().any(|arg| arg.eq_ignore_ascii_case("-noexit")) {
                return None;
            }
            Some(rest(at + 1))
        }
        ShellKind::Posix | ShellKind::Fish | ShellKind::Nu => None,
    }
}

/// Pass the Linux path through a variable so cmd never interprets its characters.
pub const WSL_DIR_VAR: &str = "NED_WSL_DIR";

/// `wsl.exe` cannot recover the folder from cmd's mapped drive letter. PowerShell
/// starts in the share itself. Add `--cd` only to a leading `wsl` running in the
/// folder's distribution. Never change the user's choice of distribution.
pub fn wsl_line_in(
    kind: ShellKind,
    args: &[OsString],
    distro: &str,
    default: impl FnOnce() -> Option<String>,
) -> Option<Vec<OsString>> {
    if kind != ShellKind::Cmd {
        return None;
    }
    let line = windows_command_line(kind, args)?;
    let at = args.iter().position(|arg| arg.eq_ignore_ascii_case("/c"))?;
    let lead = WslLead::of(&line)?;
    if lead.own_folder || !lead.runs_in(distro, default) {
        return None;
    }
    let line = lead.with_cd(&format!("\"%{WSL_DIR_VAR}%\""));
    let mut out = args[..at].to_vec();
    // `/S` takes the outer quotes off whatever the line holds.
    out.retain(|arg| !arg.eq_ignore_ascii_case("/s"));
    out.extend([
        OsString::from("/S"),
        args[at].clone(),
        OsString::from(format!("\"{line}\"")),
    ]);
    Some(out)
}

pub(crate) fn plain_wsl(line: &str) -> bool {
    WslLead::of(line).is_some_and(|lead| lead.named.is_none())
}

pub(crate) fn cmd_needs_wsl_default(args: &[OsString]) -> bool {
    let Some(line) = windows_command_line(ShellKind::Cmd, args) else {
        return false;
    };
    WslLead::of(&line).is_some_and(|lead| lead.named.is_none() && !lead.own_folder)
}

pub fn wsl_hint(line: &str, distro: &str, default: impl FnOnce() -> Option<String>) -> Option<String> {
    if !plain_wsl(line) {
        return None;
    }
    let default = default()?;
    (!default.eq_ignore_ascii_case(distro)).then(|| {
        format!("wsl runs {default} (WSL's default); this folder is in {distro}: use wsl -d {distro}")
    })
}

struct WslLead<'a> {
    head: &'a str,
    rest: &'a str,
    named: Option<&'a str>,
    own_folder: bool,
}

impl<'a> WslLead<'a> {
    /// Skip `wsl.exe` management commands, which run outside the distribution.
    fn of(line: &'a str) -> Option<Self> {
        let trimmed = line.trim_start();
        let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let word = &trimmed[..end];
        if !word.eq_ignore_ascii_case("wsl") && !word.eq_ignore_ascii_case("wsl.exe") {
            return None;
        }
        let split = line.len() - trimmed.len() + end;
        let (head, rest) = line.split_at(split);
        let mut lead = WslLead {
            head,
            rest,
            named: None,
            own_folder: false,
        };
        let mut words = rest.split_whitespace();
        while let Some(option) = words.next() {
            match option {
                "~" => lead.own_folder = true,
                "--cd" => {
                    lead.own_folder = true;
                    words.next();
                }
                "-d" | "--distribution" => lead.named = words.next().map(|d| d.trim_matches('"')),
                "-u" | "--user" | "--shell-type" => {
                    words.next();
                }
                "-e" | "--exec" | "--" => break,
                option if option.starts_with('-') => return None,
                _ => break,
            }
        }
        Some(lead)
    }

    fn runs_in(&self, distro: &str, default: impl FnOnce() -> Option<String>) -> bool {
        match self.named {
            Some(named) => named.eq_ignore_ascii_case(distro),
            None => default().is_some_and(|default| default.eq_ignore_ascii_case(distro)),
        }
    }

    fn with_cd(&self, folder: &str) -> String {
        format!("{} --cd {folder}{}", self.head, self.rest)
    }
}

pub(crate) fn network_folder(text: &str) -> Option<String> {
    let text = text.replace('/', "\\");
    let folder = match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None if text.starts_with(r"\\?\") || text.starts_with(r"\\.\") => return None,
        None if text.starts_with(r"\\") && text.len() > 2 => text,
        None => return None,
    };
    Some(folder.trim_end_matches('\\').to_owned())
}

/// `%%cd:~,%` expands to a literal `%`.
/// Double backslashes before every quote, including the closing one, because the Windows
/// C runtime folds each pair into one backslash there.
fn cmd_quote(word: &str) -> String {
    let mut quoted = String::with_capacity(word.len() + 2);
    quoted.push('"');
    let mut backslashes = 0;
    for c in word.chars() {
        match c {
            '\\' => {
                backslashes += 1;
                quoted.push(c);
                continue;
            }
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push('"');
            }
            '%' => quoted.push_str("%%cd:~,"),
            _ => {}
        }
        backslashes = 0;
        quoted.push(c);
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes));
    quoted.push('"');
    quoted
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("a quote is not closed")]
pub struct UnclosedQuote;

/// Shell settings use POSIX quoting. Preserve separators in unquoted absolute Windows paths.
pub fn split(value: &str) -> Result<Vec<String>, UnclosedQuote> {
    let value = value.trim();
    if !cfg!(windows) {
        return shell_words::split(value).map_err(|_| UnclosedQuote);
    }
    split_windows(value, |whole| Path::new(whole).is_file())
}

fn split_windows(value: &str, names_file: impl FnOnce(&str) -> bool) -> Result<Vec<String>, UnclosedQuote> {
    // Keep accepting an unquoted drive path with spaces. A complete executable
    // name before the first space already separates the program from its arguments.
    if has_drive_prefix(value.as_bytes())
        && is_absolute_in(value, Style::Windows)
        && !value.contains(['"', '\''])
        && let Some((first, _)) = value.split_once(char::is_whitespace)
        && !first
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("exe"))
        && names_file(value)
    {
        return Ok(vec![value.to_owned()]);
    }
    let mut escaped = String::with_capacity(value.len());
    let mut quote = None;
    let mut start = 0;
    let mut path = false;
    let mut chars = value.char_indices();
    while let Some((at, c)) = chars.next() {
        if at == start {
            let word = value[at..].split([' ', '\t', '\n']).next().unwrap_or_default();
            // A doubled backslash alone can be an ordinary escaped argument.
            path = if let Some(unc) = word.strip_prefix(r"\\") {
                unc.split_once(['/', '\\'])
                    .is_some_and(|(host, share)| !host.is_empty() && !share.is_empty())
            } else {
                has_drive_prefix(word.as_bytes()) && is_absolute_in(word, Style::Windows)
            };
        }
        escaped.push(c);
        match (quote, c) {
            (None, ' ' | '\t' | '\n') => start = at + 1,
            (None, '#') if at == start => {
                for (i, c) in chars.by_ref() {
                    escaped.push(c);
                    if c == '\n' {
                        start = i + 1;
                        break;
                    }
                }
            }
            (None, '\\') if path && !chars.as_str().starts_with([' ', '\t', '\n', '"', '\'']) => {
                escaped.push('\\')
            }
            (None | Some('"'), '\\') => escaped.extend(chars.next().map(|(_, c)| c)),
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            _ => {}
        }
    }
    shell_words::split(&escaped).map_err(|_| UnclosedQuote)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_keep_their_separators_with_arguments() {
        for path in [r"C:\Tools\pwsh.exe", r"\\host\share\pwsh.exe"] {
            let line = format!("{path} -NoLogo");
            assert_eq!(
                split_windows(&line, |_| panic!("unexpected lookup")).unwrap(),
                [path, "-NoLogo"]
            );
            let line = format!(r#"{path} -NoLogo -File "C:\My Scripts\init.ps1""#);
            assert_eq!(
                split_windows(&line, |_| false).unwrap(),
                [path, "-NoLogo", "-File", r"C:\My Scripts\init.ps1"]
            );
        }
        let path = r"C:\Program Files\PowerShell\7\pwsh.exe";
        assert_eq!(split_windows(path, |_| true).unwrap(), [path]);
    }

    #[test]
    fn windows_paths_leave_shell_escapes_intact() {
        let split = |line| split_windows(line, |_| false).unwrap();
        assert_eq!(
            split(r"git commit -m fix\ typo"),
            ["git", "commit", "-m", "fix typo"]
        );
        assert_eq!(split(r"show \\literal a\bc"), ["show", r"\literal", "abc"]);
        assert_eq!(
            split(r#"C:\Tools\git.exe commit -m \"fix\ typo\" -- a\\b"#),
            [r"C:\Tools\git.exe", "commit", "-m", r#""fix typo""#, "--", r"a\b"]
        );
        assert_eq!(
            split(r"C:\Program\ Files\pwsh.exe -File D:\My\ Scripts\init.ps1"),
            [r"C:\Program Files\pwsh.exe", "-File", r"D:\My Scripts\init.ps1"]
        );
    }

    #[test]
    fn a_command_line_names_its_program_through_quotes_and_assignments() {
        for (line, program) in [
            ("cargo build", "cargo"),
            ("  RUSTFLAGS=-Dwarnings CC=cc make -k", "make"),
            (
                r#""C:\Program Files\LLVM\bin\clang.exe" -c x.c"#,
                r"C:\Program Files\LLVM\bin\clang.exe",
            ),
            (r#""C:\tools\clang.exe" -c x.c"#, r"C:\tools\clang.exe"),
            (
                r"& 'C:\Program Files\LLVM\bin\clang.exe' -c x.c",
                r"C:\Program Files\LLVM\bin\clang.exe",
            ),
            (r"C:\tools\gcc.exe -c x.c", r"C:\tools\gcc.exe"),
            ("-v=1", "-v=1"),
        ] {
            assert_eq!(command_program(line), Some(program), "{line}");
        }
        assert_eq!(command_program("  A=1 "), None);
    }

    #[test]
    fn words_are_quoted_for_each_shell() {
        use ShellKind::{Cmd, Fish, Nu, Posix, PowerShell, Pwsh};
        let table = [
            (Posix, "/usr/bin/ned-edit", "/usr/bin/ned-edit"),
            (Posix, "--resume=a1:b@c%d+e,f", "--resume=a1:b@c%d+e,f"),
            (Posix, "/opt/my apps/ned-edit", "'/opt/my apps/ned-edit'"),
            (Posix, "/o'k/ned-edit", r"'/o'\''k/ned-edit'"),
            (Posix, r"a\\b", r"'a\\b'"),
            (Posix, "", "''"),
            (Posix, "a\nb", "'a\nb'"),
            (Posix, "$HOME `x`", "'$HOME `x`'"),
            (Posix, "=ls", "'=ls'"),
            (Fish, "/usr/bin/fish", "/usr/bin/fish"),
            (Fish, "my dir", "'my dir'"),
            (Fish, "o'k", r"'o\'k'"),
            (Fish, r"a\\b", r"'a\\\\b'"),
            (Fish, "100%", "'100%'"),
            (Fish, "", "''"),
            (Nu, "src/main.rs", "src/main.rs"),
            (Nu, "my dir", "'my dir'"),
            (Nu, "o'k", "\"o'k\""),
            (Nu, "o'k \"q\" \\", r#""o'k \"q\" \\""#),
            (Nu, "", "''"),
            (PowerShell, r"C:\Users\me\src", r"C:\Users\me\src"),
            (PowerShell, "my dir", "'my dir'"),
            (PowerShell, "o'k", "'o''k'"),
            (PowerShell, "o\u{2019}k", "'o\u{2019}\u{2019}k'"),
            (PowerShell, "$env:PATH", "'$env:PATH'"),
            (PowerShell, "a,b", "'a,b'"),
            (Pwsh, "--%", "'--%'"),
            (Pwsh, "", "''"),
            (Cmd, r"C:\src\ned", r"C:\src\ned"),
            (Cmd, r"C:\Program Files\ned", r#""C:\Program Files\ned""#),
            (Cmd, "a&b|c<d>e^f(g)", r#""a&b|c<d>e^f(g)""#),
            (Cmd, r#"say "hi""#, r#""say ""hi""""#),
            (Cmd, r#"a\"b"#, r#""a\\""b""#),
            (Cmd, r"C:\my dir\", r#""C:\my dir\\""#),
            (Cmd, "%PATH%", r#""%%cd:~,%PATH%%cd:~,%""#),
            (Cmd, "a=b,c;d", r#""a=b,c;d""#),
            (Cmd, "", r#""""#),
        ];
        for (kind, word, quoted) in table {
            assert_eq!(kind.quote(word), quoted, "{kind:?} {word:?}");
        }
        assert_eq!(Pwsh.quoted(r"C:\ned.ps1"), r"'C:\ned.ps1'", "for an expression");
    }

    fn words(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_direct_wsl_shell_keeps_its_guest_for_directory_changes() {
        let guest = wsl_shell(&words(&["-u", "root", "--cd", "~", "--distribution", "Dev"]))
            .expect("an interactive WSL launch");
        assert_eq!(guest.distro.as_deref(), Some("Dev"));
        assert_eq!(guest.user.as_deref(), Some("root"));
        assert!(wsl_shell(&[]).is_some_and(|guest| guest.distro.is_none()));
    }

    #[test]
    fn startup_options_leave_a_shell_reading_commands() {
        let interactive: &[(&str, &[&str])] = &[
            ("/bin/sh", &[]),
            ("/bin/bash", &["--login"]),
            ("cmd", &["/D"]),
            ("cmd.exe", &["/D", "/K", "rem"]),
            (r"C:\Windows\System32\CMD.EXE", &["/k", "vcvars64.bat"]),
            ("cmd", &["/K", "cmd", "/C", "setup"]),
            ("pwsh", &["-NoProfile", "-WorkingDirectory", "src"]),
            ("powershell", &["-NoExit", "-File", "x.ps1"]),
            ("pwsh.exe", &["-NoLogo", "-noexit", "-Command", ". ned.ps1"]),
            ("wsl", &["-d", "Name"]),
            ("WSL.exe", &["--distribution", "Name", "-u", "user", "--cd", "~"]),
            ("/bin/bash", &["--rcfile", "x", "-i"]),
            (r"C:\Program Files\Git\bin\bash.exe", &["--init-file", "a b"]),
            ("/bin/zsh", &["-il", "-o", "emacs"]),
            ("-zsh", &["-f"]),
            ("fish", &["-C", "source startup.fish"]),
            (
                "/opt/homebrew/bin/fish",
                &["--init-command", "source ned.fish", "-l"],
            ),
        ];
        for &(program, args) in interactive {
            assert!(
                interactive_shell(OsStr::new(program), &words(args)),
                "{program} {args:?}"
            );
        }
    }

    #[test]
    fn a_command_or_script_does_not_wait_for_another_line() {
        let commands: &[(&str, &[&str])] = &[
            ("cmd", &["/d", "/s", "/c", "echo", "/K"]),
            ("CMD.EXE", &["/Cecho"]),
            ("powershell.exe", &["-File", "x.ps1", "-NoExit"]),
            ("pwsh", &["-Command", "echo", "-NoExit"]),
            ("pwsh", &["-NonInteractive", "-NoExit"]),
            ("wsl.exe", &["-d", "Name", "--exec", "make"]),
            ("wsl", &["-d"]),
            ("wsl", &["-d", "Name", "--", "python"]),
            ("wsl", &["ls"]),
            ("wsl", &["--list"]),
            ("/bin/bash", &["--rcfile", "x", "-lc", "make"]),
            ("bash", &["-c", "make"]),
            ("bash", &["--rcfile"]),
            ("/bin/zsh", &["-l", "script"]),
            ("fish", &["-c", "make"]),
            ("fish", &["--command=make"]),
            ("ssh", &["host"]),
            ("python", &["-i"]),
        ];
        for &(program, args) in commands {
            assert!(
                !interactive_shell(OsStr::new(program), &words(args)),
                "{program} {args:?}"
            );
        }
    }

    #[test]
    fn a_windows_shells_line_is_what_it_reads() {
        let cmd = |args: &[&str]| windows_command_line(ShellKind::Cmd, &words(args));
        assert_eq!(
            cmd(&["/D", "/S", "/C", "\"make -k && echo ok\""]).as_deref(),
            Some("make -k && echo ok")
        );
        assert_eq!(cmd(&["/c", "dir"]).as_deref(), Some("dir"));
        assert_eq!(cmd(&["/D", "/K", "init.cmd"]), None, "interactive");
        assert_eq!(cmd(&["/D"]), None, "interactive");
        let ps = |args: &[&str]| windows_command_line(ShellKind::Pwsh, &words(args));
        assert_eq!(
            ps(&["-NoProfile", "-Command", "make", "all"]).as_deref(),
            Some("make all")
        );
        assert_eq!(ps(&["-c", "ls"]).as_deref(), Some("ls"));
        assert_eq!(
            ps(&["-NoLogo", "-NoExit", "-Command", ". ned.ps1"]),
            None,
            "interactive"
        );
        assert_eq!(ps(&["-NoLogo"]), None);
        assert_eq!(windows_command_line(ShellKind::Posix, &words(&["-c", "x"])), None);
    }

    #[test]
    fn a_wsl_line_starts_in_the_folder_when_it_runs_in_the_folders_distribution() {
        let in_folder = |line: &str, default: &str| {
            wsl_line_in(
                ShellKind::Cmd,
                &words(&["/D", "/S", "/C", &format!("\"{line}\"")]),
                "ned-build",
                || Some(default.to_owned()),
            )
        };
        let cmd = |line: &str| in_folder(line, "ned-build");
        let ran = |line: &str| Some(words(&["/D", "/S", "/C", &format!("\"{line}\"")]));
        assert_eq!(
            cmd("wsl make -k && echo done"),
            ran(r#"wsl --cd "%NED_WSL_DIR%" make -k && echo done"#),
            "the default distribution's folder: the folder through the variable, no -d"
        );
        assert_eq!(cmd(" WSL.exe pwd"), ran(r#" WSL.exe --cd "%NED_WSL_DIR%" pwd"#));
        assert_eq!(cmd("wsl"), ran(r#"wsl --cd "%NED_WSL_DIR%""#), "its shell, there");
        assert_eq!(
            cmd("wsl -e make -d"),
            ran(r#"wsl --cd "%NED_WSL_DIR%" -e make -d"#)
        );
        assert_eq!(
            in_folder("wsl make", "Debian"),
            None,
            "another default: unchanged, never a -d added"
        );
        assert_eq!(
            in_folder("wsl -d ned-build -u root make", "Debian"),
            ran(r#"wsl --cd "%NED_WSL_DIR%" -d ned-build -u root make"#),
            "the folder's distribution named"
        );
        assert_eq!(
            in_folder("wsl --distribution NED-BUILD pwd", "Debian"),
            ran(r#"wsl --cd "%NED_WSL_DIR%" --distribution NED-BUILD pwd"#)
        );
        assert_eq!(cmd("wsl -d Debian make"), None, "another distribution named");
        assert_eq!(cmd("wsl ~ ls"), None, "its own folder");
        assert_eq!(cmd("wsl --cd /tmp ls"), None);
        assert_eq!(cmd("wsl --shutdown"), None, "wsl.exe's own command");
        assert_eq!(cmd("wsl -l -v"), None);
        assert_eq!(cmd("wsl --system"), None);
        assert_eq!(cmd("make && wsl ./test"), None, "only the first word");
        assert_eq!(in_folder("wsl make", ""), None, "the default unknown");
        let asked = || -> Option<String> { panic!("the default was asked") };
        assert_eq!(
            wsl_line_in(ShellKind::Cmd, &words(&["/c", "make"]), "D", asked),
            None,
            "the default asked only for a plain wsl"
        );
        assert_eq!(
            wsl_line_in(
                ShellKind::Cmd,
                &words(&["/D", "/K", "wsl make"]),
                "ned-build",
                || { Some("ned-build".into()) }
            ),
            None,
            "interactive"
        );
        assert_eq!(
            wsl_line_in(ShellKind::Cmd, &words(&["/c", "wsl", "make"]), "D", || Some(
                "D".into()
            )),
            Some(words(&["/S", "/c", r#""wsl --cd "%NED_WSL_DIR%" make""#])),
            "a line in words becomes one quoted line"
        );
        for kind in [ShellKind::Pwsh, ShellKind::PowerShell, ShellKind::Posix] {
            assert_eq!(
                wsl_line_in(kind, &words(&["-c", "wsl make"]), "D", || Some("D".into())),
                None,
                "PowerShell starts in the share folder, which wsl.exe reads"
            );
        }
    }
}
