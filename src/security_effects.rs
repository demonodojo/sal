//! Conservative call graph and transitive security effects for transformed SAL.
use crate::ast::{Expr, Item};
use crate::capabilities::CapabilitySet;
use crate::modules::ModuleGraph;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default)]
pub struct FunctionEffects {
    pub direct: CapabilitySet,
    pub total: CapabilitySet,
    pub calls: BTreeSet<String>,
    pub unresolved: BTreeSet<String>,
}

/// Runtime name collisions are deliberately classified as sensitive even if
/// a user function exists: the type checker gives some builtins precedence.
pub fn infer_security_effects(graph: &ModuleGraph) -> BTreeMap<String, FunctionEffects> {
    let names: BTreeSet<String> = graph.order.iter().flat_map(|m| m.program.items.iter())
        .filter_map(|item| match item { Item::Fn(f) => Some(f.name.clone()), _ => None }).collect();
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
                            if crate::infer::is_runtime_builtin(name)
                                && crate::security_intrinsics::known_builtin_capabilities(name).is_none() {
                                effect.unresolved.insert(name.clone());
                            }
                        }
                        _ => { effect.unresolved.insert("indirect call".into()); }
                    }
                }
            }, &mut |_| {});
            effect.total = effect.direct;
            effects.insert(f.name.clone(), effect);
        }
    }
    propagate(&mut effects);
    effects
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
    fn recursive_calls_reach_fixed_point() {
        let fs: CapabilitySet = [Capability::FsRead].into_iter().collect();
        let mut effects = BTreeMap::from([
            ("a".into(), FunctionEffects { calls: BTreeSet::from(["b".into()]), ..Default::default() }),
            ("b".into(), FunctionEffects { calls: BTreeSet::from(["a".into()]), direct: fs, total: fs, unresolved: BTreeSet::from(["unknown".into()]) }),
        ]);
        propagate(&mut effects);
        assert!(effects["a"].total.contains(Capability::FsRead));
        assert!(effects["a"].unresolved.contains("unknown"));
    }
}
