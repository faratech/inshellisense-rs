//! Resource path helpers — centralized so the path layout can be audited
//! in one place.
//!
//! The layout mirrors upstream inshellisense's `~/.inshellisense/` tree,
//! keeping that path for runtime resources. User config stays under the XDG-standard
//! `~/.config/inshellisense-rs/` per our own convention.
//!
//! ```text
//! ~/.inshellisense/
//!   version.txt              # package version that unpacked this tree
//!   log/                     # verbose-mode debug logs
//!   shell/                   # canonical shell integration scripts
//!     shellIntegration.bash
//!     shellIntegration-env.zsh
//!     shellIntegration-login.zsh
//!     shellIntegration-profile.zsh
//!     shellIntegration-rc.zsh
//!     shellIntegration.fish
//!     shellIntegration.ps1
//!     shellIntegration.xsh
//!     shellIntegration.nu
//!   init/                    # per-shell generated init files
//!     bash/init.sh
//!     zsh/init.zsh
//!     fish/init.fish
//!     pwsh/init.ps1
//!     powershell/init.ps1
//!     xonsh/init.xsh
//!     nu/init.nu
//!   zsh-dotdir/              # ZDOTDIR isolation target for zsh
//!     .zshenv
//!     .zshrc
//!     .zlogin
//!     .zprofile
//!   spec/                    # extras specs (loaded via INSH_RS_SPECS_DIR)
//! ```

use crate::shell::Shell;
use std::path::PathBuf;

/// Read an env var as an *absolute* directory path.
///
/// An empty or relative value is rejected rather than being joined onto the
/// current directory: `HOME=` used to resolve `~/.inshellisense` to a
/// project-local `.inshellisense`, which `is uninstall` would then delete.
fn absolute_dir_var(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    if value.is_empty() {
        return None;
    }
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

pub fn home() -> Option<PathBuf> {
    // Unix: $HOME. Windows: $USERPROFILE.
    #[cfg(unix)]
    {
        absolute_dir_var("HOME")
    }
    #[cfg(windows)]
    {
        absolute_dir_var("USERPROFILE")
    }
}

/// Config dir. Unix: `$XDG_CONFIG_HOME` or `~/.config`.
/// Windows: `$APPDATA` (`C:\Users\<user>\AppData\Roaming`).
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        absolute_dir_var("APPDATA")
    }
    #[cfg(unix)]
    {
        absolute_dir_var("XDG_CONFIG_HOME").or_else(|| home().map(|h| h.join(".config")))
    }
}

/// Where shells other than bash and zsh keep their history:
/// `$XDG_DATA_HOME` or `~/.local/share`.
pub fn data_dir() -> Option<PathBuf> {
    absolute_dir_var("XDG_DATA_HOME").or_else(|| home().map(|h| h.join(".local").join("share")))
}

/// `~/.inshellisense/` — the resource root.
pub fn resource_root() -> Option<PathBuf> {
    home().map(|h| h.join(".inshellisense"))
}

pub fn version_file() -> Option<PathBuf> {
    resource_root().map(|r| r.join("version.txt"))
}

pub fn log_dir() -> Option<PathBuf> {
    resource_root().map(|r| r.join("log"))
}

/// `~/.inshellisense/shell/` — vendored shell integration scripts.
pub fn shell_dir() -> Option<PathBuf> {
    resource_root().map(|r| r.join("shell"))
}

/// `~/.inshellisense/init/<shell>/` — the per-shell generated init file directory.
pub fn init_dir(shell: Shell) -> Option<PathBuf> {
    resource_root().map(|r| r.join("init").join(shell.as_str()))
}

/// `~/.inshellisense/init/<shell>/init.<ext>` — the actual generated init file.
pub fn init_file(shell: Shell) -> Option<PathBuf> {
    init_dir(shell).map(|d| d.join(shell.init_file_name()))
}

/// `~/.inshellisense/zsh-dotdir/` — the isolated ZDOTDIR for zsh wrapping.
pub fn zsh_dotdir() -> Option<PathBuf> {
    resource_root().map(|r| r.join("zsh-dotdir"))
}

/// `~/.inshellisense/spec/` — runtime extras spec loader target.
pub fn spec_dir() -> Option<PathBuf> {
    resource_root().map(|r| r.join("spec"))
}

/// User-config root. XDG-standard: `~/.config/inshellisense-rs/`.
pub fn user_config_dir() -> Option<PathBuf> {
    config_dir().map(|c| c.join("inshellisense-rs"))
}

/// `~/.config/inshellisense-rs/rc.toml` — the primary config file path.
pub fn user_config_file() -> Option<PathBuf> {
    user_config_dir().map(|d| d.join("rc.toml"))
}

/// `~/.config/inshellisense-rs/specs/` — user-authored TOML specs.
pub fn user_specs_dir() -> Option<PathBuf> {
    user_config_dir().map(|d| d.join("specs"))
}

/// Upstream-compat config file paths. Read-only (we don't write to these).
pub fn upstream_config_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = home() {
        out.push(home.join(".inshellisenserc"));
    }
    if let Some(cfg) = config_dir() {
        out.push(cfg.join("inshellisense").join("rc.toml"));
    }
    out
}

/// The directory zsh reads the *user's* startup files from.
///
/// While a wrapped zsh starts, `ZDOTDIR` names our own wrapper directory and
/// `USER_ZDOTDIR` the user's. Taking `ZDOTDIR` at face value there made
/// `is init zsh --install-rc` edit a generated file that the next start
/// overwrites.
pub fn user_zdotdir() -> Option<PathBuf> {
    let ours = zsh_dotdir();
    ["ZDOTDIR", "USER_ZDOTDIR"]
        .into_iter()
        .filter_map(absolute_dir_var)
        .find(|dir| Some(dir) != ours.as_ref())
        .or_else(home)
}

/// Resolve a shell's rc file (absolute path). Returns None for shells
/// whose rc file needs runtime resolution (e.g. pwsh's `$PROFILE`).
///
/// zsh and fish relocate their rc files via `$ZDOTDIR` and
/// `$XDG_CONFIG_HOME`. Ignoring those wrote the init snippet to a file the
/// shell never reads, so `is init` silently had no effect.
pub fn shell_rc_file(shell: Shell) -> Option<PathBuf> {
    match shell {
        Shell::Zsh => Some(user_zdotdir()?.join(".zshrc")),
        #[cfg(unix)]
        Shell::Fish => Some(config_dir()?.join("fish").join("config.fish")),
        _ => Some(home()?.join(shell.rc_file_relative()?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `absolute_dir_var` is the guard that keeps an empty or relative `HOME`
    /// from resolving `~/.inshellisense` to a project-local directory that
    /// `is uninstall` would then delete.
    #[test]
    fn absolute_dir_var_rejects_empty_and_relative() {
        let name = "INSH_RS_PATHS_TEST";
        for value in ["", "relative/dir", "."] {
            // SAFETY: a test-only variable no other thread reads.
            unsafe { std::env::set_var(name, value) };
            assert_eq!(absolute_dir_var(name), None, "value {value:?}");
        }
        // `/abs/dir` has no drive, so it is not absolute on Windows.
        let absolute = if cfg!(windows) {
            r"C:\abs\dir"
        } else {
            "/abs/dir"
        };
        unsafe { std::env::set_var(name, absolute) };
        assert_eq!(absolute_dir_var(name), Some(PathBuf::from(absolute)));
        unsafe { std::env::remove_var(name) };
        assert_eq!(absolute_dir_var(name), None);
    }
}
