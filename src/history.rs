//! Shell history loader.
//!
//! Reads the active shell's history file and produces a list of unique
//! commands in recency order, newest first. Continuation lines are joined so a
//! multi-line entry is one suggestion rather than several fragments.

use crate::shell::Shell;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

const MAX_ENTRIES: usize = 10_000;
/// Cap for a single history file; a FIFO/device must never block (#103).
const MAX_HISTORY_BYTES: u64 = 16 * 1024 * 1024;

/// Load history for the detected shell.
pub fn load() -> Vec<String> {
    load_for(crate::shell::detect())
}

/// Load history for a specific shell.
///
/// The loader used to read `~/.bash_history` unconditionally, so zsh and fish
/// users got no history suggestions at all.
pub fn load_for(shell: Shell) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in candidates(shell) {
        // Read bytes and decode lossily: a single non-UTF-8 byte (binary
        // noise, a foreign-encoding import) made read_to_string fail and
        // silently discarded the ENTIRE history (#48). Only the corrupted
        // byte becomes U+FFFD now.
        let Some(bytes) = read_history_file(&path, MAX_HISTORY_BYTES) else {
            continue;
        };
        // zsh writes its history "metafied"; decoding that raw corrupted
        // most non-ASCII entries (#215).
        let bytes = match shell {
            Shell::Zsh => unmetafy(bytes),
            _ => bytes,
        };
        let contents = String::from_utf8_lossy(&bytes);
        let entries = match shell {
            Shell::Zsh => parse_zsh(&contents),
            Shell::Fish => parse_fish(&contents),
            Shell::Pwsh | Shell::Powershell => parse_psreadline(&contents),
            Shell::Nu => parse_nu(&contents),
            _ => parse_posix(&contents),
        };
        // Newest first.
        for entry in entries.into_iter().rev() {
            if entry.is_empty() {
                continue;
            }
            if seen.insert(entry.clone()) {
                out.push(entry);
            }
            if out.len() >= MAX_ENTRIES {
                return out;
            }
        }
    }
    out
}

/// Read a history file, keeping only its newest `limit` bytes when it is
/// larger. A file past the cap used to yield no history at all (#217); the
/// newest entries are the ones kept anyway. Only regular files are read, and
/// they are opened non-blocking, so a FIFO or device cannot hang us (#103).
fn read_history_file(path: &std::path::Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};
    match crate::generator::read_bounded_file_result(path, limit) {
        Ok(bytes) => return Some(bytes),
        Err(e) if e.kind() == ErrorKind::InvalidData => {}
        Err(_) => return None,
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    file.seek(SeekFrom::Start(meta.len().saturating_sub(limit)))
        .ok()?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    // The cut almost always lands inside an entry; drop that fragment.
    let start = bytes.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
    bytes.drain(..start);
    Some(bytes)
}

