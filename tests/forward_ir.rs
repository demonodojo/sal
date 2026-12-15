use sal_compiler::fuse::fuse_module;
use sal_compiler::ir::{ir_to_text, lower_program};
use sal_compiler::parser::parse;

#[test]
fn variant_chain_checks_declared_tag_before_reading_payload() {
    use sal_compiler::ir::IrInst;
    let p = parse("enum Token\n    Empty\n    Number(Int)\n    Call(Int, Int, Int)\n\nfn inspect(t: Token) -> Int\n    result = 0\n    match t\n        Call(a, b, c) =>\n            result = a + b + c\n        _ =>\n            result = 42\n    result\n").expect("parse");
    let ir = lower_program(&p);
    let f = ir.functions.iter().find(|f| f.name == "inspect").unwrap();
    assert!(!f.instructions.iter().any(|i| matches!(i, IrInst::EnumField { .. })), "payload reads must be conditional: {f:?}");
    assert!(f.instructions.iter().any(|i| matches!(i, IrInst::Binary { op, right, .. } if op == "eq" && right == "3")), "Call has tag 3: {f:?}");
    assert!(f.instructions.iter().any(|i| matches!(i, IrInst::If { then_body, .. } if then_body.iter().filter(|i| matches!(i, IrInst::EnumField { .. })).count() == 3)), "payload belongs to matching branch: {f:?}");
}

#[test]
fn early_return_in_if_then_body() {
    let src = include_str!("../corpus/early_return.sal");
    let p = parse(src).expect("parse early_return");
    let ir = lower_program(&p);
    let pick = ir
        .functions
        .iter()
        .find(|f| f.name == "pick")
        .expect("pick");
    let if_inst = pick
        .instructions
        .iter()
        .find_map(|i| match i {
            sal_compiler::ir::IrInst::If { then_body, .. } => Some(then_body),
            _ => None,
        })
        .expect("if in pick");
    assert!(
        if_inst.iter().any(|i| matches!(i, sal_compiler::ir::IrInst::Return { .. })),
        "return must live in then branch"
    );
}

#[test]
fn column_ops_fused_region() {
    let src = include_str!("../corpus/column_ops.sal");
    let p = parse(src).expect("parse column_ops");
    let mut ir = lower_program(&p);
    fuse_module(&mut ir);
    let text = ir_to_text(&ir);
    assert!(text.contains("ColumnBin"), "{text}");
}

#[test]
fn forward_single_fused_region() {
    let src = include_str!("../examples/forward.sal");
    let p = parse(src).expect("parse forward");
    let mut ir = lower_program(&p);
    fuse_module(&mut ir);
    let text = ir_to_text(&ir);
    assert!(text.contains("region on p"), "{text}");
    assert!(text.contains("Matmul"), "{text}");
    assert!(text.contains("peak_bytes") || text.contains("peak="), "{text}");
    // Single fused region; relu folded into matmul epilogue (no separate intermediate).
    assert_eq!(
        text.matches("region on").count(),
        1,
        "expected one fused region:\n{text}"
    );
    assert!(
        text.contains("MapEpilogue") && text.contains("relu"),
        "expected fused relu epilogue:\n{text}"
    );
    assert!(
        text.contains("peak_symbolic") || text.contains("?"),
        "dynamic axis should leave a symbolic peak size:\n{text}"
    );
    assert!(
        !text.contains("4096") && !text.contains("2048"),
        "peak_bytes must come from shapes, not magic constants:\n{text}"
    );
    // `?` on x becomes a named runtime dim arg passed to sal_matmul_f32.
    assert!(
        text.contains("x_d0") && text.contains("dim_params"),
        "expected named runtime length for `?` axis:\n{text}"
    );
    let forward = ir.functions.iter().find(|f| f.name == "forward").expect("forward");
    let mm = forward
        .instructions
        .iter()
        .find_map(|i| match i {
            sal_compiler::ir::IrInst::Call { func, args, .. }
                if func == "sal_matmul_f32" =>
            {
                Some(args)
            }
            _ => None,
        })
        .expect("matmul call");
    assert!(
        mm.len() >= 5,
        "matmul Call must carry m,k,n length args: {mm:?}"
    );
    assert_eq!(mm[2], "x_d0", "batch `?` must be the named dim arg");
}

