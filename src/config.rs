//! Global config file loader — parity port of
//! upstream inshellisense's `src/utils/config.ts`.
//!
//! Load order (last one wins per field):
//!   1. `~/.inshellisenserc` (upstream, for compat)
//!   2. `~/.config/inshellisense/rc.toml` (upstream XDG, for compat)
//!   3. `~/.config/inshellisense-rs/rc.toml` (our own)
//!
//! Every file is optional; missing files fall back to defaults. A value that
//! does not fit is reported and skipped, and costs no other setting. A file
//! that is not TOML is skipped as a whole.
//!
//! Schema (matches upstream exactly):
//!
//! ```toml
//! [bindings]
//! next_suggestion     = { key = "down",   shift = false, control = false }
//! previous_suggestion = { key = "up",     shift = false, control = false }
//! accept_suggestion   = { key = "tab",    shift = false, control = false }
//! dismiss_suggestions = { key = "escape", shift = false, control = false }
//!
//! [specs]
//! path = ["/extra/spec/dir"]   # relative paths start at this file; ~/ works
//!
//! use_aliases     = false
//! use_nerd_font   = false
//! max_suggestions = 5
//! suggestion_boundary_action = "wait"  # or "wrap", "exit"
//! ui              = "ghost"  # or "popup"
//! ```

use crate::paths;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Configs are normally a few KiB; reject special files and bound allocation.
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub bindings: Bindings,
    pub specs: SpecsConfig,
    #[serde(alias = "useAliases")]
    pub use_aliases: bool,
    #[serde(alias = "useNerdFont")]
    pub use_nerd_font: bool,
    #[serde(alias = "maxSuggestions")]
    pub max_suggestions: u8,
    #[serde(alias = "suggestionBoundaryAction")]
    pub suggestion_boundary_action: BoundaryAction,
    pub ui: UiMode,
    #[serde(alias = "descriptionWidth")]
    pub description_width: usize,
    #[serde(alias = "descriptionHeight")]
    pub description_height: usize,
    #[serde(alias = "truncateDescriptions")]
    pub truncate_descriptions: bool,
    #[serde(alias = "boxBorderStyle")]
    pub box_border_style: BoxBorderStyle,
    #[serde(alias = "activeSuggestionBackgroundColor")]
    pub active_suggestion_background_color: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bindings: Bindings::default(),
            specs: SpecsConfig::default(),
            use_aliases: false,
            use_nerd_font: false,
            max_suggestions: 5,
            suggestion_boundary_action: BoundaryAction::default(),
            ui: UiMode::Hybrid,
            description_width: crate::render::popup::DESCRIPTION_WIDTH,
            description_height: crate::render::popup::DESCRIPTION_HEIGHT,
            truncate_descriptions: true,
            box_border_style: BoxBorderStyle::default(),
            active_suggestion_background_color: "#7D56F4".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Bindings {
    #[serde(alias = "nextSuggestion")]
    pub next_suggestion: KeyBinding,
    #[serde(alias = "previousSuggestion")]
    pub previous_suggestion: KeyBinding,
    #[serde(alias = "acceptSuggestion")]
    pub accept_suggestion: KeyBinding,
    #[serde(alias = "dismissSuggestions")]
    pub dismiss_suggestions: KeyBinding,
}

