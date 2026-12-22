//! `is init <shell>` and `is install`.
//!
//! `print_init(<shell>)` emits the one-line source snippet the user
//! should add to their shell's rc file — byte-identical to upstream's
//! `is init <shell>` so our output can be dropped into an existing
//! `~/.bashrc` / `~/.zshrc` / etc. that previously had the upstream
//! line.
//!
//! `install()` is our own legacy convenience that appends the code to start
//! a session to `~/.bashrc` itself; kept for backwards compatibility with the
//! phase-0 flow, but not the default path.

use crate::shell::Shell;
use anyhow::{Context, Result};
use std::path::Path;

const MARKER: &str = "# >>> inshellisense-rs init >>>";
const MARKER_END: &str = "# <<< inshellisense-rs init <<<";

/// Shared by profile diagnostics and editors so they accept the same inputs.
pub(crate) const MAX_RC_BYTES: u64 = 16 * 1024 * 1024;

// rc files are edited as raw bytes, never as `String`. A shell profile is
// only required to be *shell*-readable, not valid UTF-8 — it may contain
// latin-1 aliases, mid-file binary, or any other locale's bytes. Decoding
// one lossily and writing the result back would silently corrupt it, and
// `read_to_string(..).unwrap_or_default()` would truncate it outright.

#[cfg(test)]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Read an rc file as raw bytes. A missing file reads as empty; every other
/// error (permission denied, a directory, I/O failure) is reported rather
/// than being coerced into "empty", which would make the caller overwrite a
/// file it could not read.
fn read_rc_bytes(rc: &Path) -> Result<Vec<u8>> {
    match crate::generator::read_bounded_file_result(rc, MAX_RC_BYTES) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", rc.display())),
    }
}

/// Trim ASCII whitespace (including a trailing `\r`) from both ends, so a
/// CRLF profile matches the same snippets an LF profile does.
fn trim_ascii(mut line: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = line {
        if first.is_ascii_whitespace() {
            line = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = line {
        if last.is_ascii_whitespace() {
            line = rest;
        } else {
            break;
        }
    }
    line
}

/// Replace `rc` in one step, so that no failure leaves half a profile (#209).
///
/// A symlink, as dotfile managers use, stays one: its target is replaced. The
/// file keeps its mode and, where we may set it, its owner.
fn write_rc(rc: &Path, contents: &[u8]) -> Result<()> {
    let target = std::fs::canonicalize(rc).unwrap_or_else(|_| rc.to_path_buf());
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let existing = std::fs::metadata(&target).ok();
        let mut name = std::ffi::OsString::from(".");
        name.push(target.file_name().unwrap_or_default());
        name.push(format!(".{}.tmp", std::process::id()));
        let tmp = target.with_file_name(name);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let written = (|| {
            if let Some(existing) = existing {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, fchown};
                    let _ = fchown(&file, Some(existing.uid()), Some(existing.gid()));
                }
                file.set_permissions(existing.permissions())?;
            }
            file.write_all(contents)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &target)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    };
    write()
        .or_else(|error| match error.kind() {
            // A file we may write in a directory we may not, or one mounted
            // on its own: there is no other way to change it.
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ResourceBusy
                if target.exists() =>
            {
                std::fs::write(&target, contents)
            }
            _ => Err(error),
        })
        .with_context(|| format!("writing {}", rc.display()))
}

/// The block appended to `~/.bashrc` by `is install`: what the generated init
/// file does outside a session (#280). Not used by `is init bash`, which emits
/// upstream's source snippet instead.
pub fn wrapper_snippet() -> String {
    let start = crate::resources::bash_start("if [ -z \"${ISTERM:-}${INSH_RS:-}\" ] &&");
    format!("{MARKER}\n{start}fi\n{MARKER_END}\n")
}

