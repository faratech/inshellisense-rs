//! Materialize vendored shell integration scripts into `~/.inshellisense/shell/`
//! and generate per-shell init files into `~/.inshellisense/init/<shell>/`.
//!
//! This is the equivalent of upstream's `unpackResources` + `createShellConfigs`
//! flow (upstream inshellisense's `src/utils/shell.ts:106-134`). Called eagerly
//! from `Cmd::Start`, `Cmd::Init`, and `Cmd::Reinit` so the runtime layout
//! is always in sync with the installed binary.
//!
//! The vendored scripts are compiled into the binary via `include_str!`.
//! No network access required.

use crate::paths;
use crate::shell::Shell;
use anyhow::{Context, Result};
use std::fs;

/// Every shell integration script we vendor, keyed by filename.
/// The extractor's output filename is what gets written into
/// `~/.inshellisense/shell/`.
const SHELL_SCRIPTS: &[(&str, &str)] = &[
    (
        "shellIntegration.bash",
        include_str!("../shell/shellIntegration.bash"),
    ),
    (
        "shellIntegration-env.zsh",
        include_str!("../shell/shellIntegration-env.zsh"),
    ),
    (
        "shellIntegration-login.zsh",
        include_str!("../shell/shellIntegration-login.zsh"),
    ),
    (
        "shellIntegration-profile.zsh",
        include_str!("../shell/shellIntegration-profile.zsh"),
    ),
    (
        "shellIntegration-rc.zsh",
        include_str!("../shell/shellIntegration-rc.zsh"),
    ),
    (
        "shellIntegration.fish",
        include_str!("../shell/shellIntegration.fish"),
    ),
    (
        "shellIntegration.ps1",
        include_str!("../shell/shellIntegration.ps1"),
    ),
    (
        "shellIntegration.xsh",
        include_str!("../shell/shellIntegration.xsh"),
    ),
    (
        "shellIntegration.nu",
        include_str!("../shell/shellIntegration.nu"),
    ),
];

/// All shells we ship init files for.
pub const ALL_SHELLS: &[Shell] = &[
    Shell::Bash,
    Shell::Zsh,
    Shell::Fish,
    Shell::Pwsh,
    Shell::Powershell,
    Shell::Xonsh,
    Shell::Nu,
];

/// FNV-1a. Stable across toolchains and platforms, unlike `DefaultHasher`,
/// so an unrelated Rust upgrade doesn't invalidate every user's cache.
fn fnv1a(bytes: &[u8], mut hash: u64) -> u64 {
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Identity of the resource tree this binary would write: the version plus
/// the *content* of every file in it.
///
/// Gating on the version alone meant a same-version binary with changed
/// integration scripts — and any user who deleted a script by hand — kept the
/// stale tree forever, because `unpack()` returned early before checking that
/// the files it promises actually exist.
pub fn fingerprint() -> String {
    fingerprint_of(&expected_contents())
}

fn fingerprint_of(files: &[(std::path::PathBuf, String)]) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    hash = fnv1a(env!("CARGO_PKG_VERSION").as_bytes(), hash);
    // The init files embed the absolute resource root, so it contributes too.
    for (path, contents) in files {
        hash = fnv1a(path.as_os_str().as_encoded_bytes(), hash);
        hash = fnv1a(contents.as_bytes(), hash);
    }
    format!("{} {:016x}", env!("CARGO_PKG_VERSION"), hash)
}

/// Every file `unpack()` is responsible for materializing, paired with the
/// exact bytes this build would put in it.
fn expected_contents() -> Vec<(std::path::PathBuf, String)> {
    let mut out = Vec::new();
    if let Some(shell_dir) = paths::shell_dir() {
        out.extend(
            SHELL_SCRIPTS
                .iter()
                .map(|(name, contents)| (shell_dir.join(name), (*contents).to_string())),
        );
    }
    for &shell in ALL_SHELLS {
        if let Some(file) = paths::init_file(shell) {
            out.push((file, init_file_contents(shell)));
        }
    }
    if let Some(dotdir) = paths::zsh_dotdir()
        && let Some(shell_dir) = paths::shell_dir()
    {
        // zsh_dotdir_contents interpolates the *shell* dir into the
        // scripts; the files themselves live in the ZDOTDIR directory.
        let shell_dir = shell_dir.display().to_string();
        out.extend(
            zsh_dotdir_contents(&shell_dir)
                .into_iter()
                .map(|(name, contents)| (dotdir.join(name), contents)),
        );
    }
    out
}

/// Every file `unpack()` is responsible for materializing.
pub fn expected_files() -> Vec<std::path::PathBuf> {
    expected_contents().into_iter().map(|(p, _)| p).collect()
}

/// Expected files that are not on disk. Empty means the tree is complete.
pub fn missing_files() -> Vec<std::path::PathBuf> {
    expected_files()
        .into_iter()
        .filter(|p| !p.exists())
        .collect()
}

/// Expected files whose on-disk bytes differ from what this build would
/// write. A truncated or hand-edited script used to be invisible: the
/// version stamp still matched, so `unpack()` skipped the repair forever and
/// every wrapped session sourced a broken script while `is doctor` called
/// the tree healthy.
pub fn mismatched_files() -> Vec<std::path::PathBuf> {
    mismatched(expected_contents())
}

fn mismatched(files: Vec<(std::path::PathBuf, String)>) -> Vec<std::path::PathBuf> {
    files
        .into_iter()
        .filter(|(path, contents)| {
            crate::generator::read_bounded_file(path, contents.len() as u64)
                .is_none_or(|bytes| bytes != contents.as_bytes())
        })
        .map(|(path, _)| path)
        .collect()
}

/// True when the on-disk tree matches this binary's content stamp, no
/// expected file has gone missing, and every expected file holds the exact
/// bytes this build writes.
pub fn tree_is_current() -> bool {
    let Some(version_file) = paths::version_file() else {
        return false;
    };
    let Some(existing) = crate::generator::read_bounded_file(&version_file, 1024) else {
        return false;
    };
    let Ok(existing) = std::str::from_utf8(&existing) else {
        return false;
    };
    // mismatched_files also detects missing files, so no separate stat pass
    // over the whole tree is needed. Special/oversized files are rejected
    // before reading or allocating their contents (#125).
    let files = expected_contents();
    existing.trim() == fingerprint_of(&files) && mismatched(files).is_empty()
}

/// Write `contents` to `path` atomically: the final name only ever appears
/// once the whole file is on disk. A plain `fs::write` truncates the
/// destination first, so a crash or ENOSPC mid-write left a partial script
/// behind that the version stamp still vouched for.
fn write_atomic(path: &std::path::Path, contents: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&tmp, contents).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    Ok(())
}

