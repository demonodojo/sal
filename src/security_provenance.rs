//! Compiler-owned provenance primitives. Never infer authority from a generated
//! symbol's spelling or from the module in which a specialization is emitted.
use std::collections::BTreeMap;
use std::path::PathBuf;
use crate::security_scopes::{ScopedCapability, ScopedSet};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionOrigin {
    pub module: PathBuf,
    pub original_symbol: String,
}

#[derive(Default)]
pub struct Provenance {
    origins: BTreeMap<String, FunctionOrigin>,
}

impl Provenance {
    pub fn register(&mut self, symbol: &str, origin: FunctionOrigin) -> Result<(), String> {
        if self.origins.contains_key(symbol) {
            return Err(format!("duplicate provenance for {symbol}"));
        }
        self.origins.insert(symbol.to_owned(), origin);
        Ok(())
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