/// Upstream-parity init snippet for each shell. The path template
/// matches `~/.inshellisense/init/<shell>/init.<ext>` shape — we use
/// `~/.inshellisense/` but otherwise emit byte-identical lines so migrating
/// users can swap out the path and everything else stays the same.
pub fn source_snippet(shell: Shell) -> String {
    let init_rel = match shell {
        Shell::Bash => "~/.inshellisense/init/bash/init.sh",
        Shell::Zsh => "~/.inshellisense/init/zsh/init.zsh",
        Shell::Fish => "~/.inshellisense/init/fish/init.fish",
        Shell::Pwsh => "~/.inshellisense/init/pwsh/init.ps1",
        Shell::Powershell => "~/.inshellisense/init/pwsh/init.ps1",
        Shell::Xonsh => "~/.inshellisense/init/xonsh/init.xsh",
        Shell::Nu => "~/.inshellisense/init/nu/init.nu",
        #[cfg(windows)]
        Shell::Cmd => return String::new(), // cmd.exe uses PROMPT env var, no init snippet
    };
    match shell {
        Shell::Bash => format!("\n\n[ -f {0} ] && source {0}\n", init_rel),
        Shell::Zsh => format!("\n\n[[ -f {0} ]] && source {0}\n", init_rel),
        Shell::Fish => format!("\n\ntest -f {0} && source {0}\n", init_rel),
        Shell::Pwsh | Shell::Powershell => format!(
            "\n\nif ( Test-Path '{0}' -PathType Leaf ) {{ . {0} }}\n",
            init_rel
        ),
        Shell::Xonsh => format!("\n\np\"{0}\".exists() && source \"{0}\"\n", init_rel),
        Shell::Nu => format!(
            "\n\nif ( '{0}' | path exists ) {{ source {0} }}\n",
            init_rel
        ),
        #[cfg(windows)]
        Shell::Cmd => unreachable!(), // handled above by early return
    }
}

pub fn print_init(shell: &str) -> Result<()> {
    let parsed = match shell {
        "bash" => Shell::Bash,
        "zsh" => Shell::Zsh,
        "fish" => Shell::Fish,
        "pwsh" => Shell::Pwsh,
        "powershell" => Shell::Powershell,
        "xonsh" => Shell::Xonsh,
        "nu" => Shell::Nu,
        other => anyhow::bail!("shell {other} not supported"),
    };
    print!("{}", source_snippet(parsed));
    Ok(())
}

/// Append `snippet` to `rc` unless `marker` is already present. Existing
/// bytes are preserved verbatim — the snippet is only ever appended, so a
/// profile we cannot decode is still a profile we can safely extend.
fn append_snippet(
    rc: &Path,
    already_present: &dyn Fn(&[u8]) -> bool,
    snippet: &str,
) -> Result<bool> {
    let existing = read_rc_bytes(rc)?;
    // Presence must be a real, uncommented installation (#108): a
    // substring search accepts a commented-out line as installed.
    if already_present(&existing) {
        return Ok(false);
    }
    if let Some(parent) = rc.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut new = existing;
    if !new.ends_with(b"\n") {
        new.push(b'\n');
    }
    new.extend_from_slice(snippet.as_bytes());
    write_rc(rc, &new)?;
    Ok(true)
}

pub fn install() -> Result<()> {
    let home = crate::paths::home().ok_or_else(|| anyhow::anyhow!("no HOME"))?;
    let rc = home.join(".bashrc");
    let snippet = wrapper_snippet();
    if replace_outdated_block(&rc, &snippet)? {
        println!("is: updated the block in {}", rc.display());
        return Ok(());
    }
    if !append_snippet(&rc, &has_wrapper_block, &snippet)? {
        println!("is: already installed in {}", rc.display());
        return Ok(());
    }
    println!("is: installed into {}", rc.display());
    println!("Open a new terminal or run `exec bash` to try it.");
    Ok(())
}

