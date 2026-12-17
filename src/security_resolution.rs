//! Resolution observations emitted by the actual type checker, rather than a
//! second implementation of builtin and lexical name lookup. Capture is
//! scoped to one inference invocation, including nested calls.
use crate::span::Span;
use std::cell::RefCell;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Callee {
    Builtin(String),
    User(String),
    Native(String),
    Callback(String),
    Constructor(String),
    Method(String),
    DynamicProtocol(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub owner: String,
    pub span: Span,
    pub callee: Callee,
    pub requests: Option<crate::security_scopes::ScopedSet>,
}

thread_local! {
    static TRACE: RefCell<Option<Vec<Call>>> = const { RefCell::new(None) };
}

struct Capture {
    previous: Option<Vec<Call>>,
}
impl Drop for Capture {
    fn drop(&mut self) {
        TRACE.with(|trace| { trace.replace(self.previous.take()); });
    }
}

pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<Call>) {
    let _scope = Capture { previous: TRACE.with(|trace| trace.replace(Some(Vec::new()))) };
    let result = f();
    let calls = TRACE.with(|trace| trace.take().unwrap_or_default());
    (result, calls)
}

/// The inference branch chooses the final kind. Drop records even early
/// returns from that branch; callers must discard observations on errors.
pub(crate) struct Observation(Option<Call>);
impl Observation {
    pub(crate) fn new(owner: &RefCell<String>, span: Span, callee: impl FnOnce() -> Callee) -> Self {
        let active = TRACE.with(|trace| trace.borrow().is_some());
        Self(active.then(|| Call { owner: owner.borrow().clone(), span, callee: callee(), requests: None }))
    }
    pub(crate) fn builtin_arguments(&mut self, args: &[crate::ast::Expr]) {
        if let Some(call) = &mut self.0 {
            if let Callee::Builtin(name) = &call.callee {
                call.requests = crate::security_scan::resolved_builtin_requests(name, args);
            }
        }
    }
    /// A forwarding method was fully checked by a nested infer_call.
    /// Keep that nested observation, not an additional unresolved wrapper.
    pub(crate) fn forwarded(&mut self) { self.0 = None; }

    pub(crate) fn set(&mut self, callee: impl FnOnce() -> Callee) {
        if let Some(call) = &mut self.0 { call.callee = callee(); call.requests = None; }
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        if let Some(call) = self.0.take() {
            TRACE.with(|trace| {
                if let Some(calls) = trace.borrow_mut().as_mut() { calls.push(call); }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_inference_distinguishes_builtin_and_user_function() {
        let p = crate::parser::parse("fn helper() -> Int\n    42\nfn main() -> Int\n    helper() + now_ns()\n").unwrap();
        let (result, calls) = capture(|| crate::infer::infer_program(&p));
        result.unwrap();
        assert!(calls.iter().any(|c| c.owner == "main" && c.callee == Callee::User("helper".into())));
        assert!(calls.iter().any(|c| c.owner == "main" && c.callee == Callee::Builtin("now_ns".into())));
    }

    #[test]
    fn builtin_resolution_takes_precedence_over_same_named_user_function() {
        let p = crate::parser::parse("fn now_ns() -> Int\n    1\nfn main() -> Int\n    now_ns()\n").unwrap();
        let (result, calls) = capture(|| crate::infer::infer_program(&p));
        result.unwrap();
        assert!(calls.iter().any(|c| c.owner == "main" && c.callee == Callee::Builtin("now_ns".into())));
        assert!(!calls.iter().any(|c| c.owner == "main" && c.callee == Callee::User("now_ns".into())));
    }

    #[test]
    fn inferred_literal_and_dynamic_resources_have_distinct_requests() {
        use crate::capabilities::Capability;
        use crate::security_scopes::ScopedCapability;
        let p = crate::parser::parse("fn literal() -> String ! alloc\n    getenv(\"SAL_TEST_TOKEN\")\nfn dynamic(name: String) -> String ! alloc\n    getenv(name)\n").unwrap();
        let (result, calls) = capture(|| crate::infer::infer_program(&p));
        result.unwrap();
        let literal = calls.iter().find(|c| c.owner == "literal").unwrap().requests.as_ref().unwrap();
        let dynamic = calls.iter().find(|c| c.owner == "dynamic").unwrap().requests.as_ref().unwrap();
        let exact = ScopedCapability::environment(Capability::EnvRead, "SAL_TEST_TOKEN").unwrap();
        let global = ScopedCapability::unrestricted(Capability::EnvRead);
        assert!(literal.covers(&exact));
        assert!(!literal.covers(&global));
        assert!(dynamic.covers(&global));
    }

    #[test]
    fn callback_resolution_has_no_builtin_authority() {
        let p = crate::parser::parse("fn apply(cb: fn(Int) -> Int, x: Int) -> Int\n    cb(x)\n").unwrap();
        let (result, calls) = capture(|| crate::infer::infer_program(&p));
        result.unwrap();
        assert!(calls.iter().any(|c| c.owner == "apply" && c.callee == Callee::Callback("cb".into()) && c.requests.is_none()));
    }

    #[test]
    fn static_and_instance_methods_record_the_resolved_function() {
        let source = "struct Counter\n    value: Int\nstatic Counter.zero() -> Int\n    0\nmethod Counter.read(self) -> Int\n    self.value\nfn sample(c: Counter) -> Int\n    Counter.zero() + c.read()\n";
        let mut p = crate::parser::parse(source).unwrap();
        crate::methods::desugar_method_defs(&mut p).unwrap();
        let (result, calls) = capture(|| crate::infer::infer_program(&p));
        result.unwrap();
        for name in ["Counter__zero", "Counter__read"] {
            assert!(calls.iter().any(|c| c.owner == "sample" && c.callee == Callee::User(name.into())));
        }
        assert!(!calls.iter().any(|c| c.owner == "sample" && matches!(c.callee, Callee::Method(_))));
    }

    #[test]
    fn forwarding_does_not_hide_nested_builtin_observation() {
        let owner = RefCell::new("main".to_owned());
        let (_, calls) = capture(|| {
            let mut method = Observation::new(&owner, Span::default(), || Callee::Method("sample".into()));
            {
                let _builtin = Observation::new(&owner, Span::default(), || Callee::Builtin("now_ns".into()));
            }
            method.forwarded();
        });
        assert_eq!(calls.len(), 1);
        assert!(matches!(&calls[0].callee, Callee::Builtin(name) if name == "now_ns"));
    }

    #[test]
    fn nested_capture_does_not_leak_into_outer_trace() {
        let owner = RefCell::new("main".to_owned());
        let (_, outer) = capture(|| {
            let _a = Observation::new(&owner, Span::default(), || Callee::Builtin("print".into()));
            let (_, inner) = capture(|| {
                let _b = Observation::new(&owner, Span::default(), || Callee::Callback("cb".into()));
            });
            assert_eq!(inner.len(), 1);
            assert!(matches!(&inner[0].callee, Callee::Callback(n) if n == "cb"));
        });
        assert_eq!(outer.len(), 1);
        assert!(matches!(&outer[0].callee, Callee::Builtin(n) if n == "print"));
    }
}
