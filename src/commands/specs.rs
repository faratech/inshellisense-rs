//! `is specs` — list the loaded specs, and check your own.
//!
//! `list` enumerates loaded spec names as JSON or plain text.
//!
//! Port of upstream inshellisense's `src/commands/specs/list.ts`. Upstream emits
//! a JSON array to stdout; we match that format exactly so scripts written
//! against upstream keep working. A `--plain` flag returns one-per-line
//! output which is friendlier for manual inspection. The `--shell` flag
//! includes shell aliases in the output (upstream: list.ts:24-26).

use crate::shell::Shell;
use crate::spec;
use anyhow::Result;

pub fn list(plain: bool, shell: Option<Shell>) -> Result<()> {
    let registry = spec::Registry::new_with_defaults();
    let mut names: Vec<String> = registry
        .names()
        .into_iter()
        .filter(|n| !n.contains('/'))
        .filter(|n| !n.is_empty() && n != "-")
        .collect();
    // If --shell is given, prepend alias names (upstream: list.ts:24-26).
    if let Some(sh) = shell {
        let aliases = crate::alias::load(sh);
        let mut alias_names: Vec<String> = aliases.into_keys().collect();
        alias_names.sort();
        // An alias may have the name of a command that has a spec (#174).
        names.retain(|name| alias_names.binary_search(name).is_err());
        alias_names.append(&mut names);
        names = alias_names;
    }
    if plain {
        for name in &names {
            println!("{}", name);
        }
    } else {
        println!("{}", serde_json::to_string(&names)?);
    }
    Ok(())
}

/// `is specs validate <path>`: a file, or a directory of them.
pub fn validate(path: &std::path::Path) -> Result<()> {
    let (count, problems) = spec::validate::check_path(path);
    for problem in &problems {
        eprintln!("{problem}");
    }
    if !problems.is_empty() {
        let s = if problems.len() == 1 { "" } else { "s" };
        anyhow::bail!("{} problem{s} found", problems.len());
    }
    match count {
        0 => anyhow::bail!("{}: no .json or .toml files", path.display()),
        1 => println!("{}: valid", path.display()),
        _ => println!("{}: {count} specs, all valid", path.display()),
    }
    Ok(())
}

/// `is specs install <name>`: upstream downloads these three on request
/// because of their size. Here they are part of the binary (#297).
pub fn install(name: &str) -> Result<()> {
    if !["aws", "az", "gcloud"].contains(&name) {
        anyhow::bail!(
            "unknown optional spec `{name}`; upstream has aws, az and gcloud, and all of them are bundled"
        );
    }
    println!("`{name}` is already bundled; there is nothing to install");
    Ok(())
}