impl Default for Bindings {
    fn default() -> Self {
        Self {
            next_suggestion: KeyBinding::new("down"),
            previous_suggestion: KeyBinding::new("up"),
            accept_suggestion: KeyBinding::new("tab"),
            dismiss_suggestions: KeyBinding::new("escape"),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SpecsConfig {
    pub path: Vec<String>,
}

/// Keys the schema does not define. Captured rather than dropped so a typo
/// like `maxSuggestion` is reported instead of silently doing nothing.
/// Loading stays non-fatal: an unknown key warns, it does not brick the CLI.
type Unknown = std::collections::BTreeMap<String, toml::Value>;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PartialConfig {
    bindings: PartialBindings,
    specs: PartialSpecsConfig,
    #[serde(alias = "useAliases")]
    use_aliases: Option<bool>,
    #[serde(alias = "useNerdFont")]
    use_nerd_font: Option<bool>,
    #[serde(alias = "maxSuggestions")]
    max_suggestions: Option<u8>,
    #[serde(alias = "suggestionBoundaryAction")]
    suggestion_boundary_action: Option<BoundaryAction>,
    ui: Option<UiMode>,
    #[serde(alias = "descriptionWidth")]
    description_width: Option<usize>,
    #[serde(alias = "descriptionHeight")]
    description_height: Option<usize>,
    #[serde(alias = "truncateDescriptions")]
    truncate_descriptions: Option<bool>,
    #[serde(alias = "boxBorderStyle")]
    box_border_style: Option<BoxBorderStyle>,
    #[serde(alias = "activeSuggestionBackgroundColor")]
    active_suggestion_background_color: Option<String>,
    #[serde(flatten)]
    unknown: Unknown,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PartialBindings {
    #[serde(alias = "nextSuggestion")]
    next_suggestion: Option<PartialKeyBinding>,
    #[serde(alias = "previousSuggestion")]
    previous_suggestion: Option<PartialKeyBinding>,
    #[serde(alias = "acceptSuggestion")]
    accept_suggestion: Option<PartialKeyBinding>,
    #[serde(alias = "dismissSuggestions")]
    dismiss_suggestions: Option<PartialKeyBinding>,
    #[serde(flatten)]
    unknown: Unknown,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PartialSpecsConfig {
    path: Option<Vec<String>>,
    #[serde(flatten)]
    unknown: Unknown,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PartialKeyBinding {
    key: Option<String>,
    shift: Option<bool>,
    control: Option<bool>,
    #[serde(flatten)]
    unknown: Unknown,
}

impl PartialBindings {
    fn by_name(&self) -> [(&'static str, &Option<PartialKeyBinding>); 4] {
        [
            ("next_suggestion", &self.next_suggestion),
            ("previous_suggestion", &self.previous_suggestion),
            ("accept_suggestion", &self.accept_suggestion),
            ("dismiss_suggestions", &self.dismiss_suggestions),
        ]
    }
}

impl Bindings {
    fn by_name(&self) -> [(&'static str, &KeyBinding); 4] {
        [
            ("next_suggestion", &self.next_suggestion),
            ("previous_suggestion", &self.previous_suggestion),
            ("accept_suggestion", &self.accept_suggestion),
            ("dismiss_suggestions", &self.dismiss_suggestions),
        ]
    }
}

impl PartialConfig {
    /// Fully-qualified names of every key the schema does not define.
    fn unknown_keys(&self) -> Vec<String> {
        // Upstream's, for what we have no use for (#298).
        const UPSTREAM_ONLY: [&str; 2] = ["cacheGeneratedSpecs", "cache_generated_specs"];
        let mut out: Vec<String> = self.unknown.keys().cloned().collect();
        out.retain(|key| !UPSTREAM_ONLY.contains(&key.as_str()));
        out.extend(self.specs.unknown.keys().map(|k| format!("specs.{k}")));
        out.extend(
            self.bindings
                .unknown
                .keys()
                .map(|k| format!("bindings.{k}")),
        );
        for (name, binding) in self.bindings.by_name() {
            if let Some(binding) = binding {
                out.extend(
                    binding
                        .unknown
                        .keys()
                        .map(|k| format!("bindings.{name}.{k}")),
                );
            }
        }
        out.sort();
        out
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KeyBinding {
    pub key: String,
    pub shift: bool,
    pub control: bool,
}

impl KeyBinding {
    pub fn new(key: &str) -> Self {
        Self {
            key: key.to_string(),
            shift: false,
            control: false,
        }
    }

    /// Does a raw stdin chunk match this binding?
    ///
    /// Terminal input is byte-oriented: plain keys map to one byte
    /// (`\t`, `\r`, `\x7f`), CSI sequences map to a 3+ byte escape
    /// burst (`\x1b[A` etc.). We do a straight byte-string compare
    /// against whichever sequence(s) the symbolic name represents.
    ///
    /// Lone-escape caveat: an `Esc` key press is delivered as a single
    /// `\x1b` byte, but CSI sequences also start with `\x1b`. Real
    /// terminals deliver the full CSI burst in one write(2), so we
    /// only treat a chunk as "escape" when it is *exactly* `\x1b`.
    pub fn matches(&self, bytes: &[u8]) -> bool {
        // A binding with a `shift`/`control` modifier must match the
        // modifier-encoded byte sequence — terminals encode modifiers in the
        // sequence itself (shift+Down = `\x1b[1;2B`, Ctrl-N = `\x0e`), so the
        // plain key bytes must NOT satisfy a modified binding. Default
        // bindings carry no modifiers and take the plain path below.
        if self.shift || self.control {
            return self.matches_modified(bytes);
        }
        self.matches_plain(bytes)
    }

    /// Named keys match case-insensitively: `"Tab"` and `"PageUp"`-style
    /// spellings are what people write, and an exact-case match turned them
    /// into bindings that never fired (#218). A single character is a
    /// literal and keeps its case.
    fn key_name(&self) -> std::borrow::Cow<'_, str> {
        if self.key.chars().nth(1).is_some() {
            std::borrow::Cow::Owned(self.key.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(&self.key)
        }
    }

    /// Can any input match this binding? Used to report bindings that
    /// silently replace a default with something that never fires.
    pub fn can_match(&self) -> bool {
        let key = self.key_name();
        let single_char = {
            let mut chars = key.chars();
            matches!((chars.next(), chars.next()), (Some(_), None))
        };
        if !self.shift && !self.control {
            return single_char
                || matches!(
                    key.as_ref(),
                    "up" | "down"
                        | "right"
                        | "left"
                        | "home"
                        | "end"
                        | "tab"
                        | "escape"
                        | "esc"
                        | "return"
                        | "enter"
                        | "backspace"
                        | "space"
                );
        }
        match key.as_ref() {
            "up" | "down" | "right" | "left" | "home" | "end" => true,
            "tab" => self.shift && !self.control,
            _ if single_char => {
                let c = key.chars().next().unwrap_or_default();
                if self.control {
                    !self.shift && c.is_ascii_alphabetic()
                } else {
                    true
                }
            }
            _ => false,
        }
    }

    fn matches_plain(&self, bytes: &[u8]) -> bool {
        match self.key_name().as_ref() {
            "up" => bytes == b"\x1b[A" || bytes == b"\x1bOA",
            "down" => bytes == b"\x1b[B" || bytes == b"\x1bOB",
            "right" => bytes == b"\x1b[C" || bytes == b"\x1bOC",
            "left" => bytes == b"\x1b[D" || bytes == b"\x1bOD",
            // SS3 forms (\x1bOH/\x1bOF) are what application-cursor mode
            // (DECCKM) terminals send, as with the arrows above (#111).
            "home" => bytes == b"\x1b[H" || bytes == b"\x1b[1~" || bytes == b"\x1bOH",
            "end" => bytes == b"\x1b[F" || bytes == b"\x1b[4~" || bytes == b"\x1bOF",
            "tab" => bytes == b"\t",
            "escape" | "esc" => bytes == b"\x1b",
            "return" | "enter" => bytes == b"\r" || bytes == b"\n",
            "backspace" => bytes == b"\x7f" || bytes == b"\x08",
            "space" => bytes == b" ",
            other => {
                // Single-char literal binding like "a" or "?".
                let mut chars = other.chars();
                match (chars.next(), chars.next()) {
                    (Some(_), None) => bytes == other.as_bytes(),
                    _ => false,
                }
            }
        }
    }

    /// Match a binding that carries a `shift` and/or `control` modifier.
    ///
    /// Arrow/Home/End keys use the xterm CSI form `\x1b[1;<mod><final>`
    /// where `<mod>` = 1 + shift(1) + control(4). Ctrl + a letter maps to
    /// the corresponding C0 control byte; Shift+Tab is backtab (`\x1b[Z`).
    fn matches_modified(&self, bytes: &[u8]) -> bool {
        let code = 1 + if self.shift { 1 } else { 0 } + if self.control { 4 } else { 0 };
        let csi = |fin: char| format!("\x1b[1;{code}{fin}").into_bytes();
        match self.key_name().as_ref() {
            "up" => bytes == csi('A'),
            "down" => bytes == csi('B'),
            "right" => bytes == csi('C'),
            "left" => bytes == csi('D'),
            "home" => bytes == csi('H'),
            "end" => bytes == csi('F'),
            // Shift+Tab is backtab; Ctrl+Tab has no standard sequence.
            "tab" => self.shift && !self.control && bytes == b"\x1b[Z",
            other => {
                let mut chars = other.chars();
                let (Some(c), None) = (chars.next(), chars.next()) else {
                    return false;
                };
                // Ctrl + single ASCII letter → C0 control byte (Ctrl-A=0x01).
                if self.control && !self.shift {
                    if c.is_ascii_alphabetic() {
                        return bytes == [(c.to_ascii_uppercase() as u8) & 0x1f];
                    }
                    return false;
                }
                // Shift + a character key. A terminal does not report a shift
                // bit for character keys — it reports the *shifted character*.
                // So `{ key = "a", shift = true }` must match the byte(s) for
                // `A`. Without this a shift-only character binding could never
                // match anything. Keys with no distinct shifted form (`?`) are
                // accepted as themselves.
                if self.shift && !self.control {
                    let shifted: String = c.to_uppercase().collect();
                    // Only the shifted character matches (#111): accepting
                    // the unshifted byte too made `{key="a", shift=true}`
                    // fire on plain `a`. Keys with no distinct shifted
                    // form (`?`) have shifted == other, so they still work.
                    return bytes == shifted.as_bytes();
                }
                // Ctrl+Shift+<char> has no portable encoding.
                false
            }
        }
    }
}

impl Default for KeyBinding {
    fn default() -> Self {
        Self::new("")
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UiMode {
    /// Grey ghost text inline after the cursor — PSReadLine style.
    Ghost,
    /// Interactive popup below/above the prompt with navigation.
    Popup,
    /// Both at once: grey ghost text for the top suggestion plus a
    /// navigable popup for the alternatives. Warp / fish / atuin style.
    /// This is the default when no `ui` is set.
    #[default]
    Hybrid,
}

impl UiMode {
    pub fn as_str(self) -> &'static str {
        match self {
            UiMode::Ghost => "ghost",
            UiMode::Popup => "popup",
            UiMode::Hybrid => "hybrid",
        }
    }
}

/// What the keys that move through the suggestions do at either end of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoundaryAction {
    /// Nothing.
    #[default]
    Wait,
    /// Go on at the other end.
    Wrap,
    /// Close the menu and hand the key to the shell, which goes through its
    /// history.
    Exit,
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BoxBorderStyle {
    /// Square corners: ┌─┐│└─┘ (default).
    #[default]
    Square,
    /// Rounded corners: ╭─╮│╰─╯.
    Rounded,
}

impl BoxBorderStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Square => "square",
            Self::Rounded => "rounded",
        }
    }
}

/// Load config from all known paths. Never fails — what is invalid logs a
/// warning and is skipped, so a botched config can't brick the CLI.
pub fn load() -> Config {
    let (mut cfg, problems) = read_all(&candidate_paths());
    for problem in problems {
        crate::notice::warn(format!("is: {problem}"));
    }
    if let Some(home) = paths::home() {
        let fig_build = home.join(".fig").join("autocomplete").join("build");
        if fig_build.exists() {
            let fig_build_str = fig_build.display().to_string();
            if !cfg.specs.path.contains(&fig_build_str) {
                cfg.specs.path.insert(0, fig_build_str);
            }
        }
    }
    cfg
}

/// Human-readable problems with the on-disk config files. `load()` tolerates
/// all of these; `is doctor` reports them.
pub fn diagnose() -> Vec<String> {
    read_all(&candidate_paths()).1
}

/// The effective settings of `files`, later ones overriding earlier ones, and
/// everything that is wrong with them.
fn read_all(files: &[PathBuf]) -> (Config, Vec<String>) {
    let mut cfg = Config::default();
    let mut problems = Vec::new();
    // Which file last changed each binding.
    let mut bound: [Option<&Path>; 4] = [None; 4];
    for file in files {
        let mut report = |problem: String| {
            let problem = format!("{}: {problem}", file.display());
            if !problems.contains(&problem) {
                problems.push(problem);
            }
        };
        let text = match read_config_text(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                report(format!("cannot read ({e})"));
                continue;
            }
        };
        let table = match text.parse::<toml::Table>() {
            Ok(table) => table,
            Err(e) => {
                report(format!("invalid TOML ({e})"));
                continue;
            }
        };
        let mut settings = Vec::new();
        split_settings(table, &mut Vec::new(), &mut settings);
        for (name, setting) in settings {
            let mut setting = match PartialConfig::deserialize(setting) {
                Ok(setting) => setting,
                Err(e) => {
                    let reason = e.to_string().trim().replace('\n', ", ");
                    report(format!("invalid value for `{name}`: {reason}"));
                    continue;
                }
            };
            for key in setting.unknown_keys() {
                report(format!("unknown key `{key}`"));
            }
            for (at, (_, binding)) in setting.bindings.by_name().into_iter().enumerate() {
                if binding.is_some() {
                    bound[at] = Some(file);
                }
            }
            if let Some(dirs) = &mut setting.specs.path {
                dirs.retain(|dir| !dir.trim().is_empty());
                for dir in dirs {
                    *dir = spec_dir(dir, file, paths::home());
                }
            }
            cfg = merge_partial(cfg, setting);
        }
    }
    // The binding as it came out, whichever parts of it a file named (#289).
    for ((name, binding), file) in cfg.bindings.by_name().into_iter().zip(bound) {
        if let Some(file) = file
            && !binding.can_match()
        {
            problems.push(format!(
                "{}: bindings.{name} (key `{}`, shift = {}, control = {}) can never match a key press",
                file.display(),
                binding.key,
                binding.shift,
                binding.control
            ));
        }
    }
    (cfg, problems)
}

/// Take a config apart into tables of one setting each, with its name, so that
/// one bad value costs nothing else (#163).
fn split_settings(
    table: toml::Table,
    parents: &mut Vec<String>,
    settings: &mut Vec<(String, toml::Table)>,
) {
    for (key, value) in table {
        parents.push(key.clone());
        match value {
            toml::Value::Table(inner) if !inner.is_empty() => {
                split_settings(inner, parents, settings);
            }
            value => {
                let mut setting = value;
                for key in parents.iter().rev() {
                    setting = toml::Value::Table([(key.clone(), setting)].into_iter().collect());
                }
                if let toml::Value::Table(setting) = setting {
                    settings.push((parents.join("."), setting));
                }
            }
        }
        parents.pop();
    }
}

/// A `[specs].path` entry of `file`. A relative one starts at the file, not at
/// whatever directory we are run from (#206).
fn spec_dir(dir: &str, file: &Path, home: Option<PathBuf>) -> String {
    let in_home = dir
        .strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with(std::path::is_separator));
    let path = match (in_home, home) {
        (Some(rest), Some(home)) => home.join(rest.trim_start_matches(std::path::is_separator)),
        _ => file.parent().unwrap_or(Path::new("")).join(dir),
    };
    path.display().to_string()
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut out = paths::upstream_config_files();
    if let Some(p) = paths::user_config_file() {
        out.push(p);
    }
    out
}

fn read_config_text(path: &Path) -> std::io::Result<String> {
    let bytes = crate::generator::read_bounded_file_result(path, MAX_CONFIG_BYTES)?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Merge a partially specified config into the accumulated effective config.
/// Only fields present in the file override earlier values.
fn merge_partial(mut base: Config, override_: PartialConfig) -> Config {
    merge_key(
        &mut base.bindings.next_suggestion,
        override_.bindings.next_suggestion,
    );
    merge_key(
        &mut base.bindings.previous_suggestion,
        override_.bindings.previous_suggestion,
    );
    merge_key(
        &mut base.bindings.accept_suggestion,
        override_.bindings.accept_suggestion,
    );
    merge_key(
        &mut base.bindings.dismiss_suggestions,
        override_.bindings.dismiss_suggestions,
    );
    if let Some(path) = override_.specs.path {
        base.specs.path = path;
    }
    if let Some(v) = override_.use_aliases {
        base.use_aliases = v;
    }
    if let Some(v) = override_.use_nerd_font {
        base.use_nerd_font = v;
    }
    if let Some(v) = override_.max_suggestions {
        base.max_suggestions = v;
    }
    if let Some(v) = override_.suggestion_boundary_action {
        base.suggestion_boundary_action = v;
    }
    if let Some(v) = override_.ui {
        base.ui = v;
    }
    if let Some(v) = override_.description_width {
        base.description_width = v.max(3);
    }
    if let Some(v) = override_.description_height {
        base.description_height = v.max(1);
    }
    if let Some(v) = override_.truncate_descriptions {
        base.truncate_descriptions = v;
    }
    if let Some(s) = override_.box_border_style {
        base.box_border_style = s;
    }
    if let Some(c) = override_.active_suggestion_background_color {
        base.active_suggestion_background_color = c;
    }
    base
}

fn merge_key(base: &mut KeyBinding, override_: Option<PartialKeyBinding>) {
    let Some(override_) = override_ else {
        return;
    };
    if let Some(key) = override_.key {
        base.key = key;
    }
    if let Some(shift) = override_.shift {
        base.shift = shift;
    }
    if let Some(control) = override_.control {
        base.control = control;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #218: named keys match whatever case they are written in; a single
    /// character stays a literal.
    #[test]
    fn key_names_are_case_insensitive_and_unusable_ones_are_reported() {
        for name in ["tab", "Tab", "TAB"] {
            assert!(KeyBinding::new(name).matches(b"\t"), "{name}");
        }
        assert!(KeyBinding::new("Down").matches(b"\x1b[B"));
        let backtab = KeyBinding {
            key: "Tab".into(),
            shift: true,
            control: false,
        };
        assert!(backtab.matches(b"\x1b[Z"));
        assert!(KeyBinding::new("A").matches(b"A"));
        assert!(!KeyBinding::new("A").matches(b"a"));

        for usable in ["Tab", "end", "x", "?"] {
            assert!(KeyBinding::new(usable).can_match(), "{usable}");
        }
        for unusable in ["pageup", "delete", "f1"] {
            assert!(!KeyBinding::new(unusable).can_match(), "{unusable}");
        }
        let ctrl_space = KeyBinding {
            key: "space".into(),
            shift: false,
            control: true,
        };
        assert!(!ctrl_space.can_match());

        let (_, problems) = read(&[
            "[bindings.accept_suggestion]\nkey = \"pageup\"\n[bindings.next_suggestion]\nkey = \"Down\"\n",
        ]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains(": bindings.accept_suggestion"));
    }

    /// Load `files` as if they were the config files, in this order.
    fn read(files: &[&str]) -> (Config, Vec<String>) {
        let dir = crate::test_support::unique_temp_dir("config-files");
        let write = |(n, text): (usize, &&str)| {
            let path = dir.join(format!("{n}.toml"));
            std::fs::write(&path, text).unwrap();
            path
        };
        let paths: Vec<_> = files.iter().enumerate().map(write).collect();
        let result = read_all(&paths);
        std::fs::remove_dir_all(dir).unwrap();
        result
    }

    /// #163: a value that does not fit costs that setting, not the file.
    #[test]
    fn one_invalid_value_leaves_the_others_in_effect() {
        let (cfg, problems) = read(&[r#"
max_suggestions = 300
use_aliases = true
useNerdFont = true
use_nerd_font = true
ui = "bogus"
[bindings]
dismiss_suggestions = 5
[bindings.accept_suggestion]
key = "right"
shift = "yes"
[specs]
path = ["/x"]
"#]);
        assert!(cfg.use_aliases && cfg.use_nerd_font);
        assert_eq!((cfg.max_suggestions, cfg.ui), (5, UiMode::Hybrid));
        assert_eq!(cfg.bindings.accept_suggestion.key, "right");
        assert_eq!(cfg.bindings.dismiss_suggestions.key, "escape");
        assert_eq!(cfg.specs.path.len(), 1);
        for name in [
            "max_suggestions",
            "ui",
            "bindings.dismiss_suggestions",
            "bindings.accept_suggestion.shift",
        ] {
            let expected = format!("invalid value for `{name}`");
            assert!(
                problems.iter().any(|p| p.contains(&expected)),
                "{problems:?}"
            );
        }
        assert_eq!(problems.len(), 4, "{problems:?}");
    }

    /// #289: Ctrl on the default key gives Ctrl+Tab, which no terminal sends.
    #[test]
    fn a_binding_is_checked_as_merged() {
        let ctrl = "[bindings.accept_suggestion]\ncontrol = true\n";
        let (_, problems) = read(&[ctrl]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("key `tab`, shift = false, control = true"));
        // A later file can make it usable.
        let (cfg, problems) = read(&[ctrl, "[bindings.accept_suggestion]\nkey = \"n\"\n"]);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(cfg.bindings.accept_suggestion.matches(b"\x0e"));
    }

    /// #296, #298: upstream's keys, in its spelling.
    #[test]
    fn upstream_keys_are_accepted() {
        let (cfg, problems) =
            read(&["suggestionBoundaryAction = \"wrap\"\ncacheGeneratedSpecs = false\n"]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(cfg.suggestion_boundary_action, BoundaryAction::Wrap);
        let (cfg, problems) = read(&["suggestion_boundary_action = \"stop\"\n"]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(cfg.suggestion_boundary_action, BoundaryAction::Wait);
    }

    /// #206: where a relative spec directory is does not depend on the
    /// directory we are run from.
    #[cfg(unix)]
    #[test]
    fn spec_directories_are_relative_to_the_config_file() {
        let home = || Some(PathBuf::from("/home/me"));
        let resolve = |dir| spec_dir(dir, Path::new("/etc/is/rc.toml"), home());
        assert_eq!(resolve("specs"), "/etc/is/specs");
        assert_eq!(resolve("/abs"), "/abs");
        assert_eq!(resolve("~/specs"), "/home/me/specs");
        assert_eq!(resolve("~other"), "/etc/is/~other");
    }

    #[test]
    fn config_reads_reject_oversized_inputs_and_preserve_read_errors() {
        let dir = crate::test_support::unique_temp_dir("config-bounded");
        let path = dir.join("rc.toml");
        assert_eq!(
            read_config_text(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_CONFIG_BYTES + 1).unwrap();
        drop(file);
        let error = read_config_text(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("read limit"));
        assert_eq!(read_all(std::slice::from_ref(&path)).1.len(), 1);
        std::fs::write(&path, [0xff]).unwrap();
        assert_eq!(
            read_config_text(&path).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        std::fs::write(&path, "max_suggestions = 7\n").unwrap();
        let (cfg, problems) = read_all(std::slice::from_ref(&path));
        assert_eq!((cfg.max_suggestions, problems.len()), (7, 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn config_loader_rejects_fifos_without_waiting_for_a_writer() {
        use std::os::unix::ffi::OsStrExt;
        let dir = crate::test_support::unique_temp_dir("config-fifo");
        let path = dir.join("rc.toml");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(read_all(&[path]).1.len() == 1).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("config load blocked on FIFO")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn config_reads_reject_devices() {
        assert_eq!(
            read_config_text(Path::new("/dev/zero")).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn default_has_hybrid_ui() {
        let c = Config::default();
        assert_eq!(c.ui, UiMode::Hybrid);
        assert_eq!(c.max_suggestions, 5);
        assert_eq!(c.bindings.accept_suggestion.key, "tab");
    }

    #[test]
    fn deserialize_full_config() {
        let toml_src = r#"
use_aliases = true
use_nerd_font = false
max_suggestions = 3
ui = "popup"

[bindings.accept_suggestion]
key = "right"
shift = false
control = false

[specs]
path = ["/tmp/extra"]
"#;
        let c: Config = toml::from_str(toml_src).expect("parse");
        assert!(c.use_aliases);
        assert_eq!(c.max_suggestions, 3);
        assert_eq!(c.ui, UiMode::Popup);
        assert_eq!(c.bindings.accept_suggestion.key, "right");
        assert_eq!(c.specs.path, vec!["/tmp/extra".to_string()]);
    }

    #[test]
    fn key_binding_matches_common_keys() {
        assert!(KeyBinding::new("up").matches(b"\x1b[A"));
        assert!(KeyBinding::new("down").matches(b"\x1b[B"));
        assert!(KeyBinding::new("right").matches(b"\x1b[C"));
        assert!(KeyBinding::new("left").matches(b"\x1b[D"));
        assert!(KeyBinding::new("tab").matches(b"\t"));
        assert!(KeyBinding::new("escape").matches(b"\x1b"));
        assert!(!KeyBinding::new("escape").matches(b"\x1b[A"));
        assert!(KeyBinding::new("return").matches(b"\r"));
        assert!(KeyBinding::new("return").matches(b"\n"));
        assert!(KeyBinding::new("backspace").matches(b"\x7f"));
        assert!(KeyBinding::new("backspace").matches(b"\x08"));
        assert!(!KeyBinding::new("down").matches(b"\x1b[A"));
        // #111: Home/End SS3 forms from application-cursor mode.
        assert!(KeyBinding::new("home").matches(b"\x1bOH"));
        assert!(KeyBinding::new("end").matches(b"\x1bOF"));
        assert!(KeyBinding::new("home").matches(b"\x1b[H"));
        assert!(KeyBinding::new("end").matches(b"\x1b[F"));
    }

    /// A terminal reports the shifted *character*, not a shift bit, so a
    /// shift-only character binding must match the uppercase byte. Previously
    /// this fell through to `false` and could never match any input.
    #[test]
    fn shift_only_character_binding_matches_shifted_char() {
        let shift_a = KeyBinding {
            key: "a".into(),
            shift: true,
            control: false,
        };
        assert!(shift_a.matches(b"A"));
        // #111: the unshifted key must NOT fire a shift binding.
        assert!(!shift_a.matches(b"a"));
        assert!(!shift_a.matches(b"b"));
        // A key with no distinct shifted form still matches itself.
        let shift_question = KeyBinding {
            key: "?".into(),
            shift: true,
            control: false,
        };
        assert!(shift_question.matches(b"?"));
    }

    /// Unknown / misspelled keys are surfaced rather than silently ignored.
    #[test]
    fn unknown_config_keys_are_reported() {
        let text = r#"
maxSuggestion = 7
[specs]
paths = ["/x"]
[bindings]
acceptSuggestions = { key = "tab" }
[bindings.accept_suggestion]
key = "tab"
modifier = "ctrl"
"#;
        let parsed: PartialConfig = toml::from_str(text).unwrap();
        assert_eq!(
            parsed.unknown_keys(),
            vec![
                "bindings.acceptSuggestions",
                "bindings.accept_suggestion.modifier",
                "maxSuggestion",
                "specs.paths",
            ]
        );
        // A correctly-spelled config reports nothing.
        let ok: PartialConfig = toml::from_str(
            "max_suggestions = 7
",
        )
        .unwrap();
        assert!(ok.unknown_keys().is_empty());
    }

    #[test]
    fn key_binding_honors_modifiers() {
        let ctrl_down = KeyBinding {
            key: "down".into(),
            shift: false,
            control: true,
        };
        assert!(ctrl_down.matches(b"\x1b[1;5B")); // Ctrl+Down
        assert!(!ctrl_down.matches(b"\x1b[B")); // plain Down must NOT satisfy it
        let shift_up = KeyBinding {
            key: "up".into(),
            shift: true,
            control: false,
        };
        assert!(shift_up.matches(b"\x1b[1;2A")); // Shift+Up
        assert!(!shift_up.matches(b"\x1b[A"));
        let ctrl_n = KeyBinding {
            key: "n".into(),
            shift: false,
            control: true,
        };
        assert!(ctrl_n.matches(b"\x0e")); // Ctrl-N
        let ctrl_shift_n = KeyBinding {
            key: "n".into(),
            shift: true,
            control: true,
        };
        assert!(!ctrl_shift_n.matches(b"\x0e")); // no portable encoding
        let shift_tab = KeyBinding {
            key: "tab".into(),
            shift: true,
            control: false,
        };
        assert!(shift_tab.matches(b"\x1b[Z"));
        // A plain (unmodified) binding must NOT match a modified sequence.
        assert!(!KeyBinding::new("down").matches(b"\x1b[1;5B"));
    }

    #[test]
    fn merge_override_wins_for_ui() {
        let base = Config::default();
        let over = PartialConfig {
            ui: Some(UiMode::Popup),
            max_suggestions: Some(8),
            ..PartialConfig::default()
        };
        let merged = merge_partial(base, over);
        assert_eq!(merged.ui, UiMode::Popup);
        assert_eq!(merged.max_suggestions, 8);
    }

    #[test]
    fn partial_merge_preserves_missing_fields_and_allows_false() {
        let base = Config {
            use_aliases: true,
            max_suggestions: 8,
            ui: UiMode::Popup,
            ..Config::default()
        };
        let over = PartialConfig {
            use_aliases: Some(false),
            ..PartialConfig::default()
        };
        let merged = merge_partial(base, over);
        assert!(!merged.use_aliases);
        assert_eq!(merged.max_suggestions, 8);
        assert_eq!(merged.ui, UiMode::Popup);
    }

    #[test]
    fn box_border_style_and_active_bg_support_camel_and_snake_case() {
        let toml_camel = r##"
boxBorderStyle = "rounded"
activeSuggestionBackgroundColor = "#2E7D32"
"##;
        let c1: Config = toml::from_str(toml_camel).expect("parse camelCase");
        assert_eq!(c1.box_border_style, BoxBorderStyle::Rounded);
        assert_eq!(c1.active_suggestion_background_color, "#2E7D32");

        let toml_snake = r##"
box_border_style = "rounded"
active_suggestion_background_color = "#112233"
"##;
        let c2: Config = toml::from_str(toml_snake).expect("parse snake_case");
        assert_eq!(c2.box_border_style, BoxBorderStyle::Rounded);
        assert_eq!(c2.active_suggestion_background_color, "#112233");

        let partial: PartialConfig = toml::from_str(toml_camel).unwrap();
        assert!(partial.unknown_keys().is_empty());
    }
    #[test]
    fn description_settings_accept_both_naming_styles_and_merge_by_field() {
        let original = toml::from_str(
            "descriptionWidth = 50\ndescriptionHeight = 8\ntruncateDescriptions = false",
        )
        .unwrap();
        let override_ =
            toml::from_str("description_width = 1\ntruncate_descriptions = true").unwrap();
        let cfg = merge_partial(merge_partial(Config::default(), original), override_);
        assert_eq!(
            (
                cfg.description_width,
                cfg.description_height,
                cfg.truncate_descriptions
            ),
            (3, 8, true)
        );
        let override_ = toml::from_str("description_height = 0").unwrap();
        assert_eq!(merge_partial(cfg, override_).description_height, 1);
    }
}
