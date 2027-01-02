use sal_compiler::{local_arrays::parse_local_int_array_program, infer::infer_program, ir::{lower_program, ir_to_text}, effects::check_effects_with_infer};

fn check(src: &str) -> Result<String, Vec<sal_compiler::diag::Diagnostic>> {
    let p = parse_local_int_array_program(src)?;
    let typed = infer_program(&p)?;
    check_effects_with_infer(&p, &typed)?;
    Ok(ir_to_text(&lower_program(&p)))
}

#[test]
fn literal_replacement_and_length_use_native_ir() {
    let s = "fn main() -> Int ! panic\n    let xs: Array[Int, 3] = [10, 20, 30]\n    xs[1] = xs[0] + 29\n    xs[1] + xs.len()\n";
    let ir = check(s).unwrap();
    assert!(ir.contains("$array_i64_init"), "{ir}");
    assert!(ir.contains("$array_i64_get"), "{ir}");
    assert!(ir.contains("$array_i64_set"), "{ir}");
    assert!(!ir.contains("sal_list_new"), "{ir}");
    assert!(ir.find("$array_i64_get").unwrap() < ir.find("$array_i64_set").unwrap(), "{ir}");
}

#[test]
fn empty_length_requires_no_alloc_or_panic() {
    let ir = check("fn main() -> Int\n    let xs: Array[Int, 0] = []\n    xs.len()\n").unwrap();
    assert!(ir.contains("$array_i64_init"));
    assert!(!ir.contains("$array_i64_get"));
}

#[test]
fn reject_unsupported_or_escaping_values() {
    for body in [
        "let xs: Array[Int, 2] = [1]\n    0",
        "let xs: Array[Int, 1] = [true]\n    0",
        "let xs: Array[Int, 1] = [1]\n    xs[true]",
        "let xs: Array[Int, 1] = [1]\n    xs",
        "let xs: Array[Int, 1] = [1]\n    y = xs\n    0",
        "let xs: Array[Int, 1] = [1]\n    y = &xs\n    0",
        "let xs: Array[Int, 1] = [1]\n    print(xs)\n    0",
        "let xs: Array[Int, 1] = [1]\n    xs = [2]\n    0",
        "let xs: Array[Float, 1] = [1]\n    0",
        "if true\n        let xs: Array[Int, 1] = [1]\n        0\n    xs[0]",
    ] {
        let s = format!("fn main() -> Int ! panic, io, alloc\n    {body}\n");
        assert!(check(&s).is_err(), "{s}");
    }
    assert!(check("fn f(x: Array[Int, 2]) -> Int\n    0\n").is_err());
    assert!(check("fn main() -> Int\n    let xs: Array[Int, 1] = [1]\n    xs[0]\n").is_err());
}

#[test]
fn nested_scope_and_loop_lowering() {
    let source = "fn main() -> Int ! panic\n    total = 0\n    i = 0\n    while i < 3\n        let xs: Array[Int, 2] = [i, 10]\n        xs[1] = xs[0] + 12\n        total = total + xs[1]\n        i = i + 1\n    total + 3\n";
    let ir = check(source).unwrap();
    assert!(ir.contains("While"), "{ir}");
    assert!(ir.contains("$array_i64_init"), "{ir}");
    assert!(ir.contains("$array_i64_set"), "{ir}");
    assert!(!ir.contains("sal_list_new"), "{ir}");
    let branch = "fn main() -> Int ! panic\n    let outer: Array[Int, 1] = [40]\n    if true\n        let inner: Array[Int, 1] = [2]\n        outer[0] + inner[0]\n    else\n        0\n";
    assert!(check(branch).unwrap().contains("$array_i64_get"));
}

#[test]
fn lexical_element_loans_lower_without_escaping_addresses() {
    let source = "fn main() -> Int ! panic\n    let xs: Array[Int, 2] = [10, 20]\n    if true\n        let p: &mut Int = &mut xs[0]\n        *p = *p + 12\n    xs[0] + xs[1]\n";
    let ir = check(source).unwrap();
    assert!(ir.contains("$array_i64_set"), "{ir}");
    assert!(ir.matches("$array_i64_get").count() >= 4, "{ir}");
    assert!(!ir.contains("sal_cell_new"), "{ir}");
    let shared = "fn main() -> Int ! panic\n    let xs: Array[Int, 2] = [20, 22]\n    let a = &xs[0]\n    let b = &xs[1]\n    *a + *b\n";
    assert!(check(shared).is_ok());
}

