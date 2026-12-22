//! Checks of spec files, for `is specs validate` and `is doctor`.

use super::model::{Arg, Subcommand};
use std::path::{Path, PathBuf};

/// Larger than any real spec; the biggest bundled one is about 5 MB.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The spec in a JSON or TOML file, or why there is none.
pub fn read_spec(path: &Path) -> Result<Subcommand, String> {
    // A FIFO or device in a spec directory must not block (#103).
    let raw = crate::generator::read_bounded_file_result(path, MAX_BYTES)
        .map_err(|e| format!("cannot read ({e})"))?;
    let text = String::from_utf8(raw).map_err(|_| "is not UTF-8".to_string())?;
    match path.extension().and_then(|e| e.to_str()) {
        Some("toml") => toml::from_str(&text).map_err(|e| e.to_string().trim_end().to_string()),
        Some("json") => serde_json::from_str(&text).map_err(|e| e.to_string()),
        _ => Err(
            "only .json and .toml specs can be used here; a JavaScript or TypeScript spec \
                  has to be extracted first, see tools/extractor"
                .into(),
        ),
    }
}

/// What a spec that could be read is still missing. Loading it drops these
/// parts without a word.
pub fn problems(spec: &Subcommand) -> Vec<String> {
    let mut problems = Vec::new();
    check(spec, "spec", &mut problems);
    problems
}

fn check(spec: &Subcommand, at: &str, problems: &mut Vec<String>) {
    let has_name = |names: &[String]| names.iter().any(|name| !name.trim().is_empty());
    if !has_name(&spec.names) {
        problems.push(format!("{at}: has no name"));
    }
    for (i, option) in spec.options.iter().enumerate() {
        let at = format!("{at}.options[{i}]");
        if !has_name(&option.names) {
            problems.push(format!("{at}: has no name"));
        }
        check_args(&option.args, &at, problems);
    }
    check_args(&spec.args, at, problems);
    for (i, sub) in spec.subcommands.iter().enumerate() {
        check(sub, &format!("{at}.subcommands[{i}]"), problems);
    }
}

fn check_args(args: &[Arg], at: &str, problems: &mut Vec<String>) {
    for (i, arg) in args.iter().enumerate() {
        for (n, suggestion) in arg.suggestions.iter().enumerate() {
            if suggestion.name.trim().is_empty() {
                problems.push(format!("{at}.args[{i}].suggestions[{n}]: has no name"));
            }
        }
    }
}

/// Every spec file in `dir`, or why it cannot be listed.
fn files_in(dir: &Path, depth: usize) -> Result<Vec<PathBuf>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut files = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            // Enough for any command, and an end to a link that points up.
            if depth < 8 {
                files.append(&mut files_in(&path, depth + 1)?);
            }
        } else if path.extension().is_some_and(|e| e == "json" || e == "toml") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Check a file, or every spec below a directory. Returns how many there were
/// and what is wrong with them.
pub fn check_path(path: &Path) -> (usize, Vec<String>) {
    let files = if path.is_dir() {
        match files_in(path, 0) {
            Ok(files) => files,
            Err(e) => return (0, vec![e]),
        }
    } else {
        vec![path.to_path_buf()]
    };
    let mut found = Vec::new();
    for file in &files {
        let problems = match read_spec(file) {
            Ok(spec) => problems(&spec),
            Err(e) => vec![e],
        };
        found.extend(problems.iter().map(|p| format!("{}: {p}", file.display())));
    }
    (files.len(), found)
}

/// What is wrong with the specs the user configured, for `is doctor`.
pub fn check_user_specs() -> Vec<String> {
    let dirs = super::configured_dirs().into_iter().map(PathBuf::from);
    dirs.chain(super::toml_specs())
        .flat_map(|path| check_path(&path).1)
        .collect()
}