/// Ensure `~/.inshellisense/` exists and contains the current version's
/// shell integration scripts + init files for every supported shell.
///
/// Returns the resource root path for logging/verification.
pub fn unpack() -> Result<std::path::PathBuf> {
    let root = paths::resource_root().context("no HOME directory")?;
    let shell_dir = paths::shell_dir().context("no HOME directory")?;

    // Skip re-unpacking only when the tree is byte-current AND complete.
    if tree_is_current() {
        return Ok(root);
    }

    fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    fs::create_dir_all(&shell_dir).with_context(|| format!("creating {}", shell_dir.display()))?;

    for (name, contents) in SHELL_SCRIPTS {
        let path = shell_dir.join(name);
        write_atomic(&path, contents).with_context(|| format!("writing {}", path.display()))?;
    }

    // Generate per-shell init files.
    for &shell in ALL_SHELLS {
        write_init_file(shell)?;
    }

    // Also populate the ZDOTDIR isolation directory for zsh.
    populate_zsh_dotdir()?;

    // Stamp the tree with the content fingerprint it was written from.
    if let Some(version_file) = paths::version_file() {
        write_atomic(&version_file, &fingerprint())?;
    }

    // Verify the pass actually produced this build's bytes. Reporting success
    // over a tree that still fails `tree_is_current()` would leave the user
    // with a broken install and no diagnostic.
    let broken = mismatched_files();
    if !broken.is_empty() {
        let names: Vec<String> = broken.iter().map(|p| p.display().to_string()).collect();
        anyhow::bail!(
            "resource repair did not take effect for: {}",
            names.join(", ")
        );
    }

    Ok(root)
}

fn write_init_file(shell: Shell) -> Result<()> {
    let dir = paths::init_dir(shell).context("no HOME directory")?;
    let file = paths::init_file(shell).context("no HOME directory")?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let contents = init_file_contents(shell);
    write_atomic(&file, &contents).with_context(|| format!("writing {}", file.display()))?;
    Ok(())
}

/// Escape a path for embedding inside a POSIX single-quoted string
/// (bash/zsh). `'` closes the quote, so it must be spliced out and back in.
fn quote_posix(path: &str) -> String {
    path.replace('\'', "'\\''")
}

/// fish honors `\` and `\'` inside single quotes.
pub(crate) fn quote_fish(path: &str) -> String {
    path.replace('\\', "\\\\").replace('\'', "\\'")
}

/// PowerShell doubles an embedded single quote.
pub(crate) fn quote_pwsh(path: &str) -> String {
    path.replace('\'', "''")
}