#[test]
fn loans_are_exclusive_and_cannot_escape_or_rebind() {
    for body in [
        "let p = &mut xs[0]\n    xs[0]",
        "let p = &xs[0]\n    xs[0] = 2\n    0",
        "let p = &xs[0]\n    let q = &mut xs[0]\n    0",
        "let p = &mut xs[0]\n    let q = &xs[0]\n    0",
        "let p = &xs[0]\n    *p = 2\n    0",
        "let p = &mut xs[0]\n    p",
        "let p = &xs[0]\n    q = p\n    0",
        "let p = &mut xs[0]\n    p = 3\n    0",
        "let p = &xs[0]\n    print(p)\n    0",
        "if true\n        let p = &xs[0]\n        0\n    *p",
    ] {
        let s = format!("fn main() -> Int ! panic, io\n    let xs: Array[Int, 2] = [1, 2]\n    {body}\n");
        assert!(check(&s).is_err(), "{s}");
    }
}

#[test]
fn unused_loan_still_checks_bounds_at_acquisition() {
    let s = "fn main() -> Int ! panic\n    let xs: Array[Int, 0] = []\n    let p = &xs[0]\n    0\n";
    assert!(check(s).unwrap().contains("$array_i64_get"));
}

#[test]
fn disjoint_literal_indices_allow_independent_mutation() {
    let source = "fn main() -> Int ! panic\n    let xs: Array[Int, 3] = [10, 20, 1]\n    let a = &mut xs[0]\n    let b = &mut xs[1]\n    *a = *a + 11\n    *b = *b + xs[2]\n    xs[2] = 0\n    *a + *b\n";
    let ir = check(source).unwrap();
    assert!(ir.matches("$array_i64_set").count() >= 3, "{ir}");
    let shared = "fn main() -> Int ! panic\n    let xs: Array[Int, 2] = [20, 22]\n    let a = &xs[0]\n    let b = &mut xs[1]\n    *b = *b + 1\n    *a + *b\n";
    assert!(check(shared).is_ok());
}

#[test]
fn dynamic_or_equal_indices_remain_conflicting() {
    for body in [
        "i = 1\n    let p = &mut xs[0]\n    xs[i]",
        "i = 1\n    let p = &mut xs[i]\n    xs[0]",
        "i = 1\n    let p = &xs[i]\n    let q = &mut xs[0]\n    0",
        "let p = &mut xs[0]\n    let q = &mut xs[0]\n    0",
        "let p = &mut xs[0]\n    let q = &mut xs[0 + 1]\n    0",
        "let p = &mut xs[0]\n    if true\n        xs[0] = 2\n    0",
    ] {
        let s = format!("fn main() -> Int ! panic\n    let xs: Array[Int, 2] = [1, 2]\n    {body}\n");
        assert!(check(&s).is_err(), "{s}");
    }
}

#[test]
fn scalar_array_elements_keep_exact_types() {
    for s in [
        "fn main() -> Int ! panic\n    let xs: Array[Float, 2] = [1.5, 2.5]\n    xs[0] = xs[0] + xs[1]\n    if xs[0] == 4.0\n        42\n    else\n        0\n",
        "fn main() -> Int ! panic\n    let xs: Array[Bool, 2] = [true, false]\n    let p: &mut Bool = &mut xs[1]\n    *p = xs[0]\n    if *p\n        42\n    else\n        0\n",
        "fn main() -> Int ! panic\n    let xs: Array[Symbol, 2] = [:red, :blue]\n    xs[0] = :blue\n    if xs[0] == xs[1]\n        42\n    else\n        0\n",
    ] {
        let ir = check(s).unwrap();
        assert!(ir.contains("$array_i64_init"), "{ir}");
        assert!(ir.contains("$array_i64_get"), "{ir}");
        assert!(ir.contains("$array_i64_set"), "{ir}");
    }
    for body in [
        "let xs: Array[Bool, 1] = [1]\n    0",
        "let xs: Array[Float, 1] = [1.0]\n    xs[0] = 2\n    0",
        "let xs: Array[Symbol, 1] = [:red]\n    let p: &Int = &xs[0]\n    0",
        "let xs: Array[Bool, 1] = [true]\n    xs[false]\n    0",
        "let xs: Array[Float, 1] = [1.0]\n    let p = &mut xs[0]\n    *p = true\n    0",
    ] {
        assert!(check(&format!("fn main() -> Int ! panic\n    {body}\n")).is_err());
    }
}

