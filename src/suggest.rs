//! Suggestion engine — maps a command line + cwd to either a tail-string
//! ghost suggestion (current renderer's interface) or a structured
//! `Vec<Suggestion>` (phase 2 consumers).
//!
//! Phase 1 keeps the old `suggest(line, cwd) -> Option<String>` method so
//! the PTY renderer keeps working. Phase 2 introduces `suggest_blob()`
//! returning `Vec<Suggestion>` for inspection via `is complete`.

use crate::generator;
use crate::history;
use crate::shell::Shell;
use crate::spec::{
    self, Registry,
    filter::{ci_starts_with, matches, path_match},
    model::{Arg, FilterStrategy, Opt, Subcommand, Suggestion, SuggestionType},
    parser::CommandToken,
    resolver::{self, ResolveResult},
};
use std::collections::HashMap;

pub(crate) struct Completion {
    pub suggestions: Vec<Suggestion>,
    pub active_token: Option<CommandToken>,
    pub argument_description: Option<String>,
}

pub struct Engine {
    registry: Registry,
    history: Vec<String>,
    /// mtime of the history file the current snapshot was read from.
    history_revision: Option<std::time::SystemTime>,
    aliases: HashMap<String, String>,
    /// True for offline `complete` queries. Upstream's offline `complete`
    /// has no live shell-session history, so the `history` template must
    /// yield nothing here (otherwise `curl ` returns `exit, ls, cd ..`).
    /// The interactive PTY engine leaves this false.
    offline: bool,
    /// Active shell context. Used for shell-specific aliases/builtins such as
    /// PowerShell's `ls` alias for `Get-ChildItem`.
    shell: Option<Shell>,
}

impl Engine {
    pub fn new(registry: Registry, history: Vec<String>) -> Self {
        Self {
            registry,
            history,
            history_revision: None,
            aliases: HashMap::new(),
            offline: false,
            shell: None,
        }
    }

    /// Reload the ghost-text history if the shell has written to its history
    /// file since the last load. The snapshot taken at startup went stale the
    /// moment the user ran their first command.
    pub fn refresh_history(&mut self) {
        let Some(shell) = self.shell else {
            return;
        };
        let revision = history::revision(shell);
        if revision.is_some() && revision == self.history_revision {
            return;
        }
        self.history_revision = revision;
        self.history = history::load_for(shell);
    }

    /// Add the utilities of an installed coreutils to the registry.
    pub fn add_coreutils(&mut self, coreutils: &'static crate::coreutils::Coreutils) {
        self.registry.add_coreutils(coreutils);
    }

    /// The history file revision the current snapshot was read at.
    pub fn history_revision(&self) -> Option<std::time::SystemTime> {
        self.history_revision
    }

    /// Replace the history snapshot with one read at `revision`.
    pub fn set_history(&mut self, history: Vec<String>, revision: Option<std::time::SystemTime>) {
        self.history = history;
        self.history_revision = revision;
    }

    pub fn set_aliases(&mut self, aliases: HashMap<String, String>) {
        self.aliases = aliases;
    }