/// Put `snippet` in the place of a block that another version installed.
fn replace_outdated_block(rc: &Path, snippet: &str) -> Result<bool> {
    let text = read_rc_bytes(rc)?;
    let blocks = marker_blocks(&text);
    let Some(first) = blocks.first() else {
        return Ok(false);
    };
    let current = |block: &std::ops::Range<usize>| {
        let lines = |text: &[u8]| -> Vec<Vec<u8>> {
            let lines = text.split(|b| *b == b'\n').map(trim_ascii);
            lines.map(<[u8]>::to_vec).collect()
        };
        lines(trim_ascii(&text[block.clone()])) == lines(trim_ascii(snippet.as_bytes()))
    };
    if blocks.iter().all(current) {
        return Ok(false);
    }
    let mut new = text[..first.start].to_vec();
    new.extend_from_slice(snippet.as_bytes());
    new.extend_from_slice(&remove_marker_blocks(&text[first.end..]));
    write_rc(rc, &new)?;
    Ok(true)
}

pub fn install_rc(shell: Shell) -> Result<()> {
    let rc = crate::paths::shell_rc_file(shell).ok_or_else(|| {
        anyhow::anyhow!(
            "{} profile path cannot be resolved automatically; run `is init {}` and add the printed snippet manually",
            shell.as_str(),
            shell.as_str()
        )
    })?;
    let snippet = source_snippet(shell);
    if !append_snippet(&rc, &|c| has_source_line(shell, c), &snippet)? {
        println!(
            "is: {} init already installed in {}",
            shell.as_str(),
            rc.display()
        );
        return Ok(());
    }
    println!(
        "is: installed {} init into {}",
        shell.as_str(),
        rc.display()
    );
    Ok(())
}

pub fn source_marker(shell: Shell) -> String {
    source_snippet(shell).trim().to_string()
}

/// Is our source snippet present as a real, executable line?
///
/// A substring search would accept `# [ -f ~/.inshellisense/... ] && source ...`
/// — a line the user deliberately commented out — as a working installation.
pub fn has_source_line(shell: Shell, contents: &[u8]) -> bool {
    let marker = source_marker(shell);
    contents
        .split_inclusive(|b| *b == b'\n')
        .any(|line| trim_ascii(line) == marker.as_bytes())
}

/// Is the `is install` wrapper present, opened *and* closed?
/// Both markers must be real (uncommented) lines (#108): a commented-out
/// marker block is not an installation, matching `has_source_line`.
pub fn has_wrapper_block(contents: &[u8]) -> bool {
    !marker_blocks(contents).is_empty()
}

/// The blocks `is install` wrote, as byte ranges with their line ends.
///
/// Markers are whole lines: the text also occurs in comments and quoted
/// strings (#168). A block runs from the last opening marker before a closing
/// one, so an opener that lost its end does not take in the lines that follow
/// it (#207).
fn marker_blocks(contents: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut blocks = Vec::new();
    let mut opened = None;
    let mut at = 0;
    for line in contents.split_inclusive(|b| *b == b'\n') {
        let end = at + line.len();
        match trim_ascii(line) {
            line if line == MARKER.as_bytes() => opened = Some(at),
            line if line == MARKER_END.as_bytes() => {
                blocks.extend(opened.take().map(|start| start..end));
            }
            _ => {}
        }
        at = end;
    }
    blocks
}

/// Is what we installed the last thing the profile does? Blank lines and
/// comments may follow it.
pub fn installed_last(shell: Shell, contents: &[u8]) -> bool {
    let is_code = |line: &[u8]| !line.is_empty() && !line.starts_with(b"#");
    let last_code = |text: &[u8]| -> Option<Vec<u8>> {
        let mut lines = text.split(|b| *b == b'\n').map(trim_ascii);
        lines.rfind(|line| is_code(line)).map(<[u8]>::to_vec)
    };
    if let Some(block) = marker_blocks(contents).last()
        && last_code(&contents[block.end..]).is_none()
    {
        return true;
    }
    last_code(contents).is_some_and(|line| line == source_marker(shell).as_bytes())
}