#[test]
fn rectangular_nested_literals_and_axis_checks() {
    let s = "fn main() -> Int ! panic\n    let xs: Array[Array[Int, 3], 2] = [[1, 2, 3], [4, 5, 6]]\n    i = 1\n    j = 2\n    xs[i][j] = 40\n    xs[i][j] + xs.len()\n";
    let ir = check(s).unwrap();
    assert!(ir.contains("$array_i64_init"), "{ir}");
    assert!(ir.matches("$array_i64_axis").count() >= 4, "{ir}");
    assert!(ir.contains("$array_i64_set"), "{ir}");
    let static_read = "fn main() -> Int ! panic\n    let xs: Array[Array[Int, 2], 2] = [[1, 2], [3, 42]]\n    xs[1][1]\n";
    assert!(!check(static_read).unwrap().contains("$array_i64_axis"));
    let invalid_axis = "fn main() -> Int ! panic\n    let xs: Array[Array[Int, 2], 2] = [[1, 2], [3, 4]]\n    xs[0][2]\n";
    assert!(check(invalid_axis).unwrap().contains("$array_i64_axis"));
    let bad = "fn main() -> Int\n    let xs: Array[Array[Int, 2], 2] = [[1], [2, 3, 4]]\n    0\n";
    assert!(check(bad).is_err());
    let partial = "fn main() -> Int ! panic\n    let xs: Array[Array[Int, 2], 1] = [[1, 2]]\n    xs[0]\n";
    assert!(check(partial).is_err());
}

#[test]
fn struct_array_fields_use_inline_words_and_exact_types() {
    let s = "struct Point\n    x: Int\n    y: Float\n    visible: Bool\nfn main() -> Int ! panic\n    let xs: Array[Point, 2] = [Point(10, 1.5, true), Point(20, 2.5, false)]\n    i = 1\n    xs[i].x = 42\n    if xs[0].visible\n        xs[i].x\n    else\n        0\n";
    let ir = check(s).unwrap();
    assert!(ir.contains("$array_i64_init"), "{ir}");
    assert!(ir.contains("$array_i64_axis"), "{ir}");
    assert!(ir.contains("$array_i64_set"), "{ir}");
    let loans = "struct Pair\n    x: Int\n    y: Int\nfn main() -> Int ! panic\n    let xs: Array[Pair, 1] = [Pair(20, 22)]\n    let a = &mut xs[0].x\n    let b = &mut xs[0].y\n    *a + *b\n";
    assert!(check(loans).is_ok());
    for body in [
        "let xs: Array[Point, 1] = [Point(1, 2, true)]\n    0",
        "let xs: Array[Point, 1] = [Point(1, 2.0)]\n    0",
        "let xs: Array[Point, 1] = [Point(1, 2.0, true)]\n    xs[0].missing",
        "let xs: Array[Point, 1] = [Point(1, 2.0, true)]\n    xs[0].y = 3\n    0",
        "let xs: Array[Point, 1] = [Point(1, 2.0, true)]\n    let p: &mut Int = &mut xs[0].y\n    0",
        "let xs: Array[Point, 1] = [Point(1, 2.0, true)]\n    let p = &mut xs[0].x\n    xs[0].x",
        "let xs: Array[Point, 1] = [Point(1, 2.0, true)]\n    xs[0]",
    ] {
        let s = format!("struct Point\n    x: Int\n    y: Float\n    visible: Bool\nfn main() -> Int ! panic\n    {body}\n");
        assert!(check(&s).is_err(), "{s}");
    }
}

