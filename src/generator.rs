//! Execution of Fig-spec generators.
//!
//! Handles `Generator::Script`, `Generator::Template`, and `Generator::Glob`.
//! `Custom(FnId)` and `PostProcess::Fn` fall through to empty until phase 6
//! wires the js_bridge. Results are cached per (cwd, script) with TTL.
//!
//! Phase 2 change: multiple generators per arg execute concurrently on
//! scoped threads. One-or-zero generator still takes the fast path.

use crate::spec::filter::path_match;
use crate::spec::model::{
    Arg, CacheSpec, CacheStrategy, Generator, JsonCommand, PostProcess, PostProcessKind,
    ProjectFileReader, ScriptInput, Subcommand, Suggestion, SuggestionType, Template,
};
use crate::spec::parser::CommandToken;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Default)]
pub(crate) struct Cancellation(Arc<CancelState>);

#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    /// Since when nobody has been waiting for this run. Set only for runs that
    /// may outlive the request that started them.
    unwanted_since: Mutex<Option<Instant>>,
}

/// How long a run goes on with nobody waiting for it. Each key cancels the
/// request that is waiting, and makes its own only once the shell has echoed
/// it; a run has to survive that gap to be shared (#254). Longer in tests,
/// where a loaded machine makes gaps of its own.
const UNWANTED_RUN_LIMIT: Duration = Duration::from_millis(if cfg!(test) { 1_000 } else { 300 });

impl Cancellation {
    pub(crate) fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire) || !self.settle(|_| {})
    }

    /// The last waiter has left: stop soon, unless another one comes.
    fn unwanted(&self) {
        self.settle(|since| *since = Some(Instant::now()));
    }

    /// Someone waits again. `false` when it is too late for that.
    fn wanted(&self) -> bool {
        self.settle(|since| *since = None)
    }

    /// Update `unwanted_since` unless its time has run out, which cancels for
    /// good. Checked under the lock, so that a run cannot stop after a new
    /// waiter was told that it goes on.
    fn settle(&self, update: impl FnOnce(&mut Option<Instant>)) -> bool {
        let mut since = self
            .0
            .unwanted_since
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.0.cancelled.load(Ordering::Acquire)
            || since.is_some_and(|since| since.elapsed() >= UNWANTED_RUN_LIMIT)
        {
            self.cancel();
            return false;
        }
        update(&mut since);
        true
    }
}

thread_local! {
    static REQUEST: std::cell::RefCell<Option<Cancellation>> = const { std::cell::RefCell::new(None) };
    /// Identity of the command line around the token being completed; see
    /// `with_token_context`.
    static TOKEN_CONTEXT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// The argument being completed asks for `debounce`.
    static DEBOUNCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How long typing has to pause before a debounced argument's generators run,
/// as upstream has it. Longer in tests, as above.
const DEBOUNCE: Duration = Duration::from_millis(if cfg!(test) { 600 } else { 100 });

/// Wait out [`DEBOUNCE`]. `false` when the run was cancelled meanwhile.
fn typing_paused() -> bool {
    let request = current_request();
    let start = Instant::now();
    loop {
        if request.as_ref().is_some_and(Cancellation::is_cancelled) {
            return false;
        }
        let left = DEBOUNCE.saturating_sub(start.elapsed());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(POLL_INTERVAL));
    }
}

/// Run `run` with uncached script output memoized for `context`: the cwd and
/// the line up to the token being typed. A script's output does not depend
/// on the partial token, yet without a cache policy — 685 of 686 bundled
/// script generators — every keystroke of that token re-ran it (#229).
pub(crate) fn with_token_context<T>(context: Option<u64>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TOKEN_CONTEXT.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(TOKEN_CONTEXT.with(|slot| slot.replace(context)));
    run()
}

/// Bumped at every new prompt; part of each token context (see
/// [`invalidate_token_memo`]).
static MEMO_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn memo_epoch() -> u64 {
    MEMO_EPOCH.load(std::sync::atomic::Ordering::Relaxed)
}

/// Forget memoized script output: a command has run since, and may have
/// changed what the scripts report. `git checkout -b new` followed by
/// `git checkout ` offered the old branches for up to 30 s, because the text
/// before the token is the same in both lines.
///
/// Output stored so far, and that of a run still in flight, belongs to the
/// previous epoch's contexts. Nothing asks for those again; they leave the
/// small memo by age or when a newer context needs the slot.
pub(crate) fn invalidate_token_memo() {
    MEMO_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn current_token_context() -> Option<u64> {
    TOKEN_CONTEXT.with(std::cell::Cell::get)
}

/// Runs of uncached scripts for the most recent token contexts.
struct TokenMemo {
    started: Instant,
    runs: HashMap<CacheKey, Arc<CacheFlight>>,
}

/// A token context older than this is not trusted: the user may have paused
/// mid-word for a long time while the world changed.
const TOKEN_MEMO_MAX_AGE: Duration = Duration::from_secs(30);
/// A failure is trusted for less: the user may be fixing its cause.
const FAILURE_MEMO_AGE: Duration = Duration::from_secs(5);
/// Tests run in parallel and would evict each other's.
const TOKEN_MEMO_CONTEXTS: usize = if cfg!(test) { 256 } else { 4 };
const TOKEN_MEMO_MAX_ENTRIES: usize = 32;

static TOKEN_MEMO: LazyLock<Mutex<HashMap<u64, TokenMemo>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One run per token context and command. Every key typed in the token shares
/// it, including keys that come while it is still going: a generator slower
/// than the typing used to be killed and started over at each key (#254), and
/// one that fails was run again for each (#257).
fn memoized_for_token(context: u64, key: CacheKey, timeout_ms: u32) -> ScriptOutput {
    let request = current_request();
    let flight = {
        let mut memo = TOKEN_MEMO.lock().unwrap_or_else(|e| e.into_inner());
        memo.retain(|_, m| m.started.elapsed() < TOKEN_MEMO_MAX_AGE);
        if !memo.contains_key(&context) && memo.len() >= TOKEN_MEMO_CONTEXTS {
            let oldest = memo.iter().min_by_key(|(_, m)| m.started).map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                memo.remove(&oldest);
            }
        }
        let runs = &mut memo
            .entry(context)
            .or_insert_with(|| TokenMemo {
                started: Instant::now(),
                runs: HashMap::new(),
            })
            .runs;
        let shared = runs.get(&key).filter(|run| run.usable()).cloned();
        let flight = match shared {
            Some(flight) => flight,
            None if runs.len() >= TOKEN_MEMO_MAX_ENTRIES && !runs.contains_key(&key) => {
                drop(memo);
                let cwd = key.cwd.as_deref().unwrap_or_default();
                return run_and_split(&key.command, &key.separator, timeout_ms, cwd).map(Arc::new);
            }
            None => {
                let flight = Arc::new(CacheFlight::default());
                runs.insert(key.clone(), flight.clone());
                let done = flight.clone();
                let cwd = key.cwd.clone().unwrap_or_default();
                spawn_run(&flight.cancel, &key, timeout_ms, cwd, move |output| {
                    done.finish(output)
                });
                flight
            }
        };
        flight.waiters.fetch_add(1, Ordering::Relaxed);
        flight
    };
    let output = flight.wait(run_budget(timeout_ms), request.as_ref());
    // Serialize the last departure with the arrival of another waiter.
    let _memo = TOKEN_MEMO.lock().unwrap_or_else(|e| e.into_inner());
    if flight.waiters.fetch_sub(1, Ordering::Relaxed) == 1 {
        flight.cancel.unwanted();
    }
    output
}

/// Run a script on a thread of its own, under `cancel`, and hand its output to
/// `finish` — `None` when it failed, was cancelled, or could not be started.
fn spawn_run(
    cancel: &Cancellation,
    key: &CacheKey,
    timeout_ms: u32,
    cwd: String,
    finish: impl Fn(ScriptOutput) + Clone + Send + 'static,
) {
    let debounced = DEBOUNCED.get();
    let (cancel, key, done) = (cancel.clone(), key.clone(), finish.clone());
    let spawned = std::thread::Builder::new()
        .name("is-generator-run".into())
        .spawn(move || {
            DEBOUNCED.set(debounced);
            done(with_request(Some(cancel), || {
                run_and_split(&key.command, &key.separator, timeout_ms, &cwd).map(Arc::new)
            }));
        });
    if spawned.is_err() {
        finish(None);
    }
}

/// How long to wait for a run that may take `timeout_ms`.
fn run_budget(timeout_ms: u32) -> Duration {
    let pause = if DEBOUNCED.get() {
        DEBOUNCE
    } else {
        Duration::ZERO
    };
    Duration::from_millis(u64::from(timeout_ms) + 50) + pause
}

fn current_request() -> Option<Cancellation> {
    REQUEST.with(|slot| slot.borrow().clone())
}

/// Keep cancellation scoped to one completion, including its generator fan-out.
pub(crate) fn with_request<T>(request: Option<Cancellation>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Cancellation>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(REQUEST.with(|slot| slot.replace(request)));
    run()
}

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Successful outputs are shared between the cached snapshot and any callers
/// awaiting the same execution. `None` means the subprocess failed.
type ScriptOutput = Option<Arc<Vec<String>>>;

#[derive(Default)]
struct CacheEntry {
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    cached: Option<CachedOutput>,
    /// The longest any caller so far wants the output kept, and whether one
    /// takes it stale.
    keep: Option<Duration>,
    serves_stale: bool,
    /// The token context of the last failed run, its timeout and its end.
    failed: Option<(u64, u32, Instant)>,
    // A timeout governs execution, not the cached output. Calls with different
    // budgets share successful snapshots but must not inherit another run's
    // shorter deadline or extend a shorter caller's deadline.
    in_flight: HashMap<u32, Arc<CacheFlight>>,
}

struct CachedOutput {
    at: Instant,
    values: Arc<Vec<String>>,
}

#[derive(Default)]
struct CacheFlight {
    // Outer None: still running. Inner None: completed unsuccessfully.
    result: Mutex<Option<ScriptOutput>>,
    done: Condvar,
    cancel: Cancellation,
    waiters: AtomicUsize,
    refresh: bool,
    /// When the run failed by itself, as opposed to being cancelled.
    failed: std::sync::OnceLock<Instant>,
}

impl CacheFlight {
    fn finish(&self, output: ScriptOutput) {
        if output.is_none() && !self.cancel.is_cancelled() {
            let _ = self.failed.set(Instant::now());
        }
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(output);
        self.done.notify_all();
    }

    /// Can another request of the same token context share this run?
    fn usable(&self) -> bool {
        match &*self.result.lock().unwrap_or_else(|e| e.into_inner()) {
            None => self.cancel.wanted(),
            Some(Some(_)) => true,
            Some(None) => self
                .failed
                .get()
                .is_some_and(|at| at.elapsed() < FAILURE_MEMO_AGE),
        }
    }

    fn wait(&self, budget: Duration, request: Option<&Cancellation>) -> ScriptOutput {
        let mut result = self.result.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + budget;
        while result.is_none() {
            if request.is_some_and(Cancellation::is_cancelled) {
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let wait = if request.is_some() {
                remaining.min(POLL_INTERVAL)
            } else {
                remaining
            };
            (result, _) = self
                .done
                .wait_timeout(result, wait)
                .unwrap_or_else(|e| e.into_inner());
        }
        if request.is_some_and(Cancellation::is_cancelled) {
            return None;
        }
        result.as_ref().cloned().flatten()
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    command: Invocation,
    cwd: Option<String>,
    separator: String,
}

const MAX_CACHE_ENTRIES: usize = 512;

static CACHE: LazyLock<Mutex<HashMap<CacheKey, Arc<CacheEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `help_subcommands` are the subcommands of the command this arg belongs to.
/// The `help` template completes them (`git help <TAB>` → `commit`, `log`, …);
/// 93 bundled specs use it.
///
/// `history` is the engine's snapshot of the wrapped shell's history, served
/// by the `history` template; `None` offline.
pub fn suggestions_for_arg(
    arg: &Arg,
    cwd: &str,
    prefix: &str,
    command_args: &[CommandToken],
    history: Option<&[String]>,
    help_subcommands: &[Subcommand],
) -> Vec<Suggestion> {
    let mut out: Vec<Suggestion> = arg
        .suggestions
        .iter()
        .filter(|s| !s.hidden)
        .cloned()
        .collect();

    // Templates listed in the `templates` field do NOT add a `..` entry
    // (upstream `ls `/`vim ` omit it); the generator form does (see below).
    for tpl in &arg.templates {
        out.extend(template_suggestions(
            *tpl,
            cwd,
            prefix,
            history,
            false,
            help_subcommands,
        ));
    }

    // Only while typing; offline there is no next key to wait for (#255).
    let debounced = arg.debounce && current_request().is_some();
    let was_debounced = DEBOUNCED.replace(debounced);

    // Multi-generator fan-out: scoped threads run shell generators in
    // parallel. Single-generator arg stays on the caller's thread.
    match arg.generators.len() {
        0 => {}
        1 => {
            out.extend(run_generator(
                &arg.generators[0],
                cwd,
                prefix,
                command_args,
                history,
                help_subcommands,
            ));
        }
        _ => {
            let request = current_request();
            let token_context = current_token_context();
            let results: Vec<Vec<Suggestion>> = std::thread::scope(|scope| {
                let handles: Vec<_> = arg
                    .generators
                    .iter()
                    .map(|g| {
                        let request = request.clone();
                        scope.spawn(move || {
                            DEBOUNCED.set(debounced);
                            with_token_context(token_context, || {
                                with_request(request, || {
                                    run_generator(
                                        g,
                                        cwd,
                                        prefix,
                                        command_args,
                                        history,
                                        help_subcommands,
                                    )
                                })
                            })
                        })
                    })
                    .collect();
                handles.into_iter().filter_map(|h| h.join().ok()).collect()
            });
            for r in results {
                out.extend(r);
            }
        }
    }
    DEBOUNCED.set(was_debounced);

    out
}

fn run_generator(
    g: &Generator,
    cwd: &str,
    prefix: &str,
    command_args: &[CommandToken],
    history: Option<&[String]>,
    help_subcommands: &[Subcommand],
) -> Vec<Suggestion> {
    if current_request()
        .as_ref()
        .is_some_and(Cancellation::is_cancelled)
    {
        return Vec::new();
    }
    let mut out = run_generator_inner(g, cwd, prefix, command_args, history, help_subcommands);
    // Script output, glob matches and project files are whatever the
    // directory or the tools in it say, not spec text: mark them so the
    // accept path quotes them. Templates are handled by type (filesystem
    // names are File/Folder; `history` is the user's own command text and
    // `help` lists spec subcommands), and `FileExistsThen` yields the spec's
    // own subcommand names.
    if matches!(
        g,
        Generator::Script { .. }
            | Generator::Glob { .. }
            | Generator::ProjectFile { .. }
            | Generator::Zoxide
            | Generator::DockerImages
            | Generator::NpmRegistry
            | Generator::NpmWorkspaces
            | Generator::LocalLoginNames
            | Generator::NodeExecutables
            | Generator::RustToolchains
    ) {
        for s in &mut out {
            s.external = true;
        }
    }
    if let Generator::Script {
        query_term: Some(separator),
        ..
    } = g
    {
        complete_last_item(&mut out, prefix, separator);
    }
    out
}

/// `partial` is a list like `a,b`: make each suggestion one for its last item,
/// shown as such, that keeps the items before it (#295).
fn complete_last_item(suggestions: &mut [Suggestion], partial: &str, separator: &str) {
    let Some(at) = partial.rfind(separator).filter(|_| !separator.is_empty()) else {
        return;
    };
    let before = &partial[..at + separator.len()];
    for s in suggestions {
        let value = s.insert_value.as_deref().unwrap_or(&s.name);
        s.insert_value = Some(format!("{before}{value}"));
        s.match_name = Some(format!("{before}{}", s.name));
        for name in &mut s.all_names {
            name.insert_str(0, before);
        }
    }
}

fn run_generator_inner(
    g: &Generator,
    cwd: &str,
    prefix: &str,
    command_args: &[CommandToken],
    history: Option<&[String]>,
    help_subcommands: &[Subcommand],
) -> Vec<Suggestion> {
    match g {
        Generator::Script {
            input,
            split_on,
            post_process,
            timeout_ms,
            cache,
            ..
        } => run_script(
            input,
            split_on.as_deref(),
            post_process,
            *timeout_ms,
            cache.as_ref(),
            cwd,
            prefix,
        ),
        Generator::Template { template } => {
            // The generator form of a filepaths/folders template appends `..`
            // (upstream `python `/`node `/`cd ` show it).
            template_suggestions(*template, cwd, prefix, history, true, help_subcommands)
        }
        Generator::Glob { pattern } => glob_paths(pattern, cwd),
        Generator::Custom { .. } => Vec::new(), // always empty without JS
        Generator::ProjectFile { reader } => project_file_suggestions(*reader, cwd),
        Generator::Zoxide => zoxide_suggestions(cwd, command_args),
        Generator::DockerImages => docker_images(cwd),
        Generator::NpmRegistry => npm_registry(cwd, prefix),
        Generator::NpmWorkspaces => npm_workspaces(cwd),
        Generator::LocalLoginNames => local_login_names(),
        Generator::NodeExecutables => node_modules_binaries(cwd, false),
        Generator::RustToolchains => rust_toolchains(cwd, prefix),
        Generator::FileExistsThen {
            path,
            content_contains,
            subcommand,
        } => file_exists_then(path, content_contains.as_deref(), subcommand, cwd),
    }
}

fn zoxide_suggestions(cwd: &str, tokens: &[CommandToken]) -> Vec<Suggestion> {
    let mut argv = ["zoxide", "query", "--list", "--score"]
        .map(String::from)
        .to_vec();
    let mut end_of_options = false;
    let terms: Vec<_> = tokens
        .iter()
        .filter_map(|token| {
            if !end_of_options && token.is_option && token.token == "--" {
                end_of_options = true;
                return None;
            }
            if token.token.is_empty() || (!end_of_options && token.is_option) {
                return None;
            }
            Some(token.token.as_str())
        })
        .collect();
    if !terms.is_empty() {
        // One argument each, as `z` itself passes them: a single `foo bar`
        // only matches a path with that very text in it (#253).
        argv.push("--".into());
        argv.extend(terms.iter().map(|term| term.to_string()));
    }

    let local = std::path::absolute(if cwd.is_empty() { "." } else { cwd }).ok();
    let raw = try_run_command(&Invocation::Argv(argv), cwd, 5_000);
    let legacy = raw.as_ref().is_err_and(|err| {
        matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
        )
    });
    let mut out = Vec::new();
    if let Ok(Some(raw)) = raw {
        for line in String::from_utf8_lossy(&raw).lines() {
            let Some((score, path)) = line.trim_start().split_once(char::is_whitespace) else {
                continue;
            };
            let Ok(score) = score.parse::<f64>() else {
                continue;
            };
            let path = path.trim_start();
            let absolute = Path::new(path);
            if !score.is_finite() || !absolute.is_absolute() {
                continue;
            }
            let immediate_child = local
                .as_deref()
                .is_some_and(|cwd| absolute.parent() == Some(cwd));
            let name = if immediate_child {
                let Some(name) = absolute.file_name() else {
                    continue;
                };
                name.to_string_lossy().into_owned()
            } else {
                path.to_owned()
            };
            out.push(Suggestion {
                name,
                description: Some(format!("Score: {score}")),
                icon: Some("💾".into()),
                // Local matches precede any other result. Rust priorities use
                // a smaller range than upstream's, and zoxide's output order
                // is preserved when multiple scores cap at the same value.
                priority: Some(if immediate_child {
                    100
                } else {
                    score.clamp(0.0, 98.0) as u8
                }),
                ..Default::default()
            });
        }
    }
    if legacy {
        out.extend(legacy_z_history(&terms));
    }
    for entry in list_paths(cwd, "", true, false) {
        if !entry.name.starts_with('.')
            && (!legacy || terms.iter().all(|term| entry.name.contains(term)))
        {
            out.push(Suggestion {
                name: entry.name,
                description: Some("Score: 0".into()),
                icon: Some("📁".into()),
                priority: Some(if legacy { 50 } else { 99 }),
                ..Default::default()
            });
        }
    }
    out
}

fn legacy_z_history(terms: &[&str]) -> Vec<Suggestion> {
    let path = ["ZSHZ_DATA", "_Z_DATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| crate::paths::home().map(|home| home.join(".z")));
    let Some(data) = path.and_then(|path| read_bounded_file(&path, MAX_GENERATOR_OUTPUT as u64))
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&data)
        .lines()
        .filter_map(|line| {
            let mut fields = line.rsplitn(3, '|');
            let _time = fields.next()?.parse::<u64>().ok()?;
            let weight = fields.next()?.parse::<f64>().ok()?;
            let path = fields.next()?;
            let name = Path::new(path).file_name()?.to_str()?;
            if !weight.is_finite()
                || !Path::new(path).is_absolute()
                || terms.contains(&name)
                || !terms.iter().all(|term| path.contains(term))
            {
                return None;
            }
            Some(Suggestion {
                name: name.into(),
                description: Some(path.into()),
                icon: Some("📁".into()),
                priority: Some((75.0 + weight.clamp(0.0, 9000.0) * 25.0 / 9000.0) as u8),
                ..Default::default()
            })
        })
        .collect()
}

fn rust_toolchains(cwd: &str, prefix: &str) -> Vec<Suggestion> {
    if !prefix.is_empty() && !prefix.starts_with('+') {
        return Vec::new();
    }
    let command = Invocation::Argv(["rustup", "toolchain", "list"].map(String::from).to_vec());
    let cache = CacheSpec {
        by_dir: false,
        ..Default::default()
    };
    run_shell_line(&command, "\n", 2_000, Some(&cache), cwd)
        .into_iter()
        .filter_map(|line| {
            let name = toolchain_channel(installed_toolchain(&line)?);
            Some(Suggestion {
                name: format!("+{name}"),
                description: Some(line),
                icon: Some("🧰".into()),
                priority: Some(45),
                ..Default::default()
            })
        })
        .collect()
}

/// The toolchain of one `rustup toolchain list` line, which is its name and
/// perhaps a parenthesized status. With none installed rustup prints a
/// sentence instead.
fn installed_toolchain(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    let toolchain = words.next()?;
    words
        .next()
        .is_none_or(|word| word.starts_with('('))
        .then_some(toolchain)
}

/// `nightly-2026-01-01` for `nightly-2026-01-01-x86_64-unknown-linux-gnu`. A
/// linked toolchain has whatever name the user gave it.
fn toolchain_channel(toolchain: &str) -> &str {
    [
        "-x86_64-",
        "-aarch64-",
        "-i686-",
        "-arm-",
        "-armv7-",
        "-riscv64gc-",
        "-powerpc64le-",
        "-s390x-",
        "-loongarch64-",
    ]
    .into_iter()
    .find_map(|target| toolchain.split_once(target).map(|(name, _)| name))
    .unwrap_or(toolchain)
}

fn docker_images(cwd: &str) -> Vec<Suggestion> {
    let argv = [
        "docker",
        "images",
        "--format",
        "{{.Repository}} {{.Size}} {{.Tag}} {{.ID}}",
    ];
    let command = Invocation::Argv(argv.map(String::from).to_vec());
    run_shell_line(&command, "\n", 5_000, None, cwd)
        .into_iter()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let repository = fields.next()?;
            let size = fields.next()?;
            let tag = fields.next()?;
            let id = fields.next()?;
            if repository == "<none>" || fields.next().is_some() {
                return None;
            }
            Some(Suggestion {
                name: repository.into(),
                description: Some(format!("{id}@{tag} - {size}")),
                icon: Some("🐳".into()),
                priority: Some(60),
                ..Default::default()
            })
        })
        .collect()
}