/// xonsh strings are Python strings: escape backslashes (so a Windows path
/// never forms a `\U` escape) and single quotes.
fn quote_python(path: &str) -> String {
    path.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Nushell single-quoted strings have no escape syntax, so use a
/// double-quoted string, which does.
pub(crate) fn quote_nu(path: &str) -> String {
    path.replace('\\', "\\\\").replace('"', "\\\"")
}

/// What `is start` exits with when no session came about. Everything else is
/// the exit status of the session, for the init files to pass on.
pub const LAUNCH_FAILED: i32 = 213;

const FAILED_NOTE: &str = "inshellisense-rs: 'is start' failed; continuing without suggestions";

/// The bash code that wraps this shell, without its closing `fi`. `head` is
/// the start of the condition: `if` or `elif`, and what must hold as well.
pub(crate) fn bash_start(head: &str) -> String {
    format!(
        r#"{head} [[ $- == *i* ]] && [ -z "${{VSCODE_RESOLVING_ENVIRONMENT:-}}" ] \
     && [ -z "${{BASH_EXECUTION_STRING:-}}" ] \
     && command is start --probe >/dev/null 2>&1; then
    __is_status=0
    if shopt -q login_shell; then
        command is start --shell bash --login || __is_status=$?
    else
        command is start --shell bash || __is_status=$?
    fi
    # {LAUNCH_FAILED}: there was no session, so this shell is still needed.
    [ "$__is_status" -eq {LAUNCH_FAILED} ] || exit "$__is_status"
    unset __is_status
    echo "{FAILED_NOTE}" >&2
"#
    )
}

/// The contents of `~/.inshellisense/init/<shell>/init.<ext>`.
///
/// Each file does two things, in this order:
///
///  1. **Inside** a wrapped session (`ISTERM`/`INSH_RS` set): source the OSC
///     6973 integration so the wrapper can see prompt markers.
///  2. **Outside** one, in an interactive shell: run `is start`, which wraps
///     this shell with ghost text, and exit with the session's status when it
///     ends, so that one `exit` closes the terminal (#281).
///
/// A shell that exits because of us must never do so without there having been
/// a session: every new terminal would close at once, with no shell left to
/// repair it from. Hence two safeguards. `is start --probe` fails for a missing
/// or broken binary, for Microsoft's `is`, and for versions of ours without the
/// second one: `is start` returns `LAUNCH_FAILED` when no session came about,
/// and the shell then carries on without suggestions.
///
/// Shells that run a single command are left alone (#279), and a login shell
/// is wrapped as one (#285).
///
/// How to exit differs: fish ignores `exit` in `config.fish`, PowerShell in a
/// profile, and xonsh reports it as an error.
///
/// The resource root is derived from `$HOME`, which may legitimately contain
/// a single quote (`/home/o'brien`). Interpolating it raw would truncate the
/// quoted string and leave the rest of the path as shell code.
fn init_file_contents(shell: Shell) -> String {
    let shell_dir = paths::shell_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "$HOME/.inshellisense/shell".to_string());
    match shell {
        Shell::Bash => format!(
            r#"# inshellisense-rs bash init — sourced from ~/.bashrc
if [ -n "${{ISTERM:-}}${{INSH_RS:-}}" ]; then
    [ -f '{sd}/shellIntegration.bash' ] && source '{sd}/shellIntegration.bash'
{start}fi
"#,
            sd = quote_posix(&shell_dir),
            start = bash_start("elif"),
        ),
        Shell::Zsh => format!(
            r#"# inshellisense-rs zsh init — sourced from ~/.zshrc
if [[ -n "${{ISTERM:-}}${{INSH_RS:-}}" ]]; then
    [[ -f '{sd}/shellIntegration-rc.zsh' ]] && source '{sd}/shellIntegration-rc.zsh'
elif [[ -o interactive ]] && [[ -z "${{VSCODE_RESOLVING_ENVIRONMENT:-}}" ]] \
     && [[ ${{+ZSH_EXECUTION_STRING}} -eq 0 ]] \
     && command is start --probe >/dev/null 2>&1; then
    __is_status=0
    if [[ -o login ]]; then
        command is start --shell zsh --login || __is_status=$?
    else
        command is start --shell zsh || __is_status=$?
    fi
    # {LAUNCH_FAILED}: there was no session, so this shell is still needed.
    [[ $__is_status -eq {LAUNCH_FAILED} ]] || exit $__is_status
    unset __is_status
    echo "{FAILED_NOTE}" >&2
fi
"#,
            sd = quote_posix(&shell_dir)
        ),
        Shell::Fish => format!(
            r#"# inshellisense-rs fish init — sourced from ~/.config/fish/config.fish
if set -q ISTERM; or set -q INSH_RS
    test -f '{sd}/shellIntegration.fish'; and source '{sd}/shellIntegration.fish'
else if status is-interactive; and not set -q VSCODE_RESOLVING_ENVIRONMENT; \
        and not string match -qr -- '^\S*fish(\s+-\S+)*\s+(-[a-zA-Z]*c|--command)(\s|=|$)' (ps -o args= -p $fish_pid 2>/dev/null); \
        and command is start --probe >/dev/null 2>&1
    # fish has no variable for the command it was given with -c.
    if status is-login
        command is start --shell fish --login
    else
        command is start --shell fish
    end
    set -l __is_status $status
    # {LAUNCH_FAILED}: there was no session, so this shell is still needed.
    # `exit` does not end fish from here.
    test $__is_status -eq {LAUNCH_FAILED}; or exec sh -c "exit $__is_status"
    echo "{FAILED_NOTE}" >&2
end
"#,
            sd = quote_fish(&shell_dir)
        ),
        // PowerShell continues a line with a backtick, never a backslash.
        // Its parameters may be shortened, and what follows -Command or -File
        // belongs to the command.
        Shell::Pwsh | Shell::Powershell => format!(
            r#"# inshellisense-rs powershell init — sourced from $PROFILE
if ( $env:ISTERM -or $env:INSH_RS ) {{
    if ( Test-Path -LiteralPath '{sd}/shellIntegration.ps1' -PathType Leaf ) {{ . '{sd}/shellIntegration.ps1' }}
}} elseif ( [Environment]::UserInteractive -and -not $env:VSCODE_RESOLVING_ENVIRONMENT -and (Get-Command is -CommandType Application -ErrorAction SilentlyContinue) ) {{
    & {{
        # One file serves both editions; name ours so `$SHELL` cannot pick another.
        $start = @('start', '--shell', $(if ( $PSVersionTable.PSEdition -eq 'Core' ) {{ 'pwsh' }} else {{ 'powershell' }}))
        foreach ( $argument in ([Environment]::GetCommandLineArgs() | Select-Object -Skip 1) ) {{
            if ( $argument -match '^(--?|/)(noe|noex|noexi|noexit)$' ) {{ break }}
            if ( $argument -match '^(--?|/)(c|co|com|comm|comma|comman|command|f|fi|fil|file|e|ec|en|enc|enco|encod|encode|encoded\w*|noni\w*)$' ) {{ return }}
            if ( $argument -match '\.ps1$' ) {{ return }}
            if ( $argument -match '^(--?|/)(l|lo|log|logi|login)$' ) {{ $start += '--login' }}
        }}
        $is = (Get-Command is -CommandType Application | Select-Object -First 1).Path
        & $is start --probe *> $null
        if ( $LASTEXITCODE -ne 0 ) {{ return }}
        & $is @start
        # {LAUNCH_FAILED}: there was no session, so this shell is still needed.
        # `exit` does not end PowerShell from here.
        if ( $LASTEXITCODE -ne {LAUNCH_FAILED} ) {{ [Environment]::Exit($LASTEXITCODE) }}
        Write-Warning "{FAILED_NOTE}"
    }}
}}
"#,
            sd = quote_pwsh(&shell_dir)
        ),
        Shell::Xonsh => format!(
            r#"# inshellisense-rs xonsh init
import os, subprocess, sys
if os.environ.get('ISTERM') or os.environ.get('INSH_RS'):
    p'{sd}/shellIntegration.xsh'.exists() and source '{sd}/shellIntegration.xsh'
elif ${{...}}.get('XONSH_INTERACTIVE') and not {{'-c', '-ic'}} & {{*sys.argv}} and not os.environ.get('VSCODE_RESOLVING_ENVIRONMENT'):
    def __is_start():
        try:
            probe = subprocess.call(['is', 'start', '--probe'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        except OSError:
            return
        if probe != 0:
            return
        # $XONSH_LOGIN is true in every interactive shell.
        login = ['--login'] if sys.argv[0].startswith('-') or {{'-l', '--login'}} & {{*sys.argv[1:]}} else []
        status = subprocess.call(['is', 'start', '--shell', 'xonsh', *login])
        # {LAUNCH_FAILED}: there was no session, so this shell is still needed.
        # `exit` here is reported as an error in the startup file.
        if status != {LAUNCH_FAILED}:
            os._exit(status if status >= 0 else 128 - status)
        print("{FAILED_NOTE}", file=sys.stderr)
    __is_start()
"#,
            sd = quote_python(&shell_dir)
        ),
        Shell::Nu => format!(
            r#"# inshellisense-rs nu init
if ('ISTERM' in $env) or ('INSH_RS' in $env) {{
    if ("{sd}/shellIntegration.nu" | path exists) {{ source "{sd}/shellIntegration.nu" }}
}} else if $nu.is-interactive and ('VSCODE_RESOLVING_ENVIRONMENT' not-in $env) and ((which is | length) > 0) {{
    if (do {{ ^is start --probe }} | complete | get exit_code) == 0 {{
        let login = if $nu.is-login {{ ['--login'] }} else {{ [] }}
        let status = try {{ ^is start --shell nu ...$login; 0 }} catch {{ $env.LAST_EXIT_CODE }}
        # {LAUNCH_FAILED}: there was no session, so this shell is still needed.
        if $status != {LAUNCH_FAILED} {{ exit $status }}
        print --stderr "{FAILED_NOTE}"
    }}
}}
"#,
            sd = quote_nu(&shell_dir)
        ),
        #[cfg(windows)]
        Shell::Cmd => {
            // cmd.exe uses the PROMPT env var set at spawn time, no init file needed.
            String::new()
        }
    }
}

/// Populate `~/.inshellisense/zsh-dotdir/` with the four zsh startup files that
/// zsh reads when ZDOTDIR is set. The rc wrapper sources the user's original
/// interactive rc before installing prompt hooks; env/login/profile delegate
/// user startup sourcing to their matching integration scripts so each user
/// file is sourced exactly once.
///
/// Port of the flow at upstream inshellisense's `src/utils/shell.ts:54-163`.
fn populate_zsh_dotdir() -> Result<()> {
    let dir = paths::zsh_dotdir().context("no HOME directory")?;
    fs::create_dir_all(&dir)?;
    let shell_dir = paths::shell_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "$HOME/.inshellisense/shell".to_string());

    for (name, contents) in zsh_dotdir_contents(&shell_dir) {
        write_atomic(&dir.join(name), &contents)?;
    }
    Ok(())
}

fn zsh_dotdir_contents(shell_dir: &str) -> Vec<(&'static str, String)> {
    let shell_dir = quote_posix(shell_dir);
    let shell_dir = shell_dir.as_str();
    let env_contents = format!(
        "# inshellisense-rs zsh .zshenv\n\
         if [[ -f '{sd}/shellIntegration-env.zsh' ]]; then\n\
             source '{sd}/shellIntegration-env.zsh'\n\
         fi\n",
        sd = shell_dir
    );
    let rc_contents = format!(
        "# inshellisense-rs zsh .zshrc\n\
         if [[ -n \"${{USER_ZDOTDIR:-}}\" && \"${{HISTFILE:-}}\" == \"$ZDOTDIR/.zsh_history\" ]]; then\n\
             HISTFILE=\"$USER_ZDOTDIR/.zsh_history\"\n\
         fi\n\
         if [[ -n \"${{USER_ZDOTDIR:-}}\" ]]; then\n\
             ZDOTDIR=$USER_ZDOTDIR\n\
             if [[ -f \"$ZDOTDIR/.zshrc\" ]]; then\n\
                 source \"$ZDOTDIR/.zshrc\"\n\
             fi\n\
             # Left on the user's directory: a login shell reads its .zlogin\n\
             # from there, and nothing in the session sees ours.\n\
             USER_ZDOTDIR=$ZDOTDIR\n\
         fi\n\
         if [[ -f '{sd}/shellIntegration-rc.zsh' ]]; then\n\
             source '{sd}/shellIntegration-rc.zsh'\n\
         fi\n",
        sd = shell_dir
    );
    let login_contents = format!(
        "# inshellisense-rs zsh .zlogin\n\
         if [[ -f '{sd}/shellIntegration-login.zsh' ]]; then\n\
             source '{sd}/shellIntegration-login.zsh'\n\
         fi\n",
        sd = shell_dir
    );
    let profile_contents = format!(
        "# inshellisense-rs zsh .zprofile\n\
         if [[ -f '{sd}/shellIntegration-profile.zsh' ]]; then\n\
             source '{sd}/shellIntegration-profile.zsh'\n\
        fi\n",
        sd = shell_dir
    );

    vec![
        (".zshenv", env_contents),
        (".zshrc", rc_contents),
        (".zlogin", login_contents),
        (".zprofile", profile_contents),
    ]
}

/// Remove the entire `~/.inshellisense/` tree. Called by `is uninstall`.
/// Returns Ok(()) if already absent.
pub fn remove_all() -> Result<()> {
    let Some(root) = paths::resource_root() else {
        return Ok(());
    };
    if root.exists() {
        fs::remove_dir_all(&root).with_context(|| format!("removing {}", root.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod init_file_tests {
    use super::*;

    /// The generated init file must both load the integration inside a
    /// session and start the wrapper outside one. Installing only the OSC
    /// hooks meant an ordinary shell emitted markers nothing was listening
    /// for, so no suggestions ever appeared.
    #[test]
    fn init_files_start_the_wrapper_outside_a_session() {
        for &shell in ALL_SHELLS {
            let contents = init_file_contents(shell);
            assert!(
                contents.contains("ISTERM") && contents.contains("INSH_RS"),
                "{} init does not check for an existing session:\n{contents}",
                shell.as_str()
            );
            let starts_wrapper =
                contents.contains("is start") || contents.contains("'is', 'start']");
            assert!(
                starts_wrapper,
                "{} init never starts the wrapper:\n{contents}",
                shell.as_str()
            );
        }
    }

    /// The shell may only exit after a session. `exec is start` once replaced
    /// it, so any startup failure of `is` closed every new terminal, with no
    /// shell left to fix it from. `tests/session.rs` runs these files.
    #[test]
    fn init_files_exit_only_after_a_session() {
        for &shell in ALL_SHELLS {
            let contents = init_file_contents(shell);
            let name = shell.as_str();
            assert!(!contents.contains("exec is start"), "{name}:\n{contents}");
            assert!(
                contents.contains("--probe"),
                "{name} trusts any `is`:\n{contents}"
            );
            let exits = contents
                .lines()
                .map(|line| line.trim().split('#').next().unwrap_or_default())
                .filter(|line| {
                    line.contains("exit $")
                        || line.contains("exit \"$")
                        || line.contains("exit(")
                        || line.contains("Exit(")
                });
            let mut found = false;
            for line in exits {
                found = true;
                // xonsh has the condition on the line before.
                assert!(
                    line.contains(&LAUNCH_FAILED.to_string())
                        || contents.contains(&format!("if status != {LAUNCH_FAILED}:")),
                    "{name} exits unconditionally: {line}"
                );
            }
            assert!(found, "{name} stays after a session:\n{contents}");
        }
    }

    /// `~/.bashrc` -> `init.sh` -> `shellIntegration.bash` -> `~/.bashrc`
    /// recursed until bash died. The init file must only source the
    /// integration when already inside a session.
    #[test]
    fn bash_init_only_sources_integration_inside_a_session() {
        let contents = init_file_contents(Shell::Bash);
        let source_line = contents
            .lines()
            .find(|l| l.contains("shellIntegration.bash"))
            .expect("integration source line");
        let guard_idx = contents.find("ISTERM").expect("session guard");
        let source_idx = contents.find(source_line).unwrap();
        assert!(
            guard_idx < source_idx,
            "the session guard must precede the source:\n{contents}"
        );
    }
}

#[cfg(test)]
mod quoting_tests {
    use super::*;

    /// `$HOME` may contain a single quote. Interpolating it raw closed the
    /// quoted string and left the remainder of the path as shell code.
    #[test]
    fn posix_quoting_survives_apostrophe() {
        assert_eq!(quote_posix("/home/o'brien/x"), "/home/o'\\''brien/x");
    }

    #[test]
    fn fish_and_python_quoting_escape_backslash_and_quote() {
        assert_eq!(quote_fish("/home/o'b"), "/home/o\\'b");
        assert_eq!(quote_python(r"C:\Users\o'b"), r"C:\\Users\\o\'b");
    }

    #[test]
    fn pwsh_quoting_doubles_apostrophe() {
        assert_eq!(quote_pwsh("/home/o'brien"), "/home/o''brien");
    }

    #[test]
    fn nu_quoting_escapes_double_quote() {
        assert_eq!(quote_nu(r#"/home/a"b"#), r#"/home/a\"b"#);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `set_var("HOME")` mutates process-global state, so HOME-scoped tests
    /// run under one lock rather than racing sibling tests.
    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Run `check` with HOME (USERPROFILE on Windows) pointed at a fresh
    /// temporary directory, restoring the previous value afterwards.
    fn with_temp_home(check: impl FnOnce(&std::path::Path)) {
        let _guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = crate::test_support::unique_temp_dir("rs-resources");
        #[cfg(unix)]
        let var = "HOME";
        #[cfg(windows)]
        let var = "USERPROFILE";
        let previous = std::env::var_os(var);
        // SAFETY: serialized by HOME_LOCK, restored before returning.
        unsafe { std::env::set_var(var, &dir) };
        check(&dir);
        // SAFETY: as above.
        unsafe {
            match previous {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A truncated integration script used to keep the matching version stamp
    /// forever: `unpack()` skipped the repair and `is doctor` called the tree
    /// healthy, so every wrapped session sourced an empty script.
    #[test]
    fn truncated_script_is_detected_and_repaired() {
        with_temp_home(|_home| {
            unpack().expect("initial unpack");
            assert!(tree_is_current(), "fresh tree must be current");

            let script = paths::shell_dir().unwrap().join("shellIntegration.bash");
            fs::write(&script, "").unwrap();
            assert!(
                !tree_is_current(),
                "a matching stamp must not vouch for truncated content"
            );
            assert_eq!(mismatched_files(), vec![script.clone()]);

            unpack().expect("repairing unpack");
            assert_eq!(
                fs::read(&script).unwrap(),
                include_bytes!("../shell/shellIntegration.bash").as_slice()
            );
            assert!(tree_is_current(), "repair must restore currency");
        });
    }

    #[test]
    fn oversized_resource_and_version_stamp_are_repaired() {
        with_temp_home(|_home| {
            unpack().unwrap();
            let script = paths::shell_dir().unwrap().join("shellIntegration.ps1");
            let file = fs::File::create(&script).unwrap();
            file.set_len(64 * 1024 * 1024).unwrap();
            assert_eq!(mismatched_files(), vec![script]);
            unpack().unwrap();
            let version = paths::version_file().unwrap();
            let file = fs::File::create(&version).unwrap();
            file.set_len(64 * 1024 * 1024).unwrap();
            assert!(!tree_is_current());
            unpack().unwrap();
            assert!(tree_is_current());
        });
    }

    fn generated_zsh_file(name: &str) -> String {
        zsh_dotdir_contents("/tmp/is-shell")
            .into_iter()
            .find(|(file, _)| *file == name)
            .map(|(_, contents)| contents)
            .unwrap()
    }

    fn vendored_script(name: &str) -> &'static str {
        SHELL_SCRIPTS
            .iter()
            .find(|(file, _)| *file == name)
            .map(|(_, contents)| *contents)
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn generated_zsh_rc_preserves_history_and_custom_overrides() {
        use std::process::Command;
        if Command::new("zsh").arg("--version").output().is_err() {
            return;
        }
        let dir = crate::test_support::unique_temp_dir("rs-zsh-history");
        let user = dir.join("user config");
        fs::create_dir(&user).unwrap();
        let wrapper = dir.join(".zshrc");
        fs::write(&wrapper, generated_zsh_file(".zshrc")).unwrap();
        let run = |history: Option<&str>| {
            let mut cmd = Command::new("zsh");
            cmd.args([
                "-f",
                "-c",
                "source \"$1\"; print -r -- \"${HISTFILE-unset}\"",
                "zsh",
            ])
            .arg(&wrapper)
            .env("ZDOTDIR", &dir)
            .env("USER_ZDOTDIR", &user)
            .env_remove("HISTFILE");
            if let Some(history) = history {
                cmd.env("HISTFILE", history);
            }
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "{:?}", output);
            String::from_utf8(output.stdout)
                .unwrap()
                .trim_end()
                .to_owned()
        };
        let wrapper_history = dir.join(".zsh_history");
        assert_eq!(
            run(Some(wrapper_history.to_str().unwrap())),
            user.join(".zsh_history").to_str().unwrap()
        );
        assert_eq!(run(Some("custom_history")), "custom_history");
        assert_eq!(run(None), "unset");
        fs::write(user.join(".zshrc"), "HISTFILE=my_override\n").unwrap();
        assert_eq!(run(Some(wrapper_history.to_str().unwrap())), "my_override");
        fs::remove_dir_all(dir).unwrap();
    }

    /// #223: the user's .zshrc runs with its own ZDOTDIR, as their
    /// .zshenv/.zprofile/.zlogin already do, so `${ZDOTDIR:-$HOME}` paths in
    /// it resolve to their files. It stays there afterwards: the session is the
    /// user's, and a login shell reads their .zlogin from it directly.
    #[cfg(unix)]
    #[test]
    fn generated_zsh_rc_sources_the_user_rc_with_the_user_zdotdir() {
        use std::process::Command;
        if Command::new("zsh").arg("--version").output().is_err() {
            return;
        }
        let dir = crate::test_support::unique_temp_dir("rs-zsh-zdotdir");
        let user = dir.join("user config");
        fs::create_dir(&user).unwrap();
        let wrapper = dir.join(".zshrc");
        fs::write(&wrapper, generated_zsh_file(".zshrc")).unwrap();
        fs::write(
            user.join(".zshrc"),
            "print -r -- \"rc:$ZDOTDIR\" > \"$USER_ZDOTDIR/../seen\"\n",
        )
        .unwrap();
        let output = Command::new("zsh")
            .args([
                "-f",
                "-c",
                "source \"$1\"; print -r -- \"after:$ZDOTDIR\"",
                "zsh",
            ])
            .arg(&wrapper)
            .env("ZDOTDIR", &dir)
            .env("USER_ZDOTDIR", &user)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let seen = fs::read_to_string(dir.join("seen")).unwrap();
        assert_eq!(seen.trim_end(), format!("rc:{}", user.display()));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim_end(),
            format!("after:{}", user.display())
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Read from `pty` into `output` until `done` holds or `timeout_ms`
    /// passes. Waiting on what the shell prints, not on fixed delays, keeps
    /// these tests stable when a loaded machine starts the shell slowly.
    #[cfg(unix)]
    fn read_until(
        pty: &crate::platform::UnixPty,
        output: &mut Vec<u8>,
        timeout_ms: u64,
        done: impl Fn(&[u8]) -> bool,
    ) -> bool {
        use crate::platform::PtyHandle;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut buf = [0u8; 4096];
        while !done(output) {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            if pty.poll(20).0 {
                let n = pty.read_pty(&mut buf);
                if n > 0 {
                    output.extend_from_slice(&buf[..n as usize]);
                }
            }
        }
        true
    }

    #[cfg(unix)]
    fn occurrences(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|window| *window == needle)
            .count()
    }

    #[cfg(unix)]
    const PROMPT_END: &[u8] = b"\x1b]6973;PE\x07";

    /// #224: the bash integration leaves HISTCONTROL alone, adds no
    /// subshell to a prompt, and runs each element of an array
    /// PROMPT_COMMAND exactly once.
    #[cfg(unix)]
    #[test]
    fn bash_integration_keeps_histcontrol_and_forks_nothing_per_prompt() {
        use crate::platform::{PtyHandle, UnixPty, find_on_path};
        let bash = find_on_path("bash").unwrap();
        let dir = crate::test_support::unique_temp_dir("rs-bash-integration");
        let script = dir.join("shellIntegration.bash");
        fs::write(&script, vendored_script("shellIntegration.bash")).unwrap();
        // A file per element: each prompt appends one line to each.
        fs::write(
            dir.join("rc"),
            format!(
                "HISTCONTROL=ignoreboth\n\
                 PROMPT_COMMAND=('echo x >> \"$HOME/a\"' 'echo x >> \"$HOME/b\"')\n\
                 source '{}'\n",
                script.display()
            ),
        )
        .unwrap();
        let home = dir.to_str().unwrap().to_owned();
        let env = vec![
            ("HOME".to_owned(), home.clone()),
            ("HISTFILE".to_owned(), format!("{home}/hist")),
            ("PS1".to_owned(), "> ".to_owned()),
        ];
        let argv = vec![
            bash.clone(),
            "--noprofile".to_owned(),
            "--rcfile".to_owned(),
            format!("{home}/rc"),
            "-i".to_owned(),
        ];
        let mut pty = UnixPty::spawn(&bash, &argv, &env, 24, 200).unwrap();
        let mut output = Vec::new();
        let prompts = |n: usize| move |out: &[u8]| occurrences(out, PROMPT_END) >= n;
        assert!(
            read_until(&pty, &mut output, 10_000, prompts(1)),
            "no first prompt"
        );
        for n in 2..=4 {
            pty.pty_write(b"\r");
            read_until(&pty, &mut output, 5_000, prompts(n));
        }
        pty.pty_write(b"echo \"HC=[$HISTCONTROL]\"\r");
        read_until(&pty, &mut output, 5_000, prompts(5));
        // Everything that runs at a prompt, as bash sees it after sourcing.
        pty.pty_write(
            b"declare -f __is_precmd __is_update_cwd __is_update_prompt __is_escape_value __is_prompt_cmd_original > \"$HOME/hooks\"\r",
        );
        read_until(&pty, &mut output, 5_000, prompts(6));
        pty.pty_write(b"exit\r");
        read_until(&pty, &mut output, 1_000, |_| false);
        pty.close();
        let _ = pty.try_wait();
        let text = String::from_utf8_lossy(&output).into_owned();
        let count = |name: &str| {
            fs::read_to_string(dir.join(name))
                .unwrap_or_default()
                .lines()
                .count()
        };
        let (a, b) = (count("a"), count("b"));
        let hooks = fs::read_to_string(dir.join("hooks")).unwrap_or_default();
        fs::remove_dir_all(&dir).unwrap();
        assert!(text.contains("HC=[ignoreboth]"), "{text:?}");
        assert!(text.contains("\x1b]6973;PS\x07") && text.contains("\x1b]6973;PE\x07"));
        assert!(
            a >= 4 && a == b,
            "PROMPT_COMMAND elements ran {a} and {b} times"
        );
        assert!(hooks.contains("__is_update_cwd"), "{hooks}");
        // No command substitution, so no subshell, at any prompt.
        assert!(!hooks.contains("$(") && !hooks.contains('`'), "{hooks}");
        assert!(!vendored_script("shellIntegration.bash").contains("bash-preexec.sh"));
    }

    /// #220: sourcing the zsh integration twice — the wrapper .zshrc plus the
    /// installed init line in the user's ~/.zshrc — must leave one prompt
    /// hook. The second load used to make zle-line-init call itself.
    #[cfg(unix)]
    #[test]
    fn zsh_integration_sourced_twice_marks_each_prompt_once() {
        use crate::platform::{PtyHandle, UnixPty, find_on_path};
        let Some(zsh) = find_on_path("zsh") else {
            return;
        };
        let dir = crate::test_support::unique_temp_dir("rs-zsh-twice");
        let script = dir.join("shellIntegration-rc.zsh");
        fs::write(&script, vendored_script("shellIntegration-rc.zsh")).unwrap();
        fs::write(
            dir.join(".zshrc"),
            format!(
                "source '{0}'\nsource '{0}'\nPROMPT='> '\n",
                script.display()
            ),
        )
        .unwrap();
        let home = dir.to_str().unwrap().to_owned();
        let env = vec![
            ("HOME".to_owned(), home.clone()),
            ("ZDOTDIR".to_owned(), home.clone()),
            ("HISTFILE".to_owned(), format!("{home}/hist")),
        ];
        // `-d`: no global rc files. A distribution's zshrc may run compinit,
        // which stops to ask about insecure directories and eats the input.
        let argv = vec![zsh.clone(), "-d".to_owned(), "-i".to_owned()];
        let mut pty = UnixPty::spawn(&zsh, &argv, &env, 24, 80).unwrap();
        let mut output = Vec::new();
        let prompts = |n: usize| move |out: &[u8]| occurrences(out, PROMPT_END) >= n;
        // A recursing hook never emits PromptEnd, so these waits time out
        // and the assertions below report what was printed instead.
        if read_until(&pty, &mut output, 10_000, prompts(1)) {
            for n in 2..=3 {
                pty.pty_write(b"\r");
                read_until(&pty, &mut output, 5_000, prompts(n));
            }
        }
        pty.pty_write(b"exit\r");
        read_until(&pty, &mut output, 1_000, |_| false);
        pty.close();
        let _ = pty.try_wait();
        let text = String::from_utf8_lossy(&output).into_owned();
        fs::remove_dir_all(dir).unwrap();
        assert!(!text.contains("maximum nested function level"), "{text:?}");
        let starts = text.matches("\x1b]6973;PS\x07").count();
        let ends = text.matches("\x1b]6973;PE\x07").count();
        assert!(starts >= 3, "{text:?}");
        assert_eq!(starts, ends, "{text:?}");
    }

    /// Start `argv` on a PTY, wait for the first prompt, send each line and
    /// wait for the prompt after it. Returns everything printed and whether
    /// every prompt was marked.
    #[cfg(unix)]
    fn run_lines(argv: &[String], env: &[(String, String)], lines: &[&str]) -> (String, bool) {
        use crate::platform::{PtyHandle, UnixPty};
        let mut pty = UnixPty::spawn(&argv[0], argv, env, 24, 200).unwrap();
        let mut output = Vec::new();
        let prompts = |n: usize| move |out: &[u8]| occurrences(out, PROMPT_END) >= n;
        let mut marked = read_until(&pty, &mut output, 10_000, prompts(1));
        for line in lines {
            if !marked {
                break;
            }
            let seen = occurrences(&output, PROMPT_END);
            pty.pty_write(line.as_bytes());
            pty.pty_write(b"\r");
            marked = read_until(&pty, &mut output, 3_000, prompts(seen + 1));
        }
        pty.pty_write(b"exit\r");
        read_until(&pty, &mut output, 300, |_| false);
        pty.close();
        let _ = pty.try_wait();
        (String::from_utf8_lossy(&output).into_owned(), marked)
    }

    /// A bash started with `rc` as its rc file; `{script}` in `rc` is the path
    /// of the integration script. Returns the output, whether every prompt was
    /// marked, and `$HOME/log`.
    #[cfg(unix)]
    fn bash_session(name: &str, rc: &str, lines: &[&str]) -> (String, bool, String) {
        let bash = crate::platform::find_on_path("bash").unwrap();
        let dir = crate::test_support::unique_temp_dir(name);
        let script = dir.join("shellIntegration.bash");
        fs::write(&script, vendored_script("shellIntegration.bash")).unwrap();
        fs::write(
            dir.join("rc"),
            rc.replace("{script}", script.to_str().unwrap()),
        )
        .unwrap();
        let home = dir.to_str().unwrap().to_owned();
        let env = [
            ("HOME".to_owned(), home.clone()),
            ("HISTFILE".to_owned(), format!("{home}/hist")),
            ("PS1".to_owned(), "> ".to_owned()),
        ];
        let argv = [
            bash,
            "--noprofile".to_owned(),
            "--rcfile".to_owned(),
            format!("{home}/rc"),
            "-i".to_owned(),
        ];
        let (text, marked) = run_lines(&argv, &env, lines);
        let log = fs::read_to_string(dir.join("log")).unwrap_or_default();
        fs::remove_dir_all(&dir).unwrap();
        (text, marked, log)
    }

    /// Re-sourcing an rc file that assigns PS1 and PROMPT_COMMAND, as most do,
    /// removes our markers and our hook; the script has to put both back rather
    /// than trust that it was loaded once.
    #[cfg(unix)]
    #[test]
    fn bash_integration_survives_resourcing_the_rc_file() {
        let (text, marked, log) = bash_session(
            "rs-bash-resource",
            "PS1='> '\nPROMPT_COMMAND='echo x >> \"$HOME/log\"'\nsource '{script}'\n",
            &["source \"$HOME/rc\"", "", "source \"$HOME/rc\"", ""],
        );
        assert!(marked, "{text:?}");
        // One run per prompt: the hook must not pile up either.
        assert_eq!(log.lines().count(), 5, "{text:?}");
    }

    /// starship and others save PROMPT_COMMAND, run it from their own hook and
    /// set PS1 afterwards. Wrapping that hook again must not make ours call
    /// itself, and must still run what it replaced the first time.
    #[cfg(unix)]
    #[test]
    fn bash_integration_wraps_a_framework_that_saved_our_hook() {
        let (text, marked, log) = bash_session(
            "rs-bash-framework",
            "[ -n \"$PROMPT_COMMAND\" ] || PROMPT_COMMAND='echo first >> \"$HOME/log\"'\n\
             source '{script}'\n\
             framework() { eval \"$saved\"; PS1='fw> '; }\n\
             saved=$PROMPT_COMMAND PROMPT_COMMAND=framework\n\
             source '{script}'\n",
            &["", ""],
        );
        assert!(marked, "{text:?}");
        assert!(!text.contains("nesting"), "{text:?}");
        assert!(
            text.contains("\x1b]6973;PS\x07fw> \x1b]6973;PE\x07"),
            "{text:?}"
        );
        assert_eq!(log, "first\n".repeat(3), "{text:?}");
    }

    /// Every PROMPT_COMMAND element sees the status of the user's last command,
    /// an empty first element does not hide the others (systemd's osc-context
    /// profile script creates one), and no variable of ours leaks.
    #[cfg(unix)]
    #[test]
    fn bash_prompt_commands_run_as_bash_runs_them() {
        let (text, marked, log) = bash_session(
            "rs-bash-status",
            "PROMPT_COMMAND=('' 'echo \"a=$?\" >> \"$HOME/log\"' 'echo \"b=$?\" >> \"$HOME/log\"')\n\
             source '{script}'\ncmd=mine\n",
            &["(exit 7)", "echo \"cmd=[$cmd]\""],
        );
        assert!(marked, "{text:?}");
        assert_eq!(log, "a=0\nb=0\na=7\nb=7\na=0\nb=0\n", "{text:?}");
        assert!(text.contains("cmd=[mine]"), "{text:?}");
    }

    /// A zsh whose own .zshrc is `rc`. Returns the output and whether every
    /// prompt was marked; `None` when zsh is not installed.
    #[cfg(unix)]
    fn zsh_session(name: &str, rc: &str, lines: &[&str]) -> Option<(String, bool)> {
        let zsh = crate::platform::find_on_path("zsh")?;
        let dir = crate::test_support::unique_temp_dir(name);
        let script = dir.join("shellIntegration-rc.zsh");
        fs::write(&script, vendored_script("shellIntegration-rc.zsh")).unwrap();
        fs::write(
            dir.join(".zshrc"),
            rc.replace("{script}", script.to_str().unwrap()),
        )
        .unwrap();
        let home = dir.to_str().unwrap().to_owned();
        let env = [
            ("HOME".to_owned(), home.clone()),
            ("ZDOTDIR".to_owned(), home.clone()),
            ("HISTFILE".to_owned(), format!("{home}/hist")),
        ];
        let result = run_lines(&[zsh, "-d".to_owned(), "-i".to_owned()], &env, lines);
        fs::remove_dir_all(dir).unwrap();
        Some(result)
    }

    /// The zsh counterpart: oh-my-zsh defines zle-line-init outright, and
    /// `add-zle-hook-widget` saves the installed widget to call it later.
    #[cfg(unix)]
    #[test]
    fn zsh_integration_survives_resourcing_the_rc_file() {
        for (name, framework) in [
            (
                "rs-zsh-resource",
                "zle-line-init() { : }; zle -N zle-line-init",
            ),
            (
                "rs-zsh-azhw",
                "autoload -Uz add-zle-hook-widget; fw() { : }; \
                 add-zle-hook-widget line-init fw",
            ),
        ] {
            for rc in [
                format!("{framework}\nsource '{{script}}'\nPROMPT='> '\n"),
                // The init line is not always last.
                format!("source '{{script}}'\n{framework}\nsource '{{script}}'\nPROMPT='> '\n"),
            ] {
                let Some((text, marked)) =
                    zsh_session(name, &rc, &["source ~/.zshrc", "", "source ~/.zshrc", ""])
                else {
                    return;
                };
                assert!(marked, "{rc}\n{text:?}");
                assert!(!text.contains("maximum nested"), "{rc}\n{text:?}");
                let starts = text.matches("\x1b]6973;PS\x07").count();
                let ends = text.matches("\x1b]6973;PE\x07").count();
                assert_eq!((starts, ends), (5, 5), "{rc}\n{text:?}");
            }
        }
    }

    /// A wrapped login zsh reads each of the user's files once and ends up with
    /// the user's ZDOTDIR.
    #[cfg(unix)]
    #[test]
    fn zsh_login_session_reads_user_files_once_and_keeps_their_zdotdir() {
        let Some(zsh) = crate::platform::find_on_path("zsh") else {
            return;
        };
        let dir = crate::test_support::unique_temp_dir("rs-zsh-login");
        let (user, dotdir, shell) = (dir.join("user"), dir.join("dotdir"), dir.join("shell"));
        for d in [&user, &dotdir, &shell] {
            fs::create_dir(d).unwrap();
        }
        for (name, contents) in zsh_dotdir_contents(shell.to_str().unwrap()) {
            fs::write(dotdir.join(name), contents).unwrap();
        }
        for part in ["env", "login", "profile", "rc"] {
            let name = format!("shellIntegration-{part}.zsh");
            fs::write(shell.join(&name), vendored_script(&name)).unwrap();
        }
        for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
            fs::write(user.join(name), format!("echo '{name}' >> \"$HOME/log\"\n")).unwrap();
        }
        let env = [
            ("HOME".to_owned(), dir.display().to_string()),
            ("ZDOTDIR".to_owned(), dotdir.display().to_string()),
            ("USER_ZDOTDIR".to_owned(), user.display().to_string()),
        ];
        let argv = [zsh, "--login".to_owned(), "-d".to_owned(), "-i".to_owned()];
        let (text, marked) = run_lines(&argv, &env, &["echo \"zd=[$ZDOTDIR]\""]);
        let log = fs::read_to_string(dir.join("log")).unwrap_or_default();
        fs::remove_dir_all(&dir).unwrap();
        assert!(marked, "{text:?}");
        assert_eq!(log, ".zshenv\n.zprofile\n.zshrc\n.zlogin\n", "{text:?}");
        assert!(
            text.contains(&format!("zd=[{}]", user.display())),
            "{text:?}"
        );
    }

    /// #284: a user's `set -u` applies to what we run at each prompt too.
    #[cfg(unix)]
    #[test]
    fn prompt_hooks_work_with_unset_variables_forbidden() {
        let (text, marked, _) = bash_session(
            "rs-bash-nounset",
            "set -u\nunset PROMPT_COMMAND\nsource '{script}'\n",
            &["", "source '{script}'", "echo done"],
        );
        assert!(marked && !text.contains("unbound"), "{text:?}");
        if let Some((text, marked)) = zsh_session(
            "rs-zsh-nounset",
            "setopt nounset\nsource '{script}'\nPROMPT='> '\n",
            &["", "echo done"],
        ) {
            assert!(marked && !text.contains("parameter not set"), "{text:?}");
        }
    }

    /// #292: the directory is reported without a fork, special characters or
    /// not, and the byte-by-byte loop still escapes them.
    #[cfg(unix)]
    #[test]
    fn directories_are_escaped_without_a_subshell() {
        let lines = [r"cd ~ && mkdir 'a;b\c' && cd 'a;b\c'", ""];
        let rc = "source '{script}'\nPS1='> '\nPROMPT='> '\n";
        let (bash, marked, _) = bash_session("rs-bash-escape", rc, &lines);
        assert!(marked && bash.contains(r"/a\x3bb\\c"), "{bash:?}");
        if let Some((zsh, marked)) = zsh_session("rs-zsh-escape", rc, &lines) {
            assert!(marked && zsh.contains(r"/a\x3bb\\c"), "{zsh:?}");
        }
        let script = vendored_script("shellIntegration-rc.zsh");
        assert!(!script.contains("$(__is"), "{script}");
    }

    #[test]
    fn generated_zsh_env_login_profile_do_not_double_source_user_files() {
        for file in [".zshenv", ".zlogin", ".zprofile"] {
            let contents = generated_zsh_file(file);
            assert!(
                !contents.contains("USER_ZDOTDIR"),
                "{file} should delegate user startup sourcing to the integration script"
            );
        }
        let rc = generated_zsh_file(".zshrc");
        assert!(rc.contains("USER_ZDOTDIR"));
        assert!(rc.contains(".zshrc"));
    }

    #[test]
    fn vendored_zsh_scripts_have_expected_safe_content() {
        assert!(!vendored_script("shellIntegration-rc.zsh").contains(".zshrc"));
        assert!(vendored_script("shellIntegration-env.zsh").contains(".zshenv"));
        assert!(vendored_script("shellIntegration-login.zsh").contains(".zlogin"));
        assert!(vendored_script("shellIntegration-profile.zsh").contains(".zprofile"));
    }

    #[test]
    fn zsh_init_guards_against_execution_string() {
        let zsh_init = init_file_contents(Shell::Zsh);
        assert!(zsh_init.contains("ZSH_EXECUTION_STRING"));
    }

    /// #222: `is start` falls back to `$SHELL` — the login shell — when it
    /// cannot tell which shell started it, because `BASH_VERSION` and friends
    /// are not exported. Each init file names its own shell.
    #[test]
    fn init_files_name_their_shell() {
        for (shell, start) in [
            (Shell::Bash, "is start --shell bash"),
            (Shell::Zsh, "is start --shell zsh"),
            (Shell::Fish, "is start --shell fish"),
            (Shell::Xonsh, "'is', 'start', '--shell', 'xonsh'"),
            (
                Shell::Pwsh,
                "$start = @('start', '--shell', $(if ( $PSVersionTable.PSEdition -eq 'Core' ) { 'pwsh' } else { 'powershell' }))",
            ),
            (Shell::Nu, "^is start --shell nu"),
        ] {
            let init = init_file_contents(shell);
            assert!(init.contains(start), "{shell:?}: {init}");
        }
    }

    /// #216: `bash -i -c …` (the alias probe, or any script run that way)
    /// must not start a wrapped session.
    #[test]
    fn bash_init_guards_against_execution_string() {
        let bash_init = init_file_contents(Shell::Bash);
        assert!(bash_init.contains("BASH_EXECUTION_STRING"));
    }

    /// Resource writes go through a temp file + rename so an interrupted pass
    /// can never leave a truncated script at the final path, and no temp
    /// file lingers afterwards.
    #[test]
    fn atomic_write_replaces_exactly_and_leaves_no_temp_file() {
        let dir = crate::test_support::unique_temp_dir("rs-atomic");
        let path = dir.join("script.sh");
        fs::write(&path, "stale bytes from a previous install").unwrap();
        write_atomic(&path, "fresh\nbytes\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "fresh\nbytes\n");
        let count = fs::read_dir(&dir).unwrap().count();
        assert_eq!(count, 1, "the temp file must be gone, not lingering");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Every expected file has known content to compare against — otherwise
    /// `mismatched_files()` would silently check nothing.
    #[test]
    fn expected_contents_covers_every_vendored_and_generated_file() {
        // 10 vendored scripts + 7 init files + 4 zsh dotdir files.
        assert_eq!(
            expected_contents().len(),
            SHELL_SCRIPTS.len() + ALL_SHELLS.len() + 4
        );
        for (_, contents) in expected_contents() {
            assert!(!contents.is_empty());
        }
    }
}
