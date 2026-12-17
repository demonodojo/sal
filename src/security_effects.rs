//! Conservative call graph and transitive security effects for transformed SAL.
use crate::ast::{Expr, Item};
use crate::capabilities::CapabilitySet;
use crate::modules::ModuleGraph;
use crate::security_scopes::ScopedSet;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default)]
pub struct FunctionEffects {
    pub direct: CapabilitySet,
    pub total: CapabilitySet,
    pub direct_requests: ScopedSet,
    pub total_requests: ScopedSet,
    pub calls: BTreeSet<String>,
    pub unresolved: BTreeSet<String>,
}

/// Runtime name collisions are deliberately classified as sensitive even if
/// a user function exists: the type checker gives some builtins precedence.
pub fn infer_security_effects(graph: &ModuleGraph) -> BTreeMap<String, FunctionEffects> {
    let names: BTreeSet<String> = graph.order.iter().flat_map(|m| m.program.items.iter())
        .filter_map(|item| match item { Item::Fn(f) => Some(f.name.clone()), _ => None }).collect();
    let constructors: BTreeSet<String> = graph.order.iter().flat_map(|m| m.program.items.iter())
        .filter_map(|item| match item { Item::Struct(s) => Some(s.name.clone()), _ => None }).collect();
    let mut effects = BTreeMap::new();
    for m in &graph.order {
        for item in &m.program.items {
            let Item::Fn(f) = item else { continue };
            let mut effect = FunctionEffects { direct: crate::security_scan::function_capabilities(f), ..Default::default() };
            let mut body = f.body.clone();
            crate::specialize::walk_block(&mut body, &mut |e| {
                if let Expr::Call { func, .. } = e {
                    match func.as_ref() {
                        Expr::Ident { name, .. } => {
                            if names.contains(name) { effect.calls.insert(name.clone()); }
                            if !names.contains(name)
                                && crate::security_intrinsics::known_builtin_capabilities(name).is_none()
                                && !constructors.contains(name) {
                                effect.unresolved.insert(name.clone());
                            }
                        }
                        _ => { effect.unresolved.insert("indirect call".into()); }
                    }
                }
            }, &mut |_| {});
            effect.direct_requests = crate::security_scan::function_requests(f);
            effect.total_requests = effect.direct_requests.clone();
            effect.total = effect.direct;
            effects.insert(f.name.clone(), effect);
        }
    }
    propagate(&mut effects);
    effects
}

/// Derive call edges from the actual inference branches. Direct resource
/// requests still use the conservative scanner (including function values).
/// Never interpret an unknown runtime builtin as pure.
pub(crate) fn resolved_security_effects(graph: &ModuleGraph, target: crate::target::Target)
    -> Result<BTreeMap<String, FunctionEffects>, Vec<crate::diag::Diagnostic>>
{
    use crate::security_resolution::{capture, Callee};
    use crate::diag::{Diagnostic, ErrorCode};
    let mut effects = BTreeMap::new();
    for module in &graph.order {
        for item in &module.program.items {
            let Item::Fn(f) = item else { continue };
            let direct = crate::security_scan::function_capabilities(f);
            let direct_requests = crate::security_scan::function_requests(f);
            let effect = FunctionEffects {
                direct, total: direct, total_requests: direct_requests.clone(),
                direct_requests, ..Default::default()
            };
            if effects.insert(f.name.clone(), effect).is_some() {
                return Err(vec![Diagnostic::new(ErrorCode::EEffect,
                    format!("duplicate security function identity: {}", f.name), f.span)]);
            }
        }
    }
    for module in &graph.order {
        let (inferred, calls) = capture(|| crate::modules::infer_module(module, graph, target));
        inferred?;
        for call in calls {
            let known_user = match &call.callee {
                Callee::User(name) => effects.contains_key(name),
                _ => false,
            };
            let effect = effects.get_mut(&call.owner).ok_or_else(|| vec![
                Diagnostic::new(ErrorCode::EEffect, "call has no verified function owner", call.span)
            ])?;
            match call.callee {
                Callee::User(name) if known_user => { effect.calls.insert(name); }
                Callee::Builtin(name) => {
                    // Inference can synthesize calls not present in the scanned
                    // AST. Include their exact requests independently.
                    match call.requests {
                        Some(requests) => for request in requests.iter() {
                            effect.direct.insert(request.capability());
                            effect.total.insert(request.capability());
                            effect.direct_requests.insert(request.clone());
                            effect.total_requests.insert(request.clone());
                        },
                        None => { effect.unresolved.insert(format!("unclassified builtin {name}")); }
                    }
                }
                Callee::Constructor(_) => {}
                other => { effect.unresolved.insert(format!("{other:?}")); }
            }
        }
    }
    propagate(&mut effects);
    Ok(effects)
}