    /// Mark this engine as serving offline `complete` queries (suppresses
    /// the shell-history template, matching upstream).
    pub fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
    }

    pub fn set_shell(&mut self, shell: Shell) {
        self.shell = Some(shell);
    }

    /// The wrapped shell this engine was configured for, if any.
    pub fn shell(&self) -> Option<Shell> {
        self.shell
    }

    /// Ghost-text tail: the portion of the top suggestion after the current
    /// partial token.
    pub fn suggest(&self, line: &str, cwd: &str) -> Option<String> {
        if line.trim().is_empty() {
            return None;
        }
        let (blob, active_token) = self.suggest_blob_with_token(line, cwd);
        // Use the resolver's whole required value, including any `=` parts.
        // Trailing whitespace starts a new, empty word to complete.
        let partial = match active_token {
            Some(token) => token.token,
            None if line.ends_with(char::is_whitespace) => String::new(),
            None => return None,
        };
        if let Some(top) = blob.first()
            && let Some(tail) = ci_tail(top.match_name.as_deref().unwrap_or(&top.name), &partial)
        {
            return Some(tail);
        }
        // Fallback to history.
        self.history_tail(line)
    }

    /// `suggest`'s history fallback on its own: the rest of the newest
    /// history entry that extends `line`.
    ///
    /// The interactive loop already holds the ranked suggestions and builds
    /// the ghost for the active one itself (quoted, like popup accept). It
    /// needs this tail separately so it can tell the user's own command text,
    /// which is inserted verbatim, from a suggestion name, which is not.
    pub fn history_tail(&self, line: &str) -> Option<String> {
        if self.offline || line.trim().is_empty() {
            return None;
        }
        // Same gate as `suggest`: nothing is left to type for a complete
        // last token (#67).
        current_partial(line, self.shell)?;
        history::best_match(&self.history, line).map(|full| full[line.len()..].to_string())
    }

    /// Full suggestion blob — sorted and filtered.
    pub fn suggest_blob(&self, line: &str, cwd: &str) -> Vec<Suggestion> {
        self.suggest_blob_with_token(line, cwd).0
    }

    /// Suggestions and the resolved incomplete word used for replacement.
    /// A trailing complete word has no active token. Unknown commands and
    /// first-word completion retain the shell-aware parser's partial token.
    pub fn suggest_blob_with_token(
        &self,
        line: &str,
        cwd: &str,
    ) -> (Vec<Suggestion>, Option<CommandToken>) {
        let result = self.completion(line, cwd);
        (result.suggestions, result.active_token)
    }

    pub(crate) fn completion(&self, line: &str, cwd: &str) -> Completion {
        let mut active_token = None;
        let mut argument_description = None;
        let suggestions =
            self.suggest_blob_inner(line, cwd, &mut active_token, &mut argument_description);
        Completion {
            suggestions,
            active_token,
            argument_description,
        }
    }

    fn suggest_blob_inner(
        &self,
        line: &str,
        cwd: &str,
        active_token: &mut Option<CommandToken>,
        argument_description: &mut Option<String>,
    ) -> Vec<Suggestion> {
        let original_tokens = spec::parse_command_for(line, flavor_of(self.shell));
        *active_token = original_tokens.last().filter(|t| !t.complete).cloned();
        if original_tokens.is_empty() {
            return Vec::new();
        }

        // `git log > <TAB>`: a file, whatever the command takes (#182).
        if let Some(target) = original_tokens.last().filter(|t| t.is_redirect_target) {
            return self.redirect_targets(cwd, &target.token);
        }

        // `LANG=C git ch`: assignments come before the command word (#152).
        let flavor = flavor_of(self.shell);
        let first_word = spec::parser::leading_assignments(&original_tokens, flavor);
        // First-word completion — when the user has typed exactly one
        // token with no trailing space, they are *still typing the
        // command name*. Include both spec names and alias names,
        // with aliases at priority 100 (upstream: runtime.ts:412-426).
        if original_tokens.len() == first_word + 1 && !original_tokens[first_word].complete {
            let cmd = &original_tokens[first_word].token;
            let results = self.top_level_name_matches(cmd);
            // Add matching aliases (priority 100, type Shortcut), sorted alphabetically.
            let mut alias_results = Vec::new();
            let mut sorted_aliases: Vec<_> = self.aliases.iter().collect();
            sorted_aliases.sort_by_key(|(k, _)| *k);
            for (name, value) in sorted_aliases {
                if ci_starts_with(name, cmd) {
                    alias_results.push(Suggestion {
                        name: name.clone(),
                        description: Some(value.clone()),
                        suggestion_type: SuggestionType::Shortcut,
                        priority: Some(100),
                        ..Default::default()
                    });
                }
            }
            let mut combined = alias_results;
            combined.extend(results);
            return dedup_by_name(combined);
        }

        // Expand aliases before resolving — if the first word in the active
        // command segment is an alias, suggestions should reflect the expanded
        // command (upstream: runtime.ts:110).
        let expanded = crate::alias::expand_active_segment_for(line, &self.aliases, flavor);
        let tokens = if expanded == line {
            original_tokens
        } else {
            spec::parse_command_for(&expanded, flavor)
        };
        let tokens = &tokens[spec::parser::leading_assignments(&tokens, flavor)..];
        let Some(cmd) = tokens.first().map(|t| &t.token) else {
            return Vec::new();
        };

        // PowerShell and cmd resolve names case-insensitively.
        let case_insensitive = match self.shell {
            Some(Shell::Pwsh) | Some(Shell::Powershell) => true,
            #[cfg(windows)]
            Some(Shell::Cmd) => true,
            _ => false,
        };
        let shell_root = shell_command_override(self.shell, cmd);
        // The root lookup must honor that case-insensitivity too (#106):
        // `Git ch` in pwsh found no spec at all while `git ch` worked.
        let Some(root) = shell_root.as_ref().or_else(|| {
            self.registry.get(cmd).or_else(|| {
                if case_insensitive {
                    self.registry.get(&cmd.to_lowercase())
                } else {
                    None
                }
            })
        }) else {
            return Vec::new();
        };
        let result = resolver::resolve_with_options(&self.registry, root, tokens, case_insensitive);
        if let Some(partial) = result.active_partial {
            *active_token = Some(partial.clone());
        }

        let partial = result
            .active_partial
            .map(|t| t.token.clone())
            .unwrap_or_default();

        let mut candidates: Vec<Suggestion> = Vec::new();

        // Trailing space or partial that doesn't start with '-'? Offer
        // subcommand names. But while an option's argument is the active
        // arg (`git commit -m <TAB>`), the next word is that argument's
        // value — never a subcommand or another option (#95). The resolver
        // already reports this as `from_option`; it was never read here.
        // Ask the tokenizer, not the line: a space inside quotes ends no word.
        let trailing_space = tokens.last().is_none_or(|t| t.complete);
        let completing_option = !trailing_space
            && (partial.starts_with('-') || partial_matches_option(&result, &partial));
        // Some options have no dash (`hardhat config`), so a word can be the
        // start of an option and of a subcommand (#245).
        let completing_name = !trailing_space && !partial.starts_with('-');
        if result.from_option || !completing_option || result.end_of_options {
            *argument_description = result
                .active_arg
                .and_then(|arg| arg.description.as_ref().or(arg.name.as_ref()).cloned());
        }

        if !result.from_option && (trailing_space || completing_name) {
            for s in &result.subcommand.subcommands {
                if s.hidden && !s.names.contains(&partial) {
                    continue;
                }
                // Upstream picks the longest name when there's no
                // partial, and the first matching name otherwise
                // (from runtime/suggestion.ts::filter). Match exactly.
                let Some(name) = pick_primary(&s.names, &partial) else {
                    continue;
                };
                candidates.push(Suggestion {
                    name,
                    all_names: s.names.clone(),
                    description: s.description.clone(),
                    suggestion_type: SuggestionType::Subcommand,
                    priority: Some(s.priority.unwrap_or(50)),
                    // Carry the spec's own metadata through. Dropping it meant
                    // the UI could never mark a destructive subcommand as
                    // dangerous, nor show its icon or display name.
                    display_name: s.display_name.clone(),
                    icon: s.icon.clone(),
                    is_dangerous: s.is_dangerous,
                    deprecated: s.deprecated,
                    hidden: s.hidden,
                    ..Default::default()
                });
            }
        }

        if !result.from_option && (trailing_space || completing_option) {
            // `exclusiveOn` is mostly declared on one of the two options only,
            // but it holds both ways (#187).
            let ruled_out: Vec<&String> = result
                .persistent_options
                .iter()
                .filter(|opt| {
                    !opt.exclusive_on.is_empty()
                        && opt
                            .names
                            .iter()
                            .any(|n| count_accepted(&result.accepted_option_tokens, n) > 0)
                })
                .flat_map(|opt| &opt.exclusive_on)
                .collect();
            for opt in &result.persistent_options {
                if opt.hidden && !opt.names.contains(&partial) {
                    continue;
                }
                // Respect exclusive_on: if any of this option's names has
                // already been used, or if any accepted option is listed in
                // this option's exclusive_on set, suppress it.
                use crate::spec::model::Repeatable;
                let times_used = opt
                    .names
                    .iter()
                    .map(|n| count_accepted(&result.accepted_option_tokens, n))
                    .sum::<usize>();
                // `Repeatable::N(n)` bounds the repeat count; it was treated as
                // unbounded because the variant collapsed to a boolean.
                let allowed = match opt.is_repeatable {
                    Repeatable::Bool(false) => 1,
                    Repeatable::Bool(true) => usize::MAX,
                    Repeatable::N(n) => (n as usize).max(1),
                };
                if times_used >= allowed {
                    continue;
                }
                // `exclusive_on`/`depends_on` name options, and the user may
                // have typed any of that option's aliases. Comparing the raw
                // token against the declared name meant `-f` never satisfied a
                // `dependsOn: ["--force"]`.
                let excluded = opt
                    .exclusive_on
                    .iter()
                    .any(|e| option_satisfied(&result, &result.accepted_option_tokens, e))
                    || opt
                        .names
                        .iter()
                        .any(|n| ruled_out.iter().any(|e| name_eq(e, n)));
                if excluded {
                    continue;
                }
                let dependency_missing = !opt.depends_on.is_empty()
                    && !opt
                        .depends_on
                        .iter()
                        .any(|d| option_satisfied(&result, &result.accepted_option_tokens, d));
                if dependency_missing {
                    continue;
                }
                if result.positional_args_consumed
                    && result
                        .subcommand
                        .parser_directives
                        .options_must_precede_arguments
                {
                    continue;
                }
                let Some(name) = pick_primary(&opt.names, &partial) else {
                    continue;
                };
                candidates.push(Suggestion {
                    name,
                    all_names: opt.names.clone(),
                    description: opt.description.clone(),
                    suggestion_type: SuggestionType::Option,
                    priority: Some(opt.priority.unwrap_or(45)),
                    display_name: opt.display_name.clone(),
                    icon: opt.icon.clone(),
                    deprecated: opt.deprecated,
                    hidden: opt.hidden,
                    ..Default::default()
                });
            }
        }

        // Arg-driven suggestions, unless a subcommand has to come first (#189).
        let needs_subcommand = !result.from_option
            && result.subcommand.requires_subcommand
            && !result.subcommand.subcommands.is_empty();
        if let Some(arg) = result.active_arg.filter(|_| !needs_subcommand) {
            // Script output depends on the cwd and the words before this
            // token, not on the partial itself: keystrokes within one token
            // share a context, so a generator runs once per token (#229).
            let typed_token = result.active_partial.map_or(0, |t| t.token_length);
            let before_token = expanded.chars().count().saturating_sub(typed_token);
            let token_context = {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                generator::memo_epoch().hash(&mut hasher);
                cwd.hash(&mut hasher);
                expanded
                    .chars()
                    .take(before_token)
                    .for_each(|c| c.hash(&mut hasher));
                hasher.finish()
            };
            candidates.extend(generator::with_token_context(Some(token_context), || {
                generator::suggestions_for_arg(
                    arg,
                    cwd,
                    &partial,
                    result.command_args,
                    // The `history` template serves this snapshot of the
                    // wrapped shell's history instead of re-reading its file
                    // (#231).
                    (!self.offline).then_some(self.history.as_slice()),
                    // `help` completes the *parent's* subcommands: `git help
                    // <TAB>` must list git's subcommands, not `help`'s.
                    result
                        .parent_subcommand
                        .map(|p| p.subcommands.as_slice())
                        .unwrap_or(&result.subcommand.subcommands),
                )
            }));

            // An `isCommand` arg names another command (`sudo gi<TAB>`). The
            // resolver can only substitute a *complete* command name, so a
            // partial one offered nothing at all. Surface matching command
            // names from the registry.
            if arg.is_command {
                // With nothing typed yet the wrapper's own options come first.
                let priority = if partial.is_empty() { 40 } else { 50 };
                for name in self.registry.names_shared().iter() {
                    if !name.starts_with(&partial) || name.contains('/') || name.starts_with('-') {
                        continue;
                    }
                    candidates.push(Suggestion {
                        name: name.clone(),
                        suggestion_type: SuggestionType::Subcommand,
                        priority: Some(priority),
                        ..Default::default()
                    });
                }
            }
        }

        filter_and_rank(candidates, active_filter_strategy(&result), &partial)
    }

    /// Files and directories for the word after a redirection operator.
    fn redirect_targets(&self, cwd: &str, partial: &str) -> Vec<Suggestion> {
        let arg = Arg {
            templates: vec![crate::spec::model::Template::Filepaths],
            ..Default::default()
        };
        let candidates = generator::suggestions_for_arg(&arg, cwd, partial, &[], None, &[]);
        filter_and_rank(candidates, FilterStrategy::Default, partial)
    }

    /// Top-level command-name completion — returns every registered
    /// command whose primary name starts with `partial`. Used when
    /// the user is typing the first word of a command line and hasn't
    /// finished the command name yet.
    fn top_level_name_matches(&self, partial: &str) -> Vec<Suggestion> {
        if partial.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<Suggestion> = Vec::new();
        for name in self.registry.names_shared().iter() {
            // Skip nested path-keys like `aws/ec2` — those are
            // sub-spec load targets, not top-level executables.
            if name.contains('/') {
                continue;
            }
            if !ci_starts_with(name, partial) {
                continue;
            }
            // Root facts only: `get()` parsed every matching spec (and
            // probed coreutils for each utility) just to read these (#227).
            let Some(root) = self.registry.root_meta(name) else {
                continue;
            };
            // Only what was typed in full, as upstream has it (#188).
            if root.hidden && name != partial {
                continue;
            }
            out.push(Suggestion {
                name: name.clone(),
                all_names: root.names,
                description: None,
                suggestion_type: SuggestionType::Subcommand,
                priority: Some(root.priority.unwrap_or(40)),
                icon: root.icon,
                ..Default::default()
            });
        }
        // Sort alphabetically — upstream shows suggestions in
        // registry-insertion order which is effectively alpha because
        // @withfig/autocomplete names specs alphabetically. Matching
        // this order keeps the popup pixel-identical to upstream for
        // top-level command completion.
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

/// Keep the candidates that match `partial`, best first.
fn filter_and_rank(
    mut candidates: Vec<Suggestion>,
    strategy: FilterStrategy,
    partial: &str,
) -> Vec<Suggestion> {
    let (_, path_query) = generator::split_path_prefix(partial);
    let path_query = path_query.to_lowercase();
    candidates.retain_mut(|c| {
        if c.name.is_empty() {
            return false;
        }
        // File/folder suggestions match by case-insensitive SUBSTRING on
        // the basename — same as the generator and upstream (`ls fil` →
        // `afile.txt`, `ls -` → `specs-data`). This also correctly drops a
        // path entry like `..` when the user is typing an option (`--ve`),
        // and tolerates a dir prefix (`sub/fi` → `sub/file`).
        if matches!(
            c.suggestion_type,
            SuggestionType::Folder | SuggestionType::File
        ) {
            let (_, base) = generator::split_path_prefix(&c.name);
            return path_match(&base.to_lowercase(), &path_query).is_some();
        }
        if matches(
            strategy,
            c.match_name.as_deref().unwrap_or(&c.name),
            partial,
        ) {
            return true;
        }
        // Another name of the same suggestion, as for subcommands and options
        // (#191).
        let Some(name) = c.all_names.iter().find(|n| matches(strategy, n, partial)) else {
            return false;
        };
        c.name = name.clone();
        true
    });

    // Upstream's order: what was typed in full first, then by priority. The
    // sort is stable, so equals keep the order of the spec.
    let rank = |c: &Suggestion| {
        let priority = c.priority.unwrap_or(50);
        (is_exact(c, partial), priority)
    };
    candidates.sort_by_key(|c| std::cmp::Reverse(rank(c)));

    rank_matching_paths(&mut candidates, partial, &path_query);
    dedup_by_name(candidates)
}

/// Is `partial` the whole of one of its names?
fn is_exact(candidate: &Suggestion, partial: &str) -> bool {
    let name = candidate.match_name.as_ref().unwrap_or(&candidate.name);
    !partial.is_empty() && (name == partial || candidate.all_names.iter().any(|n| n == partial))
}

/// Reorder path slots within each group of the stable sort above.
fn rank_matching_paths(candidates: &mut [Suggestion], partial: &str, query: &str) {
    if query.is_empty() {
        return;
    }
    for group in candidates.chunk_by_mut(|a, b| {
        a.priority.unwrap_or(50) == b.priority.unwrap_or(50)
            && is_exact(a, partial) == is_exact(b, partial)
    }) {
        let paths: Vec<_> = group
            .iter()
            .enumerate()
            .filter_map(|(index, candidate)| {
                if !matches!(
                    candidate.suggestion_type,
                    SuggestionType::File | SuggestionType::Folder
                ) {
                    return None;
                }
                let (_, base) = generator::split_path_prefix(&candidate.name);
                let folded = base.to_lowercase();
                let quality = path_match(&folded, query);
                Some((
                    index,
                    (quality, base.chars().count(), folded, base.to_owned()),
                ))
            })
            .collect();
        let mut ranked: Vec<_> = paths
            .iter()
            .map(|(index, _)| std::mem::take(&mut group[*index]))
            .collect();
        let mut order: Vec<_> = (0..paths.len()).collect();
        order.sort_by(|&a, &b| paths[a].1.cmp(&paths[b].1));
        for ((slot, _), rank) in paths.into_iter().zip(order) {
            group[slot] = std::mem::take(&mut ranked[rank]);
        }
    }
}

fn active_filter_strategy(r: &ResolveResult<'_>) -> FilterStrategy {
    if let Some(arg) = r.active_arg
        && arg.filter_strategy != FilterStrategy::Default
    {
        return arg.filter_strategy;
    }
    r.subcommand.filter_strategy
}

fn partial_matches_option(result: &ResolveResult<'_>, partial: &str) -> bool {
    if partial.is_empty() {
        return false;
    }
    result
        .persistent_options
        .iter()
        .any(|opt| opt.names.iter().any(|name| ci_starts_with(name, partial)))
}

fn shell_command_override(shell: Option<Shell>, cmd: &str) -> Option<Subcommand> {
    match shell {
        Some(Shell::Pwsh | Shell::Powershell) if is_powershell_get_child_item(cmd) => {
            Some(powershell_get_child_item_spec())
        }
        #[cfg(windows)]
        Some(Shell::Cmd) if is_cmd_dir(cmd) => Some(cmd_dir_spec()),
        _ => None,
    }
}

fn is_powershell_get_child_item(cmd: &str) -> bool {
    matches!(
        cmd.to_ascii_lowercase().as_str(),
        "get-childitem" | "ls" | "dir" | "gci"
    )
}

fn powershell_get_child_item_spec() -> Subcommand {
    let mut spec = Subcommand::new("Get-ChildItem");
    spec.names = vec![
        "Get-ChildItem".into(),
        "ls".into(),
        "dir".into(),
        "gci".into(),
    ];
    spec.description = Some("Gets the items and child items in one or more locations".into());
    spec.options = vec![
        ps_opt(&["-Path"], "Specifies one or more paths"),
        ps_opt(&["-LiteralPath"], "Uses the path exactly as typed"),
        ps_opt(&["-Filter"], "Specifies a provider filter"),
        ps_opt(&["-Include"], "Includes only matching items"),
        ps_opt(&["-Exclude"], "Omits matching items"),
        ps_opt(&["-Recurse"], "Gets items in child locations"),
        ps_opt(&["-Depth"], "Limits recursive depth"),
        ps_opt(&["-Force"], "Gets hidden or system items"),
        ps_opt(&["-Name"], "Returns only item names"),
        ps_opt(
            &["-Attributes"],
            "Gets files and folders with specified attributes",
        ),
        ps_opt(&["-Directory"], "Gets only directories"),
        ps_opt(&["-File"], "Gets only files"),
        ps_opt(&["-Hidden"], "Gets only hidden items"),
        ps_opt(&["-ReadOnly"], "Gets only read-only items"),
        ps_opt(&["-System"], "Gets only system items"),
        ps_opt(&["-ErrorAction"], "Specifies the action for errors"),
        ps_opt(&["-Verbose"], "Displays detailed operation information"),
        ps_opt(&["-Debug"], "Displays debug information"),
        ps_opt(&["-WhatIf"], "Shows what would happen without running"),
        ps_opt(&["-Confirm"], "Prompts before running"),
    ];
    spec.args = vec![Arg {
        name: Some("path".into()),
        is_optional: true,
        is_variadic: true,
        // Without a template these overrides offered no filesystem entries at
        // all — `ls <TAB>` in PowerShell completed nothing.
        templates: vec![crate::spec::model::Template::Filepaths],
        ..Default::default()
    }];
    spec
}

fn ps_opt(names: &[&str], description: &str) -> Opt {
    Opt {
        names: names.iter().map(|s| s.to_string()).collect(),
        description: Some(description.to_string()),
        priority: Some(60),
        ..Default::default()
    }
}

#[cfg(windows)]
fn is_cmd_dir(cmd: &str) -> bool {
    cmd.eq_ignore_ascii_case("dir")
}

#[cfg(windows)]
fn cmd_dir_spec() -> Subcommand {
    let mut spec = Subcommand::new("dir");
    spec.description = Some("Displays a list of files and subdirectories in a directory".into());
    spec.options = vec![
        cmd_opt(&["/A"], "Displays files with specified attributes"),
        cmd_opt(&["/B"], "Uses bare format"),
        cmd_opt(&["/C"], "Displays thousands separator in file sizes"),
        cmd_opt(&["/D"], "Uses wide list format sorted by column"),
        cmd_opt(&["/L"], "Uses lowercase"),
        cmd_opt(&["/N"], "Uses long list format"),
        cmd_opt(&["/O"], "Lists files in sorted order"),
        cmd_opt(&["/P"], "Pauses after each screen"),
        cmd_opt(&["/Q"], "Displays file ownership"),
        cmd_opt(&["/R"], "Displays alternate data streams"),
        cmd_opt(
            &["/S"],
            "Lists matching files in current and subdirectories",
        ),
        cmd_opt(&["/T"], "Controls which time field is displayed"),
        cmd_opt(&["/W"], "Uses wide list format"),
        cmd_opt(&["/X"], "Displays short names"),
        cmd_opt(&["/4"], "Displays four-digit years"),
        cmd_opt(&["/?"], "Displays help"),
    ];
    spec.args = vec![Arg {
        name: Some("path".into()),
        is_optional: true,
        is_variadic: true,
        // Without a template these overrides offered no filesystem entries at
        // all — `ls <TAB>` in PowerShell completed nothing.
        templates: vec![crate::spec::model::Template::Filepaths],
        ..Default::default()
    }];
    spec
}

#[cfg(windows)]
fn cmd_opt(names: &[&str], description: &str) -> Opt {
    Opt {
        names: names.iter().map(|s| s.to_string()).collect(),
        description: Some(description.to_string()),
        priority: Some(60),
        ..Default::default()
    }
}

/// Port of upstream's name-picking logic from
/// upstream inshellisense's `src/runtime/suggestion.ts::filter`.
///
/// When the user has typed a partial token (e.g. `ls -`), upstream
/// picks the first alias in `names` that starts with the partial —
/// so `[-a, --attach]` with partial `-` picks `-a`. When there's no
/// partial (trailing space case, e.g. `git `), upstream picks the
/// LONGEST name via `getLong` — so `[-p, --paginate]` picks
/// `--paginate`.
///
/// Matching is case-insensitive for all partials, flags included —
/// upstream surfaces both `-C` and `-c` when you type `-c` (verified
/// against the installed upstream binary). Subcommand names like `ch`
/// → `Checkout` keep the same case-insensitive prefix behaviour.
///
/// Returns `None` when names is empty or no alias matches the partial.
/// How many times `name` appears among the tokens the user has already typed.
/// Names normalized from `--opt=PLACEHOLDER` end in `=` while the typed
/// token does not (#99), so compare with any trailing `=` stripped.
fn name_eq(a: &str, b: &str) -> bool {
    a == b || a.strip_suffix('=') == Some(b) || b.strip_suffix('=') == Some(a)
}

fn count_accepted(accepted: &[String], name: &str) -> usize {
    accepted.iter().filter(|a| name_eq(a, name)).count()
}

/// Has the option *named* `wanted` been supplied, under any of its aliases?
///
/// `exclusive_on` / `depends_on` reference an option by one of its names, but
/// the user may have typed a different alias for the same option. Resolve
/// `wanted` back to its `Opt` and check the whole alias set.
fn option_satisfied(result: &ResolveResult, accepted: &[String], wanted: &str) -> bool {
    if accepted.iter().any(|a| name_eq(a, wanted)) {
        return true;
    }
    let Some(target) = result
        .persistent_options
        .iter()
        .find(|o| o.names.iter().any(|n| name_eq(n, wanted)))
    else {
        return false;
    };
    target
        .names
        .iter()
        .any(|n| accepted.iter().any(|a| name_eq(a, n)))
}

fn pick_primary(names: &[String], partial: &str) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    if partial.is_empty() {
        // Longest name wins.
        let longest = names.iter().max_by_key(|n| n.len())?;
        return Some(longest.clone());
    }
    // First name whose case-insensitive prefix matches the partial.
    names.iter().find(|n| ci_starts_with(n, partial)).cloned()
}

