//! `is uninstall` — remove cached resources, preserving user config.
//!
//! Port of upstream inshellisense's `src/commands/uninstall.ts`. Deletes the
//! `~/.inshellisense/` resource tree (log/, shell/, init/, zsh-dotdir/, spec/,
//! version.txt) but leaves `~/.config/inshellisense-rs/` (user config, key
//! bindings, user specs) intact. Idempotent — re-running is safe.

use crate::{paths, resources, shell::Shell, shell_init};
use anyhow::Result;

pub fn run() -> Result<()> {
    let Some(root) = paths::resource_root() else {
        println!("is: no HOME — nothing to remove");
        return Ok(());
    };
    let touched = shell_init::remove_installed_entries()?;
    if !root.exists() {
        println!("• {} not present — nothing to do", root.display());
        println!("  user config at ~/.config/inshellisense-rs/ preserved");
        for rc in touched {
            println!("  removed init entry from {}", rc.display());
        }
        print_manual_steps();
        return Ok(());
    }
    resources::remove_all()?;
    println!("✓ removed {}", root.display());
    for rc in touched {
        println!("  removed init entry from {}", rc.display());
    }
    print_manual_steps();
    println!("  user config at ~/.config/inshellisense-rs/ preserved");
    println!("  run `cargo uninstall inshellisense-rs` to remove the binary");
    Ok(())
}

/// The profiles whose place only the shell itself knows. For nu it matters:
/// it reads `source` while parsing, so the file missing is an error at every
/// start, whatever condition the line is under (#287).
fn print_manual_steps() {
    println!("  not checked: Nushell and PowerShell profiles. If you added one, remove:");
    for (shell, profile) in [(Shell::Nu, "$nu.config-path"), (Shell::Pwsh, "$PROFILE")] {
        println!("    {profile}: {}", shell_init::source_marker(shell));
    }
}
