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
        "let xs: Array[Float, 1] = [1.0]\n    0",
        "let xs: Array[Int, 1] = [1]\n    while false\n        xs[0] = 2\n    0",
    ] {
        let s = format!("fn main() -> Int ! panic, io, alloc\n    {body}\n");
        assert!(check(&s).is_err(), "{s}");
    }
    assert!(check("fn f(x: Array[Int, 2]) -> Int\n    0\n").is_err());
    assert!(check("fn main() -> Int\n    let xs: Array[Int, 1] = [1]\n    xs[0]\n").is_err());
}
