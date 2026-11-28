use oxc_ast::ast::{Argument, AssignmentExpression, CallExpression, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_syntax::symbol::SymbolId;

use super::{AsyncLoaderModule, HoistedModule, Reexport};
use crate::ast_deobfuscate::turbopack::shapes::{
    ReexportSource, asset_path, async_loader, context_map, edge_entry, esm_bindings, module_id, reexport_groups,
};

/// Reads the `__turbopack_context__` calls of one factory.
pub(super) struct FactoryScan<'s> {
    pub(super) scoping: &'s Scoping,
    pub(super) context: Option<SymbolId>,
    pub(super) exports: Vec<String>,
    pub(super) hoisted: Vec<HoistedModule>,
    pub(super) dependencies: Vec<String>,
    pub(super) externals: Vec<String>,
    pub(super) reexports: Vec<Reexport>,
    pub(super) context_map: Vec<(String, String)>,
    pub(super) edge_entry: Option<String>,
    pub(super) async_loader: Option<AsyncLoaderModule>,
    pub(super) asset: Option<String>,
}

impl FactoryScan<'_> {
    fn depend_on(&mut self, id: String) {
        if !self.dependencies.contains(&id) {
            self.dependencies.push(id);
        }
    }

    fn context_member<'b>(&self, callee: &'b Expression<'_>) -> Option<&'b str> {
        let Expression::StaticMemberExpression(member) = callee.without_parentheses() else {
            return None;
        };
        let Expression::Identifier(object) = member.object.without_parentheses() else {
            return None;
        };
        let symbol = self.scoping.get_reference(object.reference_id()).symbol_id();
        (symbol.is_some() && symbol == self.context).then_some(member.property.name.as_str())
    }
}

pub(super) fn first_module_id(args: &[Argument<'_>], index: usize) -> Option<String> {
    args.get(index)?.as_expression().and_then(module_id)
}

impl<'a> Visit<'a> for FactoryScan<'_> {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        match self.context_member(&call.callee) {
            Some("s") => {
                if let Some(Argument::ArrayExpression(list)) = call.arguments.first() {
                    let names: Vec<String> = esm_bindings(list)
                        .into_iter()
                        .map(|(name, _)| name.to_string())
                        .collect();
                    match first_module_id(&call.arguments, 1) {
                        Some(id) => self.hoisted.push(HoistedModule { id, exports: names }),
                        None => self.exports.extend(names),
                    }
                }
            }
            Some("S") => {
                if let Some(Argument::ArrayExpression(list)) = call.arguments.first()
                    && let Some(groups) = reexport_groups(list)
                {
                    let mut names = Vec::new();
                    for group in groups {
                        let from = match group.source {
                            ReexportSource::Module(id) => {
                                self.depend_on(id.clone());
                                Some(id)
                            }
                            ReexportSource::Namespace(_) => None,
                        };
                        names.extend(group.pairs.iter().map(|(exported, _)| exported.clone()));
                        self.reexports.push(Reexport {
                            from,
                            names: group.pairs,
                        });
                    }
                    match first_module_id(&call.arguments, 1) {
                        Some(id) => self.hoisted.push(HoistedModule { id, exports: names }),
                        None => self.exports.extend(names),
                    }
                }
            }
            Some("i" | "r" | "A") => {
                if let Some(id) = first_module_id(&call.arguments, 0) {
                    self.depend_on(id);
                }
            }
            Some("v") if !matches!(call.arguments.first(), Some(Argument::ObjectExpression(_))) => {
                let value = call.arguments.first().and_then(Argument::as_expression);
                if let Some(loader) = value.and_then(async_loader) {
                    self.async_loader = Some(AsyncLoaderModule {
                        module: loader.module,
                        chunks: loader.chunks,
                    });
                } else if let Some(path) = value.and_then(asset_path) {
                    self.asset = Some(path.to_string());
                }
            }
            Some("q") => {
                if let [Argument::StringLiteral(path)] = call.arguments.as_slice()
                    && let Some(path) = path.value.as_str()
                {
                    self.asset = Some(path.to_string());
                }
            }
            Some("v" | "f") => {
                if let Some(Argument::ObjectExpression(map)) = call.arguments.first()
                    && let Some(entries) = context_map(map)
                {
                    for (_, id) in &entries {
                        self.depend_on(id.clone());
                    }
                    self.context_map.extend(entries);
                }
            }
            Some("x" | "y") => {
                if let Some(Argument::StringLiteral(request)) = call.arguments.first()
                    && let Some(request) = request.value.as_str()
                    && !self.externals.iter().any(|e| e == request)
                {
                    self.externals.push(request.to_string());
                }
            }
            _ => {}
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_assignment_expression(&mut self, assign: &AssignmentExpression<'a>) {
        if let Some((name, _)) = edge_entry(assign) {
            self.edge_entry = Some(name.into_owned());
        }
        walk::walk_assignment_expression(self, assign);
    }
}