fn propagate(effects: &mut BTreeMap<String, FunctionEffects>) {
    loop {
        let previous = effects.clone();
        let mut changed = false;
        for effect in effects.values_mut() {
            for callee in &effect.calls {
                if let Some(other) = previous.get(callee) {
                    let union = effect.total.union(other.total);
                    changed |= union != effect.total;
                    effect.total = union;
                    for request in other.total_requests.iter() {
                        changed |= effect.total_requests.insert(request.clone());
                    }
                    let old_len = effect.unresolved.len();
                    effect.unresolved.extend(other.unresolved.iter().cloned());
                    changed |= old_len != effect.unresolved.len();
                }
            }
        }
        if !changed { break; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::Capability;
    #[test]
    fn resolved_method_propagates_security_effect_to_its_caller() {
        use crate::modules::LoadedModule;
        let path = std::path::PathBuf::from("main.sal");
        let mut program = crate::parser::parse("struct Clock\n    marker: Int\nstatic Clock.sample() -> Int\n    now_ns()\nfn main() -> Int\n    Clock.sample()\n").unwrap();
        crate::methods::desugar_method_defs(&mut program).unwrap();
        let graph = ModuleGraph {
            root: path.clone(), project_root: ".".into(),
            order: vec![LoadedModule { path, program, has_methods: true }],
        };
        let effects = resolved_security_effects(&graph, crate::target::Target::Linux).unwrap();
        assert!(effects["main"].calls.contains("Clock__sample"));
        assert!(!effects["main"].direct.contains(Capability::Clock));
        assert!(effects["main"].total.contains(Capability::Clock));
        assert!(effects["main"].unresolved.is_empty());
    }

    #[test]
    fn unresolved_callback_is_never_an_empty_effect() {
        use crate::modules::LoadedModule;
        let path = std::path::PathBuf::from("main.sal");
        let program = crate::parser::parse("fn apply(cb: fn(Int) -> Int, x: Int) -> Int\n    cb(x)\n").unwrap();
        let graph = ModuleGraph {
            root: path.clone(), project_root: ".".into(),
            order: vec![LoadedModule { path, program, has_methods: false }],
        };
        let effects = resolved_security_effects(&graph, crate::target::Target::Linux).unwrap();
        assert!(effects["apply"].unresolved.iter().any(|name| name.contains("Callback")));
        assert!(effects["apply"].calls.is_empty());
    }

    #[test]
    fn inferred_builtin_requests_preserve_literal_scope() {
        use crate::security_scopes::ScopedCapability;
        use crate::modules::LoadedModule;
        let path = std::path::PathBuf::from("main.sal");
        let program = crate::parser::parse("fn helper() -> String ! io, alloc\n    read_file(\"/data/a\")\nfn main() -> String ! io, alloc\n    helper()\n").unwrap();
        let graph = ModuleGraph {
            root: path.clone(), project_root: ".".into(),
            order: vec![LoadedModule { path, program, has_methods: false }],
        };
        let effects = resolved_security_effects(&graph, crate::target::Target::Linux).unwrap();
        let exact = ScopedCapability::path(Capability::FsRead, "/data/a").unwrap();
        assert!(effects["helper"].direct_requests.covers(&exact));
        assert!(effects["main"].total_requests.covers(&exact));
        assert!(!effects["main"].total_requests.covers(&ScopedCapability::unrestricted(Capability::FsRead)));
        assert!(effects["main"].unresolved.is_empty());
    }
    #[test]
    fn scoped_effects_propagate_without_widening() {
        use crate::security_scopes::ScopedCapability;
        let request = ScopedCapability::path(Capability::FsRead, "/data/a").unwrap();
        let mut direct = ScopedSet::default();
        direct.insert(request.clone());
        let mut effects = BTreeMap::from([
            ("a".into(), FunctionEffects { calls: BTreeSet::from(["b".into()]), ..Default::default() }),
            ("b".into(), FunctionEffects { calls: BTreeSet::from(["a".into()]), direct_requests: direct.clone(), total_requests: direct, ..Default::default() }),
        ]);
        propagate(&mut effects);
        assert!(effects["a"].total_requests.covers(&request));
        assert!(!effects["a"].total_requests.covers(&ScopedCapability::unrestricted(Capability::FsRead)));
        assert!(!effects["a"].total_requests.covers(&ScopedCapability::path(Capability::FsRead, "/data/b").unwrap()));
    }
    #[test]
    fn recursive_calls_reach_fixed_point() {
        let fs: CapabilitySet = [Capability::FsRead].into_iter().collect();
        let mut effects = BTreeMap::from([
            ("a".into(), FunctionEffects { calls: BTreeSet::from(["b".into()]), ..Default::default() }),
            ("b".into(), FunctionEffects { calls: BTreeSet::from(["a".into()]), direct: fs, total: fs, unresolved: BTreeSet::from(["unknown".into()]), ..Default::default() }),
        ]);
        propagate(&mut effects);
        assert!(effects["a"].total.contains(Capability::FsRead));
        assert!(effects["a"].unresolved.contains("unknown"));
    }
}

pub fn verify_effects(
    graph: &ModuleGraph,
    provenance: &crate::security_provenance::Provenance,
    declarations: &BTreeMap<std::path::PathBuf, crate::security_scopes::ScopedSet>,
) -> Result<(), Vec<crate::diag::Diagnostic>> {
    use crate::diag::{Diagnostic, ErrorCode};
    let effects = resolved_security_effects(graph, crate::target::Target::Linux)?;
    let mut errors = Vec::new();
    for (symbol, effect) in effects {
        for name in &effect.unresolved {
            errors.push(Diagnostic::new(ErrorCode::EEffect,
                format!("{symbol}: unresolved security effect: {name}"), Default::default()));
        }
        for request in effect.total_requests.iter() {
            // Inference can discover operations absent from the source
            // inventory. Their native isolation requirement is independent
            // of whether the owner declared the capability.
            if let Err(message) = crate::security_boundary::check_native_boundary(request.capability()) {
                errors.push(Diagnostic::new(ErrorCode::EEffect,
                    format!("{symbol}: {message}"), Default::default()));
            }
            if let Err(message) = provenance.authorize(&symbol, request, declarations) {
                errors.push(Diagnostic::new(ErrorCode::EEffect, message, Default::default()));
            }
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}