#[test]
fn dense_owned_literal_constructs_and_drops_in_order() {
    let src = "fn main() -> Int ! panic, alloc\n    let xs: Array[String, 2] = [str_slice(\"hello\", 0, 2), \"world\"]\n    xs.len()\n";
    let ir = check(src).unwrap();
    let reserve = ir.find("$array_string_reserve").unwrap();
    let first = ir.find("$array_string_append").unwrap();
    let last = ir.rfind("$array_string_append").unwrap();
    let drop = ir.find("$array_string_drop_prefix").unwrap();
    assert!(reserve < first && first < last && last < drop, "{ir}");
    assert!(!ir.contains("sal_list_new"), "{ir}");
}

#[test]
fn dense_owned_literal_rejects_nonowners_and_unsupported_access() {
    for body in [
        "let xs: Array[String, 2] = [\"a\"]\n    0",
        "let xs: Array[String, 1] = [42]\n    0",
        "let xs: Array[String, 1] = [\"a\"]\n    xs[0]",
        "let xs: Array[String, 1] = [\"a\"]\n    xs[0] = 42\n    0",
        "let xs: Array[String, 1] = [\"a\"]\n    let p: &mut Int = &mut xs[0]\n    0",
        "let xs: Array[String, 1] = [\"a\"]\n    xs",
    ] {
        let src = format!("fn main() -> Int ! panic, alloc\n    {body}\n");
        assert!(check(&src).is_err(), "{src}");
    }
}

#[test]
fn dense_owned_literal_failed_try_has_prefix_cleanup() {
    let source = r#"enum Result[T, E]
    Ok(T)
    Err(E)
fn next(n: Int) -> Result[String, Int] ! alloc
    if n == 0
        Err(7)
    else
        Ok(str_slice("second", 0, 3))
fn build(n: Int) -> Result[Int, Int] ! alloc, panic
    let xs: Array[String, 2] = [str_slice("first", 0, 3), try next(n)]
    Ok(xs.len())
"#;
    let ir = check(source).unwrap();
    // One release belongs to the failing try, one to normal completion.
    let releases = ir.match_indices("$array_string_drop_prefix").map(|(i, _)| i).collect::<Vec<_>>();
    let appends = ir.match_indices("$array_string_append").map(|(i, _)| i).collect::<Vec<_>>();
    assert_eq!(appends.len(), 2, "{ir}");
    assert_eq!(releases.len(), 2, "{ir}");
    assert!(appends[0] < releases[0] && releases[0] < appends[1] && appends[1] < releases[1], "{ir}");
}

#[test]
fn dense_owned_literal_transfers_local_only_once() {
    let valid = "fn main() -> Int ! alloc, panic\n    s = str_slice(\"first\", 0, 3)\n    let xs: Array[String, 1] = [s]\n    xs.len()\n";
    let moved_twice = "fn main() -> Int ! alloc, panic\n    s = str_slice(\"first\", 0, 3)\n    let xs: Array[String, 2] = [s, s]\n    xs.len()\n";
    for (src, ok) in [(valid, true), (moved_twice, false)] {
        let p = parse_local_int_array_program(src).unwrap();
        let typed = infer_program(&p).unwrap();
        assert_eq!(sal_compiler::borrowck::check_borrows(&p, &typed).is_ok(), ok, "{src}");
    }
}

#[test]
fn dense_owned_literal_break_lowers_through_scope_exit() {
    let src = "fn main() -> Int ! alloc, panic\n    i = 0\n    while i < 2\n        let xs: Array[String, 1] = [str_slice(\"first\", 0, 3)]\n        if i == 1\n            break\n        i = i + xs.len()\n    i\n";
    let mut p = parse_local_int_array_program(src).unwrap();
    sal_compiler::loops::desugar_break(&mut p).unwrap();
    let typed = infer_program(&p).unwrap();
    check_effects_with_infer(&p, &typed).unwrap();
    let ir = ir_to_text(&lower_program(&p));
    assert!(ir.contains("While"), "{ir}");
    assert!(ir.contains("$array_string_append"), "{ir}");
    assert_eq!(ir.matches("$array_string_drop_prefix").count(), 1, "{ir}");
}

