//! Fig spec data model — Rust mirror of `@withfig/autocomplete-types`.
//!
//! Kept deliberately close to the upstream TypeScript schema so an extractor
//! can deserialize real Fig specs directly into these structs. The phase-1
//! surface covers everything inshellisense's runtime actually consumes plus
//! the HIGH-priority fields from the plan.

use serde::{Deserialize, Serialize};

/// Root spec form — a command like `git` resolves to one of these.
pub type Spec = Subcommand;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct Subcommand {
    /// Primary name plus any aliases. Always at least one entry.
    #[serde(deserialize_with = "de_string_or_vec", alias = "name")]
    pub names: Vec<String>,

    // Raw Fig specs are camelCase; our canonical (extractor) format is
    // snake_case. Every multi-word field therefore carries a camelCase
    // alias — without one, serde silently leaves the field at its default.
    #[serde(alias = "displayName")]
    pub display_name: Option<String>,
    pub description: Option<String>,

    pub subcommands: Vec<Subcommand>,
    pub options: Vec<Opt>,
    #[serde(deserialize_with = "de_arg_or_vec", default)]
    pub args: Vec<Arg>,

    #[serde(alias = "loadSpec")]
    pub load_spec: Option<LoadSpec>,

    #[serde(alias = "filterStrategy")]
    pub filter_strategy: FilterStrategy,
    #[serde(alias = "requiresSubcommand")]
    pub requires_subcommand: bool,
    #[serde(alias = "parserDirectives")]
    pub parser_directives: ParserDirectives,

    pub priority: Option<u8>,
    pub hidden: bool,
    #[serde(alias = "isDangerous")]
    pub is_dangerous: bool,
    pub deprecated: bool,
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct Opt {
    #[serde(deserialize_with = "de_opt_names", alias = "name")]
    pub names: Vec<String>,

    #[serde(alias = "displayName")]
    pub display_name: Option<String>,
    pub description: Option<String>,

    #[serde(deserialize_with = "de_arg_or_vec", default)]
    pub args: Vec<Arg>,

    #[serde(alias = "isPersistent")]
    pub is_persistent: bool,
    #[serde(alias = "isRequired")]
    pub is_required: bool,
    #[serde(alias = "isRepeatable")]
    pub is_repeatable: Repeatable,
    #[serde(alias = "requiresSeparator")]
    pub requires_separator: Option<String>,
    #[serde(alias = "exclusiveOn")]
    pub exclusive_on: Vec<String>,
    #[serde(alias = "dependsOn")]
    pub depends_on: Vec<String>,

    pub priority: Option<u8>,
    pub hidden: bool,
    pub deprecated: bool,
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct Arg {
    pub name: Option<String>,
    pub description: Option<String>,

    /// Inline static suggestions with metadata.
    pub suggestions: Vec<Suggestion>,
    /// Dynamic suggestion sources. Upstream Fig allows either a single
    /// generator or an array — we always store a Vec.
    pub generators: Vec<Generator>,
    /// Built-in templates.
    pub templates: Vec<Template>,

    #[serde(alias = "isVariadic")]
    pub is_variadic: bool,
    #[serde(alias = "isOptional")]
    pub is_optional: bool,
    #[serde(alias = "isCommand")]
    pub is_command: bool,
    #[serde(alias = "isScript")]
    pub is_script: bool,
    pub debounce: bool,
    #[serde(alias = "optionsCanBreakVariadicArg")]
    /// Whether an option ends a variadic argument that has begun. Unset means
    /// yes; only an explicit `false` changes anything.
    pub options_can_break_variadic_arg: Option<bool>,

    #[serde(alias = "filterStrategy")]
    pub filter_strategy: FilterStrategy,
    pub default: Option<String>,
    #[serde(alias = "loadSpec")]
    pub load_spec: Option<LoadSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Generator {
    /// Run a shell script; optionally split and post-process output.
    Script {
        input: ScriptInput,
        #[serde(default)]
        split_on: Option<String>,
        #[serde(default)]
        post_process: PostProcess,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u32,
        #[serde(default)]
        cache: Option<CacheSpec>,
        /// What separates the items of a list in one word, as in
        /// `--features a,b`: only the last item is completed.
        #[serde(default, alias = "getQueryTerm")]
        query_term: Option<String>,
    },
    /// Opaque JS generator (no-op without a JS runtime).
    Custom {
        fn_id: u32,
    },
    /// A built-in template (filepaths, folders, history, help).
    Template {
        template: Template,
    },
    /// Shell glob expansion.
    Glob {
        pattern: String,
    },
    /// Phase 6.2: read a project file at completion time and derive
    /// suggestions from one of its well-known fields. The reader
    /// dictates which file is read and how its contents are mapped.
    ProjectFile {
        reader: ProjectFileReader,
    },
    /// Query the installed zoxide executable for directory matches.
    Zoxide,
    DockerImages,
    NpmRegistry,
    NpmWorkspaces,
    LocalLoginNames,
    NodeExecutables,
    RustToolchains,
    /// Phase 6.2: if a file exists at the relative path (and optionally
    /// contains a substring), emit the given subcommand. Static
    /// alternative to many `generateSpec: async` idioms.
    FileExistsThen {
        path: String,
        #[serde(default)]
        content_contains: Option<String>,
        subcommand: Box<Subcommand>,
    },
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectFileReader {
    /// `package.json` → keys of `scripts` → suggestion per key.
    PackageJsonScripts,
    /// `package.json` → dependencies + devDependencies, filtered by the
    /// hardcoded NODE_CLIS set, → loadable subcommand suggestions.
    PackageJsonNodeClis,
    /// Walk up from cwd until `node_modules/.bin/` is found, list its
    /// entries filtered by NODE_CLIS, → loadable subcommand suggestions.
    NodeModulesBinaries,
    /// `Cargo.toml` → `[workspace.members]` → suggestion per member.
    CargoWorkspaceMembers,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ScriptInput {
    /// A raw shell command string — run with `sh -c`.
    Shell { script: String },
    /// Argv form — run without a shell.
    Argv { argv: Vec<String> },
    /// A templated form whose placeholders are filled from the token stream.
    /// `{tokens[2]}` etc. Phase 4 pattern-matches these from TS closures.
    FnTemplate { template: String },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PostProcess {
    /// No post-processing; values come from `split_on` directly.
    None {},
    /// Split on the given separator (overrides generator.split_on).
    Split { sep: String },
    /// A named structural pattern the extractor recognized.
    Pattern { inner: PostProcessKind },
    /// Opaque JS callback; resolved via js_bridge.
    Fn { fn_id: u32 },
}

impl Default for PostProcess {
    fn default() -> Self {
        PostProcess::None {}
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PostProcessKind {
    SplitLines {},
    SplitLinesFiltered {
        skip_prefixes: Vec<String>,
    },
    JsonParse {},
    JsonPath {
        path: String,
    },
    GitBranches {},
    KeyValueColon {},
    TableColumn {
        index: u8,
        sep: String,
    },
    /// First whitespace token becomes the suggestion name, the remainder
    /// becomes its description (e.g. `ps -o pid=,comm=` → `{1234: systemd}`).
    FirstTokenRest {},
    /// `git branch` listing: the branch names, the current branch at priority
    /// 100 and the rest at 75, matching upstream.
    ///
    /// `remotes/origin/x` becomes `x`, which is what `git checkout` wants, or
    /// `origin/x` with `keep_remote`, for commands that take any revision.
    GitBranchList {
        #[serde(default)]
        keep_remote: bool,
    },
    /// `git config --get-regexp ^alias.`: `alias.<name> <command>` per line.
    GitAliases {},
    /// `git --list-cmds=others`: `lfs` for a `git-lfs` program.
    GitExternalCommands {},
    /// `rustup toolchain list`: each line is `<name> (active, default)` /
    /// `<name> (installed)`; the trailing status annotation is not a toolchain
    /// name. Strip it and also emit the deduplicated short names
    /// (`stable` from `stable-x86_64-unknown-linux-gnu`), matching upstream.
    RustupToolchains {},
    /// `rustup target list`: each line is `<triple>` or `<triple> (installed)`;
    /// the triple is the suggestion, the installed marker its description.
    RustupTargets {},
    /// `tailscale status --json`: the whole blob is one JSON object
    /// (`{"Self":{...},"Peer":{"node":{"DNSName":...,"HostName":...,"OS":...}}}`);
    /// each peer's short DNS name becomes a suggestion (the `:port` form
    /// appends the literal `:`). The blob itself is never a suggestion.
    TailscaleHosts {
        #[serde(default)]
        append: String,
    },
    /// `rustup target list`, installed targets only.
    RustupInstalledTargets {},
    /// `kill -l`: signal names between whitespace, numbered as `1) SIGHUP` or
    /// not.
    SignalNames {},
    /// The JSON output of one particular command. `JsonParse` only finds items
    /// under `name`; upstream has a callback for each of these.
    CommandJson {
        command: JsonCommand,
    },
}

/// The commands whose JSON output upstream maps with a callback of their own.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JsonCommand {
    AmplifyEnvs,
    AnsiblePlugins,
    /// The features of a `cargo read-manifest`.
    CargoFeatures,
    FigState,
    FlyApps,
    FlyOrgs,
    S3Buckets,
    SakeCommands,
    ScarbMembers,
    /// The ids of a `task export`.
    TaskIds,
    /// Its projects and tags.
    TaskFilters,
    /// Its ids, projects and tags.
    TaskIdsAndFilters,
    /// Its projects and tags, and each tag's removal.
    TaskChanges,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum LoadSpec {
    /// Look up another spec by name — resolved lazily by the Registry.
    SpecPath { name: String },
    /// Inline subcommand body.
    Inline { spec: Box<Subcommand> },
    /// Opaque JS function — resolved via js_bridge.
    Function { fn_id: u32 },
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Template {
    Filepaths,
    Folders,
    History,
    Help,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FilterStrategy {
    #[default]
    Default, // prefix match, case-insensitive
    Prefix,
    Fuzzy,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Repeatable {
    /// `true`/`false` literal.
    Bool(bool),
    /// Numeric repetition count from upstream `isRepeatable: 3` form.
    N(u16),
}

impl Default for Repeatable {
    fn default() -> Self {
        Repeatable::Bool(false)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct ParserDirectives {
    #[serde(alias = "flagsArePosixNoncompliant")]
    pub flags_are_posix_noncompliant: bool,
    #[serde(alias = "optionsMustPrecedeArguments")]
    pub options_must_precede_arguments: bool,
    #[serde(alias = "optionArgSeparators")]
    pub option_arg_separators: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct CacheSpec {
    pub strategy: CacheStrategy,
    #[serde(alias = "ttlSecs", alias = "ttlSeconds")]
    pub ttl_secs: u64,
    /// Fig expresses TTL in milliseconds. Keep second-based config compatible
    /// while preserving short TTLs exactly rather than rounding up (#137).
    #[serde(
        alias = "ttl",
        alias = "ttlMillis",
        skip_serializing_if = "Option::is_none"
    )]
    pub ttl_ms: Option<u64>,
    #[serde(alias = "byDir", alias = "cacheByDirectory")]
    pub by_dir: bool,
}

impl CacheSpec {
    pub fn ttl(&self) -> std::time::Duration {
        self.ttl_ms
            .map(std::time::Duration::from_millis)
            .unwrap_or_else(|| std::time::Duration::from_secs(self.ttl_secs))
    }
}

impl Default for CacheSpec {
    fn default() -> Self {
        Self {
            strategy: CacheStrategy::MaxAge,
            ttl_secs: 30,
            ttl_ms: None,
            by_dir: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CacheStrategy {
    #[default]
    #[serde(alias = "maxAge", alias = "max-age")]
    MaxAge,
    #[serde(alias = "staleWhileRevalidate", alias = "stale-while-revalidate")]
    StaleWhileRevalidate,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct Suggestion {
    pub name: String,
    #[serde(default, alias = "allNames")]
    pub all_names: Vec<String>,
    #[serde(alias = "displayName")]
    pub display_name: Option<String>,
    #[serde(alias = "insertValue")]
    pub insert_value: Option<String>,
    pub description: Option<String>,
    pub icon: Option<String>,
    #[serde(alias = "suggestionType")]
    pub suggestion_type: SuggestionType,
    pub priority: Option<u8>,
    #[serde(alias = "isDangerous")]
    pub is_dangerous: bool,
    pub hidden: bool,
    pub deprecated: bool,
    /// The name is data read at completion time — a generator's output or a
    /// project file — rather than text a spec authored. Such a value is
    /// quoted on insertion like a filename: a git ref or `package.json`
    /// script name may contain `;`, `|`, `$(...)` or a backtick. Never read
    /// from a spec, so a spec cannot opt its own text into or out of it.
    #[serde(skip)]
    pub external: bool,
    /// The typed spelling may include a prefix the menu omits (npm versions).
    #[serde(skip)]
    pub(crate) match_name: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionType {
    #[default]
    Arg,
    Folder,
    File,
    Subcommand,
    Option,
    Special,
    Mixin,
    Shortcut,
}

fn default_timeout_ms() -> u32 {
    5000
}

// ---- custom deserializers for string | string[] + arg | arg[] upstream forms ----

fn de_string_or_vec<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    // `Many` first: bundled specs always use the array form, so trying the
    // bare string first failed (building an error) for all 318k `names`
    // before succeeding (#230). A hand-written visitor avoids the buffering
    // too, but instantiates the target type once per deserializer and grew
    // the binary by 125 KB for an 8% faster parse.
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "expected a name or a list of names")]
    enum V {
        Many(Vec<String>),
        One(String),
    }
    match V::deserialize(d) {
        Ok(V::Many(v)) => Ok(v),
        Ok(V::One(s)) => Ok(vec![s]),
        Err(e) => Err(Error::custom(e.to_string())),
    }
}

/// Option names in Fig specs often embed the value placeholder in the name
/// itself (`--execute=COMMAND`, `--partial-dir=DIR` — 116 in the bundle).
/// Kept verbatim, the placeholder was displayed and inserted literally, and
/// the bare `--opt` token the tokenizer produces at `=` never matched, so
/// the option's value could not be completed (#99). Normalize to the
/// attach form `--opt=`: matching strips the trailing `=` (see
/// `Opt::matches`), and insertion ends at the `=` ready for a value.
fn de_opt_names<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(de_string_or_vec(d)?
        .into_iter()
        .map(|name| {
            if name.starts_with('-')
                && let Some((head, _)) = name.split_once('=')
                && !head.is_empty()
            {
                format!("{head}=")
            } else {
                name
            }
        })
        .collect())
}

fn de_arg_or_vec<'de, D>(d: D) -> Result<Vec<Arg>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    // `Many` must be tried first. `Arg` is `#[serde(default)]`, and serde's
    // untagged matching accepts a sequence for such a struct, so with `One`
    // first `"args": []` became one phantom required arg. Our own serializer
    // writes `[]` for every valueless flag, which corrupted each cached
    // coreutils spec the second time it was loaded (#212).
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        Many(Vec<Arg>),
        One(Arg),
    }
    match V::deserialize(d) {
        Ok(V::Many(v)) => Ok(v),
        Ok(V::One(a)) => Ok(vec![a]),
        Err(e) => Err(Error::custom(e.to_string())),
    }
}

// ---- ergonomic constructors used by curated specs ----

impl Subcommand {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            names: vec![name.into()],
            ..Default::default()
        }
    }
    pub fn name(&self) -> &str {
        self.names.first().map(|s| s.as_str()).unwrap_or("")
    }
    pub fn matches(&self, token: &str) -> bool {
        self.names.iter().any(|n| n == token)
    }
}

impl Opt {
    pub fn new(names: &[&str]) -> Self {
        Self {
            names: names.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }
    pub fn matches(&self, token: &str) -> bool {
        // Names normalized from `--opt=PLACEHOLDER` keep a trailing `=`;
        // the tokenizer splits typed input there, so the bare `--opt`
        // token must match too (#99).
        self.names
            .iter()
            .any(|n| n == token || n.strip_suffix('=') == Some(token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #212: an empty `args` array is no args — not one phantom required arg.
    /// Our own `Serialize` writes `"args":[]`, so this is the coreutils
    /// cache round trip.
    #[test]
    fn empty_args_array_yields_no_args() {
        let opt: Opt = serde_json::from_str(r#"{"names":["--check"],"args":[]}"#).unwrap();
        assert!(opt.args.is_empty(), "{:?}", opt.args);
        let spec = Subcommand {
            names: vec!["sha256sum".into()],
            options: vec![Opt {
                names: vec!["--check".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let back: Subcommand = serde_json::from_slice(&serde_json::to_vec(&spec).unwrap()).unwrap();
        assert!(back.args.is_empty());
        assert!(back.options[0].args.is_empty());
        let toml_spec: Subcommand = toml::from_str("names = [\"x\"]\nargs = []\n").unwrap();
        assert!(toml_spec.args.is_empty());
    }

    /// Both upstream shapes still load, in JSON and TOML: a bare value and
    /// an array of them.
    #[test]
    fn names_and_args_accept_one_or_many() {
        let one: Subcommand =
            serde_json::from_str(r#"{"name":"x","args":{"name":"file"}}"#).unwrap();
        assert_eq!(one.names, ["x"]);
        assert_eq!(one.args.len(), 1);
        assert_eq!(one.args[0].name.as_deref(), Some("file"));
        let many: Subcommand = serde_json::from_str(
            r#"{"names":["x","y"],"args":[{"name":"a"},{"name":"b","isOptional":true}]}"#,
        )
        .unwrap();
        assert_eq!(many.names, ["x", "y"]);
        assert_eq!(many.args.len(), 2);
        assert!(many.args[1].is_optional);
        let toml_one: Subcommand =
            toml::from_str("names = \"x\"\n[args]\nname = \"file\"\n").unwrap();
        assert_eq!(toml_one.names, ["x"]);
        assert_eq!(toml_one.args.len(), 1);
        let toml_many: Subcommand =
            toml::from_str("names = [\"x\"]\n[[args]]\nname = \"a\"\n[[args]]\nname = \"b\"\n")
                .unwrap();
        assert_eq!(toml_many.args.len(), 2);
        assert!(serde_json::from_str::<Subcommand>(r#"{"names":["x"],"args":3}"#).is_err());
    }

    /// A raw Fig spec uses camelCase keys. Before the aliases existed every
    /// flagged field parsed "successfully" while reverting to its default
    /// (`isCommand: true` became `false`, `filterStrategy: "fuzzy"` became
    /// `"default"`, …), so specs loaded without error and completed wrong.
    /// #104: `dependsOn` is a camelCase Fig key like its siblings.
    /// #99: an option name embedding `=PLACEHOLDER` normalizes to `--opt=`
    /// and still matches the bare token the tokenizer produces.
    #[test]
    fn depends_on_alias_and_placeholder_names() {
        let json = r#"{
            "name": "depcmd",
            "options": [
                {"name": "--binary", "dependsOn": ["--other"]},
                {"name": "--other"},
                {"name": "--execute=COMMAND", "args": [{"name": "cmd"}]},
                {"name": ["-e", "--level=NUM"]}
            ]
        }"#;
        let spec: Subcommand = serde_json::from_str(json).expect("spec must parse");
        assert_eq!(spec.options[0].depends_on, vec!["--other".to_string()]);
        assert_eq!(spec.options[2].names, vec!["--execute=".to_string()]);
        assert!(spec.options[2].matches("--execute"));
        assert!(spec.options[2].matches("--execute="));
        assert_eq!(
            spec.options[3].names,
            vec!["-e".to_string(), "--level=".to_string()]
        );
    }

    #[test]
    fn camel_case_fig_keys_deserialize() {
        let json = r#"{
            "name": "cmd",
            "displayName": "My Cmd",
            "subcommands": [{
                "name": "run",
                "options": [{
                    "name": ["--define", "-d"],
                    "isPersistent": true,
                    "isRequired": true,
                    "isRepeatable": 3,
                    "requiresSeparator": "=",
                    "exclusiveOn": ["--force"],
                    "args": [{
                        "isVariadic": true,
                        "isOptional": true,
                        "isScript": true,
                        "optionsCanBreakVariadicArg": true,
                        "filterStrategy": "fuzzy",
                        "suggestions": [{
                            "name": "one",
                            "insertValue": "one=",
                            "displayName": "One",
                            "suggestionType": "special",
                            "isDangerous": true
                        }]
                    }]
                }],
                "args": [{ "isCommand": true }]
            }],
            "requiresSubcommand": true,
            "parserDirectives": {
                "flagsArePosixNoncompliant": true,
                "optionsMustPrecedeArguments": true,
                "optionArgSeparators": ["="]
            },
            "filterStrategy": "fuzzy",
            "isDangerous": true
        }"#;
        let spec: Spec = serde_json::from_str(json).expect("raw Fig spec must parse");

        assert_eq!(spec.display_name.as_deref(), Some("My Cmd"));
        assert!(spec.requires_subcommand);
        assert!(spec.is_dangerous);
        assert_eq!(spec.filter_strategy, FilterStrategy::Fuzzy);
        assert_eq!(
            spec.parser_directives.option_arg_separators,
            vec!["=".to_string()]
        );
        assert!(spec.parser_directives.flags_are_posix_noncompliant);
        assert!(spec.parser_directives.options_must_precede_arguments);

        let run = &spec.subcommands[0];
        let opt = &run.options[0];
        assert!(opt.is_persistent);
        assert!(opt.is_required);
        assert_eq!(opt.is_repeatable, Repeatable::N(3));
        assert_eq!(opt.requires_separator.as_deref(), Some("="));
        assert_eq!(opt.exclusive_on, vec!["--force".to_string()]);

        let opt_arg = &opt.args[0];
        assert!(opt_arg.is_variadic);
        assert!(opt_arg.is_optional);
        assert!(opt_arg.is_script);
        assert_eq!(opt_arg.filter_strategy, FilterStrategy::Fuzzy);

        let sugg = &opt_arg.suggestions[0];
        assert_eq!(sugg.insert_value.as_deref(), Some("one="));
        assert_eq!(sugg.display_name.as_deref(), Some("One"));
        assert_eq!(sugg.suggestion_type, SuggestionType::Special);
        assert!(sugg.is_dangerous);

        // The flag that drives `sudo <cmd>`-style delegation must survive.
        assert!(run.args[0].is_command);
    }

    /// Keep the second-based compatibility spellings accepted by older builds.
    #[test]
    fn cache_spec_accepts_second_based_compatibility_field_names() {
        let json = r#"{ "strategy": "staleWhileRevalidate", "ttlSeconds": 60, "byDir": true }"#;
        let cache: CacheSpec = serde_json::from_str(json).expect("upstream cache shape");
        assert_eq!(cache.ttl_secs, 60);
        assert!(cache.by_dir);
        assert_eq!(cache.strategy, CacheStrategy::StaleWhileRevalidate);
        assert_eq!(cache.ttl(), std::time::Duration::from_secs(60));
    }

    #[test]
    fn cache_spec_preserves_fig_millisecond_ttl_and_directory_policy() {
        let cache: CacheSpec =
            serde_json::from_str(r#"{"strategy":"max-age","ttl":125,"cacheByDirectory":false}"#)
                .unwrap();
        assert_eq!(cache.ttl(), std::time::Duration::from_millis(125));
        assert!(!cache.by_dir);
        assert_eq!(cache.strategy, CacheStrategy::MaxAge);
        let json = serde_json::to_value(&cache).unwrap();
        assert_eq!(json["ttl_ms"], 125);
        assert_eq!(json["by_dir"], false);
        let canonical: CacheSpec = serde_json::from_value(json).unwrap();
        assert_eq!(canonical.ttl(), cache.ttl());
    }

    /// Our canonical (extractor/bundle) format is snake_case and stays the
    /// wire format on serialize — aliases are deserialization-only.
    #[test]
    fn canonical_snake_case_round_trip_is_unchanged() {
        let mut opt = Opt::new(&["--define"]);
        opt.requires_separator = Some("=".into());
        opt.args.push(Arg {
            is_command: true,
            ..Default::default()
        });
        let serialized = serde_json::to_string(&opt).expect("serialize");
        assert!(
            serialized.contains("\"requires_separator\""),
            "wire format must stay snake_case: {serialized}"
        );
        assert!(!serialized.contains("requiresSeparator"));

        let back: Opt = serde_json::from_str(&serialized).expect("round trip");
        assert_eq!(back.requires_separator.as_deref(), Some("="));
        assert!(back.args[0].is_command);
    }
}