/// Undo zsh's history metafication: a byte in 0x83..=0xA2 is stored as the
/// Meta byte 0x83 followed by that byte XOR 0x20. Every raw 0x83 in such a
/// file is therefore a Meta marker.
fn unmetafy(bytes: Vec<u8>) -> Vec<u8> {
    const META: u8 = 0x83;
    if !bytes.contains(&META) {
        return bytes;
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut iter = bytes.into_iter();
    while let Some(byte) = iter.next() {
        if byte == META {
            if let Some(next) = iter.next() {
                out.push(next ^ 0x20);
            }
        } else {
            out.push(byte);
        }
    }
    out
}

/// bash: one command per line, `\` continues onto the next line. Lines
/// starting with `#` are timestamps written by `HISTTIMEFORMAT`.
fn parse_posix(contents: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending: Option<String> = None;
    for line in contents.lines() {
        if pending.is_none() && (line.trim().is_empty() || line.starts_with('#')) {
            continue;
        }
        let continues = line.bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1;
        let piece = if continues {
            &line[..line.len() - 1]
        } else {
            line
        };
        match &mut pending {
            Some(acc) => {
                acc.push(' ');
                acc.push_str(piece.trim());
            }
            None => pending = Some(piece.trim().to_string()),
        }
        if !continues && let Some(entry) = pending.take() {
            out.push(entry);
        }
    }
    // An unterminated continuation is still a command.
    if let Some(entry) = pending {
        out.push(entry);
    }
    out
}

/// zsh puts a backslash before each newline of an entry, whatever stands in
/// front of it, and a space after a final backslash.
fn parse_zsh(contents: &str) -> Vec<String> {
    escaped_newline_entries(contents, '\\')
        .into_iter()
        .filter_map(|mut entry| {
            let end = entry.trim_end_matches(' ').len();
            if end < entry.len() && entry[..end].ends_with('\\') {
                entry.pop();
            }
            let command = zsh_command(&entry);
            if command.starts_with('#') {
                return None;
            }
            single_line(command, Shell::Zsh)
        })
        .collect()
}

/// The command of one zsh entry: `: <start>:<elapsed>;<command>` under
/// `EXTENDED_HISTORY`, the bare command otherwise. A bare command that starts
/// with `:` is written as `\:`.
fn zsh_command(entry: &str) -> &str {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let extended = || {
        let (start, rest) = entry.strip_prefix(':')?.split_once(':')?;
        let (elapsed, command) = rest.split_once(';')?;
        (number(start.trim_start()) && number(elapsed)).then_some(command)
    };
    extended().unwrap_or_else(|| {
        entry
            .strip_prefix('\\')
            .filter(|rest| rest.starts_with(':'))
            .unwrap_or(entry)
    })
}

/// fish stores YAML-ish records; the command lives on a `- cmd:` line, with
/// `\\` for a backslash and `\n` for a newline.
fn parse_fish(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter_map(|line| line.strip_prefix("- cmd:"))
        .filter_map(|cmd| {
            let mut entry = String::with_capacity(cmd.len());
            let mut chars = cmd.trim().chars();
            while let Some(c) = chars.next() {
                match (c, chars.clone().next()) {
                    ('\\', Some('n')) => entry.push('\n'),
                    ('\\', Some('\\')) => entry.push('\\'),
                    _ => {
                        entry.push(c);
                        continue;
                    }
                }
                chars.next();
            }
            single_line(&entry, Shell::Fish)
        })
        .collect()
}

/// PSReadLine puts a backtick before each newline of an entry.
fn parse_psreadline(contents: &str) -> Vec<String> {
    escaped_newline_entries(contents, '`')
        .iter()
        .filter_map(|entry| single_line(entry, Shell::Pwsh))
        .collect()
}

/// Nushell writes a newline within an entry as `<\n>`. It has no line
/// continuation, so such an entry is never one line.
fn parse_nu(contents: &str) -> Vec<String> {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains("<\\n>"))
        .map(str::to_string)
        .collect()
}

/// Split into entries whose inner newlines are written as `escape` + newline.
fn escaped_newline_entries(contents: &str, escape: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut lines = contents.lines();
    while let Some(first) = lines.next() {
        let mut entry = first.to_string();
        while entry.ends_with(escape) {
            entry.pop();
            let Some(next) = lines.next() else {
                break;
            };
            entry.push('\n');
            entry.push_str(next);
        }
        out.push(entry);
    }
    out
}

/// `entry` as the one line it is offered as, or `None` when there is none.
///
/// An escaped newline only continues the line, so it can go. Any other newline
/// ends a command or belongs to a string: joining `do echo $i` and `done` with
/// a space gave a command that prints "done" (#249).
fn single_line(entry: &str, shell: Shell) -> Option<String> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    if !entry.contains('\n') {
        return Some(entry.to_string());
    }
    let powershell = matches!(shell, Shell::Pwsh | Shell::Powershell);
    let escape = if powershell { '`' } else { '\\' };
    let mut out = String::with_capacity(entry.len());
    let mut quote = None;
    let mut chars = entry.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            return None;
        }
        // Only fish has escapes within single quotes, of `'` and itself.
        if c == escape && (quote != Some('\'') || shell == Shell::Fish) {
            match (chars.next(), quote) {
                (Some('\n'), None) => {
                    let mut blank = false;
                    while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {
                        blank = true;
                    }
                    if blank && !out.ends_with([' ', '\t']) {
                        out.push(' ');
                    }
                }
                (Some('\n'), Some('"')) if !powershell => {}
                (Some('\n'), _) => return None,
                (next, _) => {
                    out.push(c);
                    out.extend(next);
                }
            }
            continue;
        }
        match quote {
            Some(open) if open == c => quote = None,
            None if matches!(c, '\'' | '"') => quote = Some(c),
            _ => {}
        }
        out.push(c);
    }
    Some(out)
}

