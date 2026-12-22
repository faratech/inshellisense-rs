//! Shell abstraction — enum, detection, source commands, init snippets.
//!
//! Port of upstream inshellisense's `src/utils/shell.ts`. Handles the supported shells:
//!   bash, zsh, fish, pwsh (PowerShell Core), powershell (Windows),
//!   xonsh, nu (Nushell), and cmd.exe on Windows.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Pwsh,
    Powershell,
    Xonsh,
    Nu,
    #[cfg(windows)]
    Cmd,
}

/// The `source` command fish runs from `--init-command`.
///
/// fish parses that text as fish code, so the path must arrive as a quoted
/// string: an unquoted path breaks on any whitespace (`/Users/Foo Bar`), and
/// on Windows fish treats `\` as an escape outside quotes, mangling
/// `C:\Users\me\...` even without spaces. Mixed separators (`C:/Users/...`,
/// what upstream gets out of `cygpath -m`) keep Windows paths intact, and the
/// single-quoted string survives apostrophes via `resources::quote_fish`.
fn fish_source_command(script: &std::path::Path) -> String {
    let text = if cfg!(windows) {
        script.display().to_string().replace('\\', "/")
    } else {
        script.display().to_string()
    };
    format!("source '{}'", crate::resources::quote_fish(&text))
}

/// Complete spawn descriptor for `pty::run_wrapped_shell`. Computed from
/// a `Shell` value via `Shell::spawn_target`. Port of
/// upstream inshellisense's `src/isterm/pty.ts:377-429` (`convertToPtyTarget`).
pub struct SpawnTarget {
    /// The shell binary name or absolute path (passed to portable-pty).
    pub binary: String,
    /// Arguments to pass to the shell.
    pub args: Vec<String>,
    /// Extra env vars to set on the child process (on top of the parent's env
    /// + the dual-guard ISTERM/INSH_RS markers).
    pub env: Vec<(String, String)>,
}

