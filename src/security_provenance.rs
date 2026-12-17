//! Compiler-owned provenance primitives. Never infer authority from a generated
//! symbol's spelling or from the module in which a specialization is emitted.
use std::collections::BTreeMap;
use std::path::PathBuf;
use crate::security_scopes::{ScopedCapability, ScopedSet};

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FunctionOrigin {
    pub module: PathBuf,
    pub original_symbol: String,
}

#[derive(Default)]
pub struct Provenance {
    origins: BTreeMap<String, FunctionOrigin>,
    ambiguous: std::collections::BTreeSet<String>,
}

impl Provenance {
    pub fn register(&mut self, symbol: &str, origin: FunctionOrigin) -> Result<(), String> {
        if self.origins.contains_key(symbol) || self.ambiguous.contains(symbol) {
            // A conflicting registration must poison the identity even if a
            // caller later ignores the error. Never retain the first grant.
            self.invalidate(symbol);
            return Err(format!("duplicate provenance for {symbol}"));
        }
        self.origins.insert(symbol.to_owned(), origin);
        Ok(())
    }

    pub(crate) fn register_observed(&mut self, symbol: &str, origin: FunctionOrigin) {
        if self.register(symbol, origin).is_err() {
            self.origins.remove(symbol);
            self.ambiguous.insert(symbol.to_owned());
        }
    }

    pub(crate) fn invalidate(&mut self, symbol: &str) {
        self.origins.remove(symbol);
        self.ambiguous.insert(symbol.to_owned());
    }

    pub(crate) fn derive_observed(&mut self, original: &str, generated: &str) {
        match self.origin(original).cloned() {
            Ok(origin) => self.register_observed(generated, origin),
            Err(_) => {
                self.origins.remove(generated);
                self.ambiguous.insert(generated.to_owned());
            }
        }
    }

    /// Inlined definitions may share module-level authority only when every
    /// contributor has known provenance and the same canonical module.
    pub(crate) fn derive_composite(&mut self, contributors: &[String], generated: &str) {
        let origin = contributors.first().and_then(|name| self.origin(name).ok()).cloned();
        if let Some(origin) = origin {
            if contributors.iter().all(|name| self.origin(name).is_ok_and(|o| o.module == origin.module)) {
                self.register_observed(generated, origin);
                return;
            }
        }
        self.invalidate(generated);
    }