#[allow(dead_code)]
fn type_rank(t: SuggestionType) -> u8 {
    // Lower is more preferred in ties.
    match t {
        SuggestionType::Subcommand => 0,
        SuggestionType::Option => 1,
        SuggestionType::Arg => 2,
        SuggestionType::Folder => 3,
        SuggestionType::File => 4,
        SuggestionType::Mixin | SuggestionType::Shortcut => 5,
        SuggestionType::Special => 6,
    }
}

/// Most candidates one request keeps. A directory with a million entries or a
/// generator printing a million lines otherwise sends every one of them to the
/// UI thread on each keystroke (and through `is complete`); nobody pages that
/// far through a popup.
pub(crate) const MAX_SUGGESTIONS: usize = 5_000;

/// Drop later duplicates by name and keep at most `MAX_SUGGESTIONS`, in rank
/// order.
fn dedup_by_name(mut v: Vec<Suggestion>) -> Vec<Suggestion> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    v.retain(|s| seen.len() < MAX_SUGGESTIONS && seen.insert(s.name.clone()));
    v
}

/// The remainder of `name` after `partial`, matched case-insensitively:
/// filtering and ranking are case-insensitive, so the ghost must be too —
/// `git CH` has a `checkout` candidate but an exact-case `starts_with`
/// produced no tail at all (#105). Slices by char count, not bytes, so a
/// case fold that changes byte length cannot split a char boundary.
pub(crate) fn ci_tail(name: &str, partial: &str) -> Option<String> {
    let n = partial.chars().count();
    let head: String = name.chars().take(n).collect();
    if head.chars().count() != n || head.to_lowercase() != partial.to_lowercase() {
        return None;
    }
    let tail: String = name.chars().skip(n).collect();
    if tail.is_empty() { None } else { Some(tail) }
}