impl Shell {
    pub fn as_str(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Zsh => "zsh",
            Shell::Fish => "fish",
            Shell::Pwsh => "pwsh",
            Shell::Powershell => "powershell",
            Shell::Xonsh => "xonsh",
            Shell::Nu => "nu",
            #[cfg(windows)]
            Shell::Cmd => "cmd",
        }
    }

    /// Compute the binary, argv, and env overrides needed to spawn this
    /// shell under a PTY with our integration script sourced at startup.
    ///
    /// `shell_dir` is the path to `~/.inshellisense/shell/` (absolute). If the
    /// directory doesn't exist yet, callers should run
    /// `crate::resources::unpack()` first.
    pub fn spawn_target(
        self,
        shell_dir: &std::path::Path,
        zsh_dotdir: &std::path::Path,
        login: bool,
    ) -> SpawnTarget {
        let path_of = |name: &str| shell_dir.join(name).display().to_string();
        let mut args: Vec<String> = Vec::new();
        let mut env: Vec<(String, String)> = Vec::new();
        let binary = self.as_str().to_string();

        match self {
            Shell::Bash => {
                args.push("--init-file".into());
                args.push(path_of("shellIntegration.bash"));
                // Tells shellIntegration.bash that bash did *not* read the
                // user's startup files itself, so the script must source them.
                // Unset by the script, so nested shells don't re-source them.
                env.push(("INSH_RS_BASH_INIT_FILE".into(), "1".into()));
            }
            Shell::Zsh => {
                // Preserve the user's original ZDOTDIR (so their .zshrc etc.
                // can still be sourced from the wrapper scripts) and point
                // zsh at our isolated dotdir.
                if let Some(dir) = crate::paths::user_zdotdir() {
                    env.push(("USER_ZDOTDIR".into(), dir.display().to_string()));
                }
                env.push(("ZDOTDIR".into(), zsh_dotdir.display().to_string()));
            }
            Shell::Fish => {
                args.push("--init-command".into());
                args.push(fish_source_command(
                    &shell_dir.join("shellIntegration.fish"),
                ));
            }
            Shell::Pwsh | Shell::Powershell => {
                args.push("-NoExit".into());
                args.push("-Command".into());
                args.push(format!(
                    "try {{ . '{}' }} catch {{}}",
                    crate::resources::quote_pwsh(&path_of("shellIntegration.ps1"))
                ));
            }
            Shell::Xonsh => {
                // Include existing user configs so our wrapper doesn't
                // shadow them — matches upstream's ordering.
                args.push("--rc".into());
                if let Some(home) = crate::paths::home() {
                    let candidates = [home.join(".xonshrc"), home.join(".config/xonsh/rc.xsh")];
                    for c in &candidates {
                        if c.exists() {
                            args.push(c.display().to_string());
                        }
                    }
                }
                args.push(path_of("shellIntegration.xsh"));
            }
            Shell::Nu => {
                args.push("--execute".into());
                args.push(format!(
                    "source \"{}\"",
                    crate::resources::quote_nu(&path_of("shellIntegration.nu"))
                ));
            }
            #[cfg(windows)]
            Shell::Cmd => {
                // cmd.exe uses the PROMPT env var for OSC 6973 markers.
                // No shell integration script needed. `$P` expands to the
                // current drive and path — without the CWD marker the tracker
                // never learned the directory, so filepath completion resolved
                // against an empty base.
                env.push((
                    "PROMPT".into(),
                    // `$P` is the raw path; cmd cannot escape it, so it goes
                    // out under CWDRAW, which the scanner does not unescape
                    // (`C:\proj\x64` read back as `C:\projd`, #225).
                    "\x1b]6973;PS\x07\x1b]6973;CWDRAW;$P\x07$P$G \x1b]6973;PE\x07".into(),
                ));
            }
        }

        if login {
            match self {
                // Bash deliberately gets no `--login`. An interactive *login*
                // bash ignores `--init-file` outright and reads
                // `~/.bash_profile` instead, so passing both silently dropped
                // the shell integration. `shellIntegration.bash` performs the
                // login startup sequence itself when `ISTERM_LOGIN` is set.
                Shell::Bash => {}
                Shell::Zsh | Shell::Fish | Shell::Xonsh | Shell::Nu => {
                    args.insert(0, "--login".into())
                }
                // `-Login` exists only in PowerShell 7+ (added in
                // 7.0-preview.3). Windows PowerShell 5.1 — the `powershell`
                // binary shipped on every Windows install — has no such host
                // parameter: it falls back to treating the whole command line
                // as -Command text, fails on `-Login`, and exits without ever
                // starting a session. Legacy powershell therefore starts
                // without it; PowerShell loads profiles either way, so a
                // login-flavored start is what it does by default.
                Shell::Pwsh => args.insert(0, "-Login".into()),
                Shell::Powershell => {}
                #[cfg(windows)]
                Shell::Cmd => {} // cmd has no login concept
            }
        }

        SpawnTarget { binary, args, env }
    }

    /// Filename for the generated init file in ~/.inshellisense/init/<shell>/<file>.
    pub fn init_file_name(self) -> &'static str {
        match self {
            Shell::Bash => "init.sh",
            Shell::Zsh => "init.zsh",
            Shell::Fish => "init.fish",
            Shell::Pwsh | Shell::Powershell => "init.ps1",
            Shell::Xonsh => "init.xsh",
            Shell::Nu => "init.nu",
            #[cfg(windows)]
            Shell::Cmd => "init.cmd",
        }
    }

    /// Path to the shell's user rc file, if any. None means "pick at runtime".
    pub fn rc_file_relative(self) -> Option<&'static str> {
        match self {
            Shell::Bash => Some(".bashrc"),
            Shell::Zsh => Some(".zshrc"),
            Shell::Fish => Some(".config/fish/config.fish"),
            Shell::Xonsh => Some(".xonshrc"),
            // pwsh / powershell / nu resolve their profile path dynamically
            // ($PROFILE for PowerShell, $env.config for nu) — handled in P3.
            _ => None,
        }
    }
}

impl Shell {
    /// The shell behind a process name or the path of its executable:
    /// `/usr/bin/zsh`, `-bash` (a login shell), `pwsh.exe`.
    fn from_program(program: &str) -> Option<Self> {
        let name = program.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        match name.strip_prefix('-').unwrap_or(name) {
            "bash" => Some(Shell::Bash),
            "zsh" => Some(Shell::Zsh),
            "fish" => Some(Shell::Fish),
            "pwsh" => Some(Shell::Pwsh),
            "powershell" => Some(Shell::Powershell),
            "xonsh" => Some(Shell::Xonsh),
            "nu" => Some(Shell::Nu),
            #[cfg(windows)]
            "cmd" => Some(Shell::Cmd),
            _ => None,
        }
    }
}