/// Where the shells keep their files.
struct Places {
    histfile: Option<PathBuf>,
    home: Option<PathBuf>,
    zdotdir: Option<PathBuf>,
    data: Option<PathBuf>,
    config: Option<PathBuf>,
}

fn candidates(shell: Shell) -> Vec<PathBuf> {
    history_files(
        shell,
        Places {
            histfile: std::env::var_os("HISTFILE")
                .filter(|file| !file.is_empty())
                .map(PathBuf::from),
            home: crate::paths::home(),
            zdotdir: crate::paths::user_zdotdir(),
            data: crate::paths::data_dir(),
            config: crate::paths::config_dir(),
        },
    )
}

/// The history files `shell` itself uses, or none. Everything but zsh and fish
/// used to get bash's (#250).
fn history_files(shell: Shell, places: Places) -> Vec<PathBuf> {
    let Places {
        histfile,
        home,
        zdotdir,
        data,
        config,
    } = places;
    let under = |dir: Option<PathBuf>, file: &str| dir.map(|dir| dir.join(file));
    let mut files: Vec<PathBuf> = match shell {
        Shell::Bash => vec![histfile, under(home, ".bash_history")],
        Shell::Zsh => vec![
            histfile,
            under(zdotdir, ".zsh_history"),
            under(home, ".zsh_history"),
        ],
        // `HISTFILE` means nothing to the others, and may well be bash's.
        Shell::Fish => vec![under(data, "fish/fish_history")],
        Shell::Pwsh | Shell::Powershell if cfg!(windows) => vec![under(
            config,
            "Microsoft/Windows/PowerShell/PSReadLine/ConsoleHost_history.txt",
        )],
        Shell::Pwsh | Shell::Powershell => {
            vec![under(data, "powershell/PSReadLine/ConsoleHost_history.txt")]
        }
        Shell::Nu => vec![
            under(config, "nushell/history.txt"),
            cfg!(target_os = "macos")
                .then(|| under(home, "Library/Application Support/nushell/history.txt"))
                .flatten(),
        ],
        // xonsh keeps one JSON file per session, and cmd none at all.
        _ => Vec::new(),
    }
    .into_iter()
    .flatten()
    .collect();
    files.dedup();
    files
}

/// Most recent modification time across the shell's history files. `Engine`
/// uses this to notice when a new command has been written and reload, rather
/// than serving the snapshot taken when the process started.
pub fn revision(shell: Shell) -> Option<std::time::SystemTime> {
    candidates(shell)
        .into_iter()
        .filter_map(|p| fs::metadata(p).ok()?.modified().ok())
        .max()
}