/// The in-progress partial token the ghost tail must complete past.
///
/// Returns `Some(text)` when a token is being typed — empty text after a
/// trailing space — and `None` when the line ends with a complete token, in
/// which case no name-based tail applies. The text comes from the same
/// tokenizer `suggest_blob` uses, so quoted/escaped partials line up with
/// what the resolver matched: `git commit -m "hello wor` yields `hello wor`
/// (not the whitespace-split `wor` that garbled ghost text, #67).
fn current_partial(line: &str, shell: Option<Shell>) -> Option<String> {
    match spec::parse_command_for(line, flavor_of(shell)).last() {
        Some(t) if !t.complete => Some(t.token.clone()),
        _ => line.ends_with(char::is_whitespace).then(String::new),
    }
}

/// Map a wrapped shell to the tokenizer rule set its command lines follow.
pub(crate) fn flavor_of(shell: Option<Shell>) -> spec::ShellFlavor {
    match shell {
        Some(Shell::Fish) => spec::ShellFlavor::Fish,
        Some(Shell::Pwsh | Shell::Powershell) => spec::ShellFlavor::PowerShell,
        #[cfg(windows)]
        Some(Shell::Cmd) => spec::ShellFlavor::Cmd,
        _ => spec::ShellFlavor::Posix,
    }
}