#[cfg(unix)]
fn local_login_names() -> Vec<Suggestion> {
    let Some(bytes) = read_bounded_file(Path::new("/etc/passwd"), MAX_MANIFEST_BYTES) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| {
            let (name, _) = line.split_once(':')?;
            if name.is_empty() || name.starts_with(['#', '+', '-']) {
                return None;
            }
            Some(Suggestion {
                name: name.into(),
                icon: Some("👤".into()),
                priority: Some(60),
                ..Default::default()
            })
        })
        .collect()
}

#[cfg(not(unix))]
fn local_login_names() -> Vec<Suggestion> {
    Vec::new()
}

fn npm_workspaces(cwd: &str) -> Vec<Suggestion> {
    for dir in Path::new(if cwd.is_empty() { "." } else { cwd }).ancestors() {
        let Some(text) = read_project_file(&dir.join("package.json"), MAX_MANIFEST_BYTES) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(workspaces) = manifest["workspaces"]
            .as_array()
            .or_else(|| manifest["workspaces"]["packages"].as_array())
        else {
            continue;
        };
        return workspaces
            .iter()
            .filter_map(|workspace| {
                Some(Suggestion {
                    name: workspace.as_str()?.into(),
                    description: Some("Workspaces".into()),
                    ..Default::default()
                })
            })
            .collect();
    }
    Vec::new()
}

/// Percent-encode everything but letters, digits and `-_.~`.
pub(crate) fn encode_url_part(input: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::new();
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte.into());
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Could `name` be (the start of) a package name in the public registry:
/// `name` or `@scope/name`?
///
/// `npm install` takes much more than names — tarball and git URLs, which may
/// carry credentials (`git+https://TOKEN@host/repo`), `user/repo` shorthands
/// and local paths. None of those can match a registry entry, so none of them
/// may be sent to it.
fn is_registry_package_name(name: &str) -> bool {
    fn part(s: &str) -> bool {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    }
    // The registry's own limit.
    if name.len() > 214 {
        return false;
    }
    match name.strip_prefix('@') {
        // Still typing: `@scope`, `@scope/`.
        Some(scoped) => match scoped.split_once('/') {
            Some((scope, "")) => part(scope),
            Some((scope, rest)) => part(scope) && part(rest),
            None => part(scoped),
        },
        None => part(name),
    }
}

/// Split `name@version` at the `@` that is not a scope marker.
fn split_package_version(typed: &str) -> (&str, bool) {
    let scope = usize::from(typed.starts_with('@'));
    match typed[scope..].find('@') {
        Some(at) => (&typed[..scope + at], true),
        None => (typed, false),
    }
}

fn npm_registry(cwd: &str, prefix: &str) -> Vec<Suggestion> {
    let (name, has_version) = split_package_version(prefix);
    if !is_registry_package_name(name) {
        return Vec::new();
    }
    let version = has_version.then(|| name.to_owned());
    let (url, accept) = match &version {
        Some(pkg) => (
            format!("https://registry.npmjs.org/{}", encode_url_part(pkg)),
            "Accept: application/vnd.npm.install-v1+json",
        ),
        None => (
            format!(
                "https://api.npms.io/v2/search/suggestions?size=20&q={}",
                encode_url_part(prefix)
            ),
            "Accept: application/json",
        ),
    };
    let argv = [
        "curl",
        "--disable",
        "--fail",
        "--silent",
        "--max-time",
        "4",
        "--proto",
        "=https",
        "-H",
        accept,
        &url,
    ];
    let cache = CacheSpec {
        ttl_secs: if version.is_some() { 172_800 } else { 60 },
        by_dir: false,
        ..Default::default()
    };
    // Parse the whole document since curl may return formatted JSON.
    let Some(reply) = run_shared(
        &Invocation::Argv(argv.map(String::from).to_vec()),
        "\0",
        5_000,
        Some(&cache),
        cwd,
    ) else {
        return Vec::new();
    };
    npm_suggestions(&reply, version.as_deref()).to_vec()
}

/// A cached npm reply and what it offers.
struct NpmReply {
    reply: std::sync::Weak<Vec<String>>,
    suggestions: Arc<[Suggestion]>,
}

/// The replies used last. A package with
/// thousands of versions is megabytes of JSON, and every key typed in the
/// version asks for it again (#256).
static NPM_REPLIES: Mutex<Vec<NpmReply>> = Mutex::new(Vec::new());
const NPM_REPLIES_KEPT: usize = 4;

#[cfg(test)]
thread_local! {
    /// npm replies parsed by this thread, for tests.
    static NPM_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `reply` is one cached answer, so its address identifies it for as long as
/// the weak reference exists.
fn npm_suggestions(reply: &Arc<Vec<String>>, version_of: Option<&str>) -> Arc<[Suggestion]> {
    let known = NPM_REPLIES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|known| std::ptr::eq(known.reply.as_ptr(), Arc::as_ptr(reply)))
        .map(|known| known.suggestions.clone());
    if let Some(known) = known {
        return known;
    }
    #[cfg(test)]
    NPM_PARSES.with(|parses| parses.set(parses.get() + 1));
    let text = reply.first().map_or("", String::as_str);
    let suggestions: Arc<[Suggestion]> = parse_npm_reply(text, version_of).into();
    let mut replies = NPM_REPLIES.lock().unwrap_or_else(|e| e.into_inner());
    replies.retain(|known| known.reply.strong_count() > 0);
    if replies.len() >= NPM_REPLIES_KEPT {
        replies.remove(0);
    }
    replies.push(NpmReply {
        reply: Arc::downgrade(reply),
        suggestions: suggestions.clone(),
    });
    suggestions
}

/// The versions of the package `version_of`, or the packages a search found.
fn parse_npm_reply(text: &str, version_of: Option<&str>) -> Vec<Suggestion> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    if let Some(pkg) = version_of {
        let mut out = Vec::new();
        if let Some(tags) = value["dist-tags"].as_object() {
            out.extend(tags.iter().map(|(tag, version)| Suggestion {
                name: tag.clone(),
                insert_value: Some(format!("{pkg}@{tag}")),
                match_name: Some(format!("{pkg}@{tag}")),
                description: version.as_str().map(str::to_owned),
                priority: Some(60),
                ..Default::default()
            }));
        }
        if let Some(versions) = value["versions"].as_object() {
            let mut versions: Vec<_> = versions.keys().map(String::as_str).collect();
            versions.sort_by_cached_key(|version| {
                let (base, pre) = version.split_once('-').unwrap_or((version, ""));
                let mut parts = base.split('.').map(|n| n.parse::<u64>().unwrap_or(0));
                std::cmp::Reverse((
                    parts.next(),
                    parts.next(),
                    parts.next(),
                    pre.is_empty(),
                    pre.to_owned(),
                ))
            });
            out.extend(versions.into_iter().map(|version| Suggestion {
                name: version.into(),
                insert_value: Some(format!("{pkg}@{version}")),
                match_name: Some(format!("{pkg}@{version}")),
                priority: Some(60),
                ..Default::default()
            }));
        }
        return out;
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let package = &result["package"];
            Some(Suggestion {
                name: package["name"].as_str()?.into(),
                description: package["description"].as_str().map(str::to_owned),
                priority: Some(60),
                ..Default::default()
            })
        })
        .collect()
}

fn file_exists_then(
    rel_path: &str,
    content_contains: Option<&str>,
    sub: &Subcommand,
    cwd: &str,
) -> Vec<Suggestion> {
    let target = working_dir(cwd).join(rel_path);
    if !target.exists() {
        return Vec::new();
    }
    if let Some(needle) = content_contains {
        let Some(contents) = read_project_file(&target, MAX_PROBE_FILE_BYTES) else {
            return Vec::new();
        };
        if !contents.contains(needle) {
            return Vec::new();
        }
    }
    sub.names
        .iter()
        .map(|n| Suggestion {
            name: n.clone(),
            description: sub.description.clone(),
            suggestion_type: SuggestionType::Subcommand,
            priority: Some(60),
            ..Default::default()
        })
        .collect()
}

/// Hardcoded set of node CLIs that are interesting as `pnpm/yarn/bun`
/// subcommands. Filtered against package.json deps or node_modules/.bin
/// entries to surface useful loadable specs.
const NODE_CLIS: &[&str] = &[
    "vite",
    "vitest",
    "jest",
    "mocha",
    "ava",
    "tap",
    "eslint",
    "prettier",
    "tsc",
    "tslint",
    "webpack",
    "rollup",
    "parcel",
    "esbuild",
    "swc",
    "next",
    "nuxt",
    "remix",
    "astro",
    "gatsby",
    "vue-cli-service",
    "nx",
    "playwright",
    "cypress",
    "storybook",
    "babel",
    "babel-node",
    "ts-node",
    "tsx",
    "tap-spec",
    "nyc",
    "lerna",
    "rush",
    "pnpm",
    "yarn",
    "bun",
    "node",
    "nodemon",
    "concurrently",
    "husky",
    "lint-staged",
    "rimraf",
    "cross-env",
    "del-cli",
    "serve",
    "http-server",
    "browser-sync",
    "stylelint",
    "postcss",
    "sass",
    "less",
    "tailwindcss",
    "fastify",
    "nest",
    "hardhat",
    "truffle",
    "ganache",
    "fauna-shell",
    "wrangler",
    "vercel",
    "netlify",
    "supabase",
    "amplify",
    "firebase",
    "convex",
    "drizzle-kit",
    "prisma",
    "knex",
    "sequelize",
    "mongoose",
];

fn is_known_node_cli(name: &str) -> bool {
    NODE_CLIS.contains(&name)
}

/// Largest manifest (`package.json`, `Cargo.toml`) read for suggestions. Real
/// ones are a few KiB; a monorepo root stays well under this.
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Largest file `FileExistsThen` scans for its marker (`manage.py`).
const MAX_PROBE_FILE_BYTES: u64 = 256 * 1024;

/// Read a file from the working directory for completion, or `None`.
///
/// These files belong to whoever authored the directory, and are read on
/// every keystroke. `read_to_string` after `exists()` followed a symlink to
/// `/dev/zero` and grew its buffer until the allocation aborted the wrapper
/// (taking the user's shell session with it), and blocked forever opening a
/// FIFO. Only regular files up to `limit` bytes are read. On Unix the file is
/// opened non-blocking so a FIFO cannot stall the open, and the type and size
/// checks use the opened handle, so swapping the path afterwards changes
/// nothing.
fn read_project_file(path: &Path, limit: u64) -> Option<String> {
    let bytes = read_bounded_file(path, limit)?;
    String::from_utf8(bytes).ok()
}

/// Bounded, regular-file-only read shared by user-controlled paths
/// (spec dirs, history files — #103, extending the #87 fix). Opening a
/// FIFO blocks forever and an unbounded read of `/dev/zero` grows until
/// OOM, so: open non-blocking on Unix, require a regular file via the
/// opened handle, and cap bytes read at `limit`.
pub(crate) fn read_bounded_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    read_bounded_file_result(path, limit).ok()
}

