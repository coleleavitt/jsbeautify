use oxc_ast::ast::{
    ArrayExpressionElement, ArrowFunctionBody, BindingPattern, CallExpression, Expression, ObjectPropertyKind, Program,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::GetSpan;
use oxc_syntax::symbol::SymbolId;

use super::factory_scan::{FactoryScan, first_module_id};
use super::{ChunkFormat, ChunkRegistration, ModuleFactory, merged, text};
use crate::ast_deobfuscate::turbopack::shapes::{
    FactoryGroup, Payload, Registration, chunk_list, factory_params, has_use_strict, module_id, node_entry_runtime,
    program_node_chunk, registration,
};

pub(super) struct RegistrationFinder<'s> {
    pub(super) source: &'s str,
    pub(super) scoping: &'s Scoping,
    /// `// MERGED MODULE: <ident>` comments: start offset and ident.
    pub(super) markers: &'s [(usize, String)],
    pub(super) registrations: Vec<ChunkRegistration>,
    /// The Node.js entry's runtime binding `R` and its registration's index.
    pub(super) entry: Option<(SymbolId, usize)>,
}

impl RegistrationFinder<'_> {
    fn module_factory(&self, group: &FactoryGroup<'_, '_>) -> ModuleFactory {
        let factory_span = group.factory.span();
        let (scope, has_directive, body) = match group.factory.without_parentheses() {
            Expression::FunctionExpression(func) => (
                func.scope_id.get(),
                func.body.as_ref().is_some_and(|body| has_use_strict(body)),
                func.body.as_deref(),
            ),
            Expression::ArrowFunctionExpression(arrow) => (
                arrow.scope_id.get(),
                arrow.has_use_strict_directive(),
                match &arrow.body {
                    ArrowFunctionBody::FunctionBody(body) => Some(&**body),
                    _ => None,
                },
            ),
            _ => (None, false, None),
        };
        let strict = !has_directive
            && (group.strict_wrapper || scope.is_some_and(|scope| self.scoping.scope_flags(scope).is_strict_mode()));
        let mut scan = FactoryScan {
            scoping: self.scoping,
            context: factory_params(group.factory)
                .and_then(|params| params.items.first())
                .and_then(|param| match &param.pattern {
                    BindingPattern::BindingIdentifier(id) => id.symbol_id.get(),
                    _ => None,
                }),
            exports: Vec::new(),
            hoisted: Vec::new(),
            dependencies: Vec::new(),
            externals: Vec::new(),
            reexports: Vec::new(),
            context_map: Vec::new(),
            edge_entry: None,
            async_loader: None,
            asset: None,
        };
        if scan.context.is_some() {
            scan.visit_expression(group.factory);
        }
        let merged = body
            .filter(|body| {
                let range = body.span.start as usize..body.span.end as usize;
                self.markers.iter().any(|(start, _)| range.contains(start))
            })
            .map_or_else(Vec::new, |body| {
                merged::merged_modules(
                    &body.statements,
                    body.span.start as usize,
                    self.markers,
                    self.scoping,
                    scan.context,
                )
            });
        ModuleFactory {
            ids: group.ids.clone(),
            id_literals: group.id_spans.iter().map(|&span| text(self.source, span)).collect(),
            start: factory_span.start as usize,
            end: factory_span.end as usize,
            strict,
            exports: scan.exports,
            hoisted: scan.hoisted,
            dependencies: scan.dependencies,
            externals: scan.externals,
            reexports: scan.reexports,
            context_map: scan.context_map,
            edge_entry: scan.edge_entry,
            async_loader: scan.async_loader,
            asset: scan.asset,
            merged,
        }
    }

    fn record(&mut self, format: ChunkFormat, callee: String, found: Registration<'_, '_>) {
        let mut record = ChunkRegistration {
            format,
            callee,
            script: found.script.map(|script| text(self.source, script.span())),
            other_chunks: Vec::new(),
            runtime_module_ids: Vec::new(),
            modules: Vec::new(),
        };
        match found.payload {
            Payload::Runtime(params) => {
                for prop in &params.properties {
                    let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                        continue;
                    };
                    if prop.key.is_specific_static_name("otherChunks") {
                        record.other_chunks = string_list(&prop.value);
                    } else if prop.key.is_specific_static_name("runtimeModuleIds") {
                        record.runtime_module_ids = string_list(&prop.value);
                    }
                }
            }
            Payload::Factories(groups) => {
                record.modules = groups.iter().map(|group| self.module_factory(group)).collect();
            }
        }
        self.registrations.push(record);
    }

    /// `R.c(chunk)` / `R.m(id)` on the Node.js entry's runtime binding.
    fn entry_call(&mut self, call: &CallExpression<'_>) -> bool {
        let Some((runtime, index)) = self.entry else {
            return false;
        };
        let Expression::StaticMemberExpression(member) = call.callee.without_parentheses() else {
            return false;
        };
        let Expression::Identifier(object) = &member.object else {
            return false;
        };
        if self.scoping.get_reference(object.reference_id()).symbol_id() != Some(runtime) {
            return false;
        }
        let Some(arg) = first_module_id(&call.arguments, 0) else {
            return false;
        };
        let record = &mut self.registrations[index];
        let list = match member.property.name.as_str() {
            "c" => &mut record.other_chunks,
            "m" => &mut record.runtime_module_ids,
            _ => return false,
        };
        if !list.contains(&arg) {
            list.push(arg);
        }
        true
    }
}

