# Changelog

All notable changes to inshellisense-rs are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.1] - 2026-12-22

Fixes from a full audit, and parity with upstream 0.1.3. Update if you use npm
completion with private git URLs: see Security.

### Security
- `npm install <word>` completion sends a word to the npm registry services only
  if it can be a package name. URLs, which may carry credentials
  (`git+https://TOKEN@host/repo`), and local paths were sent as typed, in
  0.0.9, 0.0.10 and 0.1.0 (#300). If you typed such a URL in a wrapped session,
  consider replacing the token.
- Values from a registry, tool or directory are quoted when accepted even if
  they carry a separate insert text. An npm dist-tag was inserted as is (#301).

### Changed
- `exit` in a session set up by `is init` closes the terminal, with the
  session's exit status. If `is start` fails, the plain shell stays and says so
  (#281). `is start` returns 213 when no session came about.
- The dismiss key (Esc) no longer reaches the shell while a popup is open
  (#260), and the popup stays up while its replacement is computed (#277).
- What was typed in full ranks first, then priority, as upstream (#294).
- Options after an unquoted `is complete` line belong to that line:
  `is complete ls -s` (#175).
- A config value that does not fit costs that one setting, not the whole file
  (#163). Relative `[specs].path` entries start at the config file, and later
  directories win (#205, #206).
- A user spec whose alias is the name of another command no longer replaces that
  command's spec (#246).
- `sudo `, `time ` and the like list commands before anything is typed (#185).
- xonsh and cmd offer no history: they used to be given bash's (#250).
- Cached coreutils specs are rebuilt once.

### Added
- `suggestion_boundary_action`: at the first and last suggestion, `wait`,
  `wrap` around, or `exit` to the shell's history (#296).
- `is specs validate <path>` checks a JSON or TOML spec or a directory of them,
  and `is doctor` reports spec files that cannot be used (#297, #298).
  `is specs install aws|az|gcloud` says that they are already bundled.
- `query_term` for script generators: `cargo build --features a,b` completes
  `b` (#295).
- `git` offers your aliases, and `git-<name>` programs such as `git-lfs` (#309).
- Names are now offered for flyctl, `aws s3api`, Taskwarrior, scarb, amplify,
  sake, ansible-doc, fig and `cargo --features` (#198, #199, #248, #252).

### Fixed
- Commands: quotes, substitutions, redirections, assignments, `--` and unknown
  options are read the way the shell reads them (#152-#157, #180-#191,
  #239-#247).
- rustup and tailscale suggestions are usable as typed (#200). Thanks to XRafik
  for the contribution (#210).
- `git checkout` offers `x` for `remotes/origin/x`, `diff`, `merge` and `reset`
  offer `origin/x`, and worktree marks are gone (#248).
- `ls *.md` and similar words match files, and an empty working directory means
  the current one (#169, #172, #184).
- History: each shell reads its own file the way it writes it. An entry of
  several lines is offered only if it is one command on one line (#164-#166,
  #249, #250).
- Generators: a slow one is shared between keystrokes instead of started again,
  a failed one is not repeated at each key, and `debounce` is honoured
  (#254-#258). Their output is not reused after a command has run (#235, #236).
- Coreutils: failed probes are ignored, and wrapped usage lines understood
  (#171, #201, #202).
- Terminal: resizing, right-hand prompts, continuation lines, wide and combining
  characters no longer put suggestions in the wrong place or end the session
  (#160-#162, #196, #259-#272).
- Re-sourcing `~/.bashrc` or `~/.zshrc` no longer ends completions (#237), a
  wrapped zsh ends up with the user's `ZDOTDIR` (#238), and `PROMPT_COMMAND`
  hooks run as they do in a plain bash (#282, #283).
- Init files: a shell that runs one command is left alone, a login shell is
  wrapped as one, and another program called `is` is not run (#279, #285).
  xonsh sessions set up by `is init` have completions.
- `set -u`, zsh `nounset`, PowerShell strict mode and Nushell's vi mode work
  (#284, #290).
- `is install` no longer writes `exec is start`, and shell profiles are replaced
  in one step, keeping symlinks and modes (#168, #207, #209, #280).
- Config warnings are shown above the first prompt instead of being cleared
  away (#286).
- Windows: the idle event loop sleeps instead of using a core, characters typed
  with Alt codes arrive, and accepting a suggestion no longer deletes a word per
  character in PowerShell and cmd (#273-#275, #305).

### Dependencies
- `libc` 0.2.192, `indexmap` 2.15.0; extractor: `ts-morph` 29.0.1, `typescript`
  7.1.2, `tsx` 4.23.16; CI: Node.js 26.15.1.

## [0.1.0] - 2026-12-10

First 0.1 release: the 0.0.10 audit fixes plus a dependency refresh.

### Changed
- Refresh dependencies: `windows-sys` 0.101.0, `anyhow` 1.0.105, `serde`
  1.0.230, `serde_json` 1.0.157, `toml` 1.2.3 and their lockfile updates.
- Extractor: `@types/node` 26.6.12; `minimatch` 11.0.12 clears the
  Dependabot advisory against 11.0.9.
- CI: Rust 1.100.1 (matching `rust-toolchain.toml`), `actions/setup-node`
  v7.2.0, Node.js 26.15.0.

## [0.0.10] - 2026-12-10

Resolves the December 2026 audit tracked in GitHub issues #211 through #234,
plus #158, #159, #192 and #193 from the previous backlog.

### Fixed
- A popup drawn above the prompt repaints the output it covered when it
  closes instead of erasing it (#211).
- `"args": []` in a spec no longer becomes a phantom required argument, which
  corrupted every cached coreutils spec from its second load (#212).
- Completions no longer appear inside REPLs, `cat` or typeahead while a
  command runs in a shell whose prompt markers work (#213).
- A panic while computing suggestions costs that request, not the session and
  the wrapped shell (#214).
- Input the shell is not reading yet is queued instead of dropped (#158); keys
  and paste markers split across reads are reassembled (#159).
- Ghost text accepts SS3 Right/End from application-cursor terminals (#193).
- zsh history is unmetafied; a history file over 16 MiB keeps its newest
  entries instead of loading none (#215, #217).
- The alias probe keeps its output when an rc file backgrounds a process and
  no longer starts a nested `is start` (#216).
- Key names are case-insensitive, bindings no key can produce are reported,
  and config warnings print once (#218). `is init` without a shell targets
  the current one (#219).
- The zsh integration loads once — a second load made `zle-line-init`
  recurse on every prompt — and the user's `.zshrc` runs with their own
  `ZDOTDIR` (#220, #223). Generated init files name their shell (#222).
- Bash no longer loads the vendored bash-preexec, which stripped
  `ignorespace` from `HISTCONTROL`; a prompt forks nothing (was 5) (#224).
- Windows: F5–F12 no longer panic, AltGr characters are typed rather than
  sent as Meta chords, and cmd's cwd is not mangled by escape decoding
  (#192, #221, #225).
- The Unix PTY child does nothing but exec after fork, so it cannot
  deadlock on a lock another thread held (#234).

### Performance
- The event loop is woken when suggestions, the engine or aliases are ready
  and on resize and child exit: keystroke-to-paint 50 ms -> under 1 ms, idle
  wakeups 20/s -> 1/s on Unix (#226).
- The spec bundle is stored as an index plus independent zstd frames and
  decompressed per spec on first use; first-word completion reads only the
  index. A wrapped shell's idle memory is ~5 MB (was ~82 MB) and
  `is complete 'git ch'` takes ~20 ms (was ~180 ms) (#227, #228). The first
  lookup of each spec now costs one frame decompression (~15 ms).
- Uncached script generators run once per token instead of on every
  keystroke; directory listings are reused while unchanged; the `history`
  template uses the loaded snapshot and history reloads off the event loop
  (#229, #231, #232).
- Faster spec parsing, option merging, OSC scanning, prefix matching and
  generator reaping; bracketed paste is forwarded in one write (#230, #233).

### Changed
- `specs-data/bundle.bin` replaces `bundle.json.zst`; it is built by
  `tools/extractor/bundle.ts` (`npm run bundle`).

## [0.0.9] - 2026-11-22

Closes the gaps found in the tested Microsoft inshellisense 0.1.0 cases and
updates the toolchain to Rust 1.100.0.

### Added
- Complete Docker images, npm packages and versions, npm workspaces,
  installed Rust toolchains, and directories from zoxide or legacy z history.
- Show argument hints in popups and include them in JSON completion output.
- Fit popups to narrow terminals and make description size and truncation
  configurable.

### Fixed
- Cancel obsolete completion requests so slow generators do not delay new
  suggestions. Close generator stdout on Windows even when a descendant
  retains the write handle.
- Forward keys directly to alternate-screen applications, and preserve the
  user's zsh history path.
- Rank file and folder suggestions by match quality. Restore missing
  suggestions for bunx, login, and ssh-keygen.

### Changed
- Pin Rust 1.100.0 and refresh Cargo and extractor dependencies.
- Add deterministic parity fixtures, record intentional differences, and
  run the generator cleanup regression in Windows CI.

## [0.0.8] - 2026-10-21

Resolves 35 audit findings tracked in GitHub issues #116 through #150 and
updates Rust to 1.99.1 alongside project dependencies and CI tooling.

### Fixed
- PowerShell and Fish prompt integration can be sourced repeatedly without
  recursive prompt calls (#116, #147).
- Completion retains positional progress across flags, consumes required
  option values literally, and honors shell-specific quotes, aliases, and
  attached CLI shell flags (#120-#122, #131, #134, #141, #144).
- Generator caches preserve argv boundaries and each caller's TTL, coalesce
  concurrent executions, retry failures, and refresh stale results in the
  background. Extraction retains requested cache settings and millisecond
  TTLs; coreutils caches notice in-place binary replacement (#117, #132,
  #137, #138).
- Alias discovery stays outside the engine lock and detaches from the
  controlling terminal. Probe output, resource reads, and total shutdown
  draining are bounded; cyclic spec directories stop at ancestors
  (#118, #119, #124-#127, #139, #140, #145).
- Async responses and typeahead cannot accept stale completions. Prompt
  markers retain their byte order, and popups fit around multiline prompts
  and wrapped command text (#129, #133, #136, #142, #143).
- Text entered while the completion engine loads receives suggestions as
  soon as it is ready, without requiring another key or redraw. Aliases
  published later also refresh the current completion context (#149, #150).
- Absolute root paths complete independently of the working directory (#123).
- Wrapped Fish disables its native autosuggestions in ghost and hybrid modes
  so they cannot hide completions; popup mode retains them. Multiline Fish
  prompts preserve their line breaks (#146, #148).

### Performance
- Escape parsing runs in linear time; resolver traversal uses a constant
  stack and moves its context instead of repeatedly cloning it (#121, #128).
- Ordinary directory entries avoid a metadata syscall per match. PTY scanning
  avoids copying each incoming chunk, offline completion skips unused history,
  and parity content sampling respects its subprocess budget
  (#123, #130, #135, #136).

### Changed
- Pin Rust 1.99.1 for development and CI; refresh Cargo and extractor
  dependencies and lockfiles, GitHub Actions, and the CI Node.js runtime.
- Run extractor fixture and Fish integration tests in CI alongside corpus
  extraction.

## [0.0.7] - 2026-10-12

Resolves the October 2026 audit tracked in GitHub issues #92 through #115
(24 confirmed bugs: 2 P1, 13 P2, 9 P3) and refreshes the toolchain and
dependencies to latest.

### Fixed
- **CLI argument guard (P1, #92)**: `--help=<value>` no longer bypasses the
  unknown-argument guard, so `is uninstall --help=foo` is rejected instead of
  deleting the resource tree. Attached value forms (`-szsh`, `--shell=zsh`)
  are accepted consistently, and `is list-specs --help` prints help (#112).
- **Probe hangs (P1, #93)**: Coreutils and alias probes reap children that
  close stdout but keep running, within budget, instead of waiting forever.
- **Resolver & engine (#94-#98)**: Unknown options are skipped rather than
  aborting the line; no completions are offered past an unknown subcommand
  word or while an option argument is pending; attached short values
  (`ssh -p2222`) resolve; options after required positionals take effect.
- **Specs (#99, #104)**: Option names embedding `=PLACEHOLDER` normalize to
  `--opt=` and complete their values; `dependsOn` is no longer dropped.
- **Tokenizer (#100, #101)**: Quoted `;`/`|`/`&&` no longer split the command,
  and an escaped backslash lets a following quote close.
- **Terminal & PTY (#102, #114, #115)**: Typeahead before prompt end is
  tracked; the output drain is bounded per tick so continuous output cannot
  starve Ctrl-C; bracketed paste is forwarded verbatim.
- **IO bounds (#103)**: Spec-directory and history reads are bounded,
  regular-file-only reads, so FIFOs/devices cannot hang completion.
- **Rendering & config (#105-#111)**: Case-insensitive ghost text and
  PowerShell root lookup; non-ASCII config colors fall back instead of
  panicking; popup redraw signature covers type/icon/color; Above popups
  bottom-align; commented-out shell installs are not reported as installed;
  shift keybindings and SS3 Home/End match correctly.
- **Generator cache (#113)**: The cache key includes the split separator.

### Changed
- **Toolchain**: Rust 1.98.1 → 1.99.0 (latest stable); declared
  `rust-version` and CI toolchain updated to match.
- **Dependencies**: `Cargo.lock` refreshed to latest compatible versions
  (11 packages, including `ruzstd` 0.9.1, `serde_json` 1.0.154,
  `toml` 1.1.8, `libc` 0.2.190, `syn` 3.0.9).

## [0.0.6] - 2026-09-27

Brings inshellisense-rs to comprehensive feature and behavioral parity with
upstream Microsoft `@microsoft/inshellisense` v0.0.4, updates the extractor
tooling stack, and modernizes Rust dependencies.

### Added
- **CLI Shell Option**: Added `-s, --shell <SHELL>` to `is specs list` and its
  `--help` text, supporting shell-filtered spec listing matching upstream Commander.
- **Spec Search Path Fallback**: Added automatic detection and inclusion of
  `~/.fig/autocomplete/build` in spec lookup paths when present.
- **Popup Customization**: Added support for rounded border styling
  (`BoxBorderStyle::Rounded`) and custom active background colors (`#RRGGBB`
  24-bit truecolor or 256-color fallback).
- **Zsh Execution Guard**: Added `[[ ${+ZSH_EXECUTION_STRING} -eq 0 ]]` guard in
  zsh shell integration snippet to prevent launching in non-interactive `zsh -c`.

### Changed
- **Upstream Feature Parity**:
  - Matched exact upstream string outputs for `is --check` (`inshellisense session [live]`
    and `inshellisense session [not found]`) and re-entry guard messages.
  - Aligned top-level command completion priority to 40 (aliases 100) and lazily omitted
    root command descriptions matching upstream behavior.
  - Adopted Fig spec author declaration order (stable sort) as tiebreaker for equal priorities
    instead of artificial alphabetical sorting.
  - Parity scan scores against `@microsoft/inshellisense@0.0.4`: CLI: 100%, Init: 100%,
    Complete: 87.7%, Specs: 85.2%, Render: 80.0%.
- **Extractor Tooling Upgrade**:
  - Upgraded TypeScript 5.4 → 7.0.2 and `ts-morph` 22.0.0 → 28.0.0.
  - Replaced deprecated glob dependencies with `tinyglobby` and `fdir`.
  - Added `tsconfig.json` and `npm run check` (`tsc --noEmit`) step in CI.
- **Dependencies & Toolchain**:
  - Declared toolchain pinned to Rust 1.98.1.
  - Updated Cargo dependencies (`syn` 3.0.6, `toml` 1.1.6, `indexmap` 2.14.2, `twox-hash` 2.1.4).

### Performance
- **Zero-Copy Spec Indexing**: Stored `(offset, len)` slices into a shared bundle buffer instead of cloning each spec's raw JSON into individual heap `Vec<u8>` buffers. Eliminates 1,470 heap allocations and reduces peak memory consumption from 218 MB to 137 MB (an 80+ MB / 37% RAM reduction).
- **Hot-Path Zero-Allocation Terminal Tracking**: Optimized `command_before_cursor` to return `&str` by character-boundary index rather than allocating a new `String` on every keystroke.
- **TUI Direct Border Slicing**: Replaced per-frame `String` border repetitions in popup rendering with zero-copy static slices.

## [0.0.5] - 2026-08-22

Resolves the remediation plans tracked in GitHub issues #2 through #8
(prior audit) and #48 through #84 (August 2026 audit).

### Changed
- **Toolchain and dependencies (2026-08-22).** Raised the declared MSRV from
  1.85 to 1.88 so MSRV-aware resolution stops holding packages back, bumped
  `ruzstd` 0.8 → 0.9, and refreshed `Cargo.lock` (19 packages; `syn` moves to
  3.x transitively via `serde_derive`). Collapsed 26 nested-`if` sites for the
  `collapsible_if` lint enabled by rustc 1.98's clippy. CI already tracks
  `dtolnay/rust-toolchain@stable` and needed no change.

### Fixed (August audit — issues #48–#84)
Found by a multi-agent audit (37 verified findings) and fixed the same day;
details per issue in the tracker, plan in `docs/remediation-plan-2026-08.md`.

- **Tracked command line.** Wide-char continuation cells no longer become
  phantom spaces (cursor offsets now counted in chars, not cells); a byte
  slice in separated-option matching that could panic inside a multi-byte
  char is boundary-safe; the tokenizer no longer splits plain words at `=`
  (`env FOO=bar git ch` completes again — deliberate upstream divergence);
  ghost-tail partials come from the tokenizer, so quoted/escaped tokens line
  up with resolution. (#53–#55, #67)
- **PTY event loop.** The post-exit drain is bounded (~500 ms quiet period,
  non-blocking master fd): a background job left running by the user no
  longer freezes `is start` on exit. stdin EOF/HUP/error is dropped from the
  poll set instead of busy-spinning at 100% CPU, and raw-mode failure is
  fatal rather than silently ignored. (#52, #61)
- **Windows console input.** stdin is classified at spawn: consoles read
  KEY_EVENTs as before; pipes (mintty, CI, redirections) get a verbatim
  byte relay instead of silent total keystroke loss. Synthetic VT-input
  records are filtered only when they carry neither key nor character, so
  pastes/IME text survive; Alt acts as xterm Meta (ESC prefix); the process
  thread attribute list is deleted on every spawn path; env inheritance uses
  `vars_os` instead of panicking on non-Unicode variables. (#50, #51, #62,
  #75, #76)
- **History, aliases, generators.** One non-UTF-8 byte no longer discards
  the whole history file; alias parsing accepts only real alias definitions
  from a bounded subprocess; history templates read the wrapped shell's
  history, not the parent's; first-word ordering has a deterministic
  tiebreaker. (#48, #68, #72, #83)
- **Spec loading.** Raw camelCase Fig specs deserialize via field aliases
  instead of silently defaulting every flag; everything after a bare `--`
  is positional-only; nested disk specs register under `/`-joined keys;
  escape/quote characters follow the active shell (PowerShell backtick,
  cmd caret); `--help` synthesis requires real option-line shape.
  (#80–#82, #66, #81, #57)
- **Install & init robustness.** Resource trees are content-verified before
  being stamped current (truncated scripts are repaired, doctor detects
  mismatches); fish init commands quote their paths; generated rc blocks
  fall back to the plain shell when `is` fails instead of killing it;
  doctor respects NO_COLOR/TTY; `-Login` is only passed to pwsh 7+.
  (#64, #65, #78, #71, #79)
- **PATH & coreutils hygiene.** `find_on_path` requires an executable
  regular file and skips empty PATH elements (a directory named like a
  shell or coreutils no longer shadows the real one); coreutils cache
  files are written atomically; transient probe timeouts are not cached
  forever. (#60, #69, #70)
- **Parity tooling truthfulness.** The complete category parses the real
  JSON schema (73/73 → pass where every comparison failed); unparseable or
  empty `specs list` output fails loudly instead of passing vacuously;
  scanner children get scrubbed, deterministic environments; forkpty
  failures record as failures, not blank-screen passes; CLI tests run
  hermetic against operator env. (#49, #59, #58, #74, #84)
- **Misc.** Non-UTF-8 argv degrades lossily instead of panicking (exit 101);
  File/Folder suggestions quote per active shell (POSIX splice, PowerShell
  doubling, cmd double quotes); popup redraw signature includes description
  swap and terminal width. (#73, #63, #77)

### Fixed (prior audit)
- **Shell-aware completions on Windows.** PowerShell aliases such as `ls`, `dir`,
  and `gci` now resolve to PowerShell-shaped options, while `cmd.exe dir`
  surfaces slash-style options instead of Unix `ls` flags. (#2)
- **CLI parsing and setup flows.** `start`, `init`, `complete`, and
  `specs list --shell` now parse only their own supported flags, `init` and
  `install` propagate resource-unpack failures, `doctor` recognizes both
  wrapper and per-shell init snippets, and `uninstall` removes generated
  rc-file blocks while preserving user config. (#3)
- **Config and spec loading.** The canonical user config/spec root is now
  `~/.config/inshellisense-rs/`; upstream config files remain read-only
  compatibility inputs. Partial config files now merge without resetting
  omitted fields, and JSON spec directories from `INSH_RS_SPECS_DIR` or
  `[specs].path` load alongside user TOML specs. (#4)
- **Completion parity gaps.** Offline `complete` suppresses live history,
  trailing `--opt=` / `-f=` values parse correctly, `dependsOn` and
  `optionsMustPrecedeArguments` are honored, active-segment aliases expand after
  separators, exact-case flag ranking is preserved without dropping
  case-insensitive matches, and the parity corpus is now 117/117. (#5)
- **Generators.** Shell-command generators now enforce timeout by killing and
  waiting on overdue children, and JSON-object generator output containing
  `name` or `packages` is converted into suggestions. (#6)
- **Terminal rendering and command tracking.** Split OSC 6973 markers are scanned
  across chunk boundaries, trailing spaces are preserved in the tracked command,
  and cursor navigation clears stale ghost text before forwarding movement keys.
  (#7)
- **Shell integration and platform edge cases.** zsh wrappers no longer
  double-source user startup files, fish prompt capture preserves exact text, and
  Windows raw input now lets Ctrl-C/Ctrl-Break reach the shell instead of being
  swallowed by processed input. (#8)

### Verified
- `cargo test --all-targets`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test --test parity corpus_drives_parity_above_threshold -- --nocapture`
  reports `117/117 cases pass (100.0%)`.

## [0.0.3] — 2026-06-06

Resolves GitHub issues #1 and the flag-casing half of #2. The remaining
Windows-shell half of #2 is resolved in the 2026-06-18 unreleased changes above.

### Fixed
- **`is specs --help <cmd>`** now shows the named subcommand's help (or a clear
  "unknown subcommand" error), instead of ignoring the argument and printing the
  top-level `specs` help. The `help <cmd>` and `--help <cmd>` forms now behave
  identically. (#1)
- **Exact-case flag selection.** Typing a lowercase short flag no longer
  pre-selects its uppercase sibling: `ls -l` selects `-l` (not `-L`), `git -c`
  selects `-c`, `tar -x` selects `-x`. Both cases still appear in the popup
  (case-insensitive filter, matching upstream completeness); the exact case the
  user typed is now ranked first as the active/ghost suggestion. (#2, flag-casing)

## [0.0.2] — 2026-06-06

Parity hardening release. Every divergence from the upstream
`@microsoft/inshellisense` binary that was reproducible offline was audited
against the installed binary as ground truth and fixed. Across a 90-input
behavioral sweep the Rust port now matches upstream on every non-dynamic
suggestion (identical, or a strict superset with extra useful suggestions).

### Fixed — suggestion engine / resolver / parser
- **Case-insensitive flag matching.** `git -c` now surfaces both `-C` and `-c`
  (and `grep -i` → `-i`,`-I`), matching upstream. Reverts the `0.0.1`
  case-sensitive-flag behavior, whose premise ("typing `-l` selected `-L`") was a
  misread of upstream — upstream shows both as distinct options.
- **No shell history in offline `complete`.** `curl `/`ssh ` returned shell
  history (`exit`, `ls`, `cd ..`) instead of options; the `history` template is
  now suppressed in the offline `complete` path (upstream has no live session
  history there).
- **`isCommand` wrapper commands.** `sudo ls `, `time ls `, `env …` now load and
  complete the wrapped command's spec (was 0–3 suggestions; now full).
- **`requiresSeparator` options.** An option that needs `=` (e.g. `asciinema
  rec -i `) now suppresses suggestions when given without its `=value`.
- **`allNames`** populated with every alias (`npm in` → `install` carries
  `["install","i","add"]`).
- **`activeToken`** is `null` once the line ends in whitespace; **`tokenLength`**
  now counts quote characters (`git "checkout` → 9).
- **File/path matching by case-insensitive substring** (matching upstream):
  `ls fil` → `afile.txt`, `ls -` → `specs-data`. Directory names no longer carry
  a trailing slash, so `ls `/`cd ` are byte-identical to upstream. The parent
  `..` entry is emitted for folders generators and `python`/`node` (not for
  `ls`/`git checkout`, matching upstream).

### Fixed — CLI / interactive
- `is -c` exits `0` (not `1`) when no session is found.
- `is init <bad-shell>` errors and exits `1` instead of silently defaulting to
  bash.
- `is doctor` no longer reports a missing plugin for shells that have no rc file.
- Keybinding `shift`/`control` modifiers are now honored — `KeyBinding::matches`
  understands the modifier-encoded byte sequences (e.g. `Ctrl-Down`, `Shift-Tab`,
  `Ctrl-N`); previously those config fields were silently ignored.

### Added — spec augmentation (`curated::patch`)
- A surgical, in-place augmentation pass applied to bundled specs after load
  (`Registry::get`), closing extractor gaps without re-generating the bundle and
  surviving a future re-extraction. New/repaired specs:
  - **terraform** — 21 static subcommands the extractor dropped (spread of const
    arrays that tripped the `flipImpure` fallback) re-stated via `curated::all`.
  - **kill** — process-id generator (`ps`) with the process name as description.
  - **make** — target generator (parses the Makefile; falls back to the
    `GNUmakefile`/`makefile` names like upstream's `listTargets`).
  - **systemctl** — unit-name generator (`list-unit-files`) on `status`/`start`/
    `restart`/… (was returning nothing).
  - **tar** — restored the dropped core mode flags (`-c`/`-x`/`-t`/`-r`/…).
  - **yarn** (+6 root options), **gh** (`co` alias), **npm** (`run
    --workspace(s)`), **asciinema** (`rec -i` `requiresSeparator`), **cd**
    (folders-only + `..`), **python`/`node** (`..`).
- New post-process kinds: `GitBranchList` (current branch priority 100, others
  75 — `git checkout `/`switch `/… now match upstream exactly) and
  `FirstTokenRest` (`ps`-style `name + description`).

### Changed
- README "1:1 feature parity" softened to "close behavioral parity," with the
  known offline-only divergences (npm-registry package search, live process/unit
  enumeration) called out.
- Parity corpus expanded with regression cases (`git -c`, `grep -i`, `terraform`,
  …); the two entries `0.0.1` changed to enshrine case-sensitive flags reverted.

### Known limitations (offline / no-JS boundary)
- `yarn add <pkg>` / `npm install <pkg>` complete package names via an
  npm-registry **search** generator (network + opaque JS) that offline `complete`
  does not run.
- `kill `/`systemctl <unit>` enumerate live process/unit state; the generators are
  correct in shape but the exact set is environment- and command-specific.

## [0.0.1] — 2026-04-12

First public release. 1:1 feature parity with Microsoft's inshellisense.
Cross-platform (Linux, macOS, Windows). 29 crates, ~5.8 MB binary
(vs upstream's 132 MB), 1470 specs bundled.

### Added
- **Interactive popup TUI** (`--ui popup`): upstream-exact boxed layout
  with `┌─┐│└─┘` borders, side-by-side suggestion + description columns,
  `#7D56F4` active-row highlight (256-color fallback to index 105),
  up/down/tab/escape navigation, SCO save/restore cursor, cursor-aware
  padding with swap logic.
- **Hybrid mode** (`--ui hybrid`, now default): ghost text + popup
  simultaneously. Ghost tail follows the active popup cursor; right-arrow
  accepts ghost, tab accepts popup selection.
- **Full 1470-spec corpus** bundled as zstd-compressed JSON (74 MB raw →
  3.8 MB compressed). Decoded at startup via ruzstd (pure Rust).
- **Top-level command-name completion**: typing `una` shows `uname` in
  the popup even before the user finishes the command name.
- **Parity scanner** (`cargo run --bin parity-scan`): systematic
  divergence detection across 6 categories (cli, init, doctor, complete,
  specs, render) with std::thread::scope parallelism and ranked
  markdown report.
- **Background spec loading**: registry decompresses + parses on a
  background thread; shell prompt appears in ~5 ms, suggestions ready
  in ~500 ms.
- **Platform event loop**: libc::poll on Unix, WaitForMultipleObjects on
  Windows. True zero-CPU-when-idle, matching upstream's libuv model.
- **Single stdout writer**: renderers take `&mut impl Write` instead of
  owning separate Stdout handles; eliminates ANSI interleave risk.
- Init snippets for all 7 shells (bash/zsh/fish/pwsh/powershell/xonsh/nu)
  matching upstream's exact source-line format.

### Fixed
- Ghost text no longer wipes typed characters when arrowing left/right
  through a command (cursor-navigation keys skip `renderer.clear()`).
- Stranded popup top-border after Enter/Ctrl-C (submitting latch
  suppresses redraw until next PromptStart).
- Nested shells (`sudo su`) no longer show garbage suggestions (stale
  prompt anchor auto-invalidated when cursor drifts >2 rows).
- `specs list` no longer includes nested path keys (`aws/ec2`) or junk
  entries (`-`, empty name).
- SIGWINCH 0x0 guard prevents vt100 panic on transient zero-sized PTYs.
- Startup clear-terminal (`\x1b[2J\x1b[3J\x1b[H`) matches upstream
  (Unix only; skipped on Windows where ConPTY handles its own screen).

### Changed
- Suggestion sort: priority-desc + stable insertion order (matches
  upstream's spec-file authored order, not alphabetical).
- Option aliases: emit one suggestion per option group using upstream's
  getLong/first-match logic (longest name when no partial, first match
  when partial non-empty).
- `init bash` emits upstream-parity source-line snippet; auto-exec
  wrapper moved to `insh install` for backwards compat.
- Lazy spec loading: specs are indexed by top-level key at startup
  (using serde_json RawValue — scans keys without parsing values) and
  deserialized on first `get()`, matching upstream's dynamic-import
  architecture. Cold start: 536 ms → 220 ms (2.4x faster).
- Popup signature uses u64 hash instead of 300-byte String allocation.
- Dependency tree: 83 → 29 crates. Removed clap (manual arg parsing),
  portable-pty (libc::forkpty), rayon (std::thread::scope), crossterm
  (libc termios/ioctl), dirs ($HOME env), once_cell (std::LazyLock),
  signal-hook, bytes, include_dir, ratatui.
- Single binary `is` (dropped the `insh` alias).
- libc::poll event loop (true 0% CPU when idle, matching upstream).
- Single stdout writer for all renderers (no ANSI interleave risk).
- Signal handlers (SIGTERM/SIGHUP/SIGINT) restore original termios.
- **Cross-platform**: platform abstraction layer (`src/platform/`) with
  Unix (forkpty/poll/termios) and Windows (ConPTY/WaitForMultipleObjects/
  SetConsoleMode) backends. macOS works via POSIX compatibility.
- **Windows ConPTY**: CreatePseudoConsole + CreateProcessW with full
  working I/O pipeline:
  - `ReadConsoleInputW` for stdin (reads raw KEY_EVENTs, never blocks
    on line mode). VK-to-VT conversion for arrow keys, Home/End, F1-F12.
  - `PeekNamedPipe` gate on PTY output (ConPTY signals pipe handle
    even without data; plain ReadFile deadlocks).
  - `WaitForMultipleObjects` with dual-handle probe (prevents stdin
    starvation from lowest-index-wins limitation).
  - Deferred PromptEnd anchor: ConPTY sends OSC markers before screen-
    paint bytes; anchor is applied after the next batch paints the screen.
  - Fallback anchor from cursor position on first keystroke (for
    terminals that strip custom OSC sequences entirely).
  - Exit via `\x1bc` (RIS) + `process::exit(0)`, matching upstream.
    ClosePseudoConsole deadlocks in Windows Terminal with nested ConPTY.
  - Environment block deduplication (overrides win, sorted for Windows).
  - Command-line quoting for paths with spaces in CreateProcessW.
  - Console mode: save/restore input + output independently (Git Bash
    stdout is a pipe; GetConsoleMode fails on it).
  - Filter synthetic vk=0 KEY_EVENTs from ENABLE_VIRTUAL_TERMINAL_INPUT.
  - SetConsoleCtrlHandler for Ctrl-C, Git Bash path discovery.
- **Shell::Cmd** (Windows): PROMPT-based OSC 6973 marker injection.
- **Shell detection** on Windows: defaults to pwsh, splits SHELL env var
  on both `/` and `\`, strips `.exe` suffix, skips WSL's bash.exe.
- Platform-aware paths: $USERPROFILE/$APPDATA on Windows.
- Platform-aware PATH search: semicolons + .exe/.cmd/.bat on Windows.
- Re-entry guard: running `is` inside an existing session prints status
  and exits instead of nesting (matches upstream).
- PTY master fd closed on exit; panic hook restores terminal.
- Poisoned RwLock/Mutex recovery instead of panicking.
- `is complete` JSON output matches upstream schema exactly (icon emoji,
  allNames, activeToken wrapper).

## Historical development notes

### Phase 6.2e — 100.0% pure. Method-shorthand `generateSpec` fix.

Instrumented every `ctx.has_functions = true` site with `flipImpure()`
tagged call-site traces, then ran the extractor with
`DEBUG_IMPURE_TRACE=1` on the 2 remaining partial specs.

**Root cause:** pnpm and dotnet both define `generateSpec` using ES6
method shorthand:
```ts
const completionSpec: Fig.Spec = {
  name: "pnpm",
  generateSpec(tokens, executeShellCommand) {  // <-- method shorthand
    ...
  },
};
```
My `MethodDeclaration` handler treated this like a regular method and
flipped `has_functions` for anything that wasn't `postProcess`. The
arrow/function form of `generateSpec` already dropped silently via
`TOLERANT_SCALAR_FIELDS`, but the method-shorthand form bypassed that
check.

**Fix** (`tools/extractor/extract.ts`): the MethodDeclaration handler
now checks `TOLERANT_SCALAR_FIELDS` before flipping impure. Runtime
hooks (`generateSpec`, `loadSpec`, `getVersionCommand`, etc.) in
method-shorthand form now drop silently, just like the arrow form.

**Result: 1470/1470 = 100.0% pure. Zero partials. Zero js_only. Zero
errors.** CI threshold tightened from 99% to 100%.

### Phase 6.6 — Parity expansion + CI tightening + shared engine

- **Added** shared test-engine via `OnceLock` — the 111-case parity
  corpus test now reuses a single `Registry` across all cases instead
  of rebuilding it 111 times (each build walks 1400+ spec files).
  Runtime: **60+ s → 2 s** for the corpus test.
- **Added** `INSH_RS_SPECS_DIR` env-var set inside the test so the
  corpus exercises the full 1410-spec extras tree, not just the 53
  embedded essentials.
- **Expanded** parity corpus from 82 → **111 cases** covering phase
  6.1/6.2 unlocks: pnpm/yarn/bun subcommand runners, git (now
  extractor-sourced), heroku/shopify/infracost/az versioned specs,
  composer/drush/magento/php/rails/nx static shells, rustup toolchain
  subcommand, hub re-export. Pass rate: **109/111 = 98.2%**.
- **Fixed** `Registry::load_disk_specs` key convention: nested files
  like `extras/gcloud/docker.json` (whose primary name is "docker"
  because it's the `gcloud docker` subspec) were overwriting the real
  top-level docker entry when loaded. Now keyed by path-relative-to-
  extras-root just like `walk_embedded` does for include_dir.
- **Tightened** CI extractor-regression threshold from 95% → 99%
  (matching the new 99.86% ceiling with ~0.9% drift margin).
- **Updated** README + CHANGELOG coverage numbers.

### Phase 6.2d — Always emit even partials → 100% loaded

- Changed `extractFileAs` to ALWAYS emit the spec even when
  `has_functions` is true. The 2 specs that still contain top-level
  imperative spec construction (dotnet's `for ... of` loop building
  `subcommands`, pnpm's top-level `subcommands.filter(...)` call) now
  load with their static skeleton. Their dynamic bits drop cleanly.
  Stats: **1468 pure + 2 partial = 1470/1470 loaded (100%)**.
- Verified: `pnpm <TAB>` returns 28 subcommands (i, t, m, it, up, rm,
  un, ln, rb, ls, -r, add, why, run, tst, ...); `dotnet <TAB>` under
  `INSH_RS_SPECS_DIR` returns 19 (new, add, list, remove, build,
  build-server, ...).

### Phase 6.2 — ProjectFile + FileExistsThen generators + shorthand fix

The single biggest phase — pushed coverage from 97.6% → 99.86%.

**New Generator variants** (`src/spec/model.rs` + `src/generator.rs`):
- `Generator::ProjectFile { reader: ProjectFileReader }` with four
  readers implemented in Rust: `PackageJsonScripts` (read
  package.json's scripts object), `PackageJsonNodeClis` (filter
  deps/devDeps against a hardcoded NODE_CLIS set of 60+ tool names
  like vite/jest/eslint/prettier/tsc/next/nuxt/remix/astro),
  `NodeModulesBinaries` (walk up from cwd until `node_modules/.bin/`,
  list entries filtered by NODE_CLIS), `CargoWorkspaceMembers` (read
  Cargo.toml workspace members).
- `Generator::FileExistsThen { path, content_contains, subcommand }`
  — static alternative to many `generateSpec: async` idioms. Checks
  for a marker file (and optionally a substring) and emits a
  hardcoded subcommand if present.

**Extractor improvements** (`tools/extractor/extract.ts`):
- `TOLERANT_SCALAR_FIELDS` — new concept where `generateSpec`,
  `getVersionCommand`, `loadSpec`, `isCommand`, `filterTerm`,
  `getQueryTerm`, `shouldRedraw` drop silently if impure instead of
  tainting the spec. **The single biggest coverage lever** — many
  specs were partial only because of `generateSpec`, and now they
  extract as pure with the dynamic part dropped.
- Method shorthand handler: `postProcess(out) { return ...; }` is now
  classified via the same postProcess pattern matchers as
  `postProcess: function (out) { ... }`, by duck-typing the
  `MethodDeclaration` node to the same `ArrowFunction`/`FunctionExpression`
  shape.
- **ShorthandPropertyAssignment value resolution fix** — previously
  `prop.getNameNode().getSymbol()` returned the property's own symbol
  (not the resolved variable), so shorthand references like
  `{ subcommands }` silently failed. Now uses `prop.getValueSymbol()`
  which follows to the actual top-level definition. **Unlocked many
  specs** that use ES6 shorthand for top-level constant references
  (aws-vault, many others).
- Post-extraction injection table for known idioms: pnpm/yarn/bun get
  a synthetic top-level args generator with `PackageJsonScripts` +
  `PackageJsonNodeClis` + `NodeModulesBinaries` readers; python/
  python3 get a Django marker check (`manage.py` contains "django");
  node gets an AdonisJS `ace` check; php gets artisan/please/bin-
  console checks.
- Eager-load every spec file into the ts-morph project at startup so
  cross-file symbol resolution (e.g. pnpm importing
  `dependenciesGenerator` from `./yarn`) resolves cleanly through
  `getAliasedSymbol`.

**Cleanup** (`src/curated.rs`):
- git, docker, cargo, systemctl, ssh, and every other essential is
  now extractor-sourced. `curated.rs` is empty (kept as a documented
  escape hatch for future Rust-native injection).

Validation: 31 tests pass. Release binary **4.3 MB** (up from 3.7 MB
— git alone is ~400 KB embedded, plus pnpm/node/yarn/bun additions).
Extractor stats: 1470 total, 1468 pure, 2 partial, 0 js_only,
0 errors. 53 of 58 whitelist essentials embedded (up from 46).

### Phase 6.1 — createVersionedSpec handler + filter aws/regions

- **Added** extractor pattern recognition for `export default
  createVersionedSpec(name, versionFiles)`. Algorithm: evaluate both
  args via existing `extractValue`, sort versions semver-wise
  (lexicographic fallback), pick the highest, and recursively extract
  the sibling `X.Y.Z.ts` file under the parent directory name. So
  `heroku/index.ts` → `heroku.json` (not `heroku/index.json`).
- **Added** default-import re-export handling (`import x from "./y";
  export default x;`) via `ImportClause` resolution. Unlocked `cl`
  (re-export of commercelayer).
- **Filtered** `aws/regions.ts` at the walker — it's `export default
  <string[]>` (a data helper, not a Fig.Spec) and shouldn't count as
  a non-spec error.
- **Unlocked** fig, heroku, infracost, shopify, az via the factory
  handler, plus `cl` via the default-import fix.

Stats: 1429/1471 (97.1%) → 1435/1470 (97.6%). js_only: 7 → 0.

### Phase 5 — Parity corpus + CI gate

- **Added** `tests/parity-corpus.jsonl` — **82 hand-crafted parity
  cases** covering git, docker, cargo, kubectl, npm, ssh, systemctl,
  find, grep, chmod, curl, wget, tar, make, sed, ffmpeg, rg, fd, bat,
  fzf, tmux, gh, helm, terraform, ls, ps, kill, nvim, htop, nc, nmap,
  exa, eza, and edge cases (empty line, unknown command, `--` marker,
  option-value binding). Each case uses a subset of assertion keys:
  * `expect_tail` — the exact ghost-text tail from `engine.suggest()`
  * `expect_top_name` — the top blob entry name after sorting
  * `expect_contains_name` — a list of names that must appear in the blob
  * `expect_blob_min` — minimum blob size
  * `expect_none` — engine must return None
- **Added** `corpus_drives_parity_above_threshold` test — loads the
  JSONL at runtime, runs every case, prints a pass-rate summary, fails
  if below 95% (currently: **82/82 = 100%**).
- **Added** `.github/workflows/ci.yml` — GitHub Actions workflow ready
  for when the repo goes public:
  * Builds the release binary and runs all tests
  * Fails if the release binary exceeds 6 MB (early warning for bloat)
  * Runs `cargo fmt --check` and `cargo clippy -D warnings` (both
    non-blocking initially, will tighten after cleanup)
  * Smoke-tests the binary against the 5 most common command fragments
  * Reports the parity coverage percentage
  * Separate `extractor-regression` job clones upstream
    @withfig/autocomplete, runs the extractor, and fails if pure
    extraction drops below 95%

Validation: **31 tests pass** total (14 unit + 17 parity including
the 82-case corpus at 100%). CI workflow file is ready to fire on the
first push to a GitHub remote.

### Phase 4.6 — 97.1% coverage via A1-A4 and static factory evaluator

Pushed pure-extract coverage from 94.6% → **97.1% (1429/1471)** through
six new extractor features:

- **A1: String concatenation folding** — `"foo " + "bar"` in descriptions
  now folds at extraction time. Unblocks zig and other specs that use
  multi-line concatenated strings.
- **A2: Re-export handling** — `export { default } from "./git"` now
  follows the module specifier and extracts from the target file,
  rewriting the primary name to the aliased file's basename. Unlocks
  hub, kubecolor, ubuntu-advantage, ua.
- **A3: Static factory evaluator** — `tryEvaluateFactoryCall` resolves
  `const f = (a, b) => ({...})` + `f("x", "y")` patterns by binding
  parameters to call arguments and walking the return expression with
  a substitution map. Parameter refs resolve via the `param_subs` map
  on the extract context. Handles both `export default factory()` and
  `const x = factory(...); export default x` shapes, as well as
  default-param substitution for arrow factories. Unlocks cargo (38
  subcommands!) and all 8 JetBrains IDE specs (idea, clion, pycharm,
  rubymine, goland, rustrover, webstorm, phpstorm) via the shared
  `generateInteliJCompletionSpec` helper imported from idea.ts.
- **A4: Spread element resolution** — `[...commonOptions, {...}]` and
  `{...baseFields, name: "foo"}` now inline the spread source when it
  resolves to an array or object literal at compile time.
- **Template expression folding** — `` `Hello ${name} cli` `` now
  folds at extraction time when all interpolations resolve to strings
  or primitives (typically via A3 parameter substitution).
- **Shorthand property assignment** — `{ name }` (sugar for
  `{ name: name }`) now resolves the identifier through the normal
  path, which in a factory context means via parameter substitution.
  Fixes the "empty names" error that blocked all 8 IDE specs on the
  first A3 run.
- **Skip filter for non-spec files** — `.d.ts` declarations,
  `shared.ts` helpers, and `generators.ts` utility files are excluded
  from the walker so they don't show up as extraction errors.

Minor:
- Factory evaluator is **lax**: inner impurities that hit
  non-tolerant-list fields no longer fail the whole factory call —
  they drop individual property values to null and keep extracting.
  Covers cases where one description references an unresolved helper
  but the rest of the spec is clean.
- `cargo_subcommand_completion` test updated for `cargo bu` instead of
  `cargo b` — cargo upstream declares `b` as an alias for build, so
  `cargo b` is now an exact match with no ghost tail.

Validation: **30 tests pass**. Extractor stats: 1471 total, **1429 pure
(97.1%)**, 35 partial (2.4%), 7 js_only (0.5%), 0 errors. Release binary:
**3.7 MB** stripped (up from 3.5 MB — richer embedded essentials now
include cargo with 38 subcommands). Essentials extracted: 46 of 58
whitelist commands.

Remaining 42 gap specs all fall in one of three categories:
- `generateSpec: async` that reads project files at completion time
  (git, node, python, pnpm, yarn, rustup, bun, dotnet, rails, drush,
  magento) — structurally requires runtime JS execution
- Top-level `custom: async` generators doing conditional shell work
  (aws-vault, composer, dog, esbuild, fly, kamal, mask, op, task,
  serverless, uv, xc, yarn, z) — same
- Factory index files calling `createVersionedSpec` from
  `@fig/autocomplete-helpers` (aws/regions, az/index, fig/index,
  heroku/index, infracost/index, shopify/index, cl) — external
  runtime helper package

The remaining coverage gain would require either hand-porting these
specs as Rust-native entries or the embedded JS runtime we explicitly
dropped. Realistic ceiling is ~97-98% without JS.

### Phase 4.5 — 94.6% coverage via extractor improvements; JS runtime removed

- **Removed** `src/js.rs` and the `js` / `boa_engine` feature entirely.
  Decision: skip phase 6's embedded JS runtime. 94.6% pure coverage
  without JS is the ceiling worth chasing; the remaining 5.4% are
  specs with genuinely arbitrary runtime logic (factory exports,
  custom generators that shell out conditionally) — easier to
  hand-curate the handful that matter than to ship rquickjs.
- **Added** extractor identifier resolution — references like
  `generators: tasksGenerator` now resolve the Identifier to its
  top-level `const tasksGenerator: Fig.Generator = {...}` declaration
  and extract the initializer inline. Huge coverage jump.
- **Added** extractor PropertyAccessExpression resolution — references
  like `sharedCommands.run` (Docker's shared-subcommand-record pattern)
  now resolve via the enclosing object literal. Unlocked 20+ docker
  subcommands including `run`.
- **Added** extractor `@fig/autocomplete-generators` helper recognition —
  `filepaths(...)` and `folders(...)` calls inside generator positions
  lower to `Generator::Template { filepaths }` / `folders` directly
  instead of being marked impure.
- **Added** second postProcess classifier: `JSON.parse(out) + ...map(...)`
  block-statement shape → `PostProcess::Pattern { JsonParse }`.
- **Added** parenthesized-expression unwrap for arrow bodies like
  `(x) => ({...})` — fixes the extremely common map-callback shape.
- **Added** **per-element isolation barriers** in `extractObject` for
  tolerant-list fields (`subcommands`, `options`, `args`, `generators`,
  `suggestions`). Impure elements are dropped individually instead of
  tainting the whole spec — the single biggest coverage lever. Before
  this: any one complex generator marked the entire spec as partial.
  After: the spec extracts with that one generator dropped.
- **Changed** tolerant field list widens map-body tolerance to allow
  template literals, property access, element access, and numeric
  literals in addition to simple identifiers.
- **Changed** `src/curated.rs` slimmed to just git + cargo. docker,
  systemctl, ssh, apt, gh, npm, kubectl, terraform, tar, make, jq, and
  34 others are now extractor-sourced.
- **Added** parity test `docker_run_has_detach` exercising the full
  `docker run --detach` path via the PropertyAccessExpression resolver.

Validation: **30 tests pass** (14 unit + 16 parity). Extractor stats:
1476 total, **1397 pure (94.6%)**, 51 partial (3.5%), 23 js_only (1.6%),
5 errors (0.3%). Release binary: **3.4 MB** stripped (up from 2.4 MB
because the 45-essential embed set doubled from 26 — richer specs like
docker with 58 subcommands cost bytes but aren't wasteful). Essentials
extracted: 45 of 58 whitelist commands (up from 26). The 13 whitelist
commands still partial: git, cargo, node, bun, php, composer, mix,
clang, gcc, g++, c++, clang++, dotnet — all language-specific tools
with factory exports or top-level async generators. git and cargo
still come from curated.rs; the rest are accept-and-wait for
now.

### Phase 4 — PostProcessKind DSL + lazy LoadSpec + recursive extractor + embed/extras split

- **Added** `PostProcessKind` execution in `src/generator.rs`:
  - `SplitLines` — line-by-line raw output → suggestions
  - `SplitLinesFiltered` — filter by skip-prefix
  - `JsonParse` / `JsonPath` — parse via `serde_json::Value::pointer`,
    support dotted path syntax (`items.name`) or JSON Pointer (`/items/name`)
  - `GitBranches` — strip `*`, drop `HEAD`, strip `remotes/` prefix
  - `KeyValueColon` — split lines on `:`, key → name, value → description
  - `TableColumn { index, sep }` — awk-like column extraction
- **Added** `spec::resolver::resolve_with_registry` — new entry point that
  takes a registry reference so `LoadSpec::SpecPath { name }` references
  get resolved against the loaded spec tree at descent time. Used by
  `suggest::Engine` automatically.
- **Added** Registry recursive walk via `include_dir::DirEntry`, so
  nested paths like `aws/ec2` get loaded under their full path key.
- **Added** extractor recursive directory walker — previously only
  enumerated `SRC/*.ts` top-level; now descends into `aws/`, `gcloud/`,
  `heroku/`, etc. and preserves nested paths in the output.
- **Added** extractor postProcess pattern matcher — recognizes the most
  common upstream shape `(out) => out.split("\n").map(line => ({ name: line, ... }))`
  and emits `PostProcess::Pattern { inner: SplitLines }` instead of
  marking the spec as having functions. Upgraded pure spec count from
  321 → **1032**.
- **Added** `INSH_RS_SPECS_DIR` environment variable — at registry init,
  recursively loads `.json` specs from the given directory (after the
  embedded essentials). Lets users point at a full extras tree without
  rebuilding the binary.
- **Changed** extractor splits output into two directories:
  - `specs-data/embed/` — committed, 26 top-level essentials (chmod, curl,
    find, grep, fzf, vim, nvim, top, htop, ls, cp, mv, dig, nc, nmap, ps,
    etc.), ~332 KB. Embedded into the binary via `include_dir!`.
  - `specs-data/extras/` — gitignored, 1006 specs (~107 MB) including the
    entire aws/, gcloud/, dotnet/, heroku/ subtrees. Regenerable via the
    extractor; loadable at runtime via `INSH_RS_SPECS_DIR`.
- **Removed** old `specs-data/essentials/` (superseded by `embed/`).

Validation: **29 tests pass** (14 unit + 15 parity). Release binary is
**2.4 MB** (down from 8.7 MB in phase 3 because the 1006 extras are no
longer embedded). Extractor stats: 1476 total, 1032 pure, 416 partial,
23 js_only, 5 errors. `INSH_RS_SPECS_DIR=specs-data/extras insh doctor`
loads **1002 specs** confirming runtime extras loading works.

### Phase 3 — @withfig/autocomplete extractor + 321 specs vendored

- **Added** `tools/extractor/` — Node + TypeScript extractor using
  `ts-morph`. Walks `@withfig/autocomplete/src/**/*.ts`, locates each
  file's default-exported Fig.Spec object literal, and converts the
  pure-data subset into inshellisense-rs's Rust JSON schema. Specs containing
  any inline function (arrow, function expression, method) anywhere
  in their tree are classified as `partial` or `js_only` in the
  manifest and not extracted (phase 6 handles those via rquickjs).
  ~570 lines of TypeScript.
- **Added** `specs-data/essentials/` — **321 extracted pure-data specs**
  checked into the repo (7.4 MB JSON). Covers find, grep, tar, chmod,
  curl, wget, ssh, rsync, make, sed, awk, jq, ffmpeg, yt-dlp, and 300+
  other commands that don't need JS runtime support. Rerun the
  extractor with `cd tools/extractor && npm run extract` to refresh
  when upstream releases.
- **Added** `specs-data/index.json` — manifest with extraction stats
  (total, pure, partial, js_only) and per-spec kind classification.
- **Added** `include_dir` dependency; `Registry::load_embedded_essentials`
  embeds the entire `specs-data/essentials/` tree into the binary at
  build time and deserializes each spec lazily via `serde_json`.
- **Added** extractor-spec parity tests: `extracted_find_has_options`,
  `extracted_grep_count_option`, `loaded_spec_count_at_least_100`.
- **Changed** `Registry::new_with_defaults` load order: extracted specs
  first, then curated hand-ported specs only for names not already
  loaded, then user TOML overrides. This means `git`/`docker`/`cargo`/
  `systemctl`/`ssh` still come from the curated set (they have
  function-containing specs that the extractor couldn't pure-extract),
  but everything else is now extractor-driven.
- **Changed** `Repeatable` enum redesigned to `{ Bool(bool), N(u16) }`
  untagged so serde round-trips upstream's `isRepeatable: true | number`
  variant cleanly. Fixed extractor to emit the boolean/number directly
  instead of a stringified `"true"`.
- **Fixed** dead-code warnings (`sub` helper in curated.rs removed,
  `from_variadic` underscored).

Validation: `cargo test` passes **29 tests** (14 unit + 15 parity
including 3 new extractor-driven cases). 321 of 715 upstream specs
successfully extracted (44.9% — the declarative subset). 377 specs
classified as `partial`, 17 as `js_only`, 0 errors. Release binary
8.7 MB (up from 1.8 MB — the 6.9 MB growth is embedded JSON; phase 4
will switch to MessagePack which should cut that roughly in half).
Smoke tests: `find -` → `E`, `grep --cou` → `nt`, `chmod 7` → `44`.

### Phase 2 — Suggestion engine polish + parity test harness

- **Added** `src/lib.rs` exposing modules for integration testing.
  Binary stays thin (`src/main.rs` just imports from the crate).
- **Added** `insh complete --json` flag emitting the full ranked
  `Vec<Suggestion>` as pretty JSON for inspection and parity testing.
  Also added `--cwd` override on the `complete` command.
- **Added** concurrent multi-generator execution in
  `generator::suggestions_for_arg`. Args with 2+ generators fan out
  on `std::thread::scope`; 0-1 generators stay on the caller's thread.
- **Added** `accepted_option_tokens` field on `ResolveResult` — the
  resolver now tracks option tokens the user has already typed so
  the suggest engine can respect `exclusive_on` and non-repeatable
  option filtering.
- **Added** `render::pick_top(&[Suggestion], &str) -> Option<String>`
  helper that picks the top suggestion and returns its tail relative
  to the current partial (used by the ghost-text path).
- **Added** `tests/parity.rs` — 12-case hand-crafted parity harness
  covering subcommand completion, option-value binding, `--foo=bar`
  splitting, `--` raw markers, trailing-space subcommand offering,
  unknown-command graceful handling. Scaffold for phase 5's full
  500-case corpus.
- **Changed** `suggest.rs` now filters out options whose names appear
  in `accepted_option_tokens` (unless `is_repeatable`) and options
  whose `exclusive_on` set intersects the accepted tokens.

Validation: `cargo test` passes **26 tests** (14 unit + 12 parity).
Release binary: 1.8 MB.

### Phase 1 — Schema v2 + tokenizer + resolver

- **Added** `src/spec/` module tree mirroring `@withfig/autocomplete-types`:
  - `model.rs` — `Subcommand`, `Opt`, `Arg`, `Generator`, `Suggestion`,
    `LoadSpec`, `ParserDirectives`, `PostProcess`, `PostProcessKind`,
    `ScriptInput`, `CacheSpec`, `FilterStrategy`, `Repeatable`,
    `SuggestionType`, `Template`.
  - `parser.rs` — port of inshellisense's `lex()` state machine from
    `src/runtime/parser.ts`. Handles `--foo=bar` splitting, combined
    short flags, unclosed quotes, pipe/redirect last-segment extraction,
    and bare `--` raw-mode marking (one improvement beyond upstream).
  - `resolver.rs` — port of `runSubcommand` / `runArg` / `runOption` from
    `src/runtime/runtime.ts`. Threads persistent options through
    recursion, binds option values, tracks positional arg position,
    handles variadic args and name aliases.
  - `filter.rs` — case-insensitive prefix and fuzzy filter strategies.
  - `mod.rs` — `Registry` with TOML user-override loader.
- **Added** ergonomic constructors `Subcommand::new`, `Opt::new`, plus
  `matches()` helpers for name-alias lookups.
- **Added** unit tests for tokenizer edge cases (combined shorts,
  `--foo=bar`, unclosed quotes, `--` marker, quoted strings, pipes).
- **Changed** `src/suggest.rs` now returns `Option<String>` via the new
  resolver path plus a new `suggest_blob(line, cwd) -> Vec<Suggestion>`
  method for structured output (used by phase 2's `--json` flag).
- **Changed** `src/generator.rs` now dispatches on the new `Generator`
  enum (`Script { input, split_on, post_process, timeout_ms, cache }`,
  `Template`, `Glob`, `Custom { fn_id }`). `PostProcessKind` DSL hooks
  exist but are forwarded raw until phase 4.
- **Changed** `src/curated.rs` slimmed to 5 representative specs
  (git with persistent `-C <path>` option, docker, cargo, systemctl,
  ssh). The other 10 curated specs from the phase 0 prototype come back
  via the extractor in phase 3.
- **Removed** `src/spec.rs` (replaced by `src/spec/` module tree).

Validation: 14 unit tests pass, `insh complete 'git -C /tmp st'` correctly
suggests `ash` (option-value binding works), release binary is 1.7 MB,
PTY ghost text smoke test passes.

### Phase 0 — Initial MVP

- Working PTY-wrapped bash with `portable-pty`.
- Headless VT tracking via `vt100-ctt` with OSC 6973 prompt markers
  mirroring inshellisense's shell integration protocol.
- Grey ghost-text rendering with save/restore cursor ANSI.
- Right-Arrow / End / Ctrl-E to accept the current suggestion.
- 10 hand-ported curated specs plus a TOML user-override loader.
- Shell command generators with per-(cwd, script) caching.
- `boa_engine` feature-gated scaffold for phase 6's JS escape hatch.
- `insh init` / `insh install` for bashrc integration.
- Vendored `shell/shellIntegration.bash` and `shell/bash-preexec.sh`
  with their original copyright headers preserved.