/// Remove everything this tool installs, so a caller can inspect what is
/// left. Used by doctor to spot legacy upstream entries that coexist with a
/// current install — searching the raw text finds our own snippet, since it
/// also mentions `~/.inshellisense`.
pub fn strip_our_entries(shell: Shell, contents: &[u8]) -> Vec<u8> {
    let stripped = remove_marker_blocks(contents);
    remove_exact_snippet(&stripped, source_marker(shell).as_bytes())
}

pub fn remove_installed_entries() -> Result<Vec<std::path::PathBuf>> {
    let mut touched = Vec::new();
    if let Some(rc) = crate::paths::home().map(|h| h.join(".bashrc")) {
        remove_from_rc(&rc, &[], true, &mut touched)?;
    }
    for shell in [Shell::Bash, Shell::Zsh, Shell::Fish, Shell::Xonsh] {
        if let Some(rc) = crate::paths::shell_rc_file(shell) {
            remove_from_rc(&rc, &[source_marker(shell)], false, &mut touched)?;
        }
    }
    touched.sort();
    touched.dedup();
    Ok(touched)
}

fn remove_from_rc(
    rc: &Path,
    snippets: &[String],
    remove_marker_block: bool,
    touched: &mut Vec<std::path::PathBuf>,
) -> Result<()> {
    let original = read_rc_bytes(rc)?;
    if original.is_empty() && !rc.exists() {
        return Ok(());
    }
    let mut text = original.clone();
    if remove_marker_block {
        text = remove_marker_blocks(&text);
    }
    for snippet in snippets {
        text = remove_exact_snippet(&text, snippet.as_bytes());
    }
    if text != original {
        write_rc(rc, &text)?;
        touched.push(rc.to_path_buf());
    }
    Ok(())
}

fn remove_marker_blocks(text: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(text.len());
    let mut at = 0;
    for block in marker_blocks(text) {
        kept.extend_from_slice(&text[at..block.start]);
        at = block.end;
    }
    kept.extend_from_slice(&text[at..]);
    kept
}