/// The arguments of every IR call to `func`, in order (`Call { …, func: "f", args: [..] }`).
fn call_args(text: &str, func: &str) -> Vec<Vec<String>> {
    let key = format!("func: \"{func}\", args: [");
    text.match_indices(&key)
        .map(|(i, _)| {
            let rest = &text[i + key.len()..];
            let inner = &rest[..rest.find(']').unwrap_or(0)];
            inner
                .split(", ")
                .filter(|a| !a.is_empty())
                .map(|a| a.trim_matches('"').to_string())
                .collect()
        })
        .collect()
}

#[test]
fn string_plus_chain_lowers_to_one_concat_n() {
    // SPEC «Expresiones»: a chain of three or more leaves is one `str_concat_n` (a single
    // reservation); `+` borrows its operands, so nothing is appended or freed.
    let src = r#"
fn join(s: String, n: String, m: String) -> String ! alloc
    s + n + m
"#;
    let p = parse(src).expect("parse");
    let ir = lower_program(&p);
    let text = ir_to_text(&ir);
    let join = text.split("fn main:").next().unwrap_or(&text);
    let calls = call_args(join, "sal_str_concat_n");
    assert_eq!(calls.len(), 1, "one str_concat_n for the chain:\n{text}");
    assert_eq!(calls[0].len(), 3, "the three leaves are its parts:\n{text}");
    assert!(
        !join.contains("sal_str_append") && !join.contains("\"sal_str_concat\""),
        "no pairwise concat/append on a temporary:\n{text}"
    );
    assert!(!join.contains("Binary"), "string + must not lower to integer add:\n{text}");
    // `+` frees none of its operands; the parameters are the fn's own and are released once,
    // after the concatenation (SPEC «Memoria»).
    let concat_at = join.find("sal_str_concat_n").expect("concat");
    let mut freed: Vec<String> = call_args(join, "sal_free").into_iter().flatten().collect();
    freed.sort();
    assert_eq!(freed, vec!["m", "n", "s"], "each parameter is released once:\n{text}");
    assert!(join.find("sal_free").is_some_and(|i| i > concat_at), "released after the concat:\n{text}");

    // Two leaves stay a plain `str_concat`.
    let two = lower_text("fn two(a: String, b: String) -> String ! alloc\n    a + b\n");
    assert_eq!(call_args(&two, "sal_str_concat").len(), 1, "{two}");
    assert!(!two.contains("sal_str_concat_n"), "{two}");
}

#[test]
fn string_plus_folds_adjacent_literals() {
    // `x + "a" + "b"` is `x + "ab"`: two leaves, one concat, one literal.
    let text = lower_text(
        "fn f(x: String) -> String ! alloc\n    x + \"a\" + \"b\"\n",
    );
    let calls = call_args(&text, "sal_str_concat");
    assert_eq!(calls.len(), 1, "{text}");
    assert!(text.contains("value: \"ab\""), "the literals fold into \"ab\":\n{text}");
    assert!(!text.contains("value: \"a\""), "{text}");
    // Only literals: the chain is the folded literal, with no call.
    let only = lower_text("fn g() -> String ! alloc\n    \"a\" + \"b\" + \"c\"\n");
    assert!(only.contains("value: \"abc\""), "{only}");
    assert!(!only.contains("sal_str_concat"), "{only}");
}

fn lower_text(src: &str) -> String {
    let p = parse(src).expect("parse");
    ir_to_text(&lower_program(&p))
}

#[test]
fn module_const_lowers_to_const_int() {
    let text = lower_text("MAX = 64\nfn main() -> Int\n    MAX\n");
    assert!(text.contains("ConstInt"), "{text}");
    assert!(text.contains("64"), "{text}");
    assert!(!text.contains("Call"), "{text}");
}

#[test]
fn string_plus_typed_left_from_call_and_field() {
    // The decision is infer's type of the left operand, not the syntax.
    let by_call = lower_text(
        r#"
fn tag(x: Int) -> String ! alloc
    str_from_int(x) + "a"
"#,
    );
    assert!(
        by_call.contains("sal_str_concat") && !by_call.contains("Binary"),
        "str_from_int(x) + lit must be a concat:\n{by_call}"
    );
    assert!(
        !by_call.contains("sal_free"),
        "str_from_int is a cast, not a fresh temp:\n{by_call}"
    );

    let by_field = lower_text(
        r#"
struct Msg
    text: String
    n: Int

fn show(m: Msg) -> String ! alloc
    m.text + "!"
"#,
    );
    assert!(
        by_field.contains("sal_str_concat") && !by_field.contains("Binary"),
        "m.text + lit must be a concat:\n{by_field}"
    );
}