#[test]
fn dense_owned_replacement_evaluates_rhs_then_index() {
    let src = r#"fn fresh() -> String ! alloc
    str_slice("second", 0, 3)
fn position() -> Int
    0
fn main() -> Int ! alloc, panic
    let xs: Array[String, 1] = ["first"]
    xs[position()] = fresh()
    xs.len()
"#;
    let ir = check(src).unwrap();
    let main = ir.split("fn main").last().unwrap();
    let rhs = main.find("func: \"fresh\"").unwrap();
    let idx = main.find("func: \"position\"").unwrap();
    let replace = main.find("$array_string_replace").unwrap();
    let cleanup = main.find("$array_string_drop_prefix").unwrap();
    assert!(rhs < idx && idx < replace && replace < cleanup, "{ir}");
    assert_eq!(main.matches("$array_string_replace").count(), 1, "{ir}");
    assert_eq!(main.matches("$array_string_drop_prefix").count(), 1, "{ir}");
}

#[test]
fn dense_owned_replacement_rejects_reference_and_wrong_index_type() {
    for assignment in [
        "xs[true] = \"b\"",
        "xs[0] = 42",
        "xs[0] = xs[0]",
        "xs[0] = &xs[0]",
    ] {
        let src = format!("fn main() -> Int ! alloc, panic\n    let xs: Array[String, 1] = [\"a\"]\n    {assignment}\n    xs.len()\n");
        assert!(check(&src).is_err(), "{src}");
    }
}

#[test]
fn dense_owned_replacement_failed_index_try_keeps_rhs_live() {
    let source = r#"enum Result[T, E]
    Ok(T)
    Err(E)
fn position(n: Int) -> Result[Int, Int]
    if n == 0
        Err(7)
    else
        Ok(0)
fn build(n: Int) -> Result[Int, Int] ! alloc, panic
    let xs: Array[String, 1] = [str_slice("old", 0, 3)]
    xs[try position(n)] = str_slice("new", 0, 3)
    Ok(xs.len())
"#;
    let ir = check(source).unwrap();
    let body = ir.split("fn build:").last().unwrap();
    let replace = body.find("$array_string_replace").unwrap();
    let rollback = body.find("$array_string_drop_prefix").unwrap();
    let normal = body.rfind("$array_string_drop_prefix").unwrap();
    let failed_path = &body[..replace];
    assert!(failed_path.contains("sal_free"), "{ir}");
    assert!(rollback < replace && replace < normal, "{ir}");
    assert_eq!(body.matches("$array_string_replace").count(), 1, "{ir}");
    assert_eq!(body.matches("$array_string_drop_prefix").count(), 2, "{ir}");
}

// Exercise the real checker rather than just inspecting the lowered AST.
// The ordinary compile path also checks the move-desugared body.
fn checked_owned_take(src: &str) -> Result<String, Vec<sal_compiler::diag::Diagnostic>> {
    let p = parse_local_int_array_program(src)?;
    let typed = infer_program(&p)?;
    check_effects_with_infer(&p, &typed)?;
    sal_compiler::borrowck::check_borrows(&p, &typed)?;
    Ok(ir_to_text(&lower_program(&p)))
}

#[test]
fn explicit_string_take_is_an_owned_binding_with_native_cleanup() {
    let src = r#"fn f() -> Int ! alloc, panic
    let xs: Array[String, 2] = [str_slice("first", 0, 3), str_slice("second", 0, 3)]
    let s: String = xs[0]
    let t = xs[1]
    xs[0] = str_slice("third", 0, 3)
    let u = xs[0]
    xs.len()
"#;
    let ir = checked_owned_take(src).unwrap();
    assert_eq!(ir.matches("$array_string_take").count(), 3, "{ir}");
    assert_eq!(ir.matches("$array_string_replace").count(), 1, "{ir}");
    assert_eq!(ir.matches("$array_string_drop_prefix").count(), 1, "{ir}");
    // All three extracted locals own independent allocations. Releasing
    // the array does not release these locals a second time.
    assert_eq!(ir.matches("func: \"sal_free\"").count(), 3, "{ir}");
}