/// The strings or numbers of an array literal; a chunk's `{ path, … }` object
/// gives its `path`.
fn string_list(expr: &Expression<'_>) -> Vec<String> {
    let Expression::ArrayExpression(list) = expr.without_parentheses() else {
        return Vec::new();
    };
    list.elements
        .iter()
        .filter_map(ArrayExpressionElement::as_expression)
        .filter_map(|element| match element.without_parentheses() {
            Expression::ObjectExpression(chunk) => chunk.properties.iter().find_map(|prop| match prop {
                ObjectPropertyKind::ObjectProperty(p) if p.key.is_specific_static_name("path") => module_id(&p.value),
                _ => None,
            }),
            element => module_id(element),
        })
        .collect()
}

impl<'a> Visit<'a> for RegistrationFinder<'_> {
    fn visit_program(&mut self, program: &Program<'a>) {
        if let Some(found) = program_node_chunk(program) {
            self.record(ChunkFormat::Node, "module.exports".to_string(), found);
        }
        walk::walk_program(self, program);
    }

    fn visit_variable_declarator(&mut self, decl: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(id) = &decl.id
            && let Some(symbol) = id.symbol_id.get()
            && let Some(init) = &decl.init
            && node_entry_runtime(init).is_some()
            && let Expression::CallExpression(init) = init.without_parentheses()
        {
            self.entry = Some((symbol, self.registrations.len()));
            self.registrations.push(ChunkRegistration {
                format: ChunkFormat::NodeEntry,
                callee: text(self.source, init.callee.span()),
                script: init.arguments.first().map(|path| text(self.source, path.span())),
                other_chunks: Vec::new(),
                runtime_module_ids: Vec::new(),
                modules: Vec::new(),
            });
        }
        walk::walk_variable_declarator(self, decl);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(found) = registration(call) {
            self.record(ChunkFormat::Browser, text(self.source, call.callee.span()), found);
            return;
        }
        if let Some(list) = chunk_list(call) {
            self.registrations.push(ChunkRegistration {
                format: ChunkFormat::ChunkList,
                callee: text(self.source, call.callee.span()),
                script: Some(text(self.source, list.script.span())),
                other_chunks: string_list(list.chunks),
                runtime_module_ids: Vec::new(),
                modules: Vec::new(),
            });
            return;
        }
        if self.entry_call(call) {
            return;
        }
        walk::walk_call_expression(self, call);
    }
}
