//! Fig spec module — v2 schema + tokenizer + resolver.
//!
//! Public surface: the Registry (loads curated + TOML user specs), the
//! schema types (Subcommand, Opt, Arg, Generator, etc.), the tokenizer
//! (parse_command → Vec<CommandToken>), and the resolver (walks the spec
//! tree). The suggestion engine in `src/suggest.rs` is the main consumer.

pub mod filter;
pub mod model;
pub mod parser;
pub mod resolver;
pub mod validate;

pub use model::{
    Arg, CacheSpec, CacheStrategy, FilterStrategy, Generator, LoadSpec, Opt, ParserDirectives,
    PostProcess, PostProcessKind, Repeatable, ScriptInput, Spec, Subcommand, Suggestion,
    SuggestionType, Template,
};
pub use parser::{CommandToken, ShellFlavor, parse_command, parse_command_for};
pub use resolver::{ResolveResult, resolve};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// `get(&self)` hands out `&Subcommand` borrowed from inside the map while
/// only holding a shared borrow of the Registry, so `Subcommand` must be
/// shareable across threads for `Registry: Sync` to be sound.
const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    fn assertions() {
        assert_send_sync::<Subcommand>();
    }
    let _ = assertions;
};

enum LazyEntry {
    /// Byte range (offset, length) within decompressed bundle frame `frame`.
    Framed {
        frame: usize,
        offset: usize,
        len: usize,
    },
    /// Standalone allocated bytes (e.g. tests or dynamic specs).
    #[allow(dead_code)]
    Owned(Vec<u8>),
}

/// The embedded bundle: an index plus independent zstd frames, so a lookup
/// decompresses only the frame that holds its spec. Decompressing all 78 MB
/// at every start and keeping it resident cost ~180 ms and ~80 MB per
/// session (#228). Built by `tools/extractor/bundle.ts`.
const BUNDLE: &[u8] = include_bytes!("../../specs-data/bundle.bin");

/// Root-level facts first-word completion needs, available without parsing
/// the spec (#227).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RootMeta {
    pub names: Vec<String>,
    pub icon: Option<String>,
    pub priority: Option<u8>,
    pub hidden: bool,
}

impl RootMeta {
    fn of(spec: &Subcommand) -> Self {
        Self {
            names: spec.names.clone(),
            icon: spec.icon.clone(),
            priority: spec.priority,
            hidden: spec.hidden,
        }
    }
}

/// One compressed frame: where it sits after the index, and its sizes.
#[derive(serde::Deserialize, Clone, Copy)]
struct FrameRef(usize, usize, usize);

/// One spec in the index: (frame, offset, length, root names, icon, priority,
/// hidden).
type IndexedSpec = (
    usize,
    usize,
    usize,
    Vec<String>,
    Option<String>,
    Option<u8>,
    bool,
);

#[derive(serde::Deserialize)]
struct BundleIndex {
    version: u32,
    frames: Vec<FrameRef>,
    specs: BTreeMap<String, IndexedSpec>,
}

/// Decompress one zstd frame whose size is known in advance.
fn decompress_frame(compressed: &[u8], raw_len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw_len);
    ruzstd::decoding::FrameDecoder::new()
        .decode_all_to_vec(compressed, &mut out)
        .ok()?;
    (out.len() == raw_len).then_some(out)
}

/// Split the bundle into its index and the frame region.
fn read_bundle(bundle: &'static [u8]) -> Result<(BundleIndex, &'static [u8]), String> {
    let header = bundle
        .strip_prefix(b"ISHBNDL1")
        .ok_or("not an ISHBNDL1 bundle")?;
    let word = |at: usize| -> Option<usize> {
        let bytes: [u8; 4] = header.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes) as usize)
    };
    let (Some(index_len), Some(index_raw)) = (word(0), word(4)) else {
        return Err("truncated header".into());
    };
    let index_bytes = header.get(8..8 + index_len).ok_or("truncated index")?;
    let index = decompress_frame(index_bytes, index_raw).ok_or("corrupt index frame")?;
    let index: BundleIndex = serde_json::from_slice(&index).map_err(|e| e.to_string())?;
    if index.version != 1 {
        return Err(format!("unsupported bundle version {}", index.version));
    }
    Ok((index, &header[8 + index_len..]))
}