#[test]
fn source_take_reports_moved_slot_across_control_flow() {
    let head = "fn f(i: Int, b: Bool) -> Int ! panic\n    let xs: Array[String, 2] = [\"a\", \"b\"]\n";
    for body in [
        "    let s = xs[0]\n    let t = xs[0]",
        "    let s = xs[0]\n    let t = xs[i]",
        "    let s = xs[i]\n    xs[0] = \"c\"\n    let t = xs[0]",
        "    if b\n        let s = xs[0]\n    let t = xs[0]",
        "    while b\n        let s = xs[0]",
    ] {
        let src = format!("{head}{body}\n    0\n");
        let err = checked_owned_take(&src).unwrap_err();
        assert!(err.iter().any(|d| d.code == sal_compiler::diag::ErrorCode::EMoved), "{src}: {err:?}");
    }
    for body in [
        "    let s = xs[0]\n    let t = xs[1]",
        "    let s = xs[0]\n    xs[0] = \"c\"\n    let t = xs[0]",
        "    if b\n        let s = xs[0]\n    xs[0] = \"c\"\n    let t = xs[0]",
        "    while b\n        let s = xs[0]\n        xs[0] = \"c\"",
    ] {
        let src = format!("{head}{body}\n    0\n");
        assert!(checked_owned_take(&src).is_ok(), "{src}");
    }
}

#[test]
fn source_take_keeps_other_expression_contexts_gated() {
    let head = "fn f() -> Int ! panic\n    let xs: Array[String, 1] = [\"a\"]\n";
    for body in [
        "    let s: &String = xs[0]",
        "    let s: Int = xs[0]",
        "    let s: &String = &mut xs[0]",
        "    xs[0]",
        "    let s = xs[0]\n    let s = xs[0]",
    ] {
        let src = format!("{head}{body}\n    0\n");
        assert!(parse_local_int_array_program(&src).is_err(), "{src}");
    }
}

#[test]
fn shared_string_slot_loan_uses_last_use_and_disjoint_places() {
    let head = "fn read(s: &String) -> Int\n    s.len()\nfn f(i: Int) -> Int ! alloc, panic\n    let xs: Array[String, 2] = [str_slice(\"first\", 0, 3), \"b\"]\n";
    for body in [
        "    let r = &xs[0]\n    let q = &xs[0]\n    read(r) + read(q)",
        "    let r: &String = &xs[0]\n    n = read(r)\n    xs[0] = \"c\"\n    n",
        "    let r = &xs[0]\n    let s = xs[1]\n    read(r)",
        "    let r = &xs[0]\n    xs[1] = \"c\"\n    read(r)",
        "    let r = &xs[0]\n    n = read(r)\n    let s = xs[0]\n    n",
    ] {
        let src = format!("{head}{body}\n");
        let ir = checked_owned_take(&src).unwrap();
        assert!(ir.contains("$array_string_at"), "{ir}");
        assert_eq!(ir.matches("$array_string_drop_prefix").count(), 1, "{ir}");
    }
    for body in [
        "    let r = &xs[0]\n    xs[0] = \"c\"\n    read(r)",
        "    let r = &xs[0]\n    let s = xs[0]\n    read(r)",
        "    let r = &xs[i]\n    xs[1] = \"c\"\n    read(r)",
        "    let r = &xs[0]\n    let s = xs[i]\n    read(r)",
        "    let r = &xs[0]\n    let q = r\n    xs[0] = \"c\"\n    read(q)",
    ] {
        let src = format!("{head}{body}\n");
        let err = checked_owned_take(&src).unwrap_err();
        assert!(err.iter().any(|d| d.code == sal_compiler::diag::ErrorCode::EBorrow), "{src}: {err:?}");
    }
}

#[test]
fn shared_string_slot_requires_live_owner_and_cannot_escape_storage() {
    let moved = "fn f() -> Int ! panic\n    let xs: Array[String, 1] = [\"a\"]\n    let s = xs[0]\n    let r = &xs[0]\n    0\n";
    let errs = checked_owned_take(moved).unwrap_err();
    assert!(errs.iter().any(|d| d.code == sal_compiler::diag::ErrorCode::EMoved), "{errs:?}");
    let escape = "fn f() -> &String ! panic\n    let xs: Array[String, 1] = [\"a\"]\n    let r = &xs[0]\n    r\n";
    assert!(checked_owned_take(escape).is_err());
}

