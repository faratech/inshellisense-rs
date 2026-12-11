//! Shell history loader.
//!
//! Reads the active shell's history file (bash, zsh, or fish) and produces a
//! list of unique commands in recency order, newest first. Continuation lines
//! are joined so a multi-line entry is one suggestion rather than several
//! fragments.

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
    parse_posix_lines(contents.lines())
}

fn parse_posix_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending: Option<String> = None;
    for line in lines {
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

/// zsh extended history: `: <start>:<elapsed>;<command>`, with `\`
/// continuations. Plain (non-extended) lines are passed through.
fn parse_zsh(contents: &str) -> Vec<String> {
    // Borrow each command directly instead of constructing a second copy of
    // the full history file and an intermediate vector of line slices.
    parse_posix_lines(contents.lines().map(|line| match line.strip_prefix(':') {
        Some(rest) => rest.split_once(';').map(|(_, cmd)| cmd).unwrap_or(line),
        None => line,
    }))
}

/// fish stores YAML-ish records; the command lives on a `- cmd:` line and may
/// contain escaped newlines.
fn parse_fish(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- cmd:"))
        .map(|cmd| cmd.trim().replace("\\n", " "))
        .collect()
}

fn candidates(shell: Shell) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(hf) = std::env::var("HISTFILE")
        && !hf.is_empty()
    {
        v.push(PathBuf::from(hf));
    }
    let Some(home) = crate::paths::home() else {
        return v;
    };
    match shell {
        Shell::Zsh => v.push(home.join(".zsh_history")),
        Shell::Fish => {
            let base = crate::paths::config_dir()
                .map(|c| c.join("fish"))
                .unwrap_or_else(|| home.join(".config/fish"));
            v.push(base.join("fish_history"));
            v.push(home.join(".local/share/fish/fish_history"));
        }
        _ => v.push(home.join(".bash_history")),
    }
    v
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
            let zsh = format!(": 1700000000:0;{command}\ngit status\n");
            assert_eq!(parse_zsh(&zsh), expected, "zsh backslashes={count}");
        }
    }

    /// zsh's extended format prefixes each entry with `: <start>:<elapsed>;`.
    #[test]
    fn zsh_strips_extended_metadata() {
        let text = ": 1700000000:0;git status\n: 1700000001:0;cargo build \\\n  --release\n";
        assert_eq!(parse_zsh(text), vec!["git status", "cargo build --release"]);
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
}