#[derive(Default)]
struct Inner {
    /// Parsed specs (curated, TOML user specs, and lazily-parsed bundle
    /// specs). Values are boxed so their addresses stay put while the map
    /// rebalances — `get(&self)` returns references into these allocations.
    specs: BTreeMap<String, Box<Subcommand>>,
    /// Lazy index: key → bundle frame range or owned bytes.
    lazy: BTreeMap<String, LazyEntry>,
    /// Root metadata of every lazy entry, keyed like `lazy`.
    roots: BTreeMap<String, RootMeta>,
    /// Compressed frames of the embedded bundle and where each one lies.
    frames: Vec<FrameRef>,
    frame_data: &'static [u8],
    /// Sorted, deduplicated `names()`, built on first use and dropped by
    /// any mutation. Rebuilding it cloned and sorted ~3,000 names on every
    /// first-word keystroke (#233).
    names: Option<Arc<Vec<String>>>,
    /// Root alias → primary key in `lazy`. A spec's root `names` may list
    /// aliases (`["R", "Rscript"]`), but the bundle is keyed only by the
    /// first, so typing an alias resolved to nothing.
    aliases: BTreeMap<String, String>,
    /// An installed coreutils multi-call binary, if one was detected. Its
    /// utilities that the bundle does not cover are synthesized on first
    /// `get()` from their `--help` output.
    coreutils: Option<&'static crate::coreutils::Coreutils>,
}