    pub fn fingerprint(&self) -> Result<String, String> {
        use sha2::{Digest, Sha256};
        let bytes = serde_json::to_vec(&(&self.origins, &self.ambiguous)).map_err(|e| e.to_string())?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    pub fn origin(&self, symbol: &str) -> Result<&FunctionOrigin, String> {
        self.origins.get(symbol).ok_or_else(|| format!("unknown provenance for {symbol}"))
    }

    /// The caller of a generic or protocol body is not its owner.
    pub fn derive(&mut self, original: &str, generated: &str) -> Result<(), String> {
        let origin = self.origin(original)?.clone();
        self.register(generated, origin)
    }

    pub fn rename(&mut self, old: &str, new: &str) -> Result<(), String> {
        if old == new { return self.origin(old).map(|_| ()); }
        self.derive(old, new)?;
        self.origins.remove(old);
        Ok(())
    }

    /// Resolve a resource guard through compiler-owned provenance, never
    /// through the caller's module or a module name supplied by SAL code.
    /// The declarations must have passed independent owner-policy checks.
    pub(crate) fn resource_guard<'a>(&self, symbol: &str,
        declarations: &'a BTreeMap<PathBuf, ScopedSet>)
        -> Result<crate::security_resources::ResourceGuard<'a>, String>
    {
        let origin = self.origin(symbol)?;
        let grant = declarations.get(&origin.module)
            .ok_or_else(|| format!("no validated declaration for {}", origin.module.display()))?;
        Ok(crate::security_resources::ResourceGuard::new(grant))
    }

    pub fn authorize(&self, symbol: &str, request: &ScopedCapability,
        grants: &BTreeMap<PathBuf, ScopedSet>) -> Result<(), String>
    {
        let origin = self.origin(symbol)?;
        if grants.get(&origin.module).is_some_and(|grant| grant.covers(request)) {
            Ok(())
        } else {
            Err(format!("{}: {} denied for {}", origin.module.display(), request, symbol))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::Capability;
    #[test]
    fn composite_callback_requires_every_contributor_to_have_same_module() {
        let mut p = Provenance::default();
        for (symbol, module) in [("outer", "app.sal"), ("inner", "app.sal"), ("foreign", "lib.sal")] {
            p.register(symbol, FunctionOrigin { module: module.into(), original_symbol: symbol.into() }).unwrap();
        }
        p.derive_composite(&["outer".into(), "inner".into()], "copy");
        assert_eq!(p.origin("copy").unwrap().module, PathBuf::from("app.sal"));
        for (symbol, contributors) in [
            ("mixed", vec!["outer".into(), "foreign".into()]),
            ("unknown", vec!["outer".into(), "missing".into()]),
            ("empty", vec![]),
        ] {
            p.derive_composite(&contributors, symbol);
            assert!(p.origin(symbol).is_err());
        }
    }

    #[test]
    fn mixed_or_ambiguous_origins_never_authorize() {
        let mut p = Provenance::default();
        let original = FunctionOrigin { module: "a.sal".into(), original_symbol: "f".into() };
        p.register_observed("f", original.clone());
        p.register_observed("f", original.clone());
        assert!(p.origin("f").is_err());
        p.derive_observed("f", "copy");
        assert!(p.origin("copy").is_err());
        assert!(p.register("copy", original.clone()).is_err());
        p.register("mixed", original).unwrap();
        p.invalidate("mixed");
        assert!(p.origin("mixed").is_err());
    }
    #[test]
    fn runtime_guard_uses_lexical_owner_even_for_specializations() {
        let mut p = Provenance::default();
        p.register("main", FunctionOrigin {
            module: "main.sal".into(), original_symbol: "main".into(),
        }).unwrap();
        p.register("decode", FunctionOrigin {
            module: "lib.sal".into(), original_symbol: "decode".into(),
        }).unwrap();
        p.derive("decode", "decode__Int").unwrap();
        let mut root = ScopedSet::default();
        root.insert(ScopedCapability::environment(Capability::EnvRead, "PATH").unwrap());
        let grants = BTreeMap::from([
            (PathBuf::from("main.sal"), root),
            (PathBuf::from("lib.sal"), ScopedSet::default()),
        ]);
        assert!(p.resource_guard("main", &grants).unwrap().read_env("PATH").is_ok());
        assert_eq!(p.resource_guard("decode__Int", &grants).unwrap().read_env("PATH").unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied);
        assert!(p.resource_guard("unknown", &grants).is_err());
        p.invalidate("decode__Int");
        assert!(p.resource_guard("decode__Int", &grants).is_err());
    }
    #[test]
    fn specialization_keeps_defining_module_authority() {
        let mut p = Provenance::default();
        p.register("decode", FunctionOrigin {
            module: "library.sal".into(), original_symbol: "decode".into(),
        }).unwrap();
        p.rename("decode", "library__decode").unwrap();
        p.derive("library__decode", "decode__Int").unwrap();
        let request = ScopedCapability::unrestricted(Capability::FsRead);
        let mut allowed = ScopedSet::default();
        allowed.insert(request.clone());
        let grants = BTreeMap::from([(PathBuf::from("main.sal"), allowed)]);
        assert!(p.authorize("decode__Int", &request, &grants).is_err());
        assert_eq!(p.origin("decode__Int").unwrap().original_symbol, "decode");
        assert!(p.derive("missing", "generated").is_err());
        assert!(p.derive("decode__Int", "decode__Int").is_err());
    }
}

 
/// Check the known sensitive operations in the transformed graph against
/// the declaration of their lexical owner. The supplied declarations must
/// already have passed independent owner-policy and import validation.
/// This is an experimental inventory check, not full semantic enforcement.
pub fn verify_transformed_operations(
    graph: &crate::modules::ModuleGraph,
    provenance: &Provenance,
    declarations: &BTreeMap<PathBuf, ScopedSet>,
) -> Result<(), Vec<crate::diag::Diagnostic>> {
    use crate::ast::Item;
    use crate::diag::{Diagnostic, ErrorCode};
    let mut errors = Vec::new();
    for module in &graph.order {
        for item in &module.program.items {
            let Item::Fn(f) = item else { continue };
            for request in crate::security_scan::function_requests(f).iter() {
                if let Err(message) = provenance.authorize(&f.name, request, declarations) {
                    errors.push(Diagnostic::new(ErrorCode::EEffect,
                        format!("{}: transformed function {}: {message}", module.path.display(), f.name),
                        f.span));
                }
            }
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

#[cfg(test)]
mod graph_tests {
    use super::*;
    use crate::capabilities::Capability;
    use crate::modules::{LoadedModule, ModuleGraph};

    #[test]
    fn checks_transformed_code_against_original_not_emission_module() {
        let root = PathBuf::from("main.sal");
        let leaf = PathBuf::from("library.sal");
        let program = crate::parser::parse("fn decode_copy() -> String ! io, alloc\n    read_file(\"test\")\n").unwrap();
        let graph = ModuleGraph {
            root: root.clone(), project_root: ".".into(),
            order: vec![LoadedModule { path: root.clone(), program, has_methods: false }],
        };
        let mut provenance = Provenance::default();
        provenance.register("decode", FunctionOrigin {
            module: leaf.clone(), original_symbol: "decode".into(),
        }).unwrap();
        provenance.derive("decode", "decode_copy").unwrap();
        let mut allowed = ScopedSet::default();
        allowed.insert(ScopedCapability::unrestricted(Capability::FsRead));
        let mut declarations = BTreeMap::from([(root, allowed.clone())]);
        let errors = verify_transformed_operations(&graph, &provenance, &declarations).unwrap_err();
        assert!(errors.iter().any(|d| d.message.contains("library.sal") && d.message.contains("fs.read")));
        declarations.insert(leaf, allowed);
        assert!(verify_transformed_operations(&graph, &provenance, &declarations).is_ok());
        provenance.invalidate("decode_copy");
        assert!(verify_transformed_operations(&graph, &provenance, &declarations).is_err());
    }
}

/// Additional conservative checks for a restricted compilation experiment.
/// No unknown runtime references, mixed-origin functions or native escape
/// paths are accepted. This does not yet verify all lowering-introduced calls.
pub fn verify_restricted_graph(
    graph: &crate::modules::ModuleGraph,
    provenance: &Provenance,
) -> Result<(), Vec<crate::diag::Diagnostic>> {
    use crate::ast::Item;
    use crate::diag::{Diagnostic, ErrorCode};
    let mut errors = Vec::new();
    for module in &graph.order {
        for name in crate::security_scan::unclassified_runtime_references(&module.program) {
            errors.push(Diagnostic::new(ErrorCode::EEffect,
                format!("{}: unclassified runtime operation {name}", module.path.display()),
                Default::default()));
        }
        for item in &module.program.items {
            let Item::Fn(f) = item else { continue };
            if let Err(message) = provenance.origin(&f.name) {
                errors.push(Diagnostic::new(ErrorCode::EEffect, message, f.span));
            }
            for cap in crate::security_scan::function_capabilities(f).iter() {
                if let Err(message) = crate::security_boundary::check_native_boundary(cap) {
                    errors.push(Diagnostic::new(ErrorCode::EEffect, message, f.span));
                }
            }
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}


#[cfg(test)]
mod callback_authority_tests {
    use super::*;
    use crate::capabilities::Capability;

    #[test]
    fn nested_generated_callbacks_never_acquire_emission_module_authority() {
        let mut p = Provenance::default();
        for (symbol, module) in [("caller", "main.sal"), ("callback", "files.sal")] {
            p.register(symbol, FunctionOrigin {
                module: module.into(), original_symbol: symbol.into(),
            }).unwrap();
        }
        let read = ScopedCapability::unrestricted(Capability::FsRead);
        let net = ScopedCapability::unrestricted(Capability::NetConnect);
        let mut root = ScopedSet::default();
        root.insert(read.clone());
        root.insert(net.clone());
        let mut files = ScopedSet::default();
        files.insert(read.clone());
        let grants = BTreeMap::from([
            (PathBuf::from("main.sal"), root),
            (PathBuf::from("files.sal"), files),
        ]);
        p.derive_observed("callback", "callback_specialized");
        p.derive_observed("callback_specialized", "callback_lifted");
        assert!(p.authorize("callback_lifted", &read, &grants).is_ok());
        assert!(p.authorize("callback_lifted", &net, &grants).is_err());
        p.derive_composite(&["caller".into(), "callback_lifted".into()], "inlined");
        assert!(p.authorize("inlined", &read, &grants).is_err());
        assert!(p.authorize("inlined", &net, &grants).is_err());
        p.derive_observed("inlined", "inlined_copy");
        assert!(p.authorize("inlined_copy", &net, &grants).is_err());
    }
}

#[cfg(test)]
mod duplicate_identity_tests {
    use super::*;
    use crate::capabilities::Capability;
    #[test]
    fn rejected_registration_cannot_leave_first_owners_authority_live() {
        let mut p = Provenance::default();
        let origin = |module: &str| FunctionOrigin {
            module: module.into(), original_symbol: "f".into(),
        };
        let request = ScopedCapability::unrestricted(Capability::NetConnect);
        let mut allowed = ScopedSet::default();
        allowed.insert(request.clone());
        let grants = BTreeMap::from([(PathBuf::from("main.sal"), allowed)]);
        p.register("f", origin("main.sal")).unwrap();
        assert!(p.authorize("f", &request, &grants).is_ok());
        assert!(p.register("f", origin("files.sal")).is_err());
        assert!(p.authorize("f", &request, &grants).is_err());
        assert!(p.register("f", origin("main.sal")).is_err());
        assert!(p.derive("f", "copy").is_err());
    }
}
