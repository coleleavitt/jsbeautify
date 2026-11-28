use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::files::{IndexedFile, parallel_map};
use super::graph::Graph;
use crate::ParseGoal;
use crate::ast_deobfuscate::project::facts::{FileFacts, ImportKind, collect_links};

/// What [`check_links`] found in the deobfuscated files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkReport {
    /// Files whose export names differ from the input's.
    pub changed_exports: Vec<String>,
    /// Named imports checked against their target's exports.
    pub imports_checked: usize,
    /// `file: import name from source` whose target lacks the export.
    pub broken_imports: Vec<String>,
    /// Imports whose local name equals the name of the binding it links.
    pub consistent_names: usize,
    /// Imports whose local name differs from the linked binding's name
    /// (a `$N` collision suffix, or a binding no file could name).
    pub inconsistent_names: usize,
    /// The first of them: `file: local = source#export (local there)`.
    pub inconsistent_samples: Vec<String>,
}

/// Check the deobfuscated `outputs` (same order as `inputs`): export names
/// unchanged, every named import resolves to an export of its target, and
/// linked bindings carry one name.
#[must_use]
pub fn check_links(
    inputs: &[IndexedFile],
    outputs: &[(String, String)],
    goal: impl Fn(&Path) -> ParseGoal + Sync,
) -> LinkReport {
    let after: Vec<IndexedFile> = parallel_map(outputs, |(path, code)| IndexedFile {
        path: path.clone(),
        facts: collect_links(code, goal(Path::new(path)).resolve(code, false)),
    });
    let graph = Graph::new(&after);
    let mut report = LinkReport::default();
    for (file, (before, now)) in inputs.iter().zip(&after).enumerate() {
        let names = |facts: &FileFacts| -> BTreeSet<String> {
            facts
                .exports
                .iter()
                .map(|e| e.exported.clone())
                .chain(facts.imports.iter().filter_map(|i| match &i.kind {
                    ImportKind::ReExport { exported, .. } => Some(exported.clone()),
                    ImportKind::ReExportAll { exported } => {
                        Some(exported.clone().unwrap_or_else(|| format!("* from {}", i.source)))
                    }
                    _ => None,
                }))
                .collect()
        };
        if names(&before.facts) != names(&now.facts) {
            report.changed_exports.push(now.path.clone());
        }
        for import in &now.facts.imports {
            let ImportKind::Named { imported, local } = &import.kind else {
                continue;
            };
            let Some(target) = graph.resolve(file, &import.source) else {
                continue;
            };
            report.imports_checked += 1;
            if !graph.has_export(target, imported, 0) {
                report
                    .broken_imports
                    .push(format!("{}: {imported} from {}", now.path, import.source));
                continue;
            }
            match graph.resolve_export(target, imported, 0) {
                Some(origin) if origin.local == *local => report.consistent_names += 1,
                Some(origin) => {
                    report.inconsistent_names += 1;
                    if report.inconsistent_samples.len() < 50 {
                        report.inconsistent_samples.push(format!(
                            "{}: {local} = {}#{imported} ({})",
                            now.path, import.source, origin.local
                        ));
                    }
                }
                None => {}
            }
        }
    }
    report
}