// Keep the old tokenize function path alive for any callers that still use it.
#[allow(dead_code)]
pub(crate) fn _pass_through_token(_t: &CommandToken) {}

// Shim: the old `first_arg`-based engine lived in this file; keeping a
// minimal Subcommand ref helper for test plumbing.
#[allow(dead_code)]
fn _first_arg(s: &Subcommand) -> Option<&crate::spec::model::Arg> {
    s.args.first()
}

#[cfg(test)]
mod pick_primary_tests {
    use super::{Engine, Registry, Subcommand, pick_primary};
    use super::{FilterStrategy, Suggestion, SuggestionType, filter_and_rank};
    use crate::shell::Shell;

    #[test]
    fn path_ranking_preserves_nonpath_slots_and_sort_groups() {
        let entry = |name: &str, suggestion_type, priority| Suggestion {
            name: name.into(),
            suggestion_type,
            priority: Some(priority),
            ..Default::default()
        };
        use SuggestionType::{File, Folder, Subcommand};
        let candidates = vec![
            entry("dir/spare", File, 56),
            entry("dir/stale", File, 55),
            entry("dir/subcommand", Subcommand, 55),
            entry("dir/s", Folder, 55),
            entry("dir/src", Folder, 55),
            entry("dir/docs", Folder, 55),
            entry("dir/S", Folder, 55),
            entry("dir/As", Folder, 55),
        ];
        let ranked = filter_and_rank(candidates, FilterStrategy::Prefix, "dir/s");
        let names: Vec<_> = ranked.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "dir/s",
                "dir/spare",
                "dir/S",
                "dir/subcommand",
                "dir/src",
                "dir/stale",
                "dir/As",
                "dir/docs"
            ]
        );
    }

    #[test]
    fn required_attached_equals_value_drives_suggestions_ghost_and_replacement() {
        let mut registry = Registry::default();
        registry.insert(Subcommand {
            names: vec!["audit".into()],
            options: vec![crate::spec::Opt {
                names: vec!["-e".into()],
                args: vec![crate::spec::Arg {
                    suggestions: vec![crate::spec::Suggestion {
                        name: "--flag=value".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
        let engine = Engine::new(registry, Vec::new());
        for (line, length) in [
            ("audit -e --flag=va", 9),
            ("audit -e '--flag=va'", 11),
            ("audit -e=--flag=va", 9),
        ] {
            let (blob, active) = engine.suggest_blob_with_token(line, ".");
            assert_eq!(
                blob.first().map(|s| s.name.as_str()),
                Some("--flag=value"),
                "{line}"
            );
            let active = active.unwrap();
            assert_eq!(active.token, "--flag=va", "{line}");
            assert_eq!(active.token_length, length, "{line}");
            assert!(!active.is_option, "{line}");
            assert_eq!(engine.suggest(line, ".").as_deref(), Some("lue"), "{line}");
        }
        assert!(
            engine
                .suggest_blob_with_token("audit -e --flag=value ", ".")
                .1
                .is_none()
        );
        let (_, unknown) = engine.suggest_blob_with_token("unknown tail", ".");
        assert_eq!(unknown.unwrap().token, "tail");
        let (_, first_word) = engine.suggest_blob_with_token("au", ".");
        assert_eq!(first_word.unwrap().token, "au");
    }

    #[test]
    fn powershell_alias_expansion_uses_shell_segment_rules() {
        let mut registry = Registry::default();
        registry.insert(Subcommand {
            names: vec!["git".into()],
            subcommands: vec![Subcommand {
                names: vec!["log".into()],
                options: vec![crate::spec::Opt {
                    names: vec!["--oneline".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut engine = Engine::new(registry, Vec::new());
        engine.set_shell(Shell::Pwsh);
        engine.set_aliases([("gl".into(), "git log".into())].into_iter().collect());
        let blob = engine.suggest_blob("echo a`|b | gl --one", ".");
        assert!(blob.iter().any(|s| s.name == "--oneline"));
    }

    #[test]
    fn first_command_completion_uses_shell_escape_rules() {
        let mut registry = Registry::default();
        registry.insert(Subcommand::new("my command"));
        let mut engine = Engine::new(registry, Vec::new());
        engine.set_shell(Shell::Pwsh);
        for line in ["my` co", "echo done | my` co"] {
            let blob = engine.suggest_blob(line, ".");
            assert!(
                blob.iter().any(|s| s.name == "my command"),
                "{line}: {blob:?}"
            );
        }
        engine.set_shell(Shell::Bash);
        assert!(
            engine
                .suggest_blob("my\\ co", ".")
                .iter()
                .any(|s| s.name == "my command")
        );
    }

    #[test]
    fn flag_partial_is_case_insensitive() {
        // Within one option's alias list, the FIRST case-insensitive match
        // wins — matching upstream's first-match `filter` semantics. (In
        // real specs `-C` and `-c` are distinct options, each with a single
        // name, so both surface independently; see filter.rs.)
        let names = vec!["-L".to_string(), "-l".to_string()];
        assert_eq!(pick_primary(&names, "-l").as_deref(), Some("-L"));
        assert_eq!(pick_primary(&names, "-L").as_deref(), Some("-L"));
        let single = vec!["-c".to_string()];
        assert_eq!(pick_primary(&single, "-C").as_deref(), Some("-c"));
    }

    #[test]
    fn empty_partial_picks_longest() {
        let names = vec!["-p".to_string(), "--paginate".to_string()];
        assert_eq!(pick_primary(&names, "").as_deref(), Some("--paginate"));
    }

    #[test]
    fn subcommand_partial_stays_case_insensitive() {
        let names = vec!["Checkout".to_string()];
        assert_eq!(pick_primary(&names, "ch").as_deref(), Some("Checkout"));
    }
}

#[cfg(test)]
mod partial_tests {
    use super::current_partial;
    use crate::shell::Shell;

    /// #67: whitespace splitting returned `wor`; the tokenizer yields the
    /// full in-progress quoted token content, so the ghost tail lines up
    /// with what the resolver matched.
    #[test]
    fn quoted_partial_uses_tokenizer_not_whitespace_split() {
        assert_eq!(
            current_partial("git commit -m \"hello wor", Some(Shell::Bash)).as_deref(),
            Some("hello wor")
        );
    }

    #[test]
    fn trailing_space_is_empty_partial() {
        assert_eq!(
            current_partial("git ", Some(Shell::Bash)),
            Some(String::new())
        );
    }

    /// A just-closed quoted word stays an active partial (the tokenizer
    /// marks it incomplete so more text can be appended), and its content
    /// excludes the quotes — exactly what name matching needs.
    #[test]
    fn closed_quote_stays_completable_without_quotes() {
        assert_eq!(
            current_partial("ls \"a b\"", Some(Shell::Bash)).as_deref(),
            Some("a b")
        );
    }

    #[test]
    fn escaped_space_stays_one_partial() {
        assert_eq!(
            current_partial("ls my\\ file", Some(Shell::Bash)).as_deref(),
            Some("my file")
        );
    }
}

#[cfg(test)]
mod cap_tests {
    use super::{MAX_SUGGESTIONS, Suggestion, dedup_by_name};

    /// A huge directory or generator listing is cut to `MAX_SUGGESTIONS`
    /// after ranking, keeping the best-ranked candidates in order (#87).
    #[test]
    fn candidates_are_capped_after_ranking() {
        let ranked: Vec<Suggestion> = (0..MAX_SUGGESTIONS + 1_000)
            .flat_map(|i| {
                // Every name twice: the cap counts distinct names.
                let s = Suggestion {
                    name: format!("entry-{i:05}"),
                    ..Default::default()
                };
                [s.clone(), s]
            })
            .collect();
        let kept = dedup_by_name(ranked);
        assert_eq!(kept.len(), MAX_SUGGESTIONS);
        assert_eq!(kept[0].name, "entry-00000");
        assert_eq!(
            kept[MAX_SUGGESTIONS - 1].name,
            format!("entry-{:05}", MAX_SUGGESTIONS - 1)
        );
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    fn engine(specs: &[&str]) -> Engine {
        let mut registry = Registry::default();
        for spec in specs {
            registry.insert(serde_json::from_str(spec).unwrap());
        }
        Engine::new(registry, Vec::new())
    }

    /// #184: wildcards in a file name match as the shell expands them.
    #[test]
    fn a_partial_with_wildcards_offers_the_files_it_matches() {
        let dir = crate::test_support::unique_temp_dir("wildcards");
        std::fs::create_dir(dir.join("docs")).unwrap();
        for file in [
            "CHANGELOG.md",
            "Cargo.toml",
            "README.md",
            "notes[1].txt",
            "docs/a.md",
        ] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let mut registry = Registry::default();
        registry.insert(Subcommand {
            names: vec!["show".into()],
            args: vec![Arg {
                templates: vec![crate::spec::model::Template::Filepaths],
                ..Default::default()
            }],
            ..Default::default()
        });
        let engine = Engine::new(registry, Vec::new());
        let offered = |partial: &str| {
            let line = format!("show {partial}");
            engine
                .suggest_blob_with_token(&line, dir.to_str().unwrap())
                .0
                .into_iter()
                .map(|s| s.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(offered("*.md"), ["README.md", "CHANGELOG.md"]);
        assert_eq!(offered("READ*"), ["README.md"]);
        assert_eq!(offered("R*D"), ["README.md"]);
        assert_eq!(offered("c?*.t"), ["Cargo.toml"]);
        assert_eq!(offered("[a-c]*"), ["Cargo.toml", "CHANGELOG.md"]);
        assert_eq!(offered("docs/*"), ["docs/a.md"]);
        assert_eq!(offered("notes[1"), ["notes[1].txt"]);
        assert_eq!(offered("READ"), ["README.md"]);
        assert_eq!(offered("*.rs"), Vec::<String>::new());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn names(engine: &Engine, line: &str) -> Vec<String> {
        let cwd = env!("CARGO_MANIFEST_DIR");
        let found = engine.suggest_blob(line, cwd);
        found.into_iter().map(|s| s.name).collect()
    }

    /// The bundled specs, without anything the host has installed.
    fn bundled(shell: Shell) -> Engine {
        let mut engine = Engine::new(Registry::new_with_options(false), Vec::new());
        engine.set_shell(shell);
        engine
    }

    /// Lines from the issues, each with a name that has to be offered and one
    /// that must not be.
    #[test]
    fn reported_lines_complete() {
        let engine = bundled(Shell::Bash);
        for (issue, line, offered, absent) in [
            (152, "FOO=bar git ch", "checkout", ""),
            (152, r#"FOO="a b" git ch"#, "checkout", ""),
            (152, "FOO=bar gi", "git", ""),
            (154, "dd if=READ", "README.md", "if"),
            (154, "dd bs=1 if=READ", "README.md", ""),
            (154, "dd if=x o", "of", "if"),
            (155, "speedtest --", "--no-download", ""),
            (157, "time ", "git", "-"),
            (157, "sudo ", "git", ""),
            (180, "echo hi & git ch", "checkout", ""),
            (181, "echo $(git ch", "checkout", ""),
            (181, "diff <(git ch", "checkout", "CHANGELOG.md"),
            (182, "ls >READ", "README.md", ""),
            (182, "ls 2>READ", "README.md", ""),
            (182, "git log > ", "README.md", "--follow"),
            (182, "git log >out --onel", "--oneline", ""),
            (183, "sudo -- git ch", "checkout", ""),
            (183, "command -- git ch", "checkout", ""),
            (185, "env git ch", "checkout", "chmod"),
            (185, "env A=1 B=2 git ch", "checkout", ""),
            (185, "env gi", "git", ""),
            (239, "test -", "", "--no-build"),
            (241, "git diff --stat -- READ", "README.md", ""),
            (241, "git diff --stat --ca", "--cached", ""),
            (242, "git diff HEAD --word-diff --st", "--stat", "HEAD"),
            (243, "git diff -- ", "README.md", "HEAD"),
            (244, r#"git -C $PWD/"my dir" ch"#, "checkout", ""),
            (245, "hardhat co", "compile", ""),
            (245, "hardhat co", "console", ""),
        ] {
            let got = names(&engine, line);
            assert!(
                offered.is_empty() || got.iter().any(|n| n == offered),
                "#{issue} `{line}` should offer {offered}: {:?}",
                &got[..got.len().min(12)]
            );
            assert!(
                absent.is_empty() || !got.iter().any(|n| n == absent),
                "#{issue} `{line}` should not offer {absent}"
            );
        }
    }

    /// #240: PowerShell passes `-P` on as typed, and `-p` is another option.
    #[test]
    fn exact_case_wins_in_powershell() {
        let spec = r#"{"names":["run"],
            "options":[{"names":["-p"],"args":[{"name":"port"}]},{"names":["-P"]}],
            "args":[{"suggestions":[{"name":"image"}]}]}"#;
        let mut engine = engine(&[spec]);
        engine.set_shell(Shell::Pwsh);
        assert_eq!(names(&engine, "run -P im"), ["image"]);
        assert!(names(&engine, "run -p im").is_empty());
        assert_eq!(names(&engine, "RUN -P im"), ["image"]);
    }

    /// #153: the value after a separator other than `=`.
    #[test]
    fn attached_value_completes_while_it_is_typed() {
        let engine = engine(&[r#"{"names":["sep"],"options":[{"names":["-D"],
            "requires_separator":":",
            "args":[{"suggestions":[{"name":"alpha"},{"name":"beta"}]}]}]}"#]);
        assert_eq!(names(&engine, "sep -D:"), ["alpha", "beta"]);
        let (found, token) = engine.suggest_blob_with_token("sep -D:al", "");
        assert_eq!(found[0].name, "alpha");
        let token = token.unwrap();
        assert_eq!((token.token.as_str(), token.token_length), ("al", 2));
    }

    /// #247: `--opt= value` is an empty value and a separate word.
    #[test]
    fn empty_attached_value_is_a_value() {
        let engine = engine(&[r#"{"names":["emp"],
            "options":[{"names":["--opt"],"args":[{"suggestions":[{"name":"value"}]}]}],
            "args":[{"suggestions":[{"name":"operand"}]}]}"#]);
        assert_eq!(names(&engine, "emp --opt="), ["value"]);
        assert_eq!(names(&engine, "emp --opt "), ["value"]);
        assert_eq!(names(&engine, "emp --opt= o"), ["operand"]);
    }

    /// #155: a spec written inline, also behind another stub.
    #[test]
    fn inline_specs_resolve() {
        let engine = engine(&[
            r#"{"names":["inl"],"subcommands":[{"names":["child"],"load_spec":
                {"kind":"inline","spec":{"names":["x"],"options":[{"names":["--flag"]}]}}}]}"#,
            r#"{"names":["stub"],"load_spec":{"kind":"spec_path","name":"inl"}}"#,
            r#"{"names":["loop"],"load_spec":{"kind":"spec_path","name":"loop"}}"#,
        ]);
        assert_eq!(names(&engine, "inl child "), ["--flag"]);
        assert_eq!(names(&engine, "stub child "), ["--flag"]);
        assert!(names(&engine, "loop ").is_empty());
    }

    /// #186: a subcommand's own option hides the persistent one it redefines.
    #[test]
    fn a_redefined_option_is_the_subcommands() {
        let engine = engine(&[r#"{"names":["par"],
            "options":[{"names":["--mode"],"is_persistent":true,"description":"parent",
                "args":[{"suggestions":[{"name":"p"}]}]},
                {"names":["--keep"],"is_persistent":true}],
            "subcommands":[{"names":["child"],"options":[{"names":["--mode"],
                "description":"child","args":[{"suggestions":[{"name":"c"}]}]}]}]}"#]);
        assert_eq!(names(&engine, "par child --mode "), ["c"]);
        let found = engine.suggest_blob("par child --", "");
        let modes: Vec<_> = found.iter().filter(|s| s.name == "--mode").collect();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].description.as_deref(), Some("child"));
        assert!(found.iter().any(|s| s.name == "--keep"));
    }

    /// #187: declared on `--beta` only, but neither goes with the other.
    #[test]
    fn exclusive_options_exclude_each_other() {
        let engine = engine(&[r#"{"names":["exc"],"options":[{"names":["-a","--alpha"]},
            {"names":["-b","--beta"],"exclusive_on":["--alpha"]},{"names":["--other"]}]}"#]);
        assert_eq!(names(&engine, "exc -a --"), ["--other"]);
        assert_eq!(names(&engine, "exc -b --"), ["--other"]);
    }

    /// #294: what was typed in full comes before a higher priority. Paths and
    /// aliases included.
    #[test]
    fn an_exact_match_ranks_first() {
        let suggestion = |name: &str, priority| Suggestion {
            name: name.into(),
            priority: Some(priority),
            ..Default::default()
        };
        let rank = |partial: &str, candidates: Vec<Suggestion>| -> Vec<String> {
            let ranked = filter_and_rank(candidates, FilterStrategy::Prefix, partial);
            ranked.into_iter().map(|s| s.name).collect()
        };
        let branches = || vec![suggestion("feat/foo-1234", 75), suggestion("feat/foo-", 50)];
        assert_eq!(rank("feat/foo-", branches())[0], "feat/foo-");
        assert_eq!(rank("feat/foo", branches())[0], "feat/foo-1234");
        // The case typed decides between two options, but does not beat a
        // priority for a mere beginning.
        let options = || vec![suggestion("-L", 80), suggestion("-l", 50)];
        assert_eq!(rank("-l", options()), ["-l", "-L"]);
        let mut aliased = suggestion("ls-files", 10);
        aliased.all_names = vec!["ls-files".into(), "ls".into()];
        assert_eq!(
            rank("ls", vec![suggestion("lsof", 90), aliased])[0],
            "ls-files"
        );
    }

    /// #188, #189, #191: `hidden`, `requires_subcommand` and `all_names`.
    #[test]
    fn suggestion_metadata_is_honored() {
        let engine = engine(&[
            r#"{"names":["hid"],"args":[{"suggestions":[
                {"name":"secret","hidden":true},{"name":"shown"},
                {"name":"longval","all_names":["lv"]}]}]}"#,
            r#"{"names":["req"],"requires_subcommand":true,
                "options":[{"names":["-o"],"args":[{"suggestions":[{"name":"value"}]}]}],
                "subcommands":[{"names":["doit"]}],
                "args":[{"suggestions":[{"name":"operand"}]}]}"#,
        ]);
        assert_eq!(names(&engine, "hid "), ["shown", "longval"]);
        assert_eq!(names(&engine, "hid lv"), ["lv"]);
        assert_eq!(names(&engine, "req "), ["doit", "-o"]);
        assert!(names(&engine, "req op").is_empty());
        assert_eq!(names(&engine, "req -o "), ["value"]);
    }

    /// #190: only an explicit `false` keeps options out of a variadic argument.
    #[test]
    fn options_break_variadic_arguments_unless_told_not_to() {
        let spec = |extra: &str| {
            format!(
                r#"{{"names":["var"],"options":[{{"names":["--flag"]}}],"args":[
                {{"is_variadic":true,"suggestions":[{{"name":"--fileval"}}]{extra}}}]}}"#
            )
        };
        let unset = engine(&[&spec("")]);
        assert!(names(&unset, "var aa --f").contains(&"--flag".to_string()));
        let unbroken = engine(&[&spec(r#","options_can_break_variadic_arg":false"#)]);
        assert_eq!(names(&unbroken, "var aa --f"), ["--fileval"]);
        assert_eq!(names(&unbroken, "var aa --flag --f"), ["--fileval"]);
        assert!(names(&unbroken, "var --f").contains(&"--flag".to_string()));
    }
}