#[test]
fn string_accumulator_appends_in_place() {
    // SPEC «Expresiones»: `acc = acc + …` moves `acc` into the `+`; the parts go to one
    // `str_append_n` whose first argument is `acc` (it may reuse that block).
    let text = lower_text(
        r#"
fn go(acc: String, piece: String) -> String ! alloc
    acc = acc + piece + "\n"
    acc
"#,
    );
    let calls = call_args(&text, "sal_str_append_n");
    assert_eq!(calls.len(), 1, "acc = acc + a + b is one str_append_n:\n{text}");
    assert_eq!(calls[0].len(), 3, "acc and its two parts:\n{text}");
    assert!(!text.contains("sal_str_concat"), "acc = acc + ... must not copy acc:\n{text}");
    let one = lower_text("fn go(acc: String, p: String) -> String ! alloc\n    acc = acc + p\n    acc\n");
    assert_eq!(call_args(&one, "sal_str_append").len(), 1, "{one}");
    // Not the accumulator pattern: `x = y + ...` copies `y`.
    let copy = lower_text(
        r#"
fn go(a: String, b: String) -> String ! alloc
    a = b + a
    a
"#,
    );
    assert!(copy.contains("sal_str_concat"), "a = b + a must start with a copy of b:\n{copy}");
    assert!(!copy.contains("sal_str_append"), "{copy}");
}

#[test]
fn string_accumulator_through_reference_copies() {
    // `s = s + …` with `s: &String` binds `s` to a new String: it must never write into (or
    // free) the referent, so it is a concat, not an append.
    let text = lower_text(
        r#"
fn f(s: &String) -> Int ! alloc
    s = s + "x"
    s.len()
"#,
    );
    assert_eq!(call_args(&text, "sal_str_concat").len(), 1, "{text}");
    assert!(!text.contains("sal_str_append"), "{text}");
}