/// Detect the shell we were run from. Port of `inferShell` at upstream
/// inshellisense's `src/utils/shell.ts:173-200`.
pub fn detect() -> Shell {
    detect_from(crate::platform::parent_process_name().as_deref(), |name| {
        std::env::var(name).ok()
    })
}

/// The process that ran us is the best evidence (#288): `$SHELL` is the login
/// shell, whichever one is in use, and the version variables are either not
/// exported at all or inherited from a shell further out.
fn detect_from(parent: Option<&str>, var: impl Fn(&str) -> Option<String>) -> Shell {
    if let Some(shell) = parent.and_then(Shell::from_program) {
        return shell;
    }
    // Set but empty, as a CI job or parent process leaves it, is not set (#204).
    let var = |name| var(name).filter(|value| !value.trim().is_empty());
    for (name, shell) in [
        ("NU_VERSION", Shell::Nu),
        ("XONSHRC", Shell::Xonsh),
        ("XONSH_INTERACTIVE", Shell::Xonsh),
        ("FISH_VERSION", Shell::Fish),
        ("ZSH_VERSION", Shell::Zsh),
        ("BASH_VERSION", Shell::Bash),
    ] {
        if var(name).is_some() {
            return shell;
        }
    }
    if let Some(shell) = var("SHELL").as_deref().and_then(Shell::from_program) {
        return shell;
    }
    // Fallback: platform-specific default.
    #[cfg(windows)]
    {
        // Prefer pwsh (PowerShell Core), then legacy powershell, then cmd.
        if crate::platform::find_on_path("pwsh").is_some() {
            return Shell::Pwsh;
        }
        if crate::platform::find_on_path("powershell").is_some() {
            return Shell::Powershell;
        }
        Shell::Cmd
    }
    #[cfg(not(windows))]
    Shell::Bash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detected(parent: Option<&str>, vars: &[(&str, &str)]) -> Shell {
        detect_from(parent, |name| {
            let (_, value) = vars.iter().find(|(known, _)| *known == name)?;
            Some(value.to_string())
        })
    }

    #[test]
    fn detection_uses_the_environment_without_a_shell_for_a_parent() {
        assert_eq!(
            detected(None, &[("ZSH_VERSION", "5.9"), ("SHELL", "/bin/bash")]),
            Shell::Zsh
        );
        assert_eq!(
            detected(Some("cargo"), &[("SHELL", r"C:\Git\usr\bin\fish.exe")]),
            Shell::Fish
        );
    }

    /// #288: fish does not export `FISH_VERSION`, so fish under
    /// `SHELL=/bin/bash` was taken for bash.
    #[test]
    fn the_parent_process_decides_which_shell_it_is() {
        for (parent, shell) in [
            ("fish", Shell::Fish),
            ("-zsh", Shell::Zsh),
            ("/usr/local/bin/nu", Shell::Nu),
            ("PowerShell.EXE", Shell::Powershell),
        ] {
            let vars = [("SHELL", "/bin/bash"), ("BASH_VERSION", "5.2")];
            assert_eq!(detected(Some(parent), &vars), shell, "{parent}");
        }
    }

    /// #204: `NU_VERSION=` made `is start` look for a shell that is not there.
    #[test]
    fn empty_shell_variables_are_ignored() {
        let empty = [
            ("NU_VERSION", ""),
            ("XONSHRC", " "),
            ("FISH_VERSION", ""),
            ("ZSH_VERSION", ""),
            ("SHELL", "/bin/zsh"),
        ];
        assert_eq!(detected(None, &empty), Shell::Zsh);
    }

    /// #167: the path is data, whatever characters it has.
    #[test]
    fn powershell_and_nu_targets_quote_the_path() {
        let dir = std::path::Path::new("/tmp/it's \"$HOME`x");
        let command = |shell: Shell| shell.spawn_target(dir, dir, false).args.pop().unwrap();
        assert_eq!(
            command(Shell::Pwsh).replace('\\', "/"),
            "try { . '/tmp/it''s \"$HOME`x/shellIntegration.ps1' } catch {}"
        );
        #[cfg(unix)]
        assert_eq!(
            command(Shell::Nu),
            "source \"/tmp/it's \\\"$HOME`x/shellIntegration.nu\""
        );
    }

    #[test]
    fn init_file_names() {
        assert_eq!(Shell::Bash.init_file_name(), "init.sh");
        assert_eq!(Shell::Zsh.init_file_name(), "init.zsh");
        assert_eq!(Shell::Fish.init_file_name(), "init.fish");
        assert_eq!(Shell::Pwsh.init_file_name(), "init.ps1");
        assert_eq!(Shell::Powershell.init_file_name(), "init.ps1");
        assert_eq!(Shell::Xonsh.init_file_name(), "init.xsh");
        assert_eq!(Shell::Nu.init_file_name(), "init.nu");
    }

    /// An interactive *login* bash ignores `--init-file` and reads
    /// `~/.bash_profile` instead, so passing both silently dropped the shell
    /// integration. `shellIntegration.bash` replays the login sequence itself
    /// when `ISTERM_LOGIN` is set, so bash must not be given `--login`.
    #[test]
    fn login_bash_keeps_init_file_and_drops_login_flag() {
        let shell_dir = std::path::Path::new("/tmp/shell");
        let zsh_dotdir = std::path::Path::new("/tmp/zdot");
        let target = Shell::Bash.spawn_target(shell_dir, zsh_dotdir, true);
        assert!(
            !target.args.iter().any(|a| a == "--login"),
            "bash must not be spawned with --login: {:?}",
            target.args
        );
        assert_eq!(target.args[0], "--init-file");
        assert!(target.args[1].ends_with("shellIntegration.bash"));
        // Tells the script that bash skipped the user's startup files.
        assert!(
            target
                .env
                .iter()
                .any(|(k, v)| k == "INSH_RS_BASH_INIT_FILE" && v == "1")
        );
    }

    /// Other shells still honor `--login`; only bash has the conflict.
    #[test]
    fn login_zsh_still_gets_login_flag() {
        let target = Shell::Zsh.spawn_target(
            std::path::Path::new("/tmp/shell"),
            std::path::Path::new("/tmp/zdot"),
            true,
        );
        assert_eq!(target.args.first().map(String::as_str), Some("--login"));
    }

    /// fish parses `--init-command` as fish code. An unquoted path broke on
    /// any whitespace in `$HOME` (fish then sourced `/tmp/is`, printing
    /// "No such file or directory" and loading no OSC 6973 hooks at all).
    #[test]
    fn fish_source_command_quotes_the_path() {
        let cmd = fish_source_command(std::path::Path::new(
            "/tmp/is home/.inshellisense/shell/shellIntegration.fish",
        ));
        assert_eq!(
            cmd,
            "source '/tmp/is home/.inshellisense/shell/shellIntegration.fish'"
        );
    }

    /// A single quote in `$HOME` must not close the quoted string and leave
    /// the rest of the path as fish code.
    #[test]
    fn fish_source_command_escapes_apostrophes() {
        let cmd = fish_source_command(std::path::Path::new(
            "/home/o'brien/.inshellisense/shell/shellIntegration.fish",
        ));
        assert_eq!(
            cmd,
            "source '/home/o\\'brien/.inshellisense/shell/shellIntegration.fish'"
        );
    }

    /// The spawn target itself carries the quoting, not just the helper.
    #[test]
    fn fish_spawn_target_quotes_the_init_path() {
        let target = Shell::Fish.spawn_target(
            std::path::Path::new("/tmp/is home/shell"),
            std::path::Path::new("/tmp/zdot"),
            false,
        );
        assert_eq!(target.args[0], "--init-command");
        assert_eq!(
            target.args[1],
            "source '/tmp/is home/shell/shellIntegration.fish'"
        );
    }

    /// `-Login` is a PowerShell 7+ parameter. Windows PowerShell 5.1 has no
    /// such host parameter: it fails on `-Login` and exits without starting
    /// any session, so `is start --login --shell powershell` must launch the
    /// shell bare instead.
    #[test]
    fn login_legacy_powershell_drops_the_login_flag() {
        let target = Shell::Powershell.spawn_target(
            std::path::Path::new("/tmp/shell"),
            std::path::Path::new("/tmp/zdot"),
            true,
        );
        assert!(
            !target.args.iter().any(|a| a == "-Login"),
            "powershell 5.1 cannot accept -Login: {:?}",
            target.args
        );
        assert_eq!(target.args[0], "-NoExit");
        assert!(target.args[2].contains("shellIntegration.ps1"));
    }

    /// pwsh 7+ does know `-Login`, so it keeps it.
    #[test]
    fn login_pwsh_keeps_the_login_flag() {
        let target = Shell::Pwsh.spawn_target(
            std::path::Path::new("/tmp/shell"),
            std::path::Path::new("/tmp/zdot"),
            true,
        );
        assert_eq!(target.args.first().map(String::as_str), Some("-Login"));
    }
}
