use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::graph::Graph;
use crate::ParseGoal;
use crate::ast_deobfuscate::BunHelper;
use crate::ast_deobfuscate::project::facts::{FileFacts, collect_facts};

/// Whether `path` is a JavaScript file project mode deobfuscates.
#[must_use]
pub fn is_javascript(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("js" | "mjs" | "cjs"))
}

/// Where a Bun standalone executable mounts its bundled files (`/$bunfs/root/`,
/// `B:/~BUN/root/` on Windows). Its chunks import each other by these paths.
const BUN_STANDALONE_ROOTS: [&str; 2] = ["/$bunfs/root/", "B:/~BUN/root/"];

/// `specifier` relative to the Bun standalone root, if it is under it.
pub(super) fn strip_bun_root(specifier: &str) -> Option<&str> {
    BUN_STANDALONE_ROOTS
        .iter()
        .find_map(|root| specifier.strip_prefix(root))
}

/// Whether `specifier` names a file (relative or under the Bun standalone
/// root) rather than a package or a built-in module.
pub(super) fn is_file_specifier(specifier: &str) -> bool {
    specifier.starts_with('.') || strip_bun_root(specifier).is_some()
}

/// Every file under `root`, relative to it, sorted.
///
/// # Errors
/// Returns an error if a directory cannot be read.
pub fn list_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let relative = dir.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                pending.push(relative);
            } else {
                files.push(relative);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Run `work` on every item on all cores, keeping the order.
///
/// # Panics
/// Panics if `work` panics.
pub fn parallel_map<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .min(items.len().max(1));
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else { break };
                        done.push((index, work(item)));
                    }
                    done
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("project worker panicked"))
            .collect()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// One JavaScript file of the project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedFile {
    /// Path relative to the project root, with `/` separators.
    pub path: String,
    pub facts: FileFacts,
}

/// Read the facts of `files` (relative to `root`) in parallel. `goal` gives
/// each file's parse goal; `keep_fn_names` is the option the files will be
/// deobfuscated with.
///
/// # Errors
/// Returns an error if a file cannot be read. A file that is not UTF-8 is
/// read as Latin-1 ([`crate::source_text`]).
pub fn index_project(
    root: &Path,
    files: &[PathBuf],
    goal: impl Fn(&Path) -> ParseGoal + Sync,
    isolated: bool,
    keep_fn_names: bool,
) -> std::io::Result<Vec<IndexedFile>> {
    let sources: Vec<(PathBuf, String)> = files
        .iter()
        .map(|file| Ok((file.clone(), crate::source_text::read(&root.join(file))?)))
        .collect::<std::io::Result<_>>()?;
    let source_types = parallel_map(&sources, |(path, code)| goal(path).resolve(code, isolated));
    let no_helpers = FxHashMap::default();
    let mut indexed: Vec<IndexedFile> = parallel_map(
        &sources.iter().zip(&source_types).collect::<Vec<_>>(),
        |&((path, code), &source_type)| IndexedFile {
            path: slash_path(path),
            facts: collect_facts(code, source_type, &no_helpers, keep_fn_names),
        },
    );
    // A chunk that calls an imported `__export` names its exports only once
    // the helper is known: read those chunks again with their imported helpers.
    let graph = Graph::new(&indexed);
    let import_helpers: Vec<FxHashMap<(String, String), BunHelper>> =
        (0..indexed.len()).map(|file| graph.imported_helpers(file)).collect();
    let again: Vec<usize> = (0..indexed.len())
        .filter(|&file| !import_helpers[file].is_empty())
        .collect();
    let reread = parallel_map(&again, |&file| {
        collect_facts(
            &sources[file].1,
            source_types[file],
            &import_helpers[file],
            keep_fn_names,
        )
    });
    for (file, facts) in again.into_iter().zip(reread) {
        indexed[file].facts = facts;
    }
    Ok(indexed)
}

fn slash_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
