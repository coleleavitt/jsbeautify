//! Project mode (`jsbeautify -d --project <dir> -o <outdir>`): deobfuscate the
//! files of one code-split build together.
//!
//! 1. [`index_project`] reads every JavaScript file in parallel and collects
//!    its [`FileFacts`]: ES module links between chunks, the runtime helpers
//!    each chunk defines, the names the single-file pipeline would give its
//!    exported locals, and Turbopack / webpack module ids.
//! 2. [`plan_project`] resolves every `import { a as e } from "./chunk.js"`
//!    (relative to the importing file or under a Bun standalone
//!    executable's root, through re-exports) to the binding it
//!    links and gives that binding one name in every file: its own name when
//!    `--keep-fn-names` keeps it (a function's `.name`), the runtime helper it
//!    is, the name its own file gives it, its real export name, or else
//!    `<chunk>_<export>`; in a file named only by a content hash, the shape
//!    of its declaration (`fn_1a2b3c4d`), which stays the same across builds
//!    while the code does. Two bindings one file sees never
//!    share a name. Exports nobody in the project imports are the public
//!    surface: their short names are names, while the one- to three-character
//!    names chunks use only to reach each other are not. In a file named only
//!    by a content hash every short name is minified, public or not, so its
//!    bindings take their shape names. Mangled Turbopack
//!    keys are named by the `esmReexport` lists of every chunk.
//! 3. Each file is deobfuscated by the normal pipeline with its
//!    [`ProjectSeeds`] (see [`crate::ast_deobfuscate::project`]). Import and
//!    export names never change, so links between chunks stay valid.
//! 4. [`check_links`] re-reads the outputs: every export name is kept, every
//!    import resolves to an export of its target, and linked bindings carry
//!    the same name on both ends.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::path::Path;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::ParseGoal;
use crate::ast_deobfuscate::default_export::is_minified;
#[cfg(test)]
use crate::ast_deobfuscate::project::facts::collect_facts;
pub use crate::ast_deobfuscate::project::facts::{ExportFact, FileFacts, ImportFact, ImportKind, LocalName};
pub use crate::ast_deobfuscate::project::{ExportSeed, ImportSeed, ProjectSeeds, TurbopackReexport};

mod files;
mod graph;
mod links;

use files::is_file_specifier;
pub use files::{IndexedFile, index_project, is_javascript, list_files, parallel_map};
use graph::Graph;
#[cfg(test)]
use graph::file_ident;
pub use links::{LinkReport, check_links};

/// Where a name for a linked binding came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameSource {
    /// The runtime helper the binding is.
    Helper,
    /// Its `__export` name, class name or default-export name.
    Collector,
    /// Its own unminified name.
    Local,
    /// Its own name, which `--keep-fn-names` keeps (it is a `.name`).
    Kept,
    /// Its export name.
    ExportName,
    /// `<chunk>_<export>`, or the shape of its declaration (`fn_1a2b3c4d`).
    Synthetic,
}

/// Counts for the project index.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanStats {
    pub files: usize,
    pub modules: usize,
    pub scripts: usize,
    pub commonjs: usize,
    /// `import { … }` bindings and `export { … } from` re-exports.
    pub named_imports: usize,
    /// Of those, the ones whose target file and binding were found.
    pub resolved_imports: usize,
    /// Relative module specifiers no project file matches.
    pub unresolved_specifiers: BTreeSet<String>,
    /// Files that define runtime helpers.
    pub helper_files: usize,
    /// Import bindings identified as runtime helpers of another chunk.
    pub imported_helpers: usize,
    /// Import bindings named by the plan, by where the name came from.
    pub imports_named: BTreeMap<NameSource, usize>,
    /// Minified exported locals named by the plan, by where the name came from.
    pub exports_named: BTreeMap<NameSource, usize>,
    /// Exports no project file can read (the public surface).
    pub public_exports: usize,
    /// Exports other chunks read.
    pub internal_exports: usize,
    pub turbopack_files: usize,
    pub turbopack_mangled_exports: usize,
    /// Mangled keys an `esmReexport` in the same chunk names.
    pub turbopack_named_in_file: usize,
    /// Mangled keys only another chunk's `esmReexport` names.
    pub turbopack_named_cross_file: usize,
    /// `(module, key)` read under two names, left unnamed.
    pub turbopack_conflicting_keys: usize,
    /// Turbopack module ids registered by more than one chunk.
    pub turbopack_shared_modules: usize,
    pub webpack_files: usize,
    pub webpack_modules: usize,
}

/// The naming plan: one [`ProjectSeeds`] per indexed file, in order.
pub struct ProjectPlan {
    pub seeds: Vec<ProjectSeeds>,
    pub stats: PlanStats,
}