/// Preserve I/O errors for configuration diagnostics and profile editors:
/// only NotFound may mean an absent file, never a rejected existing input.
pub(crate) fn read_bounded_file_result(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    let too_large = || {
        Error::new(
            ErrorKind::InvalidData,
            format!("file exceeds {limit} byte read limit"),
        )
    };
    if meta.len() > limit {
        return Err(too_large());
    }
    // The size can still grow between the check and the read.
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

fn project_file_suggestions(reader: ProjectFileReader, cwd: &str) -> Vec<Suggestion> {
    match reader {
        ProjectFileReader::PackageJsonScripts => package_json_scripts(cwd),
        ProjectFileReader::PackageJsonNodeClis => package_json_node_clis(cwd),
        ProjectFileReader::NodeModulesBinaries => node_modules_binaries(cwd, true),
        ProjectFileReader::CargoWorkspaceMembers => cargo_workspace_members(cwd),
    }
}

fn package_json_scripts(cwd: &str) -> Vec<Suggestion> {
    let pkg_path =
        std::path::Path::new(if cwd.is_empty() { "." } else { cwd }).join("package.json");
    let Some(text) = read_project_file(&pkg_path, MAX_MANIFEST_BYTES) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(scripts) = value.get("scripts").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    scripts
        .iter()
        .map(|(name, body)| Suggestion {
            name: name.clone(),
            description: body.as_str().map(|s| s.to_string()),
            suggestion_type: SuggestionType::Arg,
            priority: Some(70),
            ..Default::default()
        })
        .collect()
}

fn package_json_node_clis(cwd: &str) -> Vec<Suggestion> {
    let pkg_path =
        std::path::Path::new(if cwd.is_empty() { "." } else { cwd }).join("package.json");
    let Some(text) = read_project_file(&pkg_path, MAX_MANIFEST_BYTES) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for key in ["dependencies", "devDependencies", "peerDependencies"] {
        if let Some(deps) = value.get(key).and_then(|v| v.as_object()) {
            for dep_name in deps.keys() {
                if is_known_node_cli(dep_name) {
                    names.insert(dep_name.clone());
                }
            }
        }
    }
    names
        .into_iter()
        .map(|name| Suggestion {
            name: name.clone(),
            description: Some(format!("Run {} via the package manager", name)),
            suggestion_type: SuggestionType::Subcommand,
            priority: Some(65),
            ..Default::default()
        })
        .collect()
}

fn node_modules_binaries(cwd: &str, known_only: bool) -> Vec<Suggestion> {
    let mut dir = std::path::PathBuf::from(if cwd.is_empty() { "." } else { cwd });
    if let Ok(canon) = dir.canonicalize() {
        dir = canon;
    }
    loop {
        let candidate = dir.join("node_modules").join(".bin");
        if candidate.is_dir() {
            let Ok(entries) = std::fs::read_dir(&candidate) else {
                return Vec::new();
            };
            return entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !known_only || is_known_node_cli(n))
                .map(|name| Suggestion {
                    name: name.clone(),
                    description: Some(format!("Run {} from node_modules", name)),
                    suggestion_type: SuggestionType::Subcommand,
                    priority: Some(65),
                    ..Default::default()
                })
                .collect();
        }
        if !dir.pop() {
            return Vec::new();
        }
    }
}

fn cargo_workspace_members(cwd: &str) -> Vec<Suggestion> {
    let path = std::path::Path::new(if cwd.is_empty() { "." } else { cwd }).join("Cargo.toml");
    let Some(text) = read_project_file(&path, MAX_MANIFEST_BYTES) else {
        return Vec::new();
    };
    let Ok(value) = toml::from_str::<toml::Value>(&text) else {
        return Vec::new();
    };
    let Some(members) = value
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
    else {
        return Vec::new();
    };
    members
        .iter()
        .filter_map(|m| m.as_str().map(String::from))
        .map(|name| Suggestion {
            name: name.clone(),
            suggestion_type: SuggestionType::Arg,
            priority: Some(60),
            ..Default::default()
        })
        .collect()
}

fn template_suggestions(
    tpl: Template,
    cwd: &str,
    prefix: &str,
    history: Option<&[String]>,
    from_generator: bool,
    help_subcommands: &[Subcommand],
) -> Vec<Suggestion> {
    match tpl {
        // Only the FOLDERS generator appends `..` (matches upstream `cd `);
        // filepaths generators (e.g. `git checkout <file>`) do not, so
        // filepaths never sets add_parent.
        Template::Filepaths => list_paths(cwd, prefix, false, false),
        Template::Folders => list_paths(cwd, prefix, true, from_generator),
        // The engine's snapshot of the wrapped shell's history, already
        // loaded for ghost text. Re-reading the file here cost a full read
        // and parse on every keystroke (#231). Offline `complete` passes
        // none, as upstream has no live session history there.
        //
        // Only what can match is copied: this is up to 10,000 entries per
        // keystroke (#258). The ranking applies the argument's own strategy.
        Template::History => {
            use crate::spec::filter::ci_contains;
            let entry = |h: &String| Suggestion {
                name: h.clone(),
                suggestion_type: SuggestionType::Arg,
                priority: Some(55),
                ..Default::default()
            };
            let history = history.unwrap_or_default().iter();
            if prefix.is_empty() {
                history
                    .take(crate::suggest::MAX_SUGGESTIONS)
                    .map(entry)
                    .collect()
            } else {
                history
                    .filter(|h| ci_contains(h, prefix))
                    .map(entry)
                    .collect()
            }
        }
        // Fig's `help` template completes the parent command's subcommands.
        // Returning nothing meant `<cmd> help <TAB>` offered nothing at all.
        Template::Help => help_subcommands
            .iter()
            .filter(|s| !s.hidden)
            .filter_map(|s| {
                let name = s.names.first()?;
                Some(Suggestion {
                    name: name.clone(),
                    all_names: s.names.clone(),
                    description: s.description.clone(),
                    suggestion_type: SuggestionType::Subcommand,
                    priority: Some(s.priority.unwrap_or(50)),
                    icon: s.icon.clone(),
                    deprecated: s.deprecated,
                    ..Default::default()
                })
            })
            .collect(),
    }
}

/// Split a path prefix into its directory part and the basename being typed.
/// Windows accepts `\\` as a separator, so `src\\ma` must split at the
/// backslash rather than being treated as one long filename.
pub(crate) fn split_path_prefix(prefix: &str) -> (&str, &str) {
    let sep = if cfg!(windows) {
        prefix.rfind(['/', '\\'])
    } else {
        prefix.rfind('/')
    };
    match sep {
        // Keep the separator so `/foo` retains its filesystem root and
        // `C:\foo` retains the drive root on Windows (#123).
        Some(idx) => (&prefix[..=idx], &prefix[idx + 1..]),
        None => ("", prefix),
    }
}

/// Expand a leading `~` (or `~/...`) to the user's home directory. Without
/// this, `ls ~/Doc` searched for a literal directory named `~`.
fn expand_tilde(dir: &str) -> Option<std::path::PathBuf> {
    let rest = dir.strip_prefix('~')?;
    if !(rest.is_empty() || rest.starts_with('/') || (cfg!(windows) && rest.starts_with('\\'))) {
        // `~user` — we do not resolve other users' homes.
        return None;
    }
    let home = crate::paths::home()?;
    let rest = rest.trim_start_matches(['/', '\\']);
    Some(if rest.is_empty() {
        home
    } else {
        home.join(rest)
    })
}

/// One directory entry, with its lowercased name for matching.
struct ListedEntry {
    name: String,
    folded: String,
    is_dir: bool,
}

/// A directory's entries, in byte order of name. Typing a path lists the same
/// directory on every keystroke — twice when an arg carries both the
/// `filepaths` and `folders` templates — and a large directory cost tens of
/// milliseconds each time (#232).
struct DirListing {
    dir: std::path::PathBuf,
    stamp: DirStamp,
    listed: std::time::SystemTime,
    entries: Arc<Vec<ListedEntry>>,
}

/// What identifies a directory's contents. The mtime alone is not enough: a
/// symlink can be re-pointed at another directory with the same mtime, which
/// is the normal case in a Nix store.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    modified: std::time::SystemTime,
    /// Device, inode, and change time.
    #[cfg(unix)]
    inode: (u64, u64, i64, i64),
}

impl DirStamp {
    fn of(dir: &Path) -> Option<Self> {
        let meta = std::fs::metadata(dir).ok()?;
        Some(Self {
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            inode: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
            },
        })
    }
}

/// The most recently listed directories.
static LISTINGS: Mutex<Vec<DirListing>> = Mutex::new(Vec::new());
const LISTINGS_KEPT: usize = 8;