/// Rank history entries by a "starts-with then contains" heuristic and
/// return the first full entry whose prefix matches the current line, if any.
pub fn best_match<'a>(history: &'a [String], line: &str) -> Option<&'a str> {
    if line.is_empty() {
        return None;
    }
    // Exact prefix match wins: newest first.
    for entry in history {
        if entry.starts_with(line) && entry.len() > line.len() {
            return Some(entry.as_str());
        }
    }
    None
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    /// A backslash continuation is one command, not two suggestions. The old
    /// loader pushed every physical line separately, contradicting its own
    /// module docs.
    #[test]
    fn posix_joins_continuation_lines() {
        let text = "ls -la\ndocker run \\\n  --rm alpine\necho done\n";
        assert_eq!(
            parse_posix(text),
            vec!["ls -la", "docker run --rm alpine", "echo done"]
        );
    }

    #[test]
    fn posix_skips_histtimeformat_stamps() {
        let text = "#1700000000\nls -la\n#1700000001\ngit status\n";
        assert_eq!(parse_posix(text), vec!["ls -la", "git status"]);
    }

    #[test]
    fn continuations_require_an_odd_trailing_backslash_run() {
        for count in 1..=4 {
            let command = format!("echo path{}", "\\".repeat(count));
            let text = format!("{command}\ngit status\n");
            let expected = if count % 2 == 1 {
                vec![format!("{} git status", &command[..command.len() - 1])]
            } else {
                vec![command.clone(), "git status".into()]
            };
            assert_eq!(parse_posix(&text), expected, "backslashes={count}");
        }
    }

    /// #164, #249: files as zsh 5.9 writes them, plain and with
    /// `EXTENDED_HISTORY`, for the same six commands.
    #[test]
    fn zsh_entries_are_read_the_way_zsh_writes_them() {
        let plain = r"\: > /tmp/trunc; echo KEEP
docker run \\
  --rm alpine
for i in 1 2\
do echo $i\
done
echo ends\\ 
echo one\ 
git status
";
        let extended = r": 1797942193:0;: > /tmp/trunc; echo KEEP
: 1797942193:0;docker run \\
  --rm alpine
: 1797942193:12;for i in 1 2\
do echo $i\
done
: 1797942193:0;echo ends\\ 
: 1797942193:0;echo one\ 
: 1797942193:0;git status
";
        for text in [plain, extended] {
            assert_eq!(
                parse_zsh(text),
                [
                    ": > /tmp/trunc; echo KEEP",
                    "docker run --rm alpine",
                    r"echo ends\\",
                    r"echo one\",
                    "git status",
                ]
            );
        }
        // Not written by zsh, but not extended history either.
        assert_eq!(
            parse_zsh(": > /tmp/x; echo KEEP\n"),
            [": > /tmp/x; echo KEEP"]
        );
        assert_eq!(parse_zsh(": a:b; echo KEEP\n"), [": a:b; echo KEEP"]);
        // Cut short by a crash.
        assert_eq!(parse_zsh("echo a\\"), ["echo a"]);
    }

    #[test]
    fn multi_line_entries_are_joined_only_where_that_is_the_same_command() {
        let line = |entry: &str, shell| single_line(entry, shell);
        let is = |s: &str| Some(s.to_string());
        for shell in [Shell::Zsh, Shell::Fish] {
            assert_eq!(line("ls \\\n  -la", shell), is("ls -la"));
            assert_eq!(line("ls\\\n -la", shell), is("ls -la"));
            assert_eq!(line("echo pa\\\nth", shell), is("echo path"));
            assert_eq!(line("echo \"a\\\n b\"", shell), is("echo \"a b\""));
            assert_eq!(line("echo it\\'s \\\nx", shell), is("echo it\\'s x"));
            assert_eq!(line("echo 'a\\\nb'", shell), None);
            assert_eq!(line("echo 'a\nb'", shell), None);
            assert_eq!(line("a\nb", shell), None);
        }
        // An escaped quote ends no string in fish, and starts none.
        assert_eq!(
            line("echo 'it\\'s' \\\nx", Shell::Fish),
            is("echo 'it\\'s' x")
        );
        assert_eq!(line("ls `\n  -Force", Shell::Pwsh), is("ls -Force"));
        assert_eq!(line("echo \"a`\nb\"", Shell::Pwsh), None);
        assert_eq!(line(" \n ", Shell::Zsh), None);
    }

    #[test]
    fn psreadline_and_nu_entries() {
        let text = "Get-ChildItem\nls ``\n  -Force\nif ($x) {`\n  1`\n}\ncd C:\\\n";
        assert_eq!(
            parse_psreadline(text),
            ["Get-ChildItem", "ls -Force", "cd C:\\"]
        );
        assert_eq!(
            parse_nu("ls\ndef f [] {<\\n>  1<\\n>}\n\nopen a.json\n"),
            ["ls", "open a.json"]
        );
    }

    /// #166, #250: every shell reads its own history, or none.
    #[test]
    fn each_shell_has_its_own_history_file() {
        let files = |shell, histfile: Option<&str>| -> Vec<String> {
            let dir = |dir: &str| Some(PathBuf::from(dir));
            let places = Places {
                histfile: histfile.map(PathBuf::from),
                home: dir("home"),
                zdotdir: dir("zdot"),
                data: dir("data"),
                config: dir("config"),
            };
            history_files(shell, places)
                .iter()
                .map(|file| file.to_str().unwrap().replace('\\', "/"))
                .collect()
        };
        assert_eq!(files(Shell::Bash, None), ["home/.bash_history"]);
        assert_eq!(
            files(Shell::Zsh, None),
            ["zdot/.zsh_history", "home/.zsh_history"]
        );
        for shell in [Shell::Bash, Shell::Zsh] {
            assert_eq!(files(shell, Some("custom"))[0], "custom");
        }
        // An exported HISTFILE is for the shell that exported it.
        let histfile = Some("home/.bash_history");
        assert_eq!(files(Shell::Fish, histfile), ["data/fish/fish_history"]);
        let powershell = if cfg!(windows) {
            "config/Microsoft/Windows/PowerShell/PSReadLine/ConsoleHost_history.txt"
        } else {
            "data/powershell/PSReadLine/ConsoleHost_history.txt"
        };
        assert_eq!(files(Shell::Pwsh, histfile), [powershell]);
        assert_eq!(files(Shell::Powershell, histfile), [powershell]);
        assert_eq!(files(Shell::Nu, histfile)[0], "config/nushell/history.txt");
        assert!(files(Shell::Xonsh, histfile).is_empty());
    }

    #[test]
    fn zsh_passes_through_plain_lines() {
        assert_eq!(parse_zsh("ls -la\n"), vec!["ls -la"]);
    }

    /// #215: bytes exactly as zsh 5.9 wrote `echo à у 你 café`.
    #[test]
    fn zsh_history_is_unmetafied() {
        let raw = b": 1796945066:0;echo \xc3\x83\x80 \xd1\x83\xa3 \xe4\xbd\x83\x80 caf\xc3\xa9\n";
        let text = String::from_utf8(unmetafy(raw.to_vec())).unwrap();
        assert_eq!(parse_zsh(&text), vec!["echo à у 你 café"]);
        // Plain ASCII passes through untouched.
        assert_eq!(unmetafy(b"ls -la\n".to_vec()), b"ls -la\n");
    }

    /// #217: a history file over the cap keeps its newest entries instead of
    /// loading nothing; the entry the cut lands inside is dropped.
    #[test]
    fn oversized_history_keeps_its_tail() {
        let dir = crate::test_support::unique_temp_dir("hist-tail");
        let path = dir.join("history");
        let body: String = (0..1000).map(|i| format!("echo entry {i:04}\n")).collect();
        std::fs::write(&path, &body).unwrap();
        let limit = 100;
        let bytes = read_history_file(&path, limit).unwrap();
        assert!(bytes.len() as u64 <= limit);
        let entries = parse_posix(std::str::from_utf8(&bytes).unwrap());
        assert_eq!(entries.last().unwrap(), "echo entry 0999");
        assert!(entries.iter().all(|e| e.starts_with("echo entry ")));
        // Small files are read whole.
        let whole = read_history_file(&path, body.len() as u64).unwrap();
        assert_eq!(whole, body.as_bytes());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// fish stores YAML-ish records; only `- cmd:` lines are commands.
    #[test]
    fn fish_reads_cmd_records() {
        let text = "- cmd: git status\n  when: 1700000000\n- cmd: cargo test\n  when: 1700000001\n";
        assert_eq!(parse_fish(text), vec!["git status", "cargo test"]);
    }

    /// #165, #249: a file as fish 4.9 writes it.
    #[test]
    fn fish_escapes_are_decoded_once() {
        let text = r"- cmd: printf 'a\\nb'
  when: 1797941900
- cmd: for i in 1 2\n echo hi\nend
  when: 1797941900
- cmd: echo C:\\Users
  when: 1797941900
- cmd: ls \\\n  -la
  when: 1797941900
";
        assert_eq!(
            parse_fish(text),
            [r"printf 'a\nb'", r"echo C:\Users", "ls -la"]
        );
    }
}