/// Build the project naming plan of `files`.
#[must_use]
pub fn plan_project(files: &[IndexedFile]) -> ProjectPlan {
    let graph = Graph::new(files);
    let names = graph.export_local_names();
    let mut stats = PlanStats {
        files: files.len(),
        ..PlanStats::default()
    };
    let mut seeds = vec![ProjectSeeds::default(); files.len()];
    for (file, indexed) in files.iter().enumerate() {
        let facts = &indexed.facts;
        match facts.source_type.as_str() {
            "module" => stats.modules += 1,
            "commonjs" => stats.commonjs += 1,
            _ => stats.scripts += 1,
        }
        stats.helper_files += usize::from(!facts.helpers.is_empty());
        for import in &facts.imports {
            let (imported, local) = match &import.kind {
                ImportKind::Named { imported, local } => (imported, Some(local)),
                ImportKind::ReExport { imported, .. } => (imported, None),
                ImportKind::Namespace { .. }
                | ImportKind::SideEffect
                | ImportKind::Dynamic
                | ImportKind::ReExportAll { .. } => {
                    if is_file_specifier(&import.source) && graph.resolve(file, &import.source).is_none() {
                        stats
                            .unresolved_specifiers
                            .insert(format!("{}: {}", indexed.path, import.source));
                    }
                    continue;
                }
            };
            stats.named_imports += 1;
            let Some(target) = graph.resolve(file, &import.source) else {
                if is_file_specifier(&import.source) {
                    stats
                        .unresolved_specifiers
                        .insert(format!("{}: {}", indexed.path, import.source));
                }
                continue;
            };
            let Some(origin) = graph.resolve_export(target, imported, 0) else {
                continue;
            };
            stats.resolved_imports += 1;
            let Some(local) = local else { continue };
            let helper = graph.local_name(&origin).and_then(|info| info.helper.clone());
            let unminified = (!is_minified(&origin.local)).then(|| (origin.local.clone(), NameSource::Local));
            let name = names[origin.file]
                .get(&origin.local)
                .or(unminified.as_ref())
                // A kept name the importer already uses is still seeded, so
                // its later renames keep it.
                .filter(|(name, source)| is_minified(local) && (name != local || *source == NameSource::Kept));
            stats.imported_helpers += usize::from(helper.is_some());
            if let Some((_, source)) = name {
                *stats.imports_named.entry(*source).or_default() += 1;
            }
            if name.is_some() || helper.is_some() {
                seeds[file].imports.push(ImportSeed {
                    source: import.source.clone(),
                    imported: imported.clone(),
                    name: name.map(|(name, _)| name.clone()),
                    helper,
                });
            }
        }
        for export in &facts.exports {
            if graph.is_public(file, &export.exported) {
                stats.public_exports += 1;
            } else {
                stats.internal_exports += 1;
            }
            if let Some((name, source)) = names[file].get(&export.local)
                && *name != export.local
            {
                *stats.exports_named.entry(*source).or_default() += 1;
                seeds[file].exports.push(ExportSeed {
                    exported: export.exported.clone(),
                    name: name.clone(),
                });
            }
        }
    }
    plan_turbopack(files, &mut seeds, &mut stats);
    for indexed in files {
        stats.webpack_files += usize::from(!indexed.facts.webpack_modules.is_empty());
        stats.webpack_modules += indexed.facts.webpack_modules.len();
    }
    ProjectPlan { seeds, stats }
}

/// Name mangled Turbopack export keys through every chunk's `esmReexport`
/// lists: one name per `(module id, key)` in the whole project.
fn plan_turbopack(files: &[IndexedFile], seeds: &mut [ProjectSeeds], stats: &mut PlanStats) {
    let mut names: BTreeMap<(&str, &str), Option<&str>> = BTreeMap::new();
    let mut registered: FxHashMap<&str, usize> = FxHashMap::default();
    for facts in files.iter().filter_map(|f| f.facts.turbopack.as_ref()) {
        stats.turbopack_files += 1;
        for id in &facts.module_ids {
            *registered.entry(id.as_str()).or_default() += 1;
        }
        for reexport in &facts.reexports {
            let name = reexport.name.as_deref();
            names
                .entry((reexport.module.as_str(), reexport.key.as_str()))
                .and_modify(|known| {
                    if *known != name {
                        *known = None;
                    }
                })
                .or_insert(name);
        }
    }
    stats.turbopack_conflicting_keys = names.values().filter(|name| name.is_none()).count();
    stats.turbopack_shared_modules = registered.values().filter(|&&count| count > 1).count();
    for (file, indexed) in files.iter().enumerate() {
        let Some(facts) = &indexed.facts.turbopack else {
            continue;
        };
        let own: FxHashSet<(&str, &str)> = facts
            .reexports
            .iter()
            .filter(|r| r.name.is_some())
            .map(|r| (r.module.as_str(), r.key.as_str()))
            .collect();
        let mut seeded = FxHashSet::default();
        for mangled in &facts.mangled_exports {
            stats.turbopack_mangled_exports += 1;
            if mangled
                .modules
                .iter()
                .any(|m| own.contains(&(m.as_str(), mangled.key.as_str())))
            {
                stats.turbopack_named_in_file += 1;
                continue;
            }
            let Some((module, name)) = mangled
                .modules
                .iter()
                .find_map(|module| Some((module, (*names.get(&(module.as_str(), mangled.key.as_str()))?)?)))
            else {
                continue;
            };
            stats.turbopack_named_cross_file += 1;
            if seeded.insert((module.as_str(), mangled.key.as_str())) {
                seeds[file].turbopack_reexports.push(TurbopackReexport {
                    module: module.clone(),
                    key: mangled.key.clone(),
                    name: name.to_string(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests;