#[cfg(test)]
thread_local! {
    /// Directory reads performed by this thread, for tests.
    static DIRECTORY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A listing is reused while the directory's stamp is unchanged — unless its
/// mtime was within this window of the listing, where a coarse timestamp
/// could hide a later change (the same rule git applies to its index).
const LISTING_RACY_WINDOW: Duration = Duration::from_secs(2);
/// Some filesystems never move a directory's timestamps (`/proc` keeps its
/// boot time), so no stamp vouches for a listing for longer than this.
const LISTING_MAX_AGE: Duration = Duration::from_secs(3);

fn directory_entries(target: &Path) -> Option<Arc<Vec<ListedEntry>>> {
    let stamp = DirStamp::of(target);
    if let Some(stamp) = stamp {
        let listings = LISTINGS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(listing) = listings.iter().find(|l| l.dir == target)
            && listing.stamp == stamp
            && listing
                .listed
                .duration_since(stamp.modified)
                .is_ok_and(|age| age > LISTING_RACY_WINDOW)
            && listing
                .listed
                .elapsed()
                .is_ok_and(|age| age < LISTING_MAX_AGE)
        {
            return Some(listing.entries.clone());
        }
    }
    #[cfg(test)]
    DIRECTORY_READS.with(|reads| reads.set(reads.get() + 1));
    let listed = std::time::SystemTime::now();
    let request = current_request();
    let mut entries = Vec::new();
    for (index, entry) in std::fs::read_dir(target).ok()?.flatten().enumerate() {
        // A huge directory must not outlive the keystroke that asked for it.
        if index % 1024 == 1023 && request.as_ref().is_some_and(Cancellation::is_cancelled) {
            return None;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // Directory entries normally carry their type already. Only symlinks
        // need a metadata lookup to follow their target (otherwise `cd`
        // drops directory links). Avoid a stat for every ordinary entry.
        let is_dir = match entry.file_type() {
            Ok(kind) if !kind.is_symlink() => kind.is_dir(),
            _ => std::fs::metadata(entry.path())
                .map(|m| m.is_dir())
                .unwrap_or(false),
        };
        entries.push(ListedEntry {
            folded: name.to_lowercase(),
            name,
            is_dir,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let entries = Arc::new(entries);
    if let Some(stamp) = stamp {
        let mut listings = LISTINGS.lock().unwrap_or_else(|e| e.into_inner());
        listings.retain(|l| l.dir != target);
        if listings.len() >= LISTINGS_KEPT {
            listings.remove(0);
        }
        listings.push(DirListing {
            dir: target.to_path_buf(),
            stamp,
            listed,
            entries: entries.clone(),
        });
    }
    Some(entries)
}

/// `cwd` as a path. It is empty until the shell has reported one, which means
/// the directory we run in (#169).
fn working_dir(cwd: &str) -> &Path {
    Path::new(if cwd.is_empty() { "." } else { cwd })
}

fn list_paths(cwd: &str, prefix: &str, dirs_only: bool, add_parent: bool) -> Vec<Suggestion> {
    let base = working_dir(cwd);
    let (dir, file_prefix) = split_path_prefix(prefix);
    let target = if let Some(expanded) = expand_tilde(dir) {
        expanded
    } else if dir.is_empty() {
        base.to_path_buf()
    } else {
        base.join(dir)
    };
    let Some(entries) = directory_entries(&target) else {
        return Vec::new();
    };
    // Upstream matches path basenames by case-insensitive SUBSTRING, not
    // prefix — `ls fil` surfaces `afile.txt`, `ls xt` surfaces `*.txt`
    // (verified against the installed binary).
    let needle = file_prefix.to_lowercase();
    let matching = entries
        .iter()
        .filter(|e| (!dirs_only || e.is_dir) && path_match(&e.folded, &needle).is_some());
    // Filepaths template: plain alphabetical (hidden dotfiles come first
    // since `.` < any letter in ASCII). Files and directories interleave —
    // upstream does NOT group dirs first, and does NOT add `..` here (that
    // is `cd`-spec-specific). Folders template (`cd `): upstream lists
    // non-hidden dirs first, then hidden, each alphabetical. (Safe for `ls`,
    // which lists via the filepaths template first; the folders-template
    // dirs dedup away.) The listing is already in name order.
    let pairs: Vec<(String, bool)> = if dirs_only {
        let (hidden, visible): (Vec<_>, Vec<_>) = matching.partition(|e| e.name.starts_with('.'));
        visible
            .into_iter()
            .chain(hidden)
            .map(|e| (e.name.clone(), e.is_dir))
            .collect()
    } else {
        matching.map(|e| (e.name.clone(), e.is_dir)).collect()
    };

    let mut out = Vec::with_capacity(pairs.len());
    for (name, is_dir) in pairs {
        let joined = if dir.is_empty() {
            name
        } else {
            format!("{dir}{name}")
        };
        // Upstream emits directory names WITHOUT a trailing slash (`adir`,
        // not `adir/`); the Folder type still suppresses the post-accept
        // space in the popup, so deeper paths work the same.
        let (final_name, stype) = if is_dir {
            (joined, SuggestionType::Folder)
        } else {
            (joined, SuggestionType::File)
        };
        out.push(Suggestion {
            name: final_name,
            suggestion_type: stype,
            priority: Some(55),
            ..Default::default()
        });
    }
    // The generator form of filepaths/folders appends the parent dir `..`
    // (priority 50, so it sorts after the listed entries — matching upstream
    // `python `/`node `/`cd `). Honor the same substring filter, root only.
    if add_parent && dir.is_empty() && "..".contains(&needle) {
        out.push(Suggestion {
            name: "..".to_string(),
            suggestion_type: SuggestionType::Folder,
            priority: Some(50),
            ..Default::default()
        });
    }
    out
}

/// The paths that match a spec's glob pattern, as `ls -d <pattern>` lists them.
/// A shell also split the pattern at spaces, and ran what follows a `;` (#172).
fn glob_paths(pattern: &str, cwd: &str) -> Vec<Suggestion> {
    use crate::spec::filter::{glob_match, has_wildcard};
    let home = expand_tilde(pattern.split('/').next().unwrap_or_default());
    let (root, pattern) = match home {
        Some(home) => (
            format!("{}/", home.display()),
            pattern.split_once('/').map_or("", |(_, rest)| rest),
        ),
        None if pattern.starts_with('/') => ("/".to_string(), pattern),
        None => (String::new(), pattern),
    };
    let mut found = vec![(root, true)];
    for component in pattern.split('/').filter(|c| !c.is_empty()) {
        let mut next = Vec::new();
        for (base, _) in found.into_iter().filter(|(_, is_dir)| *is_dir) {
            let base = if base.is_empty() || base.ends_with('/') {
                base
            } else {
                base + "/"
            };
            let dir = working_dir(cwd).join(&base);
            if !has_wildcard(component) {
                if let Ok(target) = std::fs::metadata(dir.join(component)) {
                    next.push((format!("{base}{component}"), target.is_dir()));
                }
                continue;
            }
            next.extend(
                directory_entries(&dir)
                    .iter()
                    .flat_map(|entries| entries.iter())
                    .filter(|e| component.starts_with('.') || !e.name.starts_with('.'))
                    .filter(|e| glob_match(component, &e.name))
                    .map(|e| (format!("{base}{}", e.name), e.is_dir)),
            );
        }
        found = next;
    }
    let dirs_only = pattern.ends_with('/');
    found
        .into_iter()
        .filter(|(name, is_dir)| !name.is_empty() && (*is_dir || !dirs_only))
        .map(|(name, is_dir)| Suggestion {
            name,
            suggestion_type: if is_dir {
                SuggestionType::Folder
            } else {
                SuggestionType::File
            },
            priority: Some(60),
            ..Default::default()
        })
        .collect()
}

fn run_script(
    input: &ScriptInput,
    split_on: Option<&str>,
    post: &PostProcess,
    timeout_ms: u32,
    cache: Option<&CacheSpec>,
    cwd: &str,
    _prefix: &str,
) -> Vec<Suggestion> {
    // An argv generator names a program and its arguments. Re-serializing it
    // into a shell string changed its semantics (a literal `*` would glob, a
    // literal `$X` would expand) and could not run at all on native Windows,
    // where there is no `sh`.
    let command = match input {
        ScriptInput::Shell { script } => Invocation::Shell(script.clone()),
        ScriptInput::Argv { argv } => Invocation::Argv(argv.clone()),
        ScriptInput::FnTemplate { template } => {
            // Phase 4 will expand {tokens[N]} placeholders. For now treat as
            // a literal shell command.
            Invocation::Shell(template.clone())
        }
    };
    // `PostProcess::Split { sep }` documents that it *overrides* the
    // generator's `split_on`. It was silently ignored, and its `sep` never read.
    let sep = match post {
        PostProcess::Split { sep } => sep.as_str(),
        _ => split_on.unwrap_or("\n"),
    };
    let raw = run_shell_line(&command, sep, timeout_ms, cache, cwd);
    apply_post_process(raw, post)
}

/// How a generator's script is executed.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum Invocation {
    /// A shell fragment; needs a shell to interpret it.
    Shell(String),
    /// A program and its arguments; spawned directly.
    Argv(Vec<String>),
}

fn run_shell_line(
    command: &Invocation,
    sep: &str,
    timeout_ms: u32,
    cache: Option<&CacheSpec>,
    cwd: &str,
) -> Vec<String> {
    run_shared(command, sep, timeout_ms, cache, cwd)
        .map(Arc::unwrap_or_clone)
        .unwrap_or_default()
}

/// `run_shell_line` without copying cached output. `None` when there is none.
fn run_shared(
    command: &Invocation,
    sep: &str,
    timeout_ms: u32,
    cache: Option<&CacheSpec>,
    cwd: &str,
) -> ScriptOutput {
    let request = current_request();
    if request.as_ref().is_some_and(Cancellation::is_cancelled) {
        return None;
    }
    let timeout_ms = timeout_ms.max(1);
    // No policy, or a zero TTL, bypasses both cache reads and cache writes.
    // In particular another generator's longer TTL cannot override this call.
    let Some(spec) = cache.filter(|spec| !spec.ttl().is_zero()) else {
        // No policy at all: reuse this token's earlier run. An explicit
        // zero TTL still runs every time.
        if cache.is_none()
            && let Some(context) = current_token_context()
        {
            let key = CacheKey {
                command: command.clone(),
                cwd: Some(cwd.to_string()),
                separator: sep.to_string(),
            };
            return memoized_for_token(context, key, timeout_ms);
        }
        return run_and_split(command, sep, timeout_ms, cwd).map(Arc::new);
    };

    // Cache values depend on invocation kind, argv boundaries, separator and
    // (when requested) cwd (#113/#117). Freshness belongs to the caller's
    // policy, rather than whichever generator populated the shared snapshot.
    let key = CacheKey {
        command: command.clone(),
        cwd: spec.by_dir.then(|| cwd.to_string()),
        separator: sep.to_string(),
    };
    let entry = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if !cache.contains_key(&key) {
            // Room for a new entry: drop what no caller would accept any more.
            // An npm reply can be 4 MiB (#256).
            cache.retain(|_, entry| Arc::strong_count(entry) > 1 || entry.worth_keeping());
        }
        if let Some(entry) = cache.get(&key) {
            entry.clone()
        } else if cache.len() < MAX_CACHE_ENTRIES {
            cache.entry(key.clone()).or_default().clone()
        } else if let Some(idle) = cache
            .iter()
            .find(|(_, entry)| Arc::strong_count(entry) == 1)
            .map(|(key, _)| key.clone())
        {
            cache.remove(&idle);
            cache.entry(key.clone()).or_default().clone()
        } else {
            // Never evict active flights. Run this request without a cache
            // entry if all slots are busy.
            drop(cache);
            return run_and_split(command, sep, timeout_ms, cwd).map(Arc::new);
        }
    };
    let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    state.keep = state.keep.max(Some(spec.ttl()));
    state.serves_stale |= matches!(spec.strategy, CacheStrategy::StaleWhileRevalidate);
    if let Some(cached) = &state.cached
        && cached.at.elapsed() < spec.ttl()
    {
        return Some(cached.values.clone());
    }

    let stale = match spec.strategy {
        CacheStrategy::StaleWhileRevalidate => {
            state.cached.as_ref().map(|cached| cached.values.clone())
        }
        CacheStrategy::MaxAge => None,
    };
    if let Some((context, timeout, at)) = state.failed
        && current_token_context() == Some(context)
        && timeout >= timeout_ms
        && at.elapsed() < FAILURE_MEMO_AGE
    {
        return stale;
    }
    if stale.is_some() && !state.in_flight.is_empty() {
        // One ongoing execution is enough for stale callers, regardless of
        // its timeout. Their next request can retry if that refresh fails.
        return stale;
    }
    let running = state
        .in_flight
        .get(&timeout_ms)
        .filter(|flight| flight.refresh || flight.cancel.wanted());
    let (flight, launch) = match running {
        Some(flight) => (flight.clone(), false),
        None => {
            let flight = Arc::new(CacheFlight {
                refresh: stale.is_some(),
                ..Default::default()
            });
            state.in_flight.insert(timeout_ms, flight.clone());
            (flight, true)
        }
    };
    if stale.is_none() {
        flight.waiters.fetch_add(1, Ordering::Relaxed);
    }
    drop(state);

    if launch {
        let (entry, flight) = (entry.clone(), flight.clone());
        let context = current_token_context();
        spawn_run(
            &flight.cancel.clone(),
            &key,
            timeout_ms,
            cwd.to_string(),
            move |output| finish_cache_run(&entry, &flight, timeout_ms, context, output),
        );
    }
    if stale.is_some() {
        return stale;
    }

    let output = flight.wait(run_budget(timeout_ms), request.as_ref());
    // Serialize the last departure with registration of another waiter.
    let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    if flight.waiters.fetch_sub(1, Ordering::Relaxed) == 1
        && !flight.refresh
        && state
            .in_flight
            .get(&timeout_ms)
            .is_some_and(|current| Arc::ptr_eq(current, &flight))
    {
        if DEBOUNCED.get() {
            // The next key asks for something else, or it is not the pause
            // that the run is waiting for.
            flight.cancel.cancel();
            state.in_flight.remove(&timeout_ms);
        } else {
            flight.cancel.unwanted();
        }
    }
    output
}

impl CacheEntry {
    /// Would any caller seen so far still take the cached output?
    fn worth_keeping(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.cached.as_ref().is_some_and(|cached| {
            state.serves_stale || state.keep.is_some_and(|keep| cached.at.elapsed() < keep)
        })
    }
}

fn finish_cache_run(
    entry: &CacheEntry,
    flight: &CacheFlight,
    timeout_ms: u32,
    context: Option<u64>,
    output: ScriptOutput,
) {
    let mut state = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    if output.is_some() {
        state.failed = None;
    } else if !flight.cancel.is_cancelled() {
        state.failed = context.map(|context| (context, timeout_ms, Instant::now()));
    }
    if state
        .in_flight
        .get(&timeout_ms)
        .is_some_and(|current| std::ptr::eq(current.as_ref(), flight))
    {
        if let Some(values) = &output {
            state.cached = Some(CachedOutput {
                at: Instant::now(),
                values: values.clone(),
            });
        }
        state.in_flight.remove(&timeout_ms);
    }
    drop(state);
    flight.finish(output);
}

fn run_and_split(
    command: &Invocation,
    sep: &str,
    timeout_ms: u32,
    cwd: &str,
) -> Option<Vec<String>> {
    if DEBOUNCED.get() && !typing_paused() {
        return None;
    }
    run_command_with_timeout(command, cwd, timeout_ms).map(|bytes| {
        String::from_utf8_lossy(&bytes)
            .split(sep)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// Build the `Command` for an invocation. Argv generators are spawned
/// directly — never re-serialized through a shell.
fn build_command(invocation: &Invocation) -> Option<Command> {
    match invocation {
        Invocation::Argv(argv) => {
            // `command` is the shell's way around its own functions. Without a
            // shell there are none, nor is there such a program (#199).
            let argv = match argv.split_first()? {
                (first, rest)
                    if first == "command" && rest.first().is_some_and(|a| !a.starts_with('-')) =>
                {
                    rest
                }
                _ => argv,
            };
            let (program, args) = argv.split_first()?;
            let mut command = Command::new(program);
            command.args(args);
            Some(command)
        }
        Invocation::Shell(script) => {
            // Native Windows has no `sh`; a shell generator there must run
            // under `cmd`, otherwise the spawn fails and the generator
            // silently produces no completions.
            #[cfg(windows)]
            {
                let mut command = Command::new("cmd");
                command.arg("/C").arg(script);
                Some(command)
            }
            #[cfg(not(windows))]
            {
                let mut command = Command::new("sh");
                command.arg("-c").arg(script);
                Some(command)
            }
        }
    }
}

fn run_command_with_timeout(
    invocation: &Invocation,
    cwd: &str,
    timeout_ms: u32,
) -> Option<Vec<u8>> {
    try_run_command(invocation, cwd, timeout_ms).ok().flatten()
}

fn try_run_command(
    invocation: &Invocation,
    cwd: &str,
    timeout_ms: u32,
) -> std::io::Result<Option<Vec<u8>>> {
    let request = current_request();
    if request.as_ref().is_some_and(Cancellation::is_cancelled) {
        return Ok(None);
    }
    let Some(mut command) = build_command(invocation) else {
        return Ok(None);
    };
    command
        .current_dir(if cwd.is_empty() { "." } else { cwd })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let child = command.spawn()?;
    let timeout = Duration::from_millis(timeout_ms.max(1) as u64);
    Ok(capture_generator(child, timeout, request.as_ref()))
}

#[cfg(not(windows))]
fn capture_generator(
    mut child: std::process::Child,
    timeout: Duration,
    request: Option<&Cancellation>,
) -> Option<Vec<u8>> {
    let mut stdout = child.stdout.take()?;
    // The reader runs on its own thread and reports through a channel, so the
    // wait for it can be bounded. `join()` could block forever: a backgrounded
    // grandchild inherits the stdout pipe and holds its write end open long
    // after the direct child has exited, so `read_to_end` never returns and
    // the generator outlived its timeout.
    //
    // The read is capped too. The timeout bounds how long a generator runs,
    // not how much it prints in that time, and an abandoned reader on an
    // escaped descendant kept accumulating after the timeout fired.
    let (tx, rx) = std::sync::mpsc::channel();
    let overflowed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let overflowed = overflowed.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let limit = MAX_GENERATOR_OUTPUT as u64 + 1;
            let _ =
                std::io::Read::read_to_end(&mut std::io::Read::take(&mut stdout, limit), &mut buf);
            if buf.len() > MAX_GENERATOR_OUTPUT {
                buf = Vec::new();
                overflowed.store(true, std::sync::atomic::Ordering::Release);
            }
            let _ = tx.send(buf);
        });
    }
    let overflowed = || overflowed.load(std::sync::atomic::Ordering::Acquire);

    let start = Instant::now();
    // Output that arrived (reader at EOF) before the child was reaped.
    let mut early: Option<Vec<u8>> = None;
    loop {
        // Over the cap: the output is unusable, so stop the generator (and
        // its process group) now instead of letting it block on a full pipe
        // until the timeout.
        if overflowed() || request.is_some_and(Cancellation::is_cancelled) {
            kill_generator_child(&mut child);
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // The shell may have exited while a background descendant
                // still owns stdout. End that process group before waiting
                // for EOF, preserving the output already written (#118).
                kill_generator_child(&mut child);
                // Killing the process group closes any inherited write end, so
                // the reader unblocks; the deadline covers the case where a
                // descendant escaped the group.
                let grace = timeout
                    .saturating_sub(start.elapsed())
                    .max(Duration::from_millis(50));
                if !status.success() {
                    return None;
                }
                if let Some(bytes) = early.take() {
                    return (!overflowed()).then_some(bytes);
                }
                let deadline = Instant::now() + grace;
                while !request.is_some_and(Cancellation::is_cancelled) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let wait = if request.is_some() {
                        remaining.min(POLL_INTERVAL)
                    } else {
                        remaining
                    };
                    match rx.recv_timeout(wait) {
                        Ok(bytes) => return (!overflowed()).then_some(bytes),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
                return None;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    kill_generator_child(&mut child);
                    let _ = child.wait();
                    // Reader may still be blocked on an escaped descendant;
                    // abandon it rather than hang the completion.
                    let _ = rx.recv_timeout(Duration::from_millis(50));
                    return None;
                }
                // Wait on the reader rather than sleeping blind: its EOF
                // means the generator is finishing, and it is reaped at
                // once instead of up to 10 ms later on every run (#233).
                if early.is_none() {
                    match rx.recv_timeout(POLL_INTERVAL) {
                        Ok(bytes) => early = Some(bytes),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            std::thread::sleep(POLL_INTERVAL);
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Err(_) => {
                kill_generator_child(&mut child);
                let _ = child.wait();
                let _ = rx.recv_timeout(Duration::from_millis(50));
                return None;
            }
        }
    }
}

#[cfg(windows)]
fn capture_generator(
    mut child: std::process::Child,
    timeout: Duration,
    request: Option<&Cancellation>,
) -> Option<Vec<u8>> {
    use std::io::{ErrorKind, Read};
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut stdout = child.stdout.take()?;
    let start = Instant::now();
    let mut output = Vec::new();
    let mut buf = [0; 8192];
    let result = loop {
        if request.is_some_and(Cancellation::is_cancelled) {
            break None;
        }
        let exited = match child.try_wait() {
            Ok(Some(status)) if status.success() => true,
            Ok(Some(_)) | Err(_) => break None,
            Ok(None) => false,
        };
        let mut available = 0;
        // This handle has one reader. Read only bytes reported available so
        // a descendant retaining its write handle cannot strand a reader.
        if unsafe {
            PeekNamedPipe(
                stdout.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
            && std::io::Error::last_os_error().kind() != ErrorKind::BrokenPipe
        {
            break None;
        }
        if available == 0 && exited {
            break Some(output);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break None;
        }
        if available == 0 {
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
            continue;
        }
        let n = (available as usize)
            .min(buf.len())
            .min(MAX_GENERATOR_OUTPUT + 1 - output.len());
        match stdout.read(&mut buf[..n]) {
            Ok(n) => {
                output.extend_from_slice(&buf[..n]);
                if output.len() > MAX_GENERATOR_OUTPUT {
                    break None;
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(_) => break None,
        }
    };
    drop(stdout);
    if result.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Most bytes of generator stdout kept. Completion lists are a few KiB; even
/// every installable package on a distribution (`apt-cache pkgnames`) is
/// around 1 MiB. Output over the cap is discarded as a failed generator.
const MAX_GENERATOR_OUTPUT: usize = 4 * 1024 * 1024;

#[cfg(not(windows))]
fn kill_generator_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        let _ = libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.kill();
}

fn apply_post_process(raw: Vec<String>, post: &PostProcess) -> Vec<Suggestion> {
    match post {
        PostProcess::None {} | PostProcess::Split { .. } => raw
            .into_iter()
            .map(clean_raw_line)
            .filter(|n| !n.is_empty())
            .map(|name| Suggestion {
                name,
                suggestion_type: SuggestionType::Arg,
                priority: Some(60),
                ..Default::default()
            })
            .collect(),
        PostProcess::Pattern { inner } => apply_pattern(raw, inner),
        PostProcess::Fn { .. } => Vec::new(), // phase 6
    }
}

/// Trim leading whitespace and common decoration prefixes from raw
/// script output. Upstream's spec files often set `postProcess` to a
/// JS callback that does this cleanup; our extractor can't evaluate
/// those callbacks, so we compensate with a safe default here: strip
/// leading whitespace, leading `* ` (git branch current marker), and
/// trailing whitespace. This makes `git checkout <TAB>` return
/// `main` instead of `* main`, matching upstream's behavior.
fn clean_raw_line(line: String) -> String {
    let trimmed = line.trim();
    let stripped = trimmed.strip_prefix("* ").unwrap_or(trimmed);
    stripped.trim().to_string()
}

fn apply_pattern(raw: Vec<String>, kind: &PostProcessKind) -> Vec<Suggestion> {
    match kind {
        PostProcessKind::SplitLines {} => raw_to_suggestions(raw),
        PostProcessKind::SplitLinesFiltered { skip_prefixes } => {
            let filtered: Vec<String> = raw
                .into_iter()
                .filter(|line| !skip_prefixes.iter().any(|p| line.starts_with(p)))
                .collect();
            raw_to_suggestions(filtered)
        }
        PostProcessKind::JsonParse {} => {
            let blob = raw.join("\n");
            json_to_suggestions(&blob, None)
        }
        PostProcessKind::JsonPath { path } => {
            let blob = raw.join("\n");
            json_to_suggestions(&blob, Some(path))
        }
        PostProcessKind::GitBranches {} => raw
            .iter()
            .filter_map(|line| Some(branch_line(line)?.1))
            .map(|name| Suggestion {
                name: name.strip_prefix("remotes/").unwrap_or(name).to_string(),
                suggestion_type: SuggestionType::Arg,
                priority: Some(60),
                ..Default::default()
            })
            .collect(),
        PostProcessKind::KeyValueColon {} => raw
            .into_iter()
            .filter_map(|line| {
                let mut parts = line.splitn(2, ':');
                let key = parts.next()?.trim().to_string();
                let val = parts.next().map(|s| s.trim().to_string());
                if key.is_empty() {
                    return None;
                }
                Some(Suggestion {
                    name: key,
                    description: val,
                    suggestion_type: SuggestionType::Arg,
                    priority: Some(60),
                    ..Default::default()
                })
            })
            .collect(),
        PostProcessKind::GitBranchList { keep_remote } => {
            let mut seen = std::collections::HashSet::new();
            raw.iter()
                .filter_map(|line| branch_line(line))
                .map(|(is_current, name)| {
                    let name = match name.strip_prefix("remotes/") {
                        Some(name) if *keep_remote => name,
                        Some(name) => name.split_once('/').map_or(name, |(_, branch)| branch),
                        None => name,
                    };
                    (is_current, name)
                })
                // Local branches come first, and `x` is often in a remote too.
                .filter(|(_, name)| seen.insert(*name))
                .map(|(is_current, name)| Suggestion {
                    name: name.to_string(),
                    suggestion_type: SuggestionType::Arg,
                    priority: Some(if is_current { 100 } else { 75 }),
                    ..Default::default()
                })
                .collect()
        }
        PostProcessKind::FirstTokenRest {} => raw
            .into_iter()
            .filter_map(|line| {
                let line = line.trim();
                let mut it = line.splitn(2, char::is_whitespace);
                let name = it.next()?.trim().to_string();
                if name.is_empty() {
                    return None;
                }
                let desc = it
                    .next()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                Some(Suggestion {
                    name,
                    description: desc,
                    suggestion_type: SuggestionType::Arg,
                    priority: Some(60),
                    ..Default::default()
                })
            })
            .collect(),
        PostProcessKind::GitAliases {} => {
            // Git uses the last definition of a name, and lists it last.
            let mut aliases: Vec<Suggestion> = Vec::new();
            for line in &raw {
                // Further lines of an alias with newlines have no prefix.
                let Some(alias) = line.strip_prefix("alias.") else {
                    continue;
                };
                let (name, command) = alias.split_once(' ').unwrap_or((alias, ""));
                aliases.retain(|known| known.name != name);
                aliases.push(Suggestion {
                    name: name.into(),
                    description: Some(format!("Alias for '{command}'")),
                    suggestion_type: SuggestionType::Shortcut,
                    ..Default::default()
                });
            }
            aliases
        }
        PostProcessKind::GitExternalCommands {} => raw
            .into_iter()
            .filter(|name| !name.is_empty())
            .map(|name| Suggestion {
                description: Some(format!("Run git-{name}")),
                name,
                suggestion_type: SuggestionType::Subcommand,
                ..Default::default()
            })
            .collect(),
        PostProcessKind::TableColumn { index, sep } => raw
            .into_iter()
            .filter_map(|line| {
                let cols: Vec<&str> = if sep.is_empty() {
                    line.split_whitespace().collect()
                } else {
                    line.split(sep.as_str()).collect()
                };
                let val = cols.get(*index as usize)?.trim().to_string();
                if val.is_empty() {
                    return None;
                }
                Some(Suggestion {
                    name: val,
                    suggestion_type: SuggestionType::Arg,
                    priority: Some(60),
                    ..Default::default()
                })
            })
            .collect(),
        PostProcessKind::RustupToolchains {} => rustup_toolchains_to_suggestions(raw),
        PostProcessKind::RustupTargets {} => rustup_targets_to_suggestions(raw),
        PostProcessKind::TailscaleHosts { append } => tailscale_hosts_to_suggestions(&raw, append),
        PostProcessKind::RustupInstalledTargets {} => rustup_targets_to_suggestions(raw)
            .into_iter()
            .filter(|target| target.description.is_some())
            .collect(),
        PostProcessKind::SignalNames {} => raw_to_suggestions(
            raw.iter()
                .flat_map(|line| line.split_whitespace())
                .filter(|word| !word.starts_with(|c: char| c.is_ascii_digit()))
                .map(String::from)
                .collect(),
        ),
        PostProcessKind::CommandJson { command } => command_json(&raw.join("\n"), *command),
    }
}

/// One line of `git branch`: whether the branch is the current one, and its
/// name. `None` for lines that name no branch: `origin/HEAD -> origin/main`,
/// `(HEAD detached at 1a2b3c)`, `(no branch, rebasing x)`.
fn branch_line(line: &str) -> Option<(bool, &str)> {
    let line = line.trim();
    let (is_current, name) = match line.strip_prefix("* ") {
        Some(name) => (true, name.trim_start()),
        // Checked out in another worktree.
        None => (false, line.strip_prefix("+ ").unwrap_or(line).trim_start()),
    };
    let is_branch = !name.is_empty()
        && !name.contains(" -> ")
        // A branch can start with `(`, but not contain a space.
        && !(name.starts_with('(') && name.contains(' '))
        && name.rsplit('/').next() != Some("HEAD");
    is_branch.then_some((is_current, name))
}

/// What upstream's callback for `command` makes of its JSON output (#198).
fn command_json(text: &str, command: JsonCommand) -> Vec<Suggestion> {
    use serde_json::Value;
    let Ok(json) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let item = |name: &str, description: Option<String>, icon: Option<&str>| Suggestion {
        name: name.to_string(),
        description,
        icon: icon.map(String::from),
        suggestion_type: SuggestionType::Arg,
        priority: Some(60),
        ..Default::default()
    };
    let text = |value: &Value| value.as_str().map(String::from);
    let list = |value: &'_ Value| value.as_array().cloned().unwrap_or_default();
    let entries = |value: &Value| value.as_object().cloned().unwrap_or_default();
    match command {
        JsonCommand::AmplifyEnvs => list(&json["envs"])
            .iter()
            .filter_map(|env| Some(item(env.as_str()?, Some("Environment".into()), None)))
            .collect(),
        JsonCommand::AnsiblePlugins => entries(&json)
            .iter()
            .map(|(name, description)| item(name, text(description), None))
            .collect(),
        JsonCommand::CargoFeatures => entries(&json["features"])
            .iter()
            .map(|(name, enables)| {
                let enables: Vec<String> = list(enables).iter().filter_map(text).collect();
                let description = format!("Features: [{}]", enables.join(", "));
                item(name, Some(description), Some("🎚"))
            })
            .collect(),
        JsonCommand::FigState => entries(&json)
            .iter()
            .map(|(key, value)| item(key, Some(value.to_string()), None))
            .collect(),
        JsonCommand::FlyApps => list(&json)
            .iter()
            .filter_map(|app| {
                let name = app["ID"].as_str().or_else(|| app["Name"].as_str())?;
                let organization = app["Organization"]["Slug"].as_str();
                let icon = match app["Status"].as_str() {
                    Some("running" | "deployed") => "🟢",
                    Some("pending") => "🟡",
                    _ => "🔴",
                };
                let description = organization.map(|slug| format!("Organization: {slug}"));
                Some(item(name, description, Some(icon)))
            })
            .collect(),
        JsonCommand::FlyOrgs => {
            let mut orgs: Vec<_> = entries(&json).into_iter().collect();
            orgs.sort_by_cached_key(|(id, name)| {
                (id != "personal", text(name).map(|n| n.to_lowercase()))
            });
            orgs.iter()
                .map(|(id, name)| {
                    let icon = if id == "personal" { "👤" } else { "🏢" };
                    item(id, text(name), Some(icon))
                })
                .collect()
        }
        JsonCommand::S3Buckets => list(&json["Buckets"])
            .iter()
            .filter_map(|bucket| {
                let created = bucket["CreationDate"].as_str().map(|date| {
                    let day = date.split('T').next().unwrap_or(date);
                    format!("Created: {day}")
                });
                Some(item(bucket["Name"].as_str()?, created, None))
            })
            .collect(),
        JsonCommand::SakeCommands => entries(&json["groups"])
            .values()
            .flat_map(list)
            .filter_map(|command| {
                Some(Suggestion {
                    priority: Some(76),
                    ..item(
                        command["name"].as_str()?,
                        text(&command["description"]),
                        Some("🍶"),
                    )
                })
            })
            .collect(),
        JsonCommand::ScarbMembers => list(&json["workspace"]["members"])
            .iter()
            .filter_map(|member| Some(item(member.as_str()?.split(' ').next()?, None, None)))
            .collect(),
        JsonCommand::TaskIds
        | JsonCommand::TaskFilters
        | JsonCommand::TaskIdsAndFilters
        | JsonCommand::TaskChanges => {
            let tasks = list(&json);
            let open = |task: &&Value| task["status"] != "completed";
            let mut out = Vec::new();
            if matches!(
                command,
                JsonCommand::TaskIds | JsonCommand::TaskIdsAndFilters
            ) {
                // A deleted task has no number any more.
                out.extend(tasks.iter().filter(open).filter_map(|task| {
                    let id = task["id"].as_u64().filter(|id| *id > 0)?;
                    Some(item(
                        &id.to_string(),
                        text(&task["description"]),
                        Some("☑️"),
                    ))
                }));
            }
            if command == JsonCommand::TaskIds {
                return out;
            }
            let mut projects = std::collections::BTreeMap::<&str, usize>::new();
            for project in tasks
                .iter()
                .filter(open)
                .filter_map(|t| t["project"].as_str())
            {
                *projects.entry(project).or_default() += 1;
            }
            out.extend(projects.iter().map(|(project, count)| {
                let name = format!("project:{project}");
                item(&name, Some(format!("{count} tasks")), Some("🗂"))
            }));
            let tags: std::collections::BTreeSet<String> = tasks
                .iter()
                .flat_map(|task| list(&task["tags"]))
                .filter_map(|tag| text(&tag))
                .collect();
            out.extend(
                tags.iter()
                    .map(|tag| item(&format!("+{tag}"), None, Some("🏷"))),
            );
            if command == JsonCommand::TaskChanges {
                out.extend(
                    tags.iter()
                        .map(|tag| item(&format!("-{tag}"), None, Some("❌"))),
                );
            }
            out
        }
    }
}

/// `rustup toolchain list` lines look like
/// `stable-x86_64-unknown-linux-gnu (active, default)` or `nightly-...
/// (installed)`. The status annotation is not part of the toolchain name, so
/// the suggestion is the name with any trailing ` (…)` dropped. Upstream also
/// offers the deduplicated short names (`stable`, `nightly`); we emit those
/// first, then the full names, mirroring that ordering.
fn rustup_toolchains_to_suggestions(raw: Vec<String>) -> Vec<Suggestion> {
    let toolchains: Vec<String> = raw
        .iter()
        .filter_map(|line| installed_toolchain(line))
        .map(String::from)
        .collect();
    let short: Vec<String> = toolchains
        .iter()
        .map(|toolchain| toolchain_channel(toolchain).to_string())
        .collect();

    let mut names: Vec<String> = Vec::new();
    for name in short.iter().chain(toolchains.iter()) {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }

    names
        .into_iter()
        .map(|name| Suggestion {
            name,
            suggestion_type: SuggestionType::Arg,
            priority: Some(60),
            ..Default::default()
        })
        .collect()
}

/// `rustup target list` lines look like `x86_64-unknown-linux-gnu (installed)`
/// or a bare triple for one that is not installed. The triple is the
/// suggestion; the `(installed)` marker becomes its description so the list
/// still shows which targets are present.
fn rustup_targets_to_suggestions(raw: Vec<String>) -> Vec<Suggestion> {
    let mut seen = std::collections::BTreeSet::new();
    raw.into_iter()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let (name, desc) = split_trailing_parenthetical(line);
            if name.is_empty() || !seen.insert(name.clone()) {
                return None;
            }
            let installed = desc.as_deref() == Some("installed");
            Some(Suggestion {
                name,
                description: installed.then(|| "installed".to_string()),
                suggestion_type: SuggestionType::Arg,
                priority: Some(60),
                ..Default::default()
            })
        })
        .collect()
}

/// `tailscale status --json` prints one JSON object:
/// `{"Self":{...},"Peer":{"node":{"DNSName":"a.b.c","HostName":...,"OS":...}}}`.
/// Each peer's short DNS name is a host; the `:port` form (`tailscale file cp`)
/// appends the literal `:`. Without this the single blob line would reach the
/// user as one unusable suggestion.
fn tailscale_hosts_to_suggestions(raw: &[String], append: &str) -> Vec<Suggestion> {
    let blob = raw.join("\n");
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&blob) else {
        return Vec::new();
    };
    let Some(peers) = value.get("Peer").and_then(|p| p.as_object()) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out: Vec<Suggestion> = Vec::new();
    for peer in peers.values() {
        let Some(dns) = peer.get("DNSName").and_then(|d| d.as_str()) else {
            continue;
        };
        let short = dns.split('.').next().unwrap_or(dns).to_string();
        if short.is_empty() || !seen.insert(short.clone()) {
            continue;
        }
        out.push(Suggestion {
            name: format!("{short}{append}"),
            description: peer
                .get("HostName")
                .and_then(|h| h.as_str())
                .map(String::from)
                .or_else(|| peer.get("OS").and_then(|o| o.as_str()).map(String::from)),
            suggestion_type: SuggestionType::Arg,
            priority: Some(60),
            ..Default::default()
        });
    }
    out
}

/// Split a `name (annotation)` line into `("name", Some("annotation"))`; a
/// line with no trailing parenthetical yields `("line", None)`.
fn split_trailing_parenthetical(line: &str) -> (String, Option<String>) {
    let open = line.rfind('(');
    if let Some(i) = open
        && line.ends_with(')')
        && i > 0
    {
        let name = line[..i].trim().to_string();
        let annotation = line[i + 1..line.len() - 1].trim().to_string();
        (name, Some(annotation))
    } else {
        (line.trim().to_string(), None)
    }
}

fn raw_to_suggestions(raw: Vec<String>) -> Vec<Suggestion> {
    raw.into_iter()
        .filter(|s| !s.is_empty())
        .map(|name| Suggestion {
            name,
            suggestion_type: SuggestionType::Arg,
            priority: Some(60),
            ..Default::default()
        })
        .collect()
}

fn json_to_suggestions(blob: &str, path: Option<&str>) -> Vec<Suggestion> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(blob) else {
        return Vec::new();
    };
    let target = match path {
        Some(p) => {
            let ptr = if p.starts_with('/') {
                p.to_string()
            } else {
                format!("/{}", p.replace('.', "/"))
            };
            match value.pointer(&ptr) {
                Some(v) => v,
                None => return Vec::new(),
            }
        }
        None => &value,
    };
    json_value_to_suggestions(target)
}

fn json_value_to_suggestions(v: &serde_json::Value) -> Vec<Suggestion> {
    match v {
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|item| match item {
                serde_json::Value::String(s) => Some(Suggestion {
                    name: s.clone(),
                    suggestion_type: SuggestionType::Arg,
                    priority: Some(60),
                    ..Default::default()
                }),
                serde_json::Value::Object(obj) => {
                    // Go programs often capitalize their field names.
                    let field = |lower: &str, upper: &str| {
                        let value = obj.get(lower).or_else(|| obj.get(upper))?;
                        value.as_str().map(String::from)
                    };
                    Some(Suggestion {
                        name: field("name", "Name")?,
                        description: field("description", "Description"),
                        suggestion_type: SuggestionType::Arg,
                        priority: Some(60),
                        ..Default::default()
                    })
                }
                _ => None,
            })
            .collect(),
        serde_json::Value::Object(obj) => {
            if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
                return vec![Suggestion {
                    name: name.to_string(),
                    description: obj
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    suggestion_type: SuggestionType::Arg,
                    priority: Some(60),
                    ..Default::default()
                }];
            }
            if let Some(packages) = obj.get("packages") {
                return json_value_to_suggestions(packages);
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn cancelling_one_cache_waiter_keeps_the_shared_generator_alive() {
        let dir = crate::test_support::unique_temp_dir("shared-cache-cancel");
        let cwd = dir.to_str().unwrap();
        let command = Invocation::Shell(
            "echo start >> calls; while [ ! -f release ]; do sleep .02; done; printf ready".into(),
        );
        let key = CacheKey {
            command: command.clone(),
            cwd: Some(cwd.into()),
            separator: "\n".into(),
        };
        let policy = CacheSpec::default();
        let request = Cancellation::default();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                with_request(Some(request.clone()), || {
                    run_shell_line(&command, "\n", 5_000, Some(&policy), cwd)
                })
            });
            let second = scope.spawn(|| run_shell_line(&command, "\n", 5_000, Some(&policy), cwd));
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let entry = CACHE.lock().unwrap().get(&key).cloned();
                if entry.is_some_and(|entry| {
                    entry
                        .state
                        .lock()
                        .unwrap()
                        .in_flight
                        .get(&5_000)
                        .is_some_and(|flight| flight.waiters.load(Ordering::Relaxed) == 2)
                }) {
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(POLL_INTERVAL);
            }
            request.cancel();
            assert!(first.join().unwrap().is_empty());
            std::fs::write(dir.join("release"), "").unwrap();
            assert_eq!(second.join().unwrap(), ["ready"]);
        });
        assert_eq!(
            std::fs::read_to_string(dir.join("calls")).unwrap(),
            "start\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "subprocess fixture, invoked by windows_generator_releases_inherited_stdout"]
    fn windows_pipe_helper() {
        use std::io::Write;

        fn wait_for(path: &str) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !Path::new(path).exists() {
                assert!(Instant::now() < deadline, "waiting for {path}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        if std::env::var_os("INSH_TEST_PIPE_DESCENDANT").is_some() {
            std::fs::write("ready", "").unwrap();
            wait_for("release");
            let result = std::io::stdout().write_all(b"descendant output\n");
            std::fs::write("result", if result.is_err() { "closed" } else { "open" }).unwrap();
            // The libtest harness itself writes to stdout on return.
            std::process::exit(0);
        }
        let _descendant = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "generator::tests::windows_pipe_helper",
                "--nocapture",
            ])
            .env("INSH_TEST_PIPE_DESCENDANT", "1")
            .spawn()
            .unwrap();
        wait_for("ready");
        println!("generator output");
        if Path::new("time-out").exists() {
            wait_for("release");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_generator_releases_inherited_stdout() {
        let executable = std::env::current_exe()
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap();
        let command = Invocation::Argv(vec![
            executable,
            "--ignored".into(),
            "--exact".into(),
            "generator::tests::windows_pipe_helper".into(),
            "--nocapture".into(),
        ]);
        for (time_out, cancel) in [(true, false), (true, false), (true, true), (false, false)] {
            let dir = crate::test_support::unique_temp_dir("generator-pipe");
            if time_out {
                std::fs::write(dir.join("time-out"), "").unwrap();
            }
            let output = if cancel {
                let request = Cancellation::default();
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while !dir.join("ready").exists() {
                            assert!(
                                Instant::now() < deadline,
                                "descendant was not ready for cancellation"
                            );
                            std::thread::sleep(POLL_INTERVAL);
                        }
                        request.cancel();
                    });
                    let start = Instant::now();
                    let result = with_request(Some(request.clone()), || {
                        run_command_with_timeout(&command, dir.to_str().unwrap(), 10_000)
                    });
                    assert!(
                        start.elapsed() < Duration::from_secs(4),
                        "cancellation waited for the timeout"
                    );
                    result
                })
            } else {
                run_command_with_timeout(&command, dir.to_str().unwrap(), 2_000)
            };
            let ready = dir.join("ready").exists();
            // Release the descendant even if reporting a failure below.
            std::fs::write(dir.join("release"), "").unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            let state = loop {
                if let Ok(state) = std::fs::read_to_string(dir.join("result"))
                    && !state.is_empty()
                {
                    break state;
                }
                assert!(
                    Instant::now() < deadline,
                    "descendant did not report pipe status"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            // The descendant keeps its working directory open until it has
            // exited, which is a moment after it reports.
            while let Err(error) = std::fs::remove_dir_all(&dir) {
                assert!(Instant::now() < deadline, "{error}");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                ready,
                "descendant did not inherit the generator pipe before cancellation"
            );
            assert_eq!(
                state, "closed",
                "descendant could still write to generator stdout"
            );
            if time_out {
                assert!(output.is_none());
            } else {
                let output = String::from_utf8(output.unwrap()).unwrap();
                assert!(output.contains("generator output"));
            }
        }
    }

    use super::*;

    /// #123: a leading separator is meaningful even when it is the only one.
    #[test]
    fn path_prefix_retains_directory_separator() {
        assert_eq!(split_path_prefix("/"), ("/", ""));
        assert_eq!(split_path_prefix("/tmp"), ("/", "tmp"));
        assert_eq!(split_path_prefix("nested/file"), ("nested/", "file"));
        #[cfg(windows)]
        {
            assert_eq!(split_path_prefix("C:\\"), ("C:\\", ""));
            assert_eq!(split_path_prefix("C:\\temp"), ("C:\\", "temp"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn absolute_root_paths_and_directory_symlinks_complete() {
        let dir = crate::test_support::unique_temp_dir("root-path");
        std::fs::write(dir.join("only-in-cwd"), "").unwrap();
        std::fs::create_dir(dir.join("folder")).unwrap();
        std::fs::write(dir.join("folder").join("child"), "").unwrap();
        std::os::unix::fs::symlink("folder", dir.join("link")).unwrap();
        std::os::unix::fs::symlink("missing", dir.join("broken")).unwrap();
        let cwd = dir.to_str().unwrap();

        // Root entries retain `/` and are independent of the current dir.
        let root = list_paths(cwd, "/", false, false);
        assert!(!root.is_empty());
        assert!(root.iter().all(|s| s.name.starts_with('/')));
        assert!(!root.iter().any(|s| s.name == "/only-in-cwd"));
        assert_eq!(
            list_paths(cwd, "/", false, false)
                .into_iter()
                .map(|s| s.name)
                .collect::<Vec<_>>(),
            list_paths("/", "", false, false)
                .into_iter()
                .map(|s| format!("/{}", s.name))
                .collect::<Vec<_>>()
        );

        // The file-type fast path still follows links for folder completion.
        let folders = list_paths(cwd, "", true, false);
        assert_eq!(
            folders.into_iter().map(|s| s.name).collect::<Vec<_>>(),
            ["folder", "link"]
        );
        let nested = list_paths(cwd, "folder/", false, false);
        assert_eq!(
            nested.into_iter().map(|s| s.name).collect::<Vec<_>>(),
            ["folder/child"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    fn expire_cached_output(command: &Invocation, cwd: &str) -> Arc<CacheEntry> {
        let key = CacheKey {
            command: command.clone(),
            cwd: Some(cwd.into()),
            separator: "\n".into(),
        };
        let entry = CACHE.lock().unwrap().get(&key).unwrap().clone();
        entry.state.lock().unwrap().cached.as_mut().unwrap().at =
            Instant::now() - Duration::from_secs(60);
        entry
    }

    #[cfg(unix)]
    fn wait_for_cache_refresh(entry: &CacheEntry) {
        let start = Instant::now();
        while !entry.state.lock().unwrap().in_flight.is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "cache refresh did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_138_stale_refresh_is_asynchronous_and_shared() {
        let dir = scratch_dir("cache-138-stale");
        let cwd = dir.to_str().unwrap();
        let command = Invocation::Shell(
            "printf x >> runs; if test -e slow; then printf yes > started; while ! test -e release; do sleep 0.01; done; fi; cat value".into()
        );
        let cache = CacheSpec {
            strategy: CacheStrategy::StaleWhileRevalidate,
            ..Default::default()
        };
        std::fs::write(dir.join("value"), "old").unwrap();
        assert_eq!(
            run_shell_line(&command, "\n", 2000, Some(&cache), cwd),
            ["old"]
        );
        let entry = expire_cached_output(&command, cwd);
        std::fs::write(dir.join("value"), "new").unwrap();
        std::fs::write(dir.join("slow"), "").unwrap();
        let start = Instant::now();
        assert_eq!(
            run_shell_line(&command, "\n", 2000, Some(&cache), cwd),
            ["old"]
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "stale return waited for revalidation"
        );
        while !dir.join("started").exists() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let handles = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        run_shell_line(&command, "\n", 2000, Some(&cache), cwd)
                    })
                })
                .collect::<Vec<_>>();
            for handle in handles {
                assert_eq!(handle.join().unwrap(), ["old"]);
            }
        });
        assert_eq!(std::fs::read_to_string(dir.join("runs")).unwrap(), "xx");
        std::fs::write(dir.join("release"), "").unwrap();
        wait_for_cache_refresh(&entry);
        assert_eq!(
            run_shell_line(&command, "\n", 2000, Some(&cache), cwd),
            ["new"]
        );
        assert_eq!(std::fs::read_to_string(dir.join("runs")).unwrap(), "xx");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cache_138_refresh_failure_preserves_stale_output_and_allows_retry() {
        let dir = scratch_dir("cache-138-refresh-failure");
        let cwd = dir.to_str().unwrap();
        let command = Invocation::Shell(
            "printf x >> runs; if test -e fail; then exit 1; fi; cat value".into(),
        );
        let cache = CacheSpec {
            strategy: CacheStrategy::StaleWhileRevalidate,
            ..Default::default()
        };
        std::fs::write(dir.join("value"), "old").unwrap();
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&cache), cwd),
            ["old"]
        );
        let entry = expire_cached_output(&command, cwd);
        let cached_at = entry.state.lock().unwrap().cached.as_ref().unwrap().at;
        std::fs::write(dir.join("fail"), "").unwrap();
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&cache), cwd),
            ["old"]
        );
        wait_for_cache_refresh(&entry);
        {
            let state = entry.state.lock().unwrap();
            let cached = state.cached.as_ref().unwrap();
            assert_eq!(*cached.values, ["old"]);
            assert_eq!(cached.at, cached_at, "failure must not renew the stale TTL");
        }
        std::fs::remove_file(dir.join("fail")).unwrap();
        std::fs::write(dir.join("value"), "recovered").unwrap();
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&cache), cwd),
            ["old"]
        );
        wait_for_cache_refresh(&entry);
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&cache), cwd),
            ["recovered"]
        );
        assert_eq!(std::fs::read_to_string(dir.join("runs")).unwrap(), "xxx");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cache_138_current_caller_ttl_and_zero_bypass() {
        let dir = scratch_dir("cache-138-ttl");
        let cwd = dir.to_str().unwrap();
        let command = Invocation::Shell("cat value".into());
        let long = CacheSpec::default();
        std::fs::write(dir.join("value"), "old").unwrap();
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&long), cwd),
            ["old"]
        );
        std::fs::write(dir.join("value"), "new").unwrap();
        let zero = CacheSpec {
            ttl_secs: 0,
            ..Default::default()
        };
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&zero), cwd),
            ["new"]
        );
        // Bypassing the cache must not replace another caller's cached value.
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&long), cwd),
            ["old"]
        );
        std::thread::sleep(Duration::from_millis(30));
        let short = CacheSpec {
            ttl_ms: Some(10),
            ..Default::default()
        };
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&short), cwd),
            ["new"]
        );
        std::fs::write(dir.join("value"), "newer").unwrap();
        let zero_ms = CacheSpec {
            ttl_ms: Some(0),
            ..Default::default()
        };
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&zero_ms), cwd),
            ["newer"]
        );
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&long), cwd),
            ["new"]
        );
        assert_eq!(
            run_shell_line(&command, "\n", 1000, Some(&short), cwd),
            ["newer"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cache_138_failures_are_retried_but_successful_empty_output_is_cached() {
        let dir = scratch_dir("cache-138-failure");
        let cwd = dir.to_str().unwrap();
        let cache = CacheSpec::default();
        let fails = Invocation::Shell("if test -e value; then cat value; else exit 1; fi".into());
        assert!(run_shell_line(&fails, "\n", 1000, Some(&cache), cwd).is_empty());
        std::fs::write(dir.join("value"), "recovered").unwrap();
        assert_eq!(
            run_shell_line(&fails, "\n", 1000, Some(&cache), cwd),
            ["recovered"]
        );
        let empty = Invocation::Shell(
            "printf x >> runs; test -e empty-value && cat empty-value; exit 0".into(),
        );
        assert!(run_shell_line(&empty, "\n", 1000, Some(&cache), cwd).is_empty());
        std::fs::write(dir.join("empty-value"), "later").unwrap();
        assert!(run_shell_line(&empty, "\n", 1000, Some(&cache), cwd).is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("runs")).unwrap(), "x");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cache_138_long_caller_does_not_inherit_a_short_producers_failure() {
        let dir = scratch_dir("cache-138-producer-timeout");
        let cwd = dir.to_str().unwrap();
        let command =
            Invocation::Shell("printf started > started; sleep 1.5; printf result".into());
        let cache = CacheSpec::default();
        std::thread::scope(|scope| {
            let producer = scope.spawn(|| run_shell_line(&command, "\n", 500, Some(&cache), cwd));
            let start = Instant::now();
            while !dir.join("started").exists() {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                run_shell_line(&command, "\n", 20_000, Some(&cache), cwd),
                ["result"]
            );
            assert!(producer.join().unwrap().is_empty());
        });
        // The output remains shared across timeout policies after success.
        assert_eq!(
            run_shell_line(&command, "\n", 1, Some(&cache), cwd),
            ["result"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cache_138_waiting_caller_keeps_its_timeout() {
        let dir = scratch_dir("cache-138-wait-timeout");
        let cwd = dir.to_str().unwrap();
        let command = Invocation::Shell(
            "while ! test -e release; do printf started > started; sleep 0.01; done; printf result"
                .into(),
        );
        let cache = CacheSpec::default();
        let (started, short_output, owner_pending, released, waiter, owner) =
            std::thread::scope(|scope| {
                let owner =
                    scope.spawn(|| run_shell_line(&command, "\n", 30_000, Some(&cache), cwd));
                let start = Instant::now();
                while !dir.join("started").exists() && start.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let started = dir.join("started").exists();
                let (tx, rx) = std::sync::mpsc::channel();
                let waiter_command = &command;
                let waiter_cache = &cache;
                let waiter = scope.spawn(move || {
                    let output = run_shell_line(waiter_command, "\n", 20, Some(waiter_cache), cwd);
                    let _ = tx.send(output.clone());
                    output
                });
                let short_output = rx.recv_timeout(Duration::from_secs(5));
                let owner_pending = !owner.is_finished();
                // Release and join even when the short caller missed its outer
                // deadline, so an assertion cannot strand either subprocess.
                let released = std::fs::write(dir.join("release"), "");
                let waiter = waiter.join();
                let owner = owner.join();
                (
                    started,
                    short_output,
                    owner_pending,
                    released,
                    waiter,
                    owner,
                )
            });
        let cached = run_shell_line(&command, "\n", 20, Some(&cache), cwd);
        let removed = std::fs::remove_dir_all(dir);
        assert!(started, "producer did not reach the release gate");
        released.unwrap();
        removed.unwrap();
        assert!(
            owner_pending,
            "producer finished before the gate was released"
        );
        assert!(
            short_output
                .expect("short caller waited for the gated producer")
                .is_empty()
        );
        assert!(waiter.unwrap().is_empty());
        assert_eq!(owner.unwrap(), ["result"]);
        assert_eq!(cached, ["result"]);
    }

    #[cfg(unix)]
    #[test]
    fn cache_138_concurrent_cold_calls_share_one_execution() {
        let dir = scratch_dir("cache-138-concurrent");
        let command = Invocation::Shell("printf x >> runs; sleep 0.15; printf result".into());
        let cache = CacheSpec::default();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let handles = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        run_shell_line(&command, "\n", 1000, Some(&cache), dir.to_str().unwrap())
                    })
                })
                .collect::<Vec<_>>();
            for handle in handles {
                assert_eq!(handle.join().unwrap(), ["result"]);
            }
        });
        assert_eq!(std::fs::read_to_string(dir.join("runs")).unwrap(), "x");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// #113: same script, different separator must not share a cache entry.
    #[cfg(unix)]
    #[test]
    fn cache_key_includes_separator() {
        let cache = CacheSpec {
            ttl_secs: 60,
            by_dir: false,
            ..Default::default()
        };
        // Unique script text so no other test's cache entry can collide.
        let cmd = Invocation::Shell("printf 'a:b c:d' # cache-sep-test".into());
        let by_colon = run_shell_line(&cmd, ":", 5000, Some(&cache), ".");
        assert_eq!(by_colon, vec!["a", "b c", "d"]);
        let by_space = run_shell_line(&cmd, " ", 5000, Some(&cache), ".");
        assert_eq!(by_space, vec!["a:b", "c:d"]);
    }

    /// #117: the same joined argv text can represent different programs.
    #[cfg(unix)]
    #[test]
    fn cache_key_preserves_argv_boundaries_and_invocation_kind() {
        let cache = CacheSpec {
            ttl_secs: 60,
            ..Default::default()
        };
        let run = |command| run_shell_line(&command, "\n", 5000, Some(&cache), ".");
        let combined = Invocation::Argv(vec![
            "printf".into(),
            "%s\\n".into(),
            "cache-argv-117 a".into(),
        ]);
        let separate = Invocation::Argv(vec![
            "printf".into(),
            "%s\\n".into(),
            "cache-argv-117".into(),
            "a".into(),
        ]);
        assert_eq!(run(combined), ["cache-argv-117 a"]);
        assert_eq!(run(separate), ["cache-argv-117", "a"]);

        // Shell parsing discards a comment that direct argv passes literally.
        assert!(run(Invocation::Shell("printf %s #cache-kind-117".into())).is_empty());
        assert_eq!(
            run(Invocation::Argv(vec![
                "printf".into(),
                "%s".into(),
                "#cache-kind-117".into(),
            ])),
            ["#cache-kind-117"]
        );
    }

    /// #103: a FIFO must be skipped promptly, not block the open forever;
    /// an oversized regular file is likewise rejected.
    #[cfg(unix)]
    #[test]
    fn bounded_read_skips_fifo_and_oversized() {
        let dir = crate::test_support::unique_temp_dir("bounded");
        let fifo = dir.join("hang.json");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o644) };
        assert_eq!(rc, 0);
        let start = std::time::Instant::now();
        assert!(read_bounded_file(&fifo, 1024).is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        let big = dir.join("big");
        std::fs::write(&big, vec![b'x'; 2048]).unwrap();
        assert!(read_bounded_file(&big, 1024).is_none());
        assert_eq!(read_bounded_file(&big, 4096).unwrap().len(), 2048);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// #232: a directory is read again only when it changed; a listing taken
    /// right after a change is never trusted.
    #[cfg(unix)]
    #[test]
    fn directory_listing_is_reused_while_the_directory_is_unchanged() {
        use std::time::{Duration, SystemTime};
        let dir = crate::test_support::unique_temp_dir("listing");
        let cwd = dir.to_str().unwrap().to_owned();
        let reads = || DIRECTORY_READS.with(std::cell::Cell::get);
        let set_mtime = |ago: u64| {
            std::fs::File::open(&dir)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(ago))
                .unwrap();
        };
        let names = |prefix: &str, dirs_only| -> Vec<String> {
            list_paths(&cwd, prefix, dirs_only, false)
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        std::fs::write(dir.join("beta"), "").unwrap();
        std::fs::write(dir.join("alpha"), "").unwrap();
        std::fs::create_dir(dir.join(".hidden")).unwrap();
        std::fs::create_dir(dir.join("zdir")).unwrap();
        set_mtime(60);

        let before = reads();
        assert_eq!(names("", false), [".hidden", "alpha", "beta", "zdir"]);
        // Same directory, other templates and prefixes: no further reads.
        assert_eq!(names("", true), ["zdir", ".hidden"]);
        assert_eq!(names("a", false), ["alpha", "beta"]);
        assert_eq!(reads(), before + 1);

        // A change moves the mtime and is seen.
        std::fs::write(dir.join("gamma"), "").unwrap();
        set_mtime(30);
        assert!(names("", false).contains(&"gamma".to_string()));
        assert_eq!(reads(), before + 2);
        // Modified moments ago: re-read every time, however it looks.
        std::fs::write(dir.join("delta"), "").unwrap();
        assert!(names("", false).contains(&"delta".to_string()));
        assert!(names("", false).contains(&"delta".to_string()));
        assert_eq!(reads(), before + 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The same words before the token do not mean the same output once a
    /// command has run: `git checkout -b new`, then `git checkout ` again.
    #[cfg(unix)]
    #[test]
    fn a_new_prompt_runs_uncached_scripts_again() {
        let dir = crate::test_support::unique_temp_dir("token-memo-prompt");
        let state = dir.join("state");
        let mut registry = crate::spec::Registry::default();
        registry.insert(Subcommand {
            names: vec!["memo-prompt".into()],
            args: vec![Arg {
                generators: vec![Generator::Script {
                    input: ScriptInput::Shell {
                        script: format!("cat '{}'", state.display()),
                    },
                    split_on: None,
                    post_process: Default::default(),
                    timeout_ms: 5_000,
                    cache: None,
                    query_term: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
        let engine = crate::suggest::Engine::new(registry, Vec::new());
        let offered = || {
            engine
                .suggest_blob_with_token("memo-prompt ", dir.to_str().unwrap())
                .0
                .into_iter()
                .map(|s| s.name)
                .collect::<Vec<_>>()
        };
        std::fs::write(&state, "old\n").unwrap();
        assert_eq!(offered(), ["old"]);
        std::fs::write(&state, "old\nnew\n").unwrap();
        invalidate_token_memo();
        assert_eq!(offered(), ["old", "new"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Contents, not just an mtime: a symlink re-pointed at a directory with
    /// the same mtime (every path in a Nix store) lists the new target.
    #[cfg(unix)]
    #[test]
    fn repointed_symlink_is_listed_again() {
        use std::time::{Duration, SystemTime};
        let dir = crate::test_support::unique_temp_dir("listing-link");
        let old = SystemTime::now() - Duration::from_secs(600);
        for (target, file) in [("one", "first"), ("two", "second")] {
            let target = dir.join(target);
            std::fs::create_dir(&target).unwrap();
            std::fs::write(target.join(file), "").unwrap();
            std::fs::File::open(&target)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let link = dir.join("current");
        let list = || -> Vec<String> {
            list_paths(link.to_str().unwrap(), "", false, false)
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        std::os::unix::fs::symlink(dir.join("one"), &link).unwrap();
        assert_eq!(list(), ["first"]);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(dir.join("two"), &link).unwrap();
        assert_eq!(list(), ["second"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `/proc` keeps its boot-time mtime while processes come and go.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_listing_is_refreshed() {
        let listed = |pid: u32| {
            list_paths("/proc", "", true, false)
                .iter()
                .any(|s| s.name == pid.to_string())
        };
        listed(0);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let deadline = Instant::now() + LISTING_MAX_AGE + Duration::from_secs(2);
        let mut seen = listed(child.id());
        while !seen && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            seen = listed(child.id());
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(seen);
    }

    #[test]
    fn only_registry_names_are_looked_up() {
        for name in [
            "react",
            "lodash.get",
            "JSONStream",
            "@types",
            "@types/",
            "@types/node",
            "a",
        ] {
            assert!(is_registry_package_name(name), "{name}");
        }
        for other in [
            "",
            "-D",
            "@",
            "@/x",
            ".",
            "./local",
            "../up",
            "/abs",
            "~/home",
            "user/repo",
            "@a/b/c",
            "https:",
            "https://user:secret",
            "git+",
            "git+https://secret",
            "file:x",
            "a b",
            "$TOKEN",
            "caf\u{e9}",
        ] {
            assert!(!is_registry_package_name(other), "{other}");
        }
        assert_eq!(split_package_version("react"), ("react", false));
        assert_eq!(split_package_version("react@^1"), ("react", true));
        assert_eq!(split_package_version("@a/b"), ("@a/b", false));
        assert_eq!(split_package_version("@a/b@1"), ("@a/b", true));
        // An alias or URL after the `@` never becomes part of the name.
        assert_eq!(split_package_version("x@https://t@h"), ("x", true));
    }

    /// #229: within one token context an uncached script runs once; a new
    /// context, no context, or an explicit zero TTL runs it again.
    #[cfg(unix)]
    #[test]
    fn uncached_script_runs_once_per_token_context() {
        let dir = crate::test_support::unique_temp_dir("token-memo");
        let log = dir.join("runs");
        let script = |cache| Arg {
            generators: vec![Generator::Script {
                input: ScriptInput::Shell {
                    script: format!("echo run >> '{}'; echo alpha", log.display()),
                },
                split_on: None,
                post_process: Default::default(),
                timeout_ms: 5_000,
                cache,
                query_term: None,
            }],
            ..Default::default()
        };
        let runs = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let cwd = dir.to_str().unwrap();
        // Contexts no engine produces: hashes, not small integers.
        let (first, second) = (0x5eed_0001, 0x5eed_0002);
        let uncached = script(None);
        for prefix in ["", "a", "al", "alp"] {
            let got = with_token_context(Some(first), || {
                suggestions_for_arg(&uncached, cwd, prefix, &[], None, &[])
            });
            assert_eq!(got[0].name, "alpha");
        }
        assert_eq!(runs(), 1);
        with_token_context(Some(second), || {
            suggestions_for_arg(&uncached, cwd, "", &[], None, &[])
        });
        assert_eq!(runs(), 2);
        suggestions_for_arg(&uncached, cwd, "", &[], None, &[]);
        assert_eq!(runs(), 3);
        let zero_ttl = script(Some(CacheSpec {
            ttl_ms: Some(0),
            ..Default::default()
        }));
        for _ in 0..2 {
            with_token_context(Some(first), || {
                suggestions_for_arg(&zero_ttl, cwd, "", &[], None, &[])
            });
        }
        assert_eq!(runs(), 5);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The `history` template serves the engine's snapshot of the wrapped
    /// shell's history and reads no file (#231); offline gets none.
    #[test]
    fn history_template_serves_the_given_snapshot() {
        let arg = Arg {
            templates: vec![Template::History],
            ..Default::default()
        };
        let snapshot = vec!["git status".to_string(), "ssh host".to_string()];
        let names: Vec<String> = suggestions_for_arg(&arg, ".", "", &[], Some(&snapshot), &[])
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, snapshot);
        assert!(suggestions_for_arg(&arg, ".", "", &[], None, &[]).is_empty());
    }

    #[test]
    fn shell_line_timeout_returns_empty_quickly() {
        let start = Instant::now();
        let got = run_shell_line(
            &Invocation::Shell("sleep 2; echo late".into()),
            "\n",
            50,
            None,
            ".",
        );
        assert!(got.is_empty());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// #118: an exited shell must not leave a background process holding the
    /// output pipe, discarding complete output and consuming the full timeout.
    #[cfg(unix)]
    #[test]
    fn exited_generator_stops_background_descendants_and_preserves_output() {
        let dir = crate::test_support::unique_temp_dir("generator-descendant");
        let marker = dir.join("leaked");
        let script = "(sleep 0.3; printf leaked > leaked) & printf ready";
        let start = Instant::now();
        let got = run_shell_line(
            &Invocation::Shell(script.into()),
            "\n",
            2000,
            None,
            dir.to_str().unwrap(),
        );
        assert_eq!(got, ["ready"]);
        assert!(start.elapsed() < Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            !marker.exists(),
            "background descendant survived completion"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// #295: only the last item of a list is completed, and shown.
    #[test]
    fn lists_in_one_word_are_completed_item_by_item() {
        let mut registry = crate::spec::Registry::default();
        let spec: Subcommand = serde_json::from_str(
            r#"{"name": "tool", "options": [{"name": "--features", "args": {"name": "list",
                "generators": [{"kind": "script", "getQueryTerm": ",",
                    "input": {"kind": "argv", "argv": ["printf", "serde\\nserde_json\\ntokio\\n"]}}]}}]}"#,
        )
        .unwrap();
        registry.insert(spec);
        let engine = crate::suggest::Engine::new(registry, Vec::new());
        let offered = |line: &str| -> Vec<(String, Option<String>)> {
            let suggestions = engine.suggest_blob(line, ".");
            suggestions
                .into_iter()
                .map(|s| (s.name, s.insert_value))
                .collect()
        };
        let item = |name: &str, value: Option<&str>| (name.into(), value.map(String::from));
        assert_eq!(offered("tool --features tok"), [item("tokio", None)]);
        assert_eq!(
            offered("tool --features tokio,ser"),
            [
                item("serde", Some("tokio,serde")),
                item("serde_json", Some("tokio,serde_json"))
            ]
        );
        // An item typed in full comes first, and an item is not a list.
        assert_eq!(
            offered("tool --features tokio,serde")[0],
            item("serde", Some("tokio,serde"))
        );
        assert_eq!(offered("tool --features tokio,").len(), 3);
        assert!(offered("tool --features serde.").is_empty());
    }

    /// Generator output and project-file values are data, not spec text, so
    /// they are marked for quoting on insertion; a spec's own suggestions are
    /// not (#86).
    #[cfg(unix)]
    #[test]
    fn generator_and_project_file_values_are_marked_external() {
        let dir = std::env::temp_dir().join(format!(
            "insh-external-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"build;id":"tsc"}}"#,
        )
        .unwrap();
        let arg = Arg {
            suggestions: vec![Suggestion {
                name: "\\;".into(),
                ..Default::default()
            }],
            generators: vec![
                Generator::Script {
                    input: ScriptInput::Argv {
                        argv: vec!["printf".into(), "feat;id\\n".into()],
                    },
                    split_on: None,
                    post_process: PostProcess::default(),
                    timeout_ms: 5000,
                    cache: None,
                    query_term: None,
                },
                Generator::ProjectFile {
                    reader: ProjectFileReader::PackageJsonScripts,
                },
            ],
            ..Default::default()
        };
        let got = suggestions_for_arg(&arg, dir.to_str().unwrap(), "", &[], None, &[]);
        let _ = std::fs::remove_dir_all(&dir);
        let external = |name: &str| {
            got.iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} missing from {got:?}"))
                .external
        };
        assert!(external("feat;id"));
        assert!(external("build;id"));
        assert!(!external("\\;"), "spec-authored text must stay verbatim");
    }

    #[test]
    fn json_object_packages_become_suggestions() {
        let got = json_to_suggestions(r#"{"packages":[{"name":"pkg-a"},{"name":"pkg-b"}]}"#, None);
        let names: Vec<String> = got.into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["pkg-a", "pkg-b"]);
    }

    /// #200: `rustup toolchain list` appends a status annotation
    /// (`stable-… (active, default)`). The suggestion is the name with the
    /// trailing ` (…)` dropped, plus the deduplicated short names first —
    /// matching upstream. Pre-fix, `none` left the annotation in the name.
    #[test]
    fn rustup_toolchain_lines_drop_status_annotation() {
        let raw = vec![
            "stable-x86_64-unknown-linux-gnu (active, default)".to_string(),
            "nightly-x86_64-unknown-linux-gnu (installed)".to_string(),
            "1.75.0-x86_64-unknown-linux-gnu".to_string(),
        ];
        let got = apply_pattern(raw, &PostProcessKind::RustupToolchains {});
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        // No suggestion carries the annotation.
        assert!(
            names.iter().all(|n| !n.contains('(') && !n.contains(")")),
            "annotation leaked: {names:?}"
        );
        // Short names lead, then full names, deduplicated.
        assert_eq!(
            names,
            vec![
                "stable",
                "nightly",
                "1.75.0",
                "stable-x86_64-unknown-linux-gnu",
                "nightly-x86_64-unknown-linux-gnu",
                "1.75.0-x86_64-unknown-linux-gnu"
            ]
        );
    }

    /// #200: `rustup target list` appends ` (installed)` to installed
    /// triples. The triple is the suggestion; the marker becomes its
    /// description. Pre-fix, `none` produced `x86_64-… (installed)`.
    #[test]
    fn rustup_target_lines_drop_installed_marker() {
        let raw = vec![
            "aarch64-unknown-linux-gnu".to_string(),
            "x86_64-unknown-linux-gnu (installed)".to_string(),
        ];
        let got = apply_pattern(raw, &PostProcessKind::RustupTargets {});
        let by_name = |n: &str| got.iter().find(|s| s.name == n).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(by_name("aarch64-unknown-linux-gnu").description, None);
        assert_eq!(
            by_name("x86_64-unknown-linux-gnu").description.as_deref(),
            Some("installed")
        );
        assert!(got.iter().all(|s| !s.name.contains('(')));
    }

    /// #200: `tailscale status --json` emits one JSON object. Each peer's
    /// short DNS name becomes a suggestion (description from HostName/OS);
    /// the `:` form appends for `tailscale file cp`. Pre-fix, `none` offered
    /// the whole blob as a single suggestion.
    #[test]
    fn tailscale_status_json_becomes_peer_hostnames() {
        let blob = r#"{"Self":{"DNSName":"myhost.tailnet.ts.net","HostName":"myhost","OS":"linux"},"Peer":{"laptop":{"HostName":"laptop","OS":"macos","DNSName":"laptop.tailnet.ts.net"},"srv":{"HostName":"srv","OS":"linux","DNSName":"srv.tailnet.ts.net"}}}"#;
        let got = apply_pattern(
            vec![blob.to_string()],
            &PostProcessKind::TailscaleHosts {
                append: String::new(),
            },
        );
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["laptop", "srv"]);
        // Self is not a peer, so it is not offered.
        assert!(!names.contains(&"myhost"));
        // Descriptions fall back from HostName to OS.
        assert_eq!(got[0].description.as_deref(), Some("laptop"));

        // The `:port` form appends the literal colon.
        let colons = apply_pattern(
            vec![blob.to_string()],
            &PostProcessKind::TailscaleHosts {
                append: ":".to_string(),
            },
        );
        let colon_names: Vec<&str> = colons.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(colon_names, vec!["laptop:", "srv:"]);

        // Non-JSON output yields nothing rather than a blob suggestion.
        let not_json = apply_pattern(
            vec!["not json".to_string()],
            &PostProcessKind::TailscaleHosts {
                append: String::new(),
            },
        );
        assert!(not_json.is_empty());
    }

    /// A fresh, uniquely named directory for one test.
    #[cfg(unix)]
    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "insh-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// Run `f` on a thread and fail, rather than hang the suite, if it does
    /// not return within a few seconds.
    #[cfg(unix)]
    fn within_seconds<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("completion blocked on a project file")
    }

    /// Project files belong to whoever authored the directory and are read on
    /// every keystroke. Only small regular files may be read: a FIFO used to
    /// block the suggestion worker forever, and a link to `/dev/zero` grew the
    /// buffer until the allocation aborted the wrapper (#87).
    #[cfg(unix)]
    #[test]
    fn project_files_are_read_only_when_small_and_regular() {
        // A FIFO named package.json / manage.py.
        let fifo_dir = scratch_dir("fifo");
        for name in ["package.json", "manage.py"] {
            let path = std::ffi::CString::new(fifo_dir.join(name).to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        let cwd = fifo_dir.to_str().unwrap().to_string();
        let (scripts, clis, django) = within_seconds(move || {
            let django = Subcommand {
                names: vec!["django-admin".into()],
                ..Default::default()
            };
            (
                package_json_scripts(&cwd),
                package_json_node_clis(&cwd),
                file_exists_then("manage.py", Some("django"), &django, &cwd),
            )
        });
        assert!(scripts.is_empty() && clis.is_empty() && django.is_empty());

        // A link to an endless device.
        let zero_dir = scratch_dir("zero");
        std::os::unix::fs::symlink("/dev/zero", zero_dir.join("package.json")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", zero_dir.join("Cargo.toml")).unwrap();
        let cwd = zero_dir.to_str().unwrap().to_string();
        let (scripts, members) =
            within_seconds(move || (package_json_scripts(&cwd), cargo_workspace_members(&cwd)));
        assert!(scripts.is_empty() && members.is_empty());

        // An oversized manifest is ignored; a normal one still works.
        let big_dir = scratch_dir("big");
        let mut big = String::from(r#"{"scripts":{"build":"tsc"}}"#);
        big.push_str(&" ".repeat(MAX_MANIFEST_BYTES as usize));
        std::fs::write(big_dir.join("package.json"), big).unwrap();
        assert!(package_json_scripts(big_dir.to_str().unwrap()).is_empty());
        std::fs::write(
            big_dir.join("package.json"),
            r#"{"scripts":{"build":"tsc"}}"#,
        )
        .unwrap();
        let names: Vec<String> = package_json_scripts(big_dir.to_str().unwrap())
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["build"]);

        for dir in [fifo_dir, zero_dir, big_dir] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The timeout bounds how long a generator runs, not how much it prints.
    /// Output over the cap is discarded and the generator is stopped at once
    /// rather than left to the timeout (#87).
    #[cfg(unix)]
    #[test]
    fn generator_output_is_capped() {
        let over = format!("yes | head -c {}", MAX_GENERATOR_OUTPUT + 1);
        assert!(run_command_with_timeout(&Invocation::Shell(over), ".", 10_000).is_none());

        let at_cap = format!("yes | head -c {MAX_GENERATOR_OUTPUT}");
        let bytes = run_command_with_timeout(&Invocation::Shell(at_cap), ".", 10_000).unwrap();
        assert_eq!(bytes.len(), MAX_GENERATOR_OUTPUT);

        // Endless output: stopped as soon as the cap is reached.
        let start = Instant::now();
        assert!(run_command_with_timeout(&Invocation::Shell("yes".into()), ".", 30_000).is_none());
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "an endless generator ran for {:?}",
            start.elapsed()
        );
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;
    use crate::test_support::unique_temp_dir;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(String::from).collect()
    }

    fn names(suggestions: &[Suggestion]) -> Vec<&str> {
        suggestions.iter().map(|s| s.name.as_str()).collect()
    }

    fn process(text: &str, kind: PostProcessKind) -> Vec<Suggestion> {
        apply_pattern(lines(text), &kind)
    }

    /// #203, #248: the symbolic ref, the worktree marker and the lines that
    /// name no branch.
    #[test]
    fn branch_listings_offer_branches() {
        let text = "\
* main
+ feature
  dev
  remotes/origin/HEAD -> origin/main
  remotes/origin/dev
  remotes/origin/team/topic
  remotes/origin/HEAD";
        let checkout = process(text, PostProcessKind::GitBranchList { keep_remote: false });
        assert_eq!(names(&checkout), ["main", "feature", "dev", "team/topic"]);
        assert_eq!(checkout[0].priority, Some(100));
        assert!(checkout[1..].iter().all(|s| s.priority == Some(75)));
        assert_eq!(
            names(&process(
                text,
                PostProcessKind::GitBranchList { keep_remote: true }
            )),
            ["main", "feature", "dev", "origin/dev", "origin/team/topic"]
        );
        assert_eq!(
            names(&process(text, PostProcessKind::GitBranches {})),
            ["main", "feature", "dev", "origin/dev", "origin/team/topic"]
        );
        for current in [
            "* (no branch, rebasing dev)",
            "* (HEAD detached at 1a2b3c4)",
            "* (HEAD losgelöst bei 1a2b3c4)",
        ] {
            let text = format!("{current}\n  (odd)");
            for kind in [
                PostProcessKind::GitBranchList { keep_remote: false },
                PostProcessKind::GitBranches {},
            ] {
                assert_eq!(names(&process(&text, kind)), ["(odd)"], "{current}");
            }
        }
    }

    /// #198, #252: each command's JSON has its names somewhere else.
    #[test]
    fn command_json_finds_the_names() {
        use JsonCommand::*;
        let tasks = r#"[
            {"id":1,"description":"write","status":"pending","project":"home","tags":["a","b"]},
            {"id":2,"description":"read","status":"waiting","project":"home","tags":["b"]},
            {"id":0,"description":"done","status":"completed","project":"old","tags":["c"]},
            {"id":0,"description":"gone","status":"deleted"}
        ]"#;
        let cases: [(JsonCommand, &str, &[&str], Option<&str>); 13] = [
            (
                AmplifyEnvs,
                r#"{"envs":["dev","prod"]}"#,
                &["dev", "prod"],
                Some("Environment"),
            ),
            (
                AnsiblePlugins,
                r#"{"ansible.builtin.copy":"Copy files"}"#,
                &["ansible.builtin.copy"],
                Some("Copy files"),
            ),
            (
                CargoFeatures,
                r#"{"name":"pkg","features":{"default":["std","x"],"std":[]}}"#,
                &["default", "std"],
                Some("Features: [std, x]"),
            ),
            (
                FigState,
                r#"{"a.b":true,"c":"d"}"#,
                &["a.b", "c"],
                Some("true"),
            ),
            (
                FlyApps,
                r#"[{"ID":"app","Name":"app","Status":"deployed","Organization":{"Slug":"me"}},{"Name":"other"}]"#,
                &["app", "other"],
                Some("Organization: me"),
            ),
            (
                FlyOrgs,
                r#"{"acme":"Zeta","beta":"Alpha","personal":"Me"}"#,
                &["personal", "beta", "acme"],
                Some("Me"),
            ),
            (
                S3Buckets,
                r#"{"Buckets":[{"Name":"logs","CreationDate":"2024-05-06T07:08:09+00:00"}],"Owner":{"ID":"x"}}"#,
                &["logs"],
                Some("Created: 2024-05-06"),
            ),
            (
                SakeCommands,
                r#"{"groups":{"B":[{"name":"build","description":"Build it"}],"T":[{"name":"test"}]}}"#,
                &["build", "test"],
                Some("Build it"),
            ),
            (
                ScarbMembers,
                r#"{"workspace":{"members":["pkg 0.1.0 (path+file:///pkg)"]}}"#,
                &["pkg"],
                None,
            ),
            (TaskIds, tasks, &["1", "2"], Some("write")),
            (
                TaskFilters,
                tasks,
                &["project:home", "+a", "+b", "+c"],
                Some("2 tasks"),
            ),
            (
                TaskIdsAndFilters,
                tasks,
                &["1", "2", "project:home", "+a", "+b", "+c"],
                Some("write"),
            ),
            (
                TaskChanges,
                tasks,
                &["project:home", "+a", "+b", "+c", "-a", "-b", "-c"],
                Some("2 tasks"),
            ),
        ];
        for (command, json, expected, description) in cases {
            let got = process(json, PostProcessKind::CommandJson { command });
            assert_eq!(names(&got), expected, "{command:?}");
            assert_eq!(got[0].description.as_deref(), description, "{command:?}");
            for not_expected in ["", "null", "[]", "{}", "Error: not logged in"] {
                let got = process(not_expected, PostProcessKind::CommandJson { command });
                assert!(got.is_empty(), "{command:?} / {not_expected}");
            }
        }
        // The general kind, for specs that users write.
        let go = process(
            r#"[{"Name":"app","Description":"An app"}]"#,
            PostProcessKind::JsonParse {},
        );
        assert_eq!(names(&go), ["app"]);
        assert_eq!(go[0].description.as_deref(), Some("An app"));
    }

    /// #199: as bash, dash and /bin/kill print them.
    #[test]
    fn signal_names_are_split_from_their_numbers() {
        for text in [
            " 1) SIGHUP\t 2) SIGINT\n63) SIGRTMAX-1\t64) SIGRTMAX\t",
            "SIGHUP SIGINT\nSIGRTMAX-1 SIGRTMAX",
        ] {
            assert_eq!(
                names(&process(text, PostProcessKind::SignalNames {})),
                ["SIGHUP", "SIGINT", "SIGRTMAX-1", "SIGRTMAX"]
            );
        }
    }

    /// #200: what rustup prints when there is nothing, and names that have
    /// more to them than a channel and a target.
    #[test]
    fn rustup_listings_offer_only_what_rustup_accepts() {
        let toolchains = |text| process(text, PostProcessKind::RustupToolchains {});
        assert!(toolchains("no installed toolchains").is_empty());
        let got = toolchains(
            "stable-x86_64-unknown-linux-gnu (active, default)\n\
             nightly-2026-01-01-x86_64-unknown-linux-gnu\n\
             my-own-build",
        );
        assert_eq!(
            names(&got),
            [
                "stable",
                "nightly-2026-01-01",
                "my-own-build",
                "stable-x86_64-unknown-linux-gnu",
                "nightly-2026-01-01-x86_64-unknown-linux-gnu",
            ]
        );
        let installed = process(
            "aarch64-apple-darwin\nx86_64-unknown-linux-gnu (installed)",
            PostProcessKind::RustupInstalledTargets {},
        );
        assert_eq!(names(&installed), ["x86_64-unknown-linux-gnu"]);
    }

    /// #199: `command` is a shell builtin, not a program.
    #[test]
    fn an_argv_that_starts_with_command_runs_the_rest() {
        let program = |argv: &[&str]| {
            let argv = argv.iter().map(|a| a.to_string()).collect();
            let command = build_command(&Invocation::Argv(argv)).unwrap();
            let words = std::iter::once(command.get_program()).chain(command.get_args());
            words
                .map(|w| w.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let got = program(&["command", "some-tool", "-l"]);
        assert!(got.iter().any(|w| w.ends_with("some-tool")), "{got:?}");
        assert!(!got.contains(&"command".to_string()), "{got:?}");
        assert!(program(&["command", "-v", "x"]).contains(&"command".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn command_ls_lists() {
        let dir = unique_temp_dir("command-ls");
        std::fs::create_dir_all(dir.join(".bun-create/mine")).unwrap();
        let argv = ["command", "ls", "-1", ".bun-create"].map(String::from);
        let got = run_shell_line(
            &Invocation::Argv(argv.to_vec()),
            "\n",
            5_000,
            None,
            dir.to_str().unwrap(),
        );
        assert_eq!(got, ["mine"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// #172: the pattern is one pattern, whatever is in it.
    #[test]
    fn a_glob_is_expanded_without_a_shell() {
        let dir = unique_temp_dir("glob");
        std::fs::create_dir_all(dir.join("sub dir/deep")).unwrap();
        for file in [
            "a.txt",
            "with space.txt",
            ".hidden.txt",
            "sub dir/inner.txt",
            "sub dir/deep/x.txt",
        ] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let cwd = dir.to_str().unwrap();
        let glob = |pattern: &str| -> Vec<String> {
            glob_paths(pattern, cwd)
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        assert_eq!(glob("*.txt"), ["a.txt", "with space.txt"]);
        assert_eq!(glob("sub dir/*.txt"), ["sub dir/inner.txt"]);
        assert_eq!(glob("*/*/x.txt"), ["sub dir/deep/x.txt"]);
        assert_eq!(glob("*.txt; touch injected"), Vec::<String>::new());
        assert!(!dir.join("injected").exists());
        assert_eq!(glob(".*.txt"), [".hidden.txt"]);
        assert_eq!(glob("s*"), ["sub dir"]);
        assert_eq!(glob("*/"), ["sub dir"]);
        assert_eq!(glob("a.txt"), ["a.txt"]);
        assert_eq!(glob("missing"), Vec::<String>::new());
        assert_eq!(glob(""), Vec::<String>::new());
        if cfg!(unix) {
            assert_eq!(glob(&format!("{cwd}/a.*")), [format!("{cwd}/a.txt")]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// #169: the shell has not reported its directory yet. Tests run in the
    /// crate's.
    #[test]
    fn an_empty_cwd_is_the_current_directory() {
        assert_eq!(
            names(&list_paths("", "Cargo.tom", false, false)),
            ["Cargo.toml"]
        );
        assert_eq!(
            names(&list_paths("", "src/spec/filt", false, false)),
            ["src/spec/filter.rs"]
        );
        assert_eq!(names(&glob_paths("Cargo.t*", "")), ["Cargo.toml"]);
    }

    /// #258: entries that cannot match are not turned into suggestions.
    #[test]
    fn the_history_template_builds_only_what_can_match() {
        let arg = Arg {
            templates: vec![Template::History],
            ..Default::default()
        };
        let history: Vec<String> = (0..10_000)
            .map(|i| format!("echo {i}"))
            .chain(["Git status".into(), "ls; git log".into()])
            .collect();
        let offered =
            |prefix: &str| suggestions_for_arg(&arg, ".", prefix, &[], Some(&history), &[]);
        assert_eq!(names(&offered("git")), ["Git status", "ls; git log"]);
        assert_eq!(offered("").len(), crate::suggest::MAX_SUGGESTIONS);
    }

    /// #256: one reply is parsed once, another reply for itself.
    #[test]
    fn an_npm_reply_is_parsed_once() {
        let reply = |json: &str| Arc::new(vec![json.to_string()]);
        let parses = || NPM_PARSES.with(|parses| parses.get());
        let first =
            reply(r#"{"dist-tags":{"latest":"1.2.0"},"versions":{"1.2.0":{},"1.10.0":{}}}"#);
        for _ in 0..3 {
            let got = npm_suggestions(&first, Some("pkg"));
            assert_eq!(names(&got), ["latest", "1.10.0", "1.2.0"]);
        }
        assert_eq!(parses(), 1);
        let search = reply(r#"[{"package":{"name":"left-pad","description":"Pad"}}]"#);
        assert_eq!(names(&npm_suggestions(&search, None)), ["left-pad"]);
        assert_eq!(parses(), 2);
    }

    /// #256: outputs that no caller accepts any more make room.
    #[test]
    fn expired_outputs_are_dropped() {
        let key = |script: &str| CacheKey {
            command: Invocation::Shell(script.into()),
            cwd: None,
            separator: "\n".into(),
        };
        let put = |script: &str, age: u64, serves_stale: bool| {
            let entry = CacheEntry::default();
            {
                let mut state = entry.state.lock().unwrap();
                state.keep = Some(Duration::from_secs(60));
                state.serves_stale = serves_stale;
                state.cached = Some(CachedOutput {
                    at: Instant::now() - Duration::from_secs(age),
                    values: Arc::new(vec!["x".into()]),
                });
            }
            CACHE.lock().unwrap().insert(key(script), Arc::new(entry));
        };
        put("gen-256-expired", 61, false);
        put("gen-256-fresh", 1, false);
        put("gen-256-stale", 61, true);
        let spec = CacheSpec {
            by_dir: false,
            ..Default::default()
        };
        run_shell_line(
            &Invocation::Argv(vec!["insh-no-such-program".into()]),
            "\n",
            1_000,
            Some(&spec),
            ".",
        );
        let cache = CACHE.lock().unwrap();
        assert!(!cache.contains_key(&key("gen-256-expired")));
        assert!(cache.contains_key(&key("gen-256-fresh")));
        assert!(cache.contains_key(&key("gen-256-stale")));
    }
}

/// How often and for how long generators run while the user types.
#[cfg(all(test, unix))]
mod typing_tests {
    use super::*;
    use crate::test_support::unique_temp_dir;

    fn script(script: String, cache: Option<CacheSpec>, debounce: bool) -> Arg {
        Arg {
            debounce,
            generators: vec![Generator::Script {
                input: ScriptInput::Shell { script },
                split_on: None,
                post_process: Default::default(),
                timeout_ms: 10_000,
                cache,
                query_term: None,
            }],
            ..Default::default()
        }
    }

    /// One key: a request in a token context, given up after `patience`.
    fn key(arg: &Arg, cwd: &str, context: u64, patience: Option<Duration>) -> Vec<String> {
        let request = Cancellation::default();
        std::thread::scope(|scope| {
            let typed = scope.spawn(|| {
                with_token_context(Some(context), || {
                    with_request(Some(request.clone()), || {
                        suggestions_for_arg(arg, cwd, "", &[], None, &[])
                    })
                })
            });
            if let Some(patience) = patience {
                std::thread::sleep(patience);
                request.cancel();
            }
            let suggestions = typed.join().unwrap();
            suggestions.into_iter().map(|s| s.name).collect()
        })
    }

    fn wait_for(path: &Path) {
        let start = Instant::now();
        while !path.exists() {
            assert!(start.elapsed() < Duration::from_secs(10), "{path:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// #254: a generator slower than the typing is not started over by each
    /// key, with or without a cache policy.
    #[test]
    fn keys_in_one_token_share_a_slow_run() {
        for (context, cache) in [
            (0x5eed_0254, None),
            (0x5eed_1254, Some(CacheSpec::default())),
        ] {
            let dir = unique_temp_dir("shared-run");
            let cwd = dir.to_str().unwrap();
            let arg = script(
                "echo x >> runs; while [ ! -f release ]; do sleep .02; done; echo ready".into(),
                cache,
                false,
            );
            for _ in 0..4 {
                assert!(key(&arg, cwd, context, Some(Duration::from_millis(60))).is_empty());
            }
            wait_for(&dir.join("runs"));
            std::fs::write(dir.join("release"), "").unwrap();
            assert_eq!(key(&arg, cwd, context, None), ["ready"]);
            assert_eq!(key(&arg, cwd, context, None), ["ready"]);
            assert_eq!(runs(&dir), 1);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// The other side of #254: a run that nobody comes back for is stopped.
    #[test]
    fn an_abandoned_run_is_stopped() {
        for (context, cache) in [
            (0x5eed_2254, None),
            (0x5eed_3254, Some(CacheSpec::default())),
        ] {
            let dir = unique_temp_dir("abandoned-run");
            let cwd = dir.to_str().unwrap();
            let arg = script(
                "echo x >> runs; sleep 2.5; echo survived > survived".into(),
                cache,
                false,
            );
            assert!(key(&arg, cwd, context, Some(Duration::from_millis(50))).is_empty());
            std::thread::sleep(Duration::from_millis(3_500));
            assert!(!dir.join("survived").exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// #257: a generator that fails is not run again for the same token.
    #[test]
    fn a_failure_is_remembered_for_the_token() {
        for (context, cache) in [
            (0x5eed_0257, None),
            (0x5eed_2257, Some(CacheSpec::default())),
        ] {
            let dir = unique_temp_dir("failed-run");
            let cwd = dir.to_str().unwrap();
            let arg = script("echo x >> runs; exit 1".into(), cache, false);
            for _ in 0..3 {
                assert!(key(&arg, cwd, context, None).is_empty());
            }
            assert_eq!(runs(&dir), 1);
            // Another token: the user may have fixed it.
            assert!(key(&arg, cwd, context + 1, None).is_empty());
            assert_eq!(runs(&dir), 2);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// #255: a debounced generator waits for a pause in the typing.
    #[test]
    fn a_debounced_generator_waits_for_a_pause() {
        let dir = unique_temp_dir("debounce");
        let cwd = dir.to_str().unwrap();
        // Like npm search: another command for each key.
        let search = |n: u32| {
            script(
                format!("echo {n} >> runs; echo result"),
                Some(CacheSpec::default()),
                true,
            )
        };
        for n in 0..4 {
            assert!(
                key(
                    &search(n),
                    cwd,
                    0x5eed_0255,
                    Some(Duration::from_millis(20))
                )
                .is_empty()
            );
        }
        assert_eq!(key(&search(4), cwd, 0x5eed_0255, None), ["result"]);
        assert_eq!(std::fs::read_to_string(dir.join("runs")).unwrap(), "4\n");
        // `is complete` has no next key to wait for.
        let start = Instant::now();
        assert!(!DEBOUNCED.get());
        suggestions_for_arg(&search(5), cwd, "", &[], None, &[]);
        assert_eq!(runs(&dir), 2);
        assert!(start.elapsed() < Duration::from_secs(10));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