#[test]
fn exclusive_string_slot_writes_use_the_common_owned_cell_abi() {
    let source = r#"fn fresh() -> String ! alloc
    str_slice("replacement", 0, 3)
fn main() -> Int ! alloc, panic
    let xs: Array[String, 1] = [str_slice("original", 0, 3)]
    let r: &mut String = &mut xs[0]
    *r = fresh()
    xs.len()
"#;
    let ir = checked_owned_take(source).unwrap();
    let main = ir.split("fn main:").last().unwrap();
    let slot = main.find("$array_string_at_mut").unwrap();
    let rhs = main.find("func: \"fresh\"").unwrap();
    let read = main.find("func: \"sal_cell_get\"").unwrap();
    let release = main.find("func: \"sal_free\"").unwrap();
    let store = main.find("func: \"sal_cell_set\"").unwrap();
    let cleanup = main.find("$array_string_drop_prefix").unwrap();
    assert!(slot < rhs && rhs < read && read < release && release < store && store < cleanup, "{ir}");
    assert_eq!(main.matches("func: \"sal_free\"").count(), 1, "{ir}");
    assert_eq!(main.matches("$array_string_drop_prefix").count(), 1, "{ir}");
    assert!(!main.contains("sal_cell_new") && !main.contains("sal_cell_free"), "{ir}");
}

#[test]
fn exclusive_string_slot_respects_nll_and_independent_places() {
    let head = "fn read(s: &String) -> Int\n    s.len()\nfn f(i: Int) -> Int ! panic\n    let xs: Array[String, 2] = [\"a\", \"b\"]\n";
    for body in [
        "    let r = &mut xs[0]\n    *r = \"c\"\n    let q = &mut xs[0]\n    *q = \"d\"\n    0",
        "    let r = &mut xs[0]\n    let q = &mut xs[1]\n    *r = \"c\"\n    *q = \"d\"\n    0",
        "    let r = &mut xs[0]\n    let q = &xs[1]\n    *r = \"c\"\n    read(q)",
        "    let r = &mut xs[0]\n    *r = \"c\"\n    xs[0] = \"d\"\n    0",
        "    let r = &mut xs[0]\n    *r = \"c\"\n    let s = xs[0]\n    0",
        "    let r = &xs[0]\n    n = read(r)\n    let q = &mut xs[0]\n    *q = \"c\"\n    n",
    ] {
        let src = format!("{head}{body}\n");
        assert!(checked_owned_take(&src).is_ok(), "{src}");
    }
    for body in [
        "    let r = &mut xs[0]\n    let q = &mut xs[0]\n    *r = \"c\"\n    *q = \"d\"\n    0",
        "    let r = &mut xs[0]\n    let q = &xs[0]\n    *r = \"c\"\n    read(q)",
        "    let r = &xs[0]\n    let q = &mut xs[0]\n    *q = \"c\"\n    read(r)",
        "    let r = &mut xs[i]\n    let q = &mut xs[1]\n    *r = \"c\"\n    *q = \"d\"\n    0",
        "    let r = &mut xs[0]\n    let s = xs[0]\n    *r = \"c\"\n    0",
        "    let r = &mut xs[0]\n    xs[0] = \"d\"\n    *r = \"c\"\n    0",
        "    let r = &mut xs[0]\n    let s = *r\n    0",
        "    let r = &xs[0]\n    *r = \"c\"\n    0",
    ] {
        let src = format!("{head}{body}\n");
        let err = checked_owned_take(&src).unwrap_err();
        assert!(err.iter().any(|d| d.code == sal_compiler::diag::ErrorCode::EBorrow), "{src}: {err:?}");
    }
    let moved = format!("{head}    let s = xs[0]\n    let r = &mut xs[0]\n    0\n");
    let err = checked_owned_take(&moved).unwrap_err();
    assert!(err.iter().any(|d| d.code == sal_compiler::diag::ErrorCode::EMoved), "{err:?}");
}