/// Pull the root `names` out of a spec's raw JSON without deserializing the
/// rest of it. A full `serde_json` walk of all 1470 specs would undo the lazy
/// index that keeps startup at ~75ms.
fn probe_names(raw: &[u8]) -> Vec<String> {
    const KEY: &[u8] = b"\"names\":";
    let search_slice = if raw.len() > 1024 { &raw[..1024] } else { raw };
    let Some(pos) = search_slice
        .windows(KEY.len())
        .position(|window| window == KEY)
        .map(|p| p + KEY.len())
    else {
        return Vec::new();
    };
    // `names` deserializes from either a bare string or an array of strings.
    let mut stream =
        serde_json::Deserializer::from_slice(&raw[pos..]).into_iter::<serde_json::Value>();
    match stream.next() {
        Some(Ok(serde_json::Value::String(s))) => vec![s],
        Some(Ok(serde_json::Value::Array(items))) => items
            .into_iter()
            .filter_map(|v| match v {
                serde_json::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Lazy-loading spec registry. Matches upstream inshellisense's
/// architecture: at startup we decompress the zstd bundle and build a
/// lightweight name→byte-offset index (just scanning top-level JSON
/// keys, no deep parsing). Individual specs are deserialized on first
/// `get()` and cached. This cuts startup from ~500ms (parse all 1470
/// specs) to ~150ms (decompress + index scan), with ~1ms per-spec
/// cost on first lookup.
#[derive(Default)]
pub struct Registry {
    inner: Mutex<Inner>,
}

/// `[specs].path` and `INSH_RS_SPECS_DIR`.
fn configured_dirs() -> Vec<String> {
    let configured = crate::config::load().specs.path;
    spec_dirs(configured, std::env::var("INSH_RS_SPECS_DIR").ok())
}

/// The spec directories in the order they are loaded, in which a later spec
/// replaces an earlier one: Fig's build and `[specs].path` as configured, then
/// `INSH_RS_SPECS_DIR` (#205).
fn spec_dirs(configured: Vec<String>, extra: Option<String>) -> Vec<String> {
    let mut dirs = Vec::new();
    for dir in configured.into_iter().chain(extra) {
        dirs.retain(|known| *known != dir);
        dirs.push(dir);
    }
    dirs
}

impl Registry {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mutable access, which may change the set of names.
    fn inner_mut(&mut self) -> &mut Inner {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        inner.names = None;
        inner
    }

    pub fn new_with_defaults() -> Self {
        Self::new_with_options(true)
    }

    /// `coreutils` controls whether an installed multi-call coreutils binary is
    /// probed. Tests and the parity scanner pass `false` so their results do
    /// not depend on what happens to be installed on the host.
    pub fn new_with_options(coreutils: bool) -> Self {
        let mut r = Self::default();
        r.load_embedded_lazy();
        // Curated hand-ported specs override the bundle.
        for spec in crate::curated::all() {
            let name = spec.name().to_string();
            let inner = r.inner_mut();
            inner.lazy.remove(&name);
            if !inner.specs.contains_key(&name) {
                r.insert(spec);
            }
        }
        let mut problems = Vec::new();
        for dir in configured_dirs() {
            problems.append(&mut r.load_spec_dir(std::path::Path::new(&dir)));
        }
        problems.append(&mut r.load_toml_dir());
        for problem in problems {
            crate::notice::warn(format!("is: {problem}"));
        }
        if coreutils && let Some(coreutils) = crate::coreutils::detect() {
            r.add_coreutils(coreutils);
        }
        r
    }

    /// Register an installed coreutils multi-call binary: the `coreutils` spec
    /// itself, plus the names of every utility it provides so they resolve
    /// even when the bundled corpus has no spec for them.
    pub fn add_coreutils(&mut self, cu: &'static crate::coreutils::Coreutils) {
        let already_present = {
            let inner = self.inner_mut();
            inner.coreutils = Some(cu);
            inner.specs.contains_key("coreutils") || inner.lazy.contains_key("coreutils")
        };
        // A user or bundled spec named `coreutils` wins over ours.
        if !already_present {
            self.insert(cu.root_spec());
        }
    }

    fn load_embedded_lazy(&mut self) {
        self.load_bundle(BUNDLE);
    }

    /// Index a framed bundle. Nothing is decompressed but the index; each
    /// spec's frame is decompressed when that spec is first looked up. This
    /// is the lazy equivalent of upstream's `loadSpecsSet()`, which maps
    /// command names to file paths without loading the files.
    fn load_bundle(&mut self, bundle: &'static [u8]) {
        let (index, frame_data) = match read_bundle(bundle) {
            Ok(parts) => parts,
            Err(e) => {
                crate::notice::warn(format!("is: failed to read the spec bundle: {e}"));
                return;
            }
        };
        let inner = self.inner_mut();
        inner.frames = index.frames;
        inner.frame_data = frame_data;
        for (key, (frame, offset, len, names, icon, priority, hidden)) in index.specs {
            for alias in names.iter().skip(1) {
                // `dotnet/dotnet-test` is also called `test`, but only below
                // `dotnet` (#239).
                if *alias != key && !key.contains('/') {
                    inner.aliases.insert(alias.clone(), key.clone());
                }
            }
            inner.roots.insert(
                key.clone(),
                RootMeta {
                    names,
                    icon,
                    priority,
                    hidden,
                },
            );
            inner
                .lazy
                .insert(key, LazyEntry::Framed { frame, offset, len });
        }
    }

    /// Load JSON specs from `root`, overriding anything already registered,
    /// and say which files could not be used. Lets callers (notably tests)
    /// point at a spec directory explicitly instead of mutating the
    /// process-global `INSH_RS_SPECS_DIR`.
    pub fn load_spec_dir(&mut self, root: &std::path::Path) -> Vec<String> {
        let mut problems = Vec::new();
        Self::walk_disk(root, root, self, &mut BTreeSet::new(), &mut problems);
        problems
    }

    fn walk_disk(
        root: &std::path::Path,
        dir: &std::path::Path,
        reg: &mut Registry,
        ancestors: &mut BTreeSet<std::path::PathBuf>,
        problems: &mut Vec<String>,
    ) {
        let Ok(identity) = std::fs::canonicalize(dir) else {
            return;
        };
        // Track only the current branch: different legitimate symlinks to a
        // directory still get their own LoadSpec paths, while self/ancestor
        // cycles never re-read or re-parse the same tree (#124).
        if !ancestors.insert(identity.clone()) {
            return;
        }
        Self::walk_disk_entries(root, dir, reg, ancestors, problems);
        ancestors.remove(&identity);
    }

    fn walk_disk_entries(
        root: &std::path::Path,
        dir: &std::path::Path,
        reg: &mut Registry,
        ancestors: &mut BTreeSet<std::path::PathBuf>,
        problems: &mut Vec<String>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // DirEntry caches the ordinary file type on common platforms;
            // follow symlink metadata only when needed, rather than statting
            // every JSON file just to decide whether it is a directory.
            if file_type.is_dir() || (file_type.is_symlink() && path.is_dir()) {
                Self::walk_disk(root, &path, reg, ancestors, problems);
            } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let spec = match validate::read_spec(&path) {
                    Ok(spec) => spec,
                    Err(e) => {
                        problems.push(format!("{}: {e}", path.display()));
                        continue;
                    }
                };
                if let Ok(rel) = path.strip_prefix(root) {
                    // Registry keys always join nested levels with `/`,
                    // matching the forward-slash names in LoadSpec::SpecPath
                    // stubs and the bundled corpus (`aws/ec2`) — never the
                    // platform separator. Rendering the raw relative path
                    // produced `aws\ec2` on Windows: the guard missed, each
                    // nested spec was hoisted to the top level under its file
                    // basename, and its stub could no longer reach it.
                    let key = rel
                        .with_extension("")
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    if key.contains('/') {
                        reg.inner_mut().specs.insert(key, Box::new(spec));
                        continue;
                    }
                }
                if spec.names.is_empty() {
                    problems.push(format!("{}: the spec has no name", path.display()));
                }
                reg.insert(spec);
            }
        }
    }

    /// Register a spec under its primary name, with its other names as
    /// aliases.
    ///
    /// An alias never replaces a command that has a spec of its own: a user
    /// spec named `["hub", "git"]` used to take over `git` (#246).
    pub fn insert(&mut self, spec: Subcommand) {
        let inner = self.inner_mut();
        let Some((primary, aliases)) = spec.names.split_first() else {
            return;
        };
        let primary = primary.clone();
        for alias in aliases.iter().filter(|alias| **alias != primary) {
            inner.aliases.insert(alias.clone(), primary.clone());
        }
        inner.specs.insert(primary, Box::new(spec));
    }

    /// Look up a spec by command name. If the spec hasn't been parsed
    /// yet (still in the lazy index), parse it now and cache it.
    /// Uses `&self` so callers don't need mutable access — the maps are
    /// behind a Mutex for interior mutability.
    pub fn get(&self, name: &str) -> Option<&Subcommand> {
        let mut inner = self.lock();
        if !inner.specs.contains_key(name) {
            // A root alias resolves to the primary key the bundle is keyed by.
            let key = if inner.lazy.contains_key(name) {
                name.to_string()
            } else if let Some(primary) = inner.aliases.get(name) {
                primary.clone()
            } else {
                // A coreutils utility the bundle does not cover. Synthesizing
                // it spawns `coreutils <util> --help`, so the result — even a
                // failure — is cached, and the utility is never probed twice.
                let cu = inner.coreutils.filter(|cu| cu.provides(name))?;
                let spec = cu.spec_for(name).unwrap_or_else(|| Subcommand::new(name));
                inner.specs.insert(name.to_string(), Box::new(spec));
                let spec: *const Subcommand = &**inner.specs.get(name)?;
                // SAFETY: see the comment at the end of this function.
                return Some(unsafe { &*spec });
            };
            if let Some(spec) = inner.specs.get(&key) {
                let spec = spec.clone();
                inner.specs.insert(name.to_string(), spec);
            } else {
                let entry = inner.lazy.remove(&key)?;
                inner.roots.remove(&key);
                let spec_res = match entry {
                    LazyEntry::Framed { frame, offset, len } => {
                        let FrameRef(start, compressed, raw) = *inner.frames.get(frame)?;
                        let bytes = inner.frame_data.get(start..start + compressed)?;
                        let Some(decoded) = decompress_frame(bytes, raw) else {
                            crate::notice::warn(format!("is: corrupt spec bundle frame {frame}"));
                            return None;
                        };
                        serde_json::from_slice::<Subcommand>(decoded.get(offset..offset + len)?)
                    }
                    LazyEntry::Owned(ref bytes) => serde_json::from_slice::<Subcommand>(bytes),
                };
                match spec_res {
                    Ok(mut spec) => {
                        // Surgically augment bundled specs to close extractor
                        // gaps (missing options, opaque-JS generators, lost
                        // fields).
                        crate::curated::patch(&mut spec, &key);
                        // If an installed coreutils build *is* this command,
                        // teach the spec the options that build actually
                        // accepts. The bundled corpus is BSD-flavored and would
                        // otherwise describe a different program than the one
                        // that runs.
                        if let Some(cu) = inner.coreutils
                            && cu.owns(&key)
                        {
                            cu.augment(&mut spec);
                        }
                        if key != name {
                            inner.specs.insert(key, Box::new(spec.clone()));
                        }
                        inner.specs.insert(name.to_string(), Box::new(spec));
                    }
                    Err(e) => {
                        crate::notice::warn(format!("is: failed to parse spec `{key}`: {e}"));
                        return None;
                    }
                }
            }
        }
        let spec: *const Subcommand = &**inner.specs.get(name)?;
        // SAFETY: `spec` points into a `Box` owned by `inner.specs`, so its
        // address is stable across later map rebalancing. Entries are only
        // ever added through `&self`; every path that removes or replaces one
        // (`insert`, `walk_disk`) takes `&mut self`, which borrowck proves
        // cannot run while the returned `&'a Subcommand` is alive. The
        // allocation therefore outlives the borrow of `self`, and the value
        // is never mutated in place, so handing out shared references —
        // possibly from several threads — does not alias a `&mut`.
        Some(unsafe { &*spec })
    }

    /// Returns all registered names (both parsed and lazy).
    pub fn names(&self) -> Vec<String> {
        self.names_shared().as_ref().clone()
    }

    /// `names()` without copying: shared and cached until the next mutation.
    pub fn names_shared(&self) -> Arc<Vec<String>> {
        let mut inner = self.lock();
        if let Some(names) = &inner.names {
            return names.clone();
        }
        let mut names: Vec<String> = inner.specs.keys().cloned().collect();
        names.extend(inner.lazy.keys().cloned());
        names.extend(inner.aliases.keys().cloned());
        if let Some(cu) = inner.coreutils {
            names.extend(cu.utils.iter().cloned());
        }
        names.sort();
        names.dedup();
        let names = Arc::new(names);
        inner.names = Some(names.clone());
        names
    }

    /// Root names, icon and priority of command `name`, without parsing its
    /// spec or probing a coreutils binary. First-word completion only needs
    /// these, and fetching each match with `get()` parsed every spec that
    /// shared the typed prefix (#227).
    pub fn root_meta(&self, name: &str) -> Option<RootMeta> {
        let inner = self.lock();
        // Same precedence as `get()`: a key of its own beats an alias
        // (`hub` lists `git` as an alias, but `git` is its own spec).
        let lookup = |key: &str| {
            if let Some(spec) = inner.specs.get(key) {
                return Some(RootMeta::of(spec));
            }
            if let Some(meta) = inner.roots.get(key) {
                return Some(meta.clone());
            }
            match inner.lazy.get(key) {
                Some(LazyEntry::Owned(bytes)) => {
                    let names = probe_names(bytes);
                    Some(RootMeta {
                        names: if names.is_empty() {
                            vec![key.to_string()]
                        } else {
                            names
                        },
                        ..Default::default()
                    })
                }
                _ => None,
            }
        };
        lookup(name)
            .or_else(|| inner.aliases.get(name).and_then(|primary| lookup(primary)))
            .or_else(|| {
                inner
                    .coreutils
                    .filter(|cu| cu.provides(name))
                    .map(|_| RootMeta {
                        names: vec![name.to_string()],
                        ..Default::default()
                    })
            })
    }

    pub fn len(&self) -> usize {
        self.names().len()
    }

    pub fn is_empty(&self) -> bool {
        let inner = self.lock();
        inner.specs.is_empty() && inner.lazy.is_empty()
    }

    /// Test-only hook: seed the lazy index directly so tests can exercise
    /// the deserialize-on-first-`get` path without the embedded bundle.
    #[cfg(test)]
    fn insert_lazy(&mut self, name: &str, json: &str) {
        self.inner_mut()
            .lazy
            .insert(name.to_string(), LazyEntry::Owned(json.as_bytes().to_vec()));
    }

    fn load_toml_dir(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        for path in toml_specs() {
            match validate::read_spec(&path) {
                Ok(spec) if spec.names.is_empty() => {
                    problems.push(format!("{}: the spec has no name", path.display()));
                }
                Ok(spec) => self.insert(spec),
                Err(e) => problems.push(format!("{}: {e}", path.display())),
            }
        }
        problems
    }
}

/// The user's own specs in TOML.
fn toml_specs() -> Vec<std::path::PathBuf> {
    let entries = crate::paths::user_specs_dir().and_then(|dir| std::fs::read_dir(dir).ok());
    let mut paths: Vec<_> = entries
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "toml"))
        .collect();
    paths.sort();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #205: the configured order decides, not the alphabet.
    #[test]
    fn spec_directories_keep_their_order() {
        let dirs = |dirs: &[&str]| dirs.iter().map(|d| d.to_string()).collect::<Vec<_>>();
        assert_eq!(
            spec_dirs(dirs(&["/fig", "/b", "/a", "/b"]), Some("/env".into())),
            dirs(&["/fig", "/a", "/b", "/env"])
        );
        assert_eq!(
            spec_dirs(dirs(&["/b", "/a"]), Some("/b".into())),
            dirs(&["/a", "/b"])
        );
    }

    fn lazy_registry(count: usize) -> Registry {
        let mut reg = Registry::default();
        for i in 0..count {
            reg.insert_lazy(
                &format!("cmd{i:04}"),
                &format!(r#"{{"names":"cmd{i:04}","description":"spec {i}"}}"#),
            );
        }
        reg
    }

    /// #228: every index entry points inside its frame at one JSON value,
    /// and each frame decompresses to its declared size.
    #[test]
    fn embedded_bundle_index_and_frames_are_consistent() {
        let (index, frames) = read_bundle(BUNDLE).unwrap();
        assert!(index.specs.len() > 1000);
        let decoded: Vec<Vec<u8>> = index
            .frames
            .iter()
            .map(|&FrameRef(start, compressed, raw)| {
                decompress_frame(&frames[start..start + compressed], raw).unwrap()
            })
            .collect();
        for (key, (frame, offset, len, names, ..)) in &index.specs {
            let bytes = &decoded[*frame][*offset..offset + len];
            let raw: &serde_json::value::RawValue =
                serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("{key}: {e}"));
            assert!(raw.get().starts_with('{'), "{key}");
            assert!(!names.is_empty(), "{key}");
        }
    }

    /// #227: root metadata from the index matches the parsed spec, aliases
    /// included, and answering it parses nothing.
    #[test]
    fn root_meta_matches_the_parsed_spec_without_parsing_it() {
        let mut reg = Registry::default();
        reg.load_embedded_lazy();
        for name in ["git", "esbuild", "R", "Rscript"] {
            let meta = reg.root_meta(name).unwrap();
            assert!(!reg.lock().specs.contains_key(name), "{name} was parsed");
            let spec = reg.get(name).unwrap();
            assert_eq!(meta, RootMeta::of(spec), "{name}");
        }
        assert!(reg.root_meta("no-such-command").is_none());
        assert!(reg.root_meta("esbuild").unwrap().icon.is_some());
    }

    /// #298: a file that cannot be used is named, with the reason.
    #[test]
    fn spec_directories_report_what_they_could_not_load() {
        let dir = crate::test_support::unique_temp_dir("spec-problems");
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        write("good.json", r#"{"name": "good"}"#);
        write("bad.json", "{\n  \"names\": 5\n}");
        write("nameless.json", r#"{"description": "whose?"}"#);
        let mut registry = Registry::default();
        let problems = registry.load_spec_dir(&dir).join("\n");
        assert!(registry.get("good").is_some());
        assert_eq!(problems.lines().count(), 2, "{problems}");
        assert!(
            problems.contains("bad.json: expected a name or a list of names at line"),
            "{problems}"
        );
        assert!(problems.contains("nameless.json: the spec has no name"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The cached name list follows every mutation.
    #[test]
    fn shared_names_are_rebuilt_after_a_mutation() {
        let mut reg = lazy_registry(3);
        let before = reg.names_shared();
        assert!(Arc::ptr_eq(&before, &reg.names_shared()));
        reg.insert(Subcommand::new("added"));
        let after = reg.names_shared();
        assert!(after.contains(&"added".to_string()));
        assert!(!before.contains(&"added".to_string()));
        assert_eq!(reg.names(), *after);
    }

    #[test]
    fn embedded_generator_cache_metadata_survives_extraction() {
        let mut reg = Registry::default();
        reg.load_embedded_lazy();
        let ant = reg.get("ant").unwrap();
        let Generator::Script {
            cache: Some(cache), ..
        } = &ant.args[0].generators[0]
        else {
            panic!("the shipped ant generator lost its requested cache");
        };
        assert_eq!(cache.strategy, CacheStrategy::StaleWhileRevalidate);
        assert!(cache.by_dir);
    }

    /// `get()` hands out `&Subcommand` borrowed from inside the map. Parsing
    /// a *different* spec afterwards inserts into that same map, which
    /// rebalances its nodes. Boxing the values keeps earlier references
    /// pointing at live, unmoved specs.
    ///
    /// The held spec sorts *after* everything inserted later: a `BTreeMap`
    /// leaf split promotes its middle entry into a new root, physically
    /// moving that value. Holding the *lowest* key would not move it and so
    /// would not exercise the hazard.
    #[test]
    fn references_survive_later_lazy_inserts() {
        let mut reg = lazy_registry(512);
        reg.insert_lazy("zzzz", r#"{"names":"zzzz","description":"held"}"#);
        let held = reg.get("zzzz").expect("held spec");
        // Force node splits below `zzzz` while it is still borrowed.
        for i in 0..512 {
            let name = format!("cmd{i:04}");
            assert_eq!(reg.get(&name).expect("spec").name(), name);
        }
        assert_eq!(held.name(), "zzzz");
        assert_eq!(held.description.as_deref(), Some("held"));
    }

    /// `Registry` is `Sync` and `get()` takes `&self`, so concurrent lookups
    /// from a shared reference must not race on the interior maps.
    #[test]
    fn concurrent_get_is_race_free() {
        let reg = lazy_registry(256);
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let reg = &reg;
                scope.spawn(move || {
                    for i in 0..256 {
                        // Stagger start offsets so threads contend on the
                        // same keys in different orders.
                        let idx = (i + thread * 32) % 256;
                        let name = format!("cmd{idx:04}");
                        assert_eq!(reg.get(&name).expect("spec").name(), name);
                    }
                });
            }
        });
        assert_eq!(reg.get("cmd0000").expect("spec").name(), "cmd0000");
    }

    /// A spec whose JSON fails to parse must not be retried forever, and
    /// must not resurrect as a `None`-shaped hole in `names()`.
    #[test]
    fn unparsable_lazy_spec_returns_none() {
        let mut reg = Registry::default();
        reg.insert_lazy("broken", "{ this is not json");
        assert!(reg.get("broken").is_none());
        assert!(reg.get("broken").is_none());
    }

    fn unique_tmp_dir(tag: &str) -> std::path::PathBuf {
        crate::test_support::unique_temp_dir(&format!("rs-{tag}"))
    }

    /// A Fig-style spec tree on disk: `aws/ec2.json` holds the real body,
    /// reachable only through the nested registry key, while a stub elsewhere
    /// references it by forward-slash name (`loadSpec: aws/ec2`). The key must
    /// be joined with `/` on every platform — with the raw path separator it
    /// became `aws\ec2` on Windows, hoisting each nested file to the top
    /// level under its basename while leaving its stub unresolvable.
    #[test]
    fn nested_disk_specs_are_keyed_with_forward_slashes() {
        use crate::spec::model::LoadSpec;

        let root = unique_tmp_dir("walk-disk");
        let nested = root.join("aws");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            nested.join("ec2.json"),
            r#"{"name":"ec2","description":"elastic compute"}"#,
        )
        .unwrap();
        // A top-level file keeps registering normally.
        std::fs::write(root.join("top.json"), r#"{"name":"top"}"#).unwrap();

        let mut reg = Registry::default();
        reg.load_spec_dir(&root);

        // Reachable via the canonical nested key…
        let ec2 = reg.get("aws/ec2").expect("nested key must be registered");
        assert_eq!(ec2.description.as_deref(), Some("elastic compute"));

        // …and NOT hoisted into the top-level namespace under its basename.
        assert!(
            reg.get("ec2").is_none(),
            "nested spec leaked out as a first-word command"
        );
        assert_eq!(reg.get("top").expect("top-level spec").name(), "top");

        // The stub form resolves too: a subcommand carrying
        // LoadSpec::SpecPath { name: "aws/ec2" } loads the disk spec.
        let mut stub = Subcommand::new("ec2");
        stub.load_spec = Some(LoadSpec::SpecPath {
            name: "aws/ec2".into(),
        });
        let mut aws = Subcommand::new("aws");
        aws.subcommands.push(stub);
        reg.insert(aws);

        let tokens = crate::spec::parse_command("aws ec2 ");
        let resolved =
            crate::spec::resolver::resolve_with_registry(&reg, reg.get("aws").unwrap(), &tokens);
        assert_eq!(
            resolved.subcommand.description.as_deref(),
            Some("elastic compute")
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn disk_spec_cycles_stop_but_valid_symlink_paths_are_loaded() {
        use std::os::unix::fs::symlink;

        let root = unique_tmp_dir("spec-cycle");
        let specs = root.join("specs");
        let shared = root.join("shared");
        std::fs::create_dir_all(specs.join("real")).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(specs.join("real/one.json"), r#"{"names":["one"]}"#).unwrap();
        std::fs::write(shared.join("two.json"), r#"{"names":["two"]}"#).unwrap();
        symlink(".", specs.join("self")).unwrap();
        symlink("..", specs.join("real/parent")).unwrap();
        symlink(&shared, specs.join("external")).unwrap();
        symlink(&shared, specs.join("external-again")).unwrap();
        symlink("real/one.json", specs.join("linked.json")).unwrap();

        let mut reg = Registry::default();
        reg.load_spec_dir(&specs);
        assert_eq!(
            reg.names(),
            ["external-again/two", "external/two", "one", "real/one"]
        );
        for key in ["external/two", "external-again/two"] {
            assert_eq!(reg.get(key).unwrap().name(), "two");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #246: whatever order they are added in, a command's own spec wins over
    /// another spec's alias.
    #[test]
    fn an_alias_never_replaces_a_command() {
        let spec = |names: &[&str]| Subcommand {
            names: names.iter().map(|n| n.to_string()).collect(),
            description: Some(names[0].into()),
            ..Default::default()
        };
        for hub_first in [true, false] {
            let mut reg = Registry::default();
            let mut specs = vec![spec(&["hub", "git", "hb"]), spec(&["git"])];
            if !hub_first {
                specs.reverse();
            }
            specs.into_iter().for_each(|s| reg.insert(s));
            for (name, expected) in [("git", "git"), ("hub", "hub"), ("hb", "hub")] {
                let got = reg.get(name).unwrap().description.as_deref();
                assert_eq!(got, Some(expected), "{name}, hub first: {hub_first}");
            }
        }
        // Nor one of the bundled commands.
        let mut reg = Registry::new_with_options(false);
        reg.insert(spec(&["my-hub", "git"]));
        assert_ne!(
            reg.get("git").unwrap().description.as_deref(),
            Some("my-hub")
        );
    }

    /// #239: `dotnet/dotnet-test` is also called `test`, but only below
    /// `dotnet`.
    #[test]
    fn nested_specs_define_no_commands() {
        let reg = Registry::new_with_options(false);
        assert!(reg.get("dotnet/dotnet-test").is_some());
        let inner = reg.lock();
        for (alias, key) in &inner.aliases {
            assert!(!key.contains('/'), "{alias} -> {key}");
        }
    }
}