#[test]
fn string_plus_frees_fresh_right_temporaries() {
    let fresh = lower_text(
        r#"
fn show(s: String, n: Int) -> String ! alloc
    s + int_to_str(n)
"#,
    );
    let concat_pos = fresh.find("sal_str_concat").expect("concat");
    let free_pos = fresh.find("sal_free").expect("temp must be freed");
    assert!(
        concat_pos < free_pos,
        "the int_to_str temp is freed after the concat:\n{fresh}"
    );

    let nested = lower_text(
        r#"
fn show(s: String, t: String, u: String) -> String ! alloc
    s + (t + u)
"#,
    );
    // `+` lends its operands (SPEC «Expresiones»): the inner `t + u` is a temporary freed once,
    // and the parameters are the fn's own, each released once at its end (SPEC «Memoria»).
    let freed: Vec<String> = call_args(&nested, "sal_free").into_iter().flatten().collect();
    let temp = nested
        .lines()
        .find(|l| l.contains(r#"func: "sal_str_concat", args: ["t", "u"]"#))
        .and_then(|l| l.split('"').nth(1))
        .expect("inner temp")
        .to_string();
    assert_eq!(freed.iter().filter(|a| **a == temp).count(), 1, "the inner (t + u) temp is freed once:\n{nested}");
    let mut params: Vec<&str> = freed.iter().filter(|a| **a != temp).map(|a| a.as_str()).collect();
    params.sort();
    assert_eq!(params, vec!["s", "t", "u"], "each parameter is released once:\n{nested}");

    let cast = lower_text(
        r#"
fn show(s: String, h: Int) -> String ! alloc
    s + str_from_int(h)
"#,
    );
    let freed: Vec<String> = call_args(&cast, "sal_free").into_iter().flatten().collect();
    assert_eq!(freed, vec!["s"], "str_from_int(h) is a borrowed handle, never freed; `s` is the fn's own:\n{cast}");
}

#[test]
fn nested_variant_match_binds_inner_ident() {
    // Exercise the lowering directly, rather than depending on private helpers
    // in the selfhost ownership pass (which can disappear during refactoring).
    let p = parse(r#"
enum Inner
    Missing
    Ident(Int)

enum Outer
    Empty
    Field(Inner, Int)

fn named(name: Int) -> Int
    name

fn root(base: Inner) -> Int
    match base
        Ident(name) => named(name)
        _ => 0

fn inspect(e: Outer) -> Int
    match e
        Field(base, _) => root(base)
        _ => 0

fn nested(e: Outer) -> Int
    match e
        Field(Ident(name), _) => named(name)
        _ => 0
"#).expect("parse nested match fixture");
    let ir = lower_program(&p);
    for (caller, callee) in [("inspect", "root"), ("root", "named"), ("nested", "named")] {
        let f = ir.functions.iter().find(|f| f.name == caller).expect(caller);
        let debug = format!("{f:?}");
        let args = call_args(&debug, callee);
        assert_eq!(args.len(), 1, "{caller} must call {callee} once:\n{debug}");
        assert_eq!(args[0].len(), 1, "{debug}");
        // Owned enum payloads may be moved with sal_enum_take instead of read.
        assert!(
            debug.contains(&format!("EnumField {{ dest: {:?},", args[0][0]))
                || debug.contains(&format!(
                    "Call {{ dest: Some({:?}), func: \"sal_enum_take\",",
                    args[0][0]
                )),
            "{caller} must pass the extracted payload to {callee}:\n{debug}"
        );
    }
}

#[test]
fn match_string_pattern_lowers_to_str_eq() {
    let text = lower_text(
        r#"
fn f(s: String) -> Int
    match s
        "a" => 1
        _ => 0
"#,
    );
    assert!(
        text.contains("sal_str_eq"),
        "string literal arms use sal_str_eq:\n{text}"
    );
}

#[test]
fn match_regex_pattern_lowers_to_regex_match() {
    let text = lower_text(
        r#"
fn f(s: String) -> Int
    match s
        r"x" => 1
        _ => 0
"#,
    );
    assert!(
        text.contains("sal_regex_match"),
        "regex arms use sal_regex_match:\n{text}"
    );
}

/// SPEC «Genéricos»: each call that fixes the type parameters calls its own copy,
/// `pair__String` / `pair__Int`, with the element type known inside (`"+s"`: the list owns its `String`s; `"i"`).
/// The generic original is not lowered.
#[test]
fn generic_fn_is_monomorphized_per_type() {
    let src = "fn pair[T](a: T, b: T) -> List[T] ! alloc\n    xs = List.new[T]()\n    xs.push(a)\n    xs.push(b)\n    xs\n\nfn main() -> Int ! alloc\n    ys = pair(d\"ab\", d\"cde\")\n    ns = pair(1, 10)\n    ys.len() + ns.len()\n";
    let mut p = parse(src).expect("parse");
    sal_compiler::methods::prepare_program(&mut p).expect("prepare");
    let text = ir_to_text(&lower_program(&p));
    let fns: Vec<&str> = text.lines().filter(|l| l.starts_with("fn ")).collect();
    assert_eq!(fns, vec!["fn pair__String:", "fn pair__Int:", "fn main:"], "{text}");
    let body = |name: &str| -> String {
        text.split(&format!("fn {name}:\n")).nth(1).unwrap().split("\nfn ").next().unwrap().to_string()
    };
    assert!(body("pair__String").contains(r#"value: "+s" }"#), "{text}");
    assert!(body("pair__Int").contains(r#"value: "i" }"#), "{text}");
    assert!(body("main").contains(r#"func: "pair__String""#), "{text}");
    assert!(body("main").contains(r#"func: "pair__Int""#), "{text}");
}

#[test]
fn callback_lambda_is_lifted_and_specialized() {
    let src = "fn apply(f: fn(Int) -> Int, x: Int) -> Int\n    f(x)\n\nfn main() -> Int\n    offset = 40\n    apply(x => offset + x, 2)\n";
    let mut p = parse(src).expect("parse callback");
    sal_compiler::methods::prepare_program(&mut p).expect("specialize callback");
    let text = ir_to_text(&lower_program(&p));
    let fns: Vec<&str> = text.lines().filter(|l| l.starts_with("fn ")).collect();
    assert_eq!(fns, vec!["fn main:", "fn main__lam0:", "fn apply__s0:"], "{text}");
    assert!(text.contains("func: \"main__lam0\""), "{text}");
    assert!(!text.contains("func: \"sal_f\""), "{text}");
}