/// Drop whole lines equal to `snippet`, leaving every other line — and its
/// original terminator — byte-for-byte intact. Rebuilding the file from
/// `str::lines()` would silently rewrite a CRLF profile to LF.
fn remove_exact_snippet(text: &[u8], snippet: &[u8]) -> Vec<u8> {
    let mut changed = false;
    let mut out = Vec::with_capacity(text.len());
    for line in text.split_inclusive(|b| *b == b'\n') {
        if trim_ascii(line) == snippet {
            changed = true;
        } else {
            out.extend_from_slice(line);
        }
    }
    if changed { out } else { text.to_vec() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASH_SNIPPET: &str =
        "[ -f ~/.inshellisense/init/bash/init.sh ] && source ~/.inshellisense/init/bash/init.sh";

    #[test]
    fn remove_exact_snippet_keeps_neighboring_lines_separate() {
        let input = format!("alias ll='ls -la'\n\n{BASH_SNIPPET}\nexport FOO=bar\n");
        let output = remove_exact_snippet(input.as_bytes(), BASH_SNIPPET.as_bytes());
        assert_eq!(output, b"alias ll='ls -la'\n\nexport FOO=bar\n");
    }

    /// #108: a commented-out source line / marker block is not installed.
    #[test]
    fn commented_out_install_is_not_detected() {
        let commented = format!("# {BASH_SNIPPET}\n");
        assert!(!has_source_line(Shell::Bash, commented.as_bytes()));
        assert!(has_source_line(
            Shell::Bash,
            format!("{BASH_SNIPPET}\n").as_bytes()
        ));
        let dir = tempdir("append-commented");
        let rc = dir.join(".bashrc");
        std::fs::write(&rc, &commented).unwrap();
        let snippet = source_snippet(Shell::Bash);
        assert!(append_snippet(&rc, &|c| has_source_line(Shell::Bash, c), &snippet).unwrap());
        assert!(has_source_line(Shell::Bash, &std::fs::read(&rc).unwrap()));
        // Commented wrapper markers likewise do not count.
        assert!(!has_wrapper_block(
            format!("# {MARKER}\n# {MARKER_END}\n").as_bytes()
        ));
        assert!(has_wrapper_block(wrapper_snippet().as_bytes()));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A profile that is not valid UTF-8 must survive an install untouched
    /// apart from the appended snippet.
    #[test]
    fn append_snippet_preserves_non_utf8_bytes() {
        let dir = tempdir("append-non-utf8");
        let rc = dir.join(".bashrc");
        // `\xff` is not valid UTF-8 anywhere in a sequence.
        let original: &[u8] = b"alias caf\xe9='echo latin1'\n";
        std::fs::write(&rc, original).unwrap();

        assert!(append_snippet(&rc, &has_wrapper_block, &wrapper_snippet()).unwrap());

        let after = std::fs::read(&rc).unwrap();
        assert!(
            after.starts_with(original),
            "original bytes were not preserved: {after:?}"
        );
        assert!(contains_bytes(&after, MARKER.as_bytes()));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Re-running install on a non-UTF-8 profile must be idempotent, not
    /// append a second copy.
    #[test]
    fn append_snippet_is_idempotent_on_non_utf8() {
        let dir = tempdir("append-idempotent");
        let rc = dir.join(".bashrc");
        std::fs::write(&rc, b"\xc3\x28 broken utf8\n").unwrap();
        assert!(append_snippet(&rc, &has_wrapper_block, &wrapper_snippet()).unwrap());
        let once = std::fs::read(&rc).unwrap();
        assert!(!append_snippet(&rc, &has_wrapper_block, &wrapper_snippet()).unwrap());
        assert_eq!(std::fs::read(&rc).unwrap(), once);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Uninstall must edit a non-UTF-8 profile rather than silently skipping it.
    #[test]
    fn remove_from_rc_edits_non_utf8_profile() {
        let dir = tempdir("remove-non-utf8");
        let rc = dir.join(".bashrc");
        let mut original = b"alias caf\xe9='echo latin1'\n".to_vec();
        original.extend_from_slice(BASH_SNIPPET.as_bytes());
        original.push(b'\n');
        std::fs::write(&rc, &original).unwrap();

        let mut touched = Vec::new();
        remove_from_rc(&rc, &[BASH_SNIPPET.to_string()], false, &mut touched).unwrap();

        assert_eq!(touched, vec![rc.clone()]);
        assert_eq!(
            std::fs::read(&rc).unwrap(),
            b"alias caf\xe9='echo latin1'\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Editing a CRLF profile must not rewrite the surviving lines to LF.
    #[test]
    fn remove_exact_snippet_preserves_crlf_line_endings() {
        let input = format!("alias ll='ls -la'\r\n{BASH_SNIPPET}\r\nexport FOO=bar\r\n");
        let output = remove_exact_snippet(input.as_bytes(), BASH_SNIPPET.as_bytes());
        assert_eq!(output, b"alias ll='ls -la'\r\nexport FOO=bar\r\n");
    }

    #[test]
    fn remove_marker_blocks_handles_crlf() {
        let input = format!("keep\r\n{MARKER}\r\nexec is start\r\n{MARKER_END}\r\ntail\r\n");
        let output = remove_marker_blocks(input.as_bytes());
        assert_eq!(output, b"keep\r\ntail\r\n");
    }

    /// A profile we cannot read must abort the write, not be replaced by the
    /// snippet alone.
    #[test]
    fn read_rc_bytes_reports_unreadable_paths() {
        let dir = tempdir("unreadable");
        // A directory stands in for any non-regular / unreadable path.
        assert!(read_rc_bytes(&dir).is_err());
        assert_eq!(
            read_rc_bytes(&dir.join("absent")).unwrap(),
            Vec::<u8>::new()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn oversized_profile_rejection_preserves_existing_bytes_on_both_edit_paths() {
        use std::io::{Read, Write};
        let dir = tempdir("oversized-profile");
        let path = dir.join("profile");
        let mut prefix = b"# user byte: \xff\n".to_vec();
        prefix.extend_from_slice(wrapper_snippet().as_bytes());
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&prefix).unwrap();
        file.set_len(MAX_RC_BYTES + 1).unwrap();
        drop(file);
        assert!(append_snippet(&path, &has_wrapper_block, &wrapper_snippet()).is_err());
        let mut touched = Vec::new();
        assert!(remove_from_rc(&path, &[], true, &mut touched).is_err());
        assert!(touched.is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_RC_BYTES + 1);
        let mut after = Vec::new();
        std::fs::File::open(&path)
            .unwrap()
            .take(prefix.len() as u64)
            .read_to_end(&mut after)
            .unwrap();
        assert_eq!(after, prefix);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn removed(text: &str) -> String {
        String::from_utf8(remove_marker_blocks(text.as_bytes())).unwrap()
    }

    /// #168: a mention of the marker inside a line is the user's.
    #[test]
    fn markers_inside_other_lines_are_left_alone() {
        let text = format!("echo \"{MARKER}\"\nkeep me\n{MARKER_END}\nend\n");
        assert_eq!(removed(&text), text);
    }

    /// #207: an opener without an end does not take the lines after it along.
    #[test]
    fn a_stray_marker_does_not_take_the_lines_after_it() {
        let block = wrapper_snippet();
        assert_eq!(
            removed(&format!("{MARKER}\nMY_PRECIOUS=1\n{block}after\n{block}")),
            format!("{MARKER}\nMY_PRECIOUS=1\nafter\n")
        );
    }

    /// #280: installing again brings an old block up to date, in its place.
    #[test]
    fn an_outdated_block_is_replaced() {
        let dir = tempdir("outdated-block");
        let rc = dir.join(".bashrc");
        let old = format!("{MARKER}\n    exec is start\nfi\n{MARKER_END}\n");
        std::fs::write(&rc, format!("before\n{old}after\n")).unwrap();
        let snippet = wrapper_snippet();
        assert!(replace_outdated_block(&rc, &snippet).unwrap());
        assert_eq!(
            std::fs::read_to_string(&rc).unwrap(),
            format!("before\n{snippet}after\n")
        );
        assert!(!replace_outdated_block(&rc, &snippet).unwrap());
        assert!(!snippet.contains("exec "), "{snippet}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #209: the profile is replaced in one step, and stays what it was: a
    /// symlink into a dotfiles repository, with its mode.
    #[cfg(unix)]
    #[test]
    fn profiles_are_replaced_atomically_and_keep_link_and_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempdir("atomic-rc");
        let real = dir.join("dotfiles-bashrc");
        std::fs::write(&real, "a=1\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::metadata(&real).unwrap().ino();
        let rc = dir.join(".bashrc");
        std::os::unix::fs::symlink("dotfiles-bashrc", &rc).unwrap();
        assert!(append_snippet(&rc, &has_wrapper_block, &wrapper_snippet()).unwrap());
        assert!(rc.symlink_metadata().unwrap().is_symlink());
        let after = std::fs::metadata(&real).unwrap();
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
        assert_ne!(after.ino(), before, "written in place");
        assert!(std::fs::read(&real).unwrap().starts_with(b"a=1\n"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "left a file");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #170: a commented copy at the end does not make the live line last.
    #[test]
    fn only_live_lines_count_as_last() {
        let last = |text: String| installed_last(Shell::Bash, text.as_bytes());
        assert!(!last(format!(
            "{BASH_SNIPPET}\nalias x=1\n# {BASH_SNIPPET}\n"
        )));
        assert!(last(format!("alias x=1\n{BASH_SNIPPET}\n\n# the end\n")));
        assert!(last(format!("alias x=1\n{}\n", wrapper_snippet())));
        assert!(!last(format!("{}alias x=1\n", wrapper_snippet())));
        assert!(!last(format!("{MARKER}\n(no close)\n")));
    }

    fn tempdir(tag: &str) -> std::path::PathBuf {
        crate::test_support::unique_temp_dir(&format!("rs-{tag}"))
    }
}
