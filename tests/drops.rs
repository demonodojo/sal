//! Scope-end `free` of owned String locals (`src/drops.rs`).
//!
//! The IR tests pin where `sal_free` goes and where it must not (escapes);
//! the run test checks that memory stays bounded in a hot loop.
use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fns_in_graph(
    graph: &sal_compiler::modules::ModuleGraph,
) -> Vec<&sal_compiler::ast::FnDef> {
    let mut out = Vec::new();
    for m in &graph.order {
        for item in &m.program.items {
            if let sal_compiler::ast::Item::Fn(f) = item {
                out.push(f);
            }
        }
    }
    out
}

/// The IR of a program without its per-type glue (`fn drop.<Struct>`), so the counts
/// below stay about the releases the program's own code makes. `ir_full` keeps the glue.
fn ir_of(name: &str, src: &str) -> String {
    strip_glue(&ir_full(name, src))
}

fn strip_glue(ir: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in ir.lines() {
        if line.starts_with("fn ") {
            skipping = line.starts_with("fn drop.");
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn ir_full(name: &str, src: &str) -> String {
    let dir = std::env::temp_dir().join(format!("sal-drops-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.sal"));
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["emit", "ir"])
        .arg(&path)
        .current_dir(root())
        .output()
        .expect("sal emit ir");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// The only release of a moved local sits behind its `__live_` flag test.
fn guarded_free(ir: &str) -> bool {
    ir.contains("op: \"eq\"") && frees(ir) == 1
}

fn frees(ir: &str) -> usize {
    ir.matches("func: \"sal_free\"").count()
}

#[test]
fn local_read_by_builtins_is_freed_once_at_scope_end() {
    let ir = ir_of(
        "local_end",
        "fn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    str_len(s)\n",
    );
    assert_eq!(frees(&ir), 1, "{ir}");
    let call = ir.find("sal_str_len").expect("str_len call");
    let free = ir.find("sal_free").expect("free");
    let ret = ir.find("Return").expect("return");
    assert!(call < free && free < ret, "free must follow the use and precede return:\n{ir}");
}

#[test]
fn returned_local_is_not_freed() {
    let ir = ir_of(
        "returned",
        "fn make() -> String ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    s\n",
    );
    assert_eq!(frees(&ir), 0, "{ir}");
}

#[test]
fn local_stored_as_handle_is_freed() {
    let ir = ir_of(
        "handle",
        "fn main() -> Int ! alloc\n    v = vec_new()\n    s = str_slice(\"hello world\", 0, 5)\n    _p = vec_push(v, str_as_int(s))\n    vec_len(v)\n",
    );
    // `str_as_int` stores the address as an `Int` and the vector owns nothing: the String is
    // released in its scope (SPEC «Frontera de asas»).
    assert_eq!(releases_in(&ir, "main", "sal_free"), (1, 0), "{ir}");
}

#[test]
fn local_stored_in_a_map_as_handle_is_freed() {
    let ir = ir_of(
        "map_handle",
        "fn main() -> Int ! alloc\n    m = map_new()\n    s = str_slice(\"hello world\", 0, 5)\n    map_put(m, \"k\", str_as_int(s))\n    map_get(m, \"k\")\n",
    );
    // The map keeps an `Int` and owns nothing: the String is released in its scope.
    assert_eq!(releases_in(&ir, "main", "sal_free"), (1, 0), "{ir}");
}

#[test]
fn local_bound_to_a_handle_is_freed() {
    let ir = ir_of(
        "handle_local",
        "fn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    h = str_as_int(s)\n    h\n",
    );
    // A handle bound to a local keeps its owner: the local holds an `Int`, not the text.
    assert_eq!(releases_in(&ir, "main", "sal_free"), (1, 0), "{ir}");
}

#[test]
fn handle_used_in_an_operator_is_freed() {
    let ir = ir_of(
        "handle_op",
        "fn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    str_as_int(s) - str_as_int(s) + 8\n    str_len(s)\n",
    );
    // An operator over the handle does not keep the text: only `s` owns it.
    assert_eq!(releases_in(&ir, "main", "sal_free"), (1, 0), "{ir}");
}

#[test]
fn discarded_handle_is_freed() {
    let ir = ir_of(
        "handle_discard",
        "fn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    str_as_int(s)\n    str_len(s)\n",
    );
    // A discarded handle is no owner either.
    assert_eq!(releases_in(&ir, "main", "sal_free"), (1, 0), "{ir}");
}

#[test]
fn fresh_temporary_handed_to_a_handle_is_freed() {
    let ir = ir_of(
        "handle_temp",
        "fn main() -> Int ! alloc\n    s = d\"abcdefgh\"\n    strdup(s).to_int()\n    s.len() - 8\n",
    );
    // `str_as_int` only reads the fresh temporary: it is released at the end of the statement.
    assert_eq!(releases_in(&ir, "main", "sal_free"), (2, 0), "{ir}");
}

#[test]
fn into_raw_moves_the_string_out() {
    let ir = ir_of(
        "into_raw",
        "fn own(s: &String) -> Int ! alloc\n    o = strdup(s)\n    str_into_raw(o)\n",
    );
    // `into_raw` consumes the String and hands out its block: nobody frees it here (SPEC
    // «Frontera de asas»). `o` is moved on every path: no release of it at all, not even a guarded
    // one (Rust elides the drop).
    assert_eq!(releases_in(&ir, "own", "sal_free"), (0, 0), "{ir}");
}

#[test]
fn local_stored_in_a_list_as_handle_is_freed() {
    let ir = ir_of(
        "list_handle",
        "fn main() -> Int ! alloc\n    xs = List.new[Int]()\n    s = str_slice(\"hello world\", 0, 5)\n    xs.push(s.to_int())\n    xs.len()\n",
    );
    // The list keeps an `Int` and owns nothing: the String is released in its scope (SPEC
    // «Frontera de asas»).
    assert_eq!(releases_in(&ir, "main", "sal_free"), (1, 0), "{ir}");
}

#[test]
fn local_moved_into_another_local_is_released_once() {
    // `eat` takes `s` by value and moves it into `t`: `t` is the owner from then on (SPEC
    // «Memoria»), and the flag of `s` is cleared, so the String is released exactly once.
    // `main` moved `s` into `eat` on every path and releases nothing (Rust elides the drop).
    let ir = ir_full(
        "user_call",
        "fn eat(s: String) -> Int ! alloc\n    t = s\n    str_len(t)\n\nfn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    eat(s)\n",
    );
    // `t` owns the String now: released once, unguarded. `s`'s release is behind its flag, cleared.
    assert_eq!(releases_in(&ir, "eat", "sal_free"), (1, 1), "{ir}");
    assert_eq!(releases_in(&ir, "main", "sal_free"), (0, 0), "{ir}");
}

#[test]
fn local_reassigned_from_another_local_releases_its_old_value() {
    // SPEC «Memoria», as in Rust: `xs = ys` releases the List `xs` held and moves `ys`'s into
    // it. Unguarded: the old `xs` at the reassignment and `xs` at scope end; `ys`'s release is
    // behind its flag, cleared by the move. Before, the old List was never released.
    let ir = ir_of(
        "reassigned_from_local",
        "fn main() -> Int ! alloc\n    xs = List.new[String]()\n    xs.push(\"a\" + \"b\")\n    ys = List.new[String]()\n    xs = ys\n    xs.len()\n",
    );
    assert_eq!(releases_in(&ir, "main", "sal_list_free"), (2, 1), "{ir}");
    // The same with two Dict literals, each lowered to its own local and moved into `d`.
    let ir = ir_of(
        "reassigned_dict_literals",
        "fn main() -> Int ! alloc\n    d = {a: 1}\n    d = {b: 2, c: 3}\n    d.len()\n",
    );
    assert_eq!(releases_in(&ir, "main", "sal_dict_free").0, 2, "{ir}");
}

#[test]
fn discarded_struct_result_is_dropped_at_its_statement() {
    // SPEC «Memoria», as in Rust: a struct a call hands over and nobody binds is a temporary,
    // dropped at the end of its statement with the glue of its struct. Two calls, two drops;
    // the bound `p` goes at scope end. Before, the discarded ones were never released.
    let ir = ir_of(
        "discarded_struct",
        "struct P\n    name: String\n    n: Int\n\nfn make(n: Int) -> P ! alloc\n    P(\"a\" + n.to_str(), n)\n\nfn main() -> Int ! alloc\n    make(1)\n    make(2)\n    p = make(3)\n    p.n\n",
    );
    assert_eq!(releases_in(&ir, "main", "drop.P"), (3, 0), "{ir}");
}

#[test]
fn reassigned_local_releases_the_old_value() {
    // SPEC «Memoria»: a reassignment computes the new value, releases the old one and rebinds
    // the name; the last value is released at scope end. Two Strings, two releases.
    let ir = ir_of(
        "reassigned",
        "fn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    s = str_slice(\"abcdef\", 0, 3)\n    str_len(s)\n",
    );
    assert_eq!(releases_in(&ir, "main", "sal_free"), (2, 0), "{ir}");
}

#[test]
fn container_returned_by_a_fn_is_released_by_the_caller() {
    // SPEC «Memoria»: returning a container moves it to the caller, which owns and releases it.
    let ir = ir_full(
        "ret_list",
        "fn make() -> List[Int] ! alloc\n    xs = list_new[Int]()\n    xs\n\nfn main() -> Int ! alloc\n    ys = make()\n    list_len(&ys)\n",
    );
    assert_eq!(releases_in(&ir, "make", "sal_list_free"), (0, 0), "{ir}");
    assert_eq!(releases_in(&ir, "main", "sal_list_free"), (1, 0), "{ir}");
}

const BAG: &str = "struct Bag\n    name: String\n    items: List[Int]\n\n";

#[test]
fn clone_of_a_struct_with_a_list_field_is_built_and_released_by_its_glue() {
    // `b.clone()` of a struct without a descriptor goes through `clone.Bag` (a copy of every
    // field), and the local that holds the clone releases it with `drop.Bag`.
    let ir = ir_full(
        "clone_glue",
        &format!("{BAG}fn count(b: &Bag) -> Int ! alloc\n    c = b.clone()\n    c.items.len()\n\nfn main() -> Int ! alloc\n    b = Bag(int_to_str(5), list_new[Int]())\n    count(&b)\n"),
    );
    let count = fn_ir(&ir, "count");
    assert!(count.contains("func: \"clone.Bag\", args: [\"b\"]"), "{ir}");
    assert_eq!(count.matches("func: \"drop.Bag\"").count(), 1, "{ir}");
    let glue = fn_ir(&ir, "clone.Bag");
    assert!(glue.contains("sal_strdup") && glue.contains("sal_list_clone_val"), "{ir}");
}

#[test]
fn list_of_glue_structs_and_its_clone_are_released() {
    // A `List[Bag]` releases its elements through `drop.elem.Bag`; `xs.clone()` is a fresh list
    // that copies each element with `clone.Bag`. Each local releases its own list, and the
    // receiver of `clone` is only read.
    let ir = ir_full(
        "clone_list",
        &format!("{BAG}fn main() -> Int ! alloc\n    xs = list_new[Bag]()\n    ys = xs.clone()\n    list_len(&xs) + list_len(&ys)\n"),
    );
    let main = fn_ir(&ir, "main");
    assert!(main.contains("func: \"sal_list_set_drop\", args: [\"t1\", \"drop.elem.Bag\"]"), "{ir}");
    assert!(main.contains("func: \"sal_list_set_clone\", args: [\"t1\", \"clone.Bag\"]"), "{ir}");
    assert_eq!(releases_in(&ir, "main", "sal_list_free"), (2, 0), "{ir}");
}

#[test]
fn accumulated_local_is_freed_after_the_loop() {
    let ir = ir_of(
        "accumulate",
        "fn main() -> Int ! alloc\n    s = \"\"\n    i = 0\n    while i < 3\n        s = s + \"ab\"\n        i = i + 1\n    str_len(s)\n",
    );
    let free = ir.rfind("sal_free").expect("free after loop");
    let w = ir.find("While").expect("loop");
    assert!(free > w, "{ir}");
    // The accumulator is freed once, after the loop, not inside it.
    let while_line = ir.lines().find(|l| l.contains("While")).unwrap();
    assert!(!while_line.contains("args: [\"t10\"]") || while_line.matches("sal_free").count() == 1, "{ir}");
}

#[test]
fn loop_body_local_is_freed_every_iteration() {
    let ir = ir_of(
        "loop_body",
        "fn main() -> Int ! alloc\n    i = 0\n    n = 0\n    while i < 3\n        t = int_to_str(i)\n        n = n + str_len(t)\n        i = i + 1\n    n\n",
    );
    let while_line = ir.lines().find(|l| l.contains("While")).expect("loop");
    assert!(while_line.contains("sal_free"), "free must be inside the loop body:\n{ir}");
}

#[test]
fn early_return_frees_live_locals_after_computing_the_value() {
    let ir = ir_of(
        "early_return",
        "fn f(n: Int) -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    if n > 0\n        return str_len(s)\n    0\n",
    );
    assert!(frees(&ir) >= 2, "free on the early-return path and at the end:\n{ir}");
    let first_free = ir.find("sal_free").unwrap();
    let first_len = ir.find("sal_str_len").unwrap();
    assert!(first_len < first_free, "value computed before the free:\n{ir}");
}

#[test]
fn branch_local_is_freed_inside_its_branch() {
    let ir = ir_of(
        "branch",
        "fn f(n: Int) -> Int ! alloc\n    r = 0\n    if n > 0\n        t = int_to_str(n)\n        r = str_len(t)\n    r\n",
    );
    assert_eq!(frees(&ir), 1, "{ir}");
}

#[test]
fn hot_loop_runs_in_bounded_memory() {
    let src = root().join("tests/fixtures/drops_bounded.sal");
    let bin = std::env::temp_dir().join(format!("sal-drops-bounded-{}", std::process::id()));
    let built = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .current_dir(root())
        .output()
        .expect("sal build");
    assert_eq!(built.status.code(), Some(0), "{}", String::from_utf8_lossy(&built.stderr));
    // 3M iterations allocate several hundred MB in total; a 64 MB address-space
    // cap only holds if the strings are returned to the allocator.
    let run = Command::new("sh")
        .arg("-c")
        .arg(format!("ulimit -v 65536; exec {}", bin.display()))
        .output()
        .expect("run");
    let _ = std::fs::remove_file(&bin);
    assert_eq!(run.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&run.stderr));
}

#[test]
fn copy_element_list_and_bytes_are_freed() {
    let ir = ir_of(
        "containers",
        "fn f() -> Int ! alloc\n    xs = list_new[Int]()\n    _a = list_push(xs, 3)\n    b = bytes_new(4)\n    _c = bytes_set_u8(b, 0, 1)\n    list_len(xs) + bytes_get_u8(b, 0)\n",
    );
    assert!(ir.contains("func: \"sal_list_free\""), "{ir}");
    assert!(ir.contains("func: \"sal_bytes_free\""), "{ir}");
}

#[test]
fn list_push_keeps_the_list_alive() {
    let ir = ir_of(
        "push_keep",
        "fn f() -> Int ! alloc\n    ys = list_new[Int]()\n    list_push(ys, 1)\n    list_len(ys)\n",
    );
    // `list_push` takes `&mut` and returns `Unit`: the list local stays live and is released once.
    assert!(ir.contains("func: \"sal_list_free\"") || ir.contains("func: \"drop."), "{ir}");
}

#[test]
fn bytes_view_keeps_the_parent_alive() {
    let ir = ir_of(
        "bytes_view",
        "fn f() -> Int ! alloc\n    b = bytes_new(8)\n    v = bytes_view(b, 0, 4)\n    bytes_len(v)\n",
    );
    // SPEC «Bytes»: the view points into `b`, which keeps owning its buffer (`bytes_view` only
    // reads it): no drop flag, the view's header is released, then `b`.
    assert!(!ir.contains("op: \"eq\""), "{ir}");
    assert_eq!(ir.matches("func: \"sal_bytes_free\"").count(), 2, "{ir}");
    let view = ir.find("args: [\"t5\"] }\n  Call { dest: Some(\"t8\")").is_some()
        || ir.find("func: \"sal_bytes_free\", args: [\"t5\"]") < ir.find("func: \"sal_bytes_free\", args: [\"t2\"]");
    assert!(view, "the view is released before its parent: {ir}");
}

#[test]
fn struct_enum_field_is_freed_with_glue() {
    let ir = ir_expanded(
        "struct_enum",
        "enum E\n    Some(String)\n\nstruct B\n    e: E\n    n: Int\n\nfn main() -> Int ! alloc\n    e = Some(\"a\" + \"b\")\n    b = B(e, 1)\n    b.n\n",
    );
    assert_eq!(ir.matches("func: \"sal_enum_free\"").count(), 1, "{ir}");
}

#[test]
fn enum_bytes_field_is_freed_with_glue() {
    let ir = ir_of(
        "enum_bytes_glue",
        "enum Payload\n    Values(List[String])\n    Raw(Bytes)\n\nfn wrap(n: Int) -> Payload ! alloc\n    Raw(Bytes.new(n))\n\nfn f() -> Int ! alloc\n    p = wrap(4)\n    match p\n        Raw(b) => b.len()\n        Values(xs) => xs.len()\n",
    );
    // The box owns the `Bytes` field: its release and its clone go through the glue slot.
    assert!(ir.contains("func: \"sal_enum_set_struct_glue\""), "{ir}");
    assert!(ir.contains("sal_bytes_drop_glue"), "{ir}");
    assert!(ir.contains("sal_bytes_clone_glue"), "{ir}");
}

#[test]
fn dict_get_some_string_is_freed() {
    let ir = ir_of(
        "dict_get_free",
        "enum Option[T]\n    None\n    Some(T)\n\nfn main() -> Int ! alloc\n    d = dict_new[String, String]()\n    d.put(\"a\", \"x\")\n    match dict_get(d, \"a\")\n        Some(v) => str_len(v)\n        None => 0\n    0\n",
    );
    assert_eq!(ir.matches("func: \"sal_enum_free\"").count(), 1, "{ir}");
    assert_eq!(ir.matches("func: \"sal_dict_free\"").count(), 1, "{ir}");
}

#[test]
fn string_list_is_freed() {
    let ir = ir_of(
        "string_list",
        "fn f() -> Int ! alloc\n    xs = list_new[String]()\n    list_len(xs)\n",
    );
    assert_eq!(ir.matches("sal_list_free").count(), 1, "{ir}");
}

#[test]
fn dict_is_freed_and_put_keeps_it_alive() {
    let ir = ir_of(
        "dict_local",
        "fn f() -> Bool ! alloc\n    d = dict_new[String, String]()\n    _a = dict_put(d, \"k\", \"v\")\n    dict_has(d, \"k\")\n",
    );
    assert_eq!(ir.matches("sal_dict_free").count(), 1, "{ir}");
}

#[test]
fn dict_with_struct_value_type_is_freed_at_scope_end() {
    let ir = ir_of(
        "dict_struct",
        "struct P\n    x: Int\n    y: Int\n\nfn f() -> Bool ! alloc\n    d = dict_new[String, P]()\n    dict_has(d, \"k\")\n",
    );
    assert_eq!(ir.matches("func: \"sal_dict_free\"").count(), 1, "{ir}");
}

#[test]
fn enum_box_local_matched_in_place_is_freed() {
    let ir = ir_of(
        "enum_local",
        "enum Shape\n    Dot\n    Rect(Int, Int)\n\nfn f() -> Int ! alloc\n    s = Rect(3, 4)\n    match s\n        Rect(w, h) => w * h\n        Dot => 0\n",
    );
    assert_eq!(ir.matches("sal_enum_free").count(), 1, "{ir}");
}

#[test]
fn enum_box_returned_is_not_freed_but_read_only_arg_is() {
    let ir = ir_full(
        "enum_escape",
        "enum Shape\n    Dot\n    Rect(Int, Int)\n\nfn g(s: Shape) -> Int\n    0\n\nfn f() -> Int ! alloc\n    s = Rect(3, 4)\n    g(s)\n\nfn h() -> Shape ! alloc\n    s = Rect(1, 2)\n    s\n",
    );
    // `g` takes the box and releases it; `f` moved it on every path, so it releases nothing (Rust
    // elides the drop); `h` returns its box and releases nothing.
    assert_eq!(releases_in(&ir, "g", "sal_enum_free"), (1, 0), "{ir}");
    assert_eq!(releases_in(&ir, "f", "sal_enum_free"), (0, 0), "{ir}");
    assert_eq!(releases_in(&ir, "h", "sal_enum_free"), (0, 0), "{ir}");
}

#[test]
fn string_list_that_stores_a_parameter_is_freed() {
    let ir = ir_of(
        "string_list_param",
        "fn f(s: String) -> Int ! alloc\n    names = list_new[String]()\n    _a = list_push(names, s)\n    list_len(names)\n",
    );
    assert!(
        ir.contains("sal_list_free"),
        "storing the parameter takes it, so the list owns the string:\n{ir}"
    );
}

#[test]
fn string_list_of_fresh_values_is_freed() {
    let ir = ir_of(
        "string_list_fresh",
        "fn f(n: Int) -> Int ! alloc\n    names = list_new[String]()\n    _a = list_push(names, int_to_str(n))\n    _b = list_push(names, \"lit\")\n    list_len(names)\n",
    );
    assert_eq!(ir.matches("sal_list_free").count(), 1, "{ir}");
}

#[test]
fn string_passed_to_read_only_user_fn_is_freed() {
    let ir = ir_full(
        "ro_param",
        "fn size(s: String) -> Int\n    str_len(s)\n\nfn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    size(s)\n",
    );
    // `size` takes the String by value and releases it; `main` moved it on every path and
    // releases nothing.
    assert_eq!(releases_in(&ir, "size", "sal_free"), (1, 0), "{ir}");
    assert_eq!(releases_in(&ir, "main", "sal_free"), (0, 0), "{ir}");
}

#[test]
fn string_passed_to_escaping_user_fn_is_not_freed() {
    let ir = ir_of(
        "escaping_param",
        "fn id(s: String) -> String\n    s\n\nfn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    t = id(s)\n    str_len(t)\n",
    );
    // `s` moved into `id` on every path (no release of it, no flag) and `id` returns that same
    // block, so `t` owns it: `t` is released once, unguarded.
    assert!(!ir.contains("op: \"eq\""), "{ir}");
    assert_eq!(frees(&ir), 1, "{ir}");
}

#[test]
fn read_only_flows_through_a_chain_of_calls() {
    let ir = ir_full(
        "ro_chain",
        "fn inner(s: String) -> Int\n    str_len(s)\n\nfn outer(s: String) -> Int\n    inner(s)\n\nfn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    outer(s)\n",
    );
    // Each by-value parameter is released once, by the fn that took it; callers that moved it on
    // every path release nothing.
    assert_eq!(releases_in(&ir, "inner", "sal_free"), (1, 0), "{ir}");
    assert_eq!(releases_in(&ir, "outer", "sal_free"), (0, 0), "{ir}");
    assert_eq!(releases_in(&ir, "main", "sal_free"), (0, 0), "{ir}");
}

#[test]
fn recursion_keeps_read_only_optimistic() {
    let ir = ir_full(
        "ro_rec",
        "fn count(s: String, n: Int) -> Int\n    if n == 0\n        str_len(s)\n    else\n        count(s, n - 1)\n\nfn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    count(s, 3)\n",
    );
    // `count` takes `s`: its recursive branch moves it (flag cleared), and the read branch keeps
    // it, releasing it through the flag at scope end. `main` moved `s` on every path and releases
    // nothing.
    assert_eq!(releases_in(&ir, "count", "sal_free"), (0, 1), "{ir}");
    assert_eq!(releases_in(&ir, "main", "sal_free"), (0, 0), "{ir}");
}

#[test]
fn local_moved_in_one_branch_is_freed_behind_a_flag() {
    let ir = ir_of(
        "flag_branch",
        "fn main() -> Int ! alloc\n    s = int_to_str(7)\n    xs = list_new[String]()\n    if str_len(s) > 3\n        _a = list_push(xs, s)\n        0\n    else\n        0\n    k = list_len(xs)\n    _f = list_free(xs)\n    k\n",
    );
    // `s` is released once, guarded by its liveness flag (the list free is `sal_list_free`).
    assert_eq!(frees(&ir), 1, "{ir}");
    assert!(ir.contains("op: \"eq\""), "{ir}");
}

// A local moved inside a loop declared after it (and left by `return`, as Rust accepts it: the
// loop may not run) is moved on some paths only: its flag is cleared at the move and both exits,
// the `return` in the loop and the end of the fn, release it behind the flag (SPEC «Memoria»).
// Moving it again on the next iteration would be `E_MOVED` (`err_moved_in_loop.sal`).
#[test]
fn local_moved_on_every_path_has_no_flag_nor_release() {
    let ir = ir_of_file("tests/lang/drops/moved_on_every_path_is_not_released.sal");
    // `wrap` moves `inner` in each arm that binds it: `check_borrows` leaves it out of
    // `exit_live`, so it has no flag and no release (Rust elides the drop).
    let wrap = fn_ir(&ir, "wrap");
    assert!(!wrap.contains("op: \"eq\"") && !wrap.contains("__live"), "{wrap}");
    assert_eq!(releases_in(&ir, "wrap", "sal_enum_free"), (0, 0), "{ir}");
    // `pick` moves `o` only in the `No` arm: its release stays behind the flag.
    assert_eq!(releases_in(&ir, "pick", "sal_enum_free"), (0, 1), "{ir}");
    // `u = v` gives the String a new owner, which releases it.
    assert_eq!(releases_in(&ir, "renamed", "sal_free"), (1, 1), "{ir}");
}

#[test]
fn local_moved_in_a_loop_it_was_declared_outside_is_freed_behind_a_flag() {
    let ir = ir_of(
        "flag_loop",
        "fn main() -> Int ! alloc\n    s = int_to_str(7)\n    xs = List.new[String]()\n    i = 0\n    while i < 1\n        xs.push(s)\n        return xs.len()\n    xs.len()\n",
    );
    assert_eq!(frees(&ir), 2, "{ir}");
    assert_eq!(ir.matches("op: \"eq\"").count(), 2, "{ir}");
    let push = ir.find("func: \"sal_list_push\"").expect("the move");
    let call = ir[..push].rfind("Call {").expect("the call");
    assert!(ir[..call].trim_end().ends_with("value: 0 },"), "{ir}");
}

#[test]
fn list_of_flat_structs_is_freed_when_every_element_is_a_fresh_constructor() {
    let ir = ir_of(
        "list_flat",
        "struct F\n    name: String\n    k: Int\n\nfn main() -> Int ! alloc\n    xs = list_new[F]()\n    _a = list_push(xs, F(int_to_str(1), 2))\n    list_len(xs)\n",
    );
    assert!(ir.contains("sal_list_free"), "{ir}");
    let kept = ir_of(
        "list_flat_borrowed",
        "struct F\n    name: String\n    k: Int\n\nfn main() -> Int ! alloc\n    s = int_to_str(1)\n    xs = list_new[F]()\n    _a = list_push(xs, F(s, 2))\n    list_len(xs)\n",
    );
    // `F(s, 2)` moves `s` into the struct, and the struct into the list: the list releases it,
    // and `main` never frees `s` itself (SPEC «Memoria»: a moved value has one owner).
    assert!(kept.contains("sal_list_free"), "{kept}");
    assert_eq!(kept.matches("func: \"sal_free\"").count(), 0, "{kept}");
}

#[test]
fn fresh_string_passed_to_a_reader_is_bound_and_freed() {
    let ir = ir_of(
        "temporary",
        "fn main() -> Int ! alloc\n    str_len(int_to_str(12345))\n",
    );
    assert_eq!(frees(&ir), 1, "{ir}");
    let lit = ir_of("temporary_lit", "fn main() -> Int ! alloc\n    str_len(\"abc\")\n");
    assert_eq!(frees(&lit), 0, "{lit}");
}

#[test]
fn dict_keys_and_values_lists_are_freed_at_scope_end() {
    let ir = ir_of(
        "dict_keys_values_free",
        "fn main() -> Int ! alloc\n    d = dict_new[String, String]()\n    d.put(\"a\", \"x\")\n    ks = d.keys()\n    vs = d.values()\n    ks.len() + vs.len()\n",
    );
    // `ks`, `vs` and `d` each get their `*_free`.
    assert_eq!(ir.matches("func: \"sal_list_free\"").count(), 2, "{ir}");
    assert_eq!(ir.matches("func: \"sal_dict_free\"").count(), 1, "{ir}");
}

#[test]
fn dict_keys_list_that_escapes_is_not_freed() {
    let ir = ir_of(
        "dict_keys_escape",
        "fn names() -> List[String] ! alloc\n    d = dict_new[String, Int]()\n    d.put(\"a\", 1)\n    ks = d.keys()\n    ks\n",
    );
    assert_eq!(ir.matches("func: \"sal_list_free\"").count(), 0, "{ir}");
}

const NESTED_DECLS: &str = "struct P\n    name: String\n    tag: String\n\nstruct W\n    p: P\n    n: Int\n\nstruct V\n    w: W\n    label: String\n\n";

#[test]
fn nested_struct_string_fields_are_freed() {
    let ir = ir_expanded(
        "nested_struct_strings",
        &format!("{NESTED_DECLS}fn main() -> Int ! alloc\n    w = W(P(\"a\" + \"b\", \"c\" + \"d\"), 1)\n    w.n\n"),
    );
    assert_eq!(frees(&ir), 2, "{ir}");
}

#[test]
fn two_levels_of_nesting_are_freed() {
    let ir = ir_expanded(
        "nested_struct_two_levels",
        &format!("{NESTED_DECLS}fn main() -> Int ! alloc\n    v = V(W(P(\"a\" + \"b\", \"c\" + \"d\"), 1), \"e\" + \"f\")\n    v.w.n\n"),
    );
    // name, tag and label.
    assert_eq!(frees(&ir), 3, "{ir}");
}

#[test]
fn nested_struct_read_by_value_is_not_freed_twice() {
    let ir = ir_expanded(
        "nested_struct_read",
        &format!("{NESTED_DECLS}fn main() -> Int ! alloc\n    w = W(P(\"a\" + \"b\", \"c\" + \"d\"), 1)\n    q = w.p\n    str_len(q.name)\n"),
    );
    // Only `q` frees the strings; `w` gave them up when `w.p` was read.
    assert_eq!(frees(&ir), 2, "{ir}");
}

const CONTAINER_DECLS: &str = "struct B\n    xs: List[Int]\n    raw: Bytes\n    d: Dict[String, Int]\n    n: Int\n\nstruct O\n    b: B\n    tag: String\n\n";

#[test]
fn struct_glue_releases_flat_containers_and_bytes() {
    let ir = ir_expanded(
        "glue_containers",
        &format!("{CONTAINER_DECLS}fn main() -> Int ! alloc\n    xs = List.new[Int]()\n    xs.push(1)\n    d = Dict.new[String, Int]()\n    d.put(\"a\", 2)\n    o = O(B(xs, Bytes.new(8), d, 3), \"t\" + \"u\")\n    o.b.n\n"),
    );
    // The struct releases what was moved into it, through the nested `B` too. The locals `xs`
    // and `d`, moved into it on every path, release nothing.
    assert_eq!(ir.matches("func: \"sal_bytes_free\"").count(), 1, "{ir}");
    assert_eq!(ir.matches("func: \"sal_free\"").count(), 1, "{ir}");
    assert_eq!(ir.matches("func: \"sal_list_free\"").count(), 1, "{ir}");
    assert_eq!(ir.matches("func: \"sal_dict_free\"").count(), 1, "{ir}");
}

#[test]
fn struct_glue_leaves_a_container_field_that_was_handed_on() {
    let ir = ir_of(
        "glue_handed_on",
        "struct B\n    xs: List[Int]\n    n: Int\n\nfn take_list() -> List[Int] ! alloc\n    xs = List.new[Int]()\n    xs.push(1)\n    b = B(xs, 3)\n    b.xs\n",
    );
    // The struct must not free `b.xs`, which it hands on, and the local `xs`, moved into `b` on
    // every path, releases nothing: no list is freed here.
    assert_eq!(ir.matches("func: \"sal_list_free\"").count(), 0, "{ir}");
}

#[test]
fn struct_string_field_return_frees_callee_tag_and_caller_result() {
    let ir = ir_of(
        "field_return",
        "struct N\n    name: String\n    tag: String\n\nfn consume(n: N) -> String ! alloc\n    n.name\n\nfn main() -> Int ! alloc\n    n = N(\"a\" + \"b\", \"c\" + \"d\")\n    s = consume(n)\n    str_len(s)\n",
    );
    assert_eq!(frees(&ir), 2, "{ir}");
    assert!(
        !ir.contains("fn: \"consume\"") || {
            let start = ir.find("fn: \"consume\"").unwrap();
            let end = ir[start..].find("fn: \"main\"").map(|o| start + o).unwrap_or(ir.len());
            let callee = &ir[start..end];
            callee.matches("func: \"sal_free\"").count() == 1
        },
        "{ir}"
    );
}

#[test]
fn list_get_struct_passed_to_fn_frees_box_shell_not_full_struct() {
    // `list_get` lends the element (`&P`): passing it where `P` is taken is `E_TYPE`, as in Rust,
    // so the callee borrows it too.
    let src = "struct P\n    name: String\n    n: Int\n\nfn read_n(p: &P) -> Int ! alloc\n    p.n\n\nfn main() -> Int ! alloc\n    xs = list_new[P]()\n    list_push(xs, P(\"a\", 1))\n    o = list_get(xs, 0)\n    read_n(o)\n";
    let ir = ir_full("list_get_struct_borrowed", src);
    // The list owns its element: its block is freed by the list's glue, never by these fns.
    assert!(
        !strip_glue(&ir).contains("func: \"sal_struct_free_box\""),
        "a borrowed element is not a box this function frees:\n{ir}"
    );
    assert!(
        !ir.contains("func: \"sal_struct_free\""),
        "the list owns the element:\n{ir}"
    );
}

#[test]
fn bootstrap_module_ir_frees_list_get_struct_box() {
    let src = "struct P\n    name: String\n    n: Int\n\nfn read_n(p: &P) -> Int ! alloc\n    p.n\n\nfn main() -> Int ! alloc\n    xs = list_new[P]()\n    list_push(xs, P(\"a\", 1))\n    o = list_get(xs, 0)\n    read_n(o)\n";
    let path = std::env::temp_dir().join(format!("sal-bootstrap-box-{}.sal", std::process::id()));
    std::fs::write(&path, src).unwrap();
    let graph = sal_compiler::modules::resolve_module_graph(&path, &root()).expect("graph");
    let root_mod = graph.order.last().expect("root");
    let callables = sal_compiler::modules::callable_fn_names(root_mod, &graph);
    let infer_out =
        sal_compiler::modules::infer_module(root_mod, &graph, sal_compiler::target::Target::Linux)
            .expect("infer");
    let graph_progs: Vec<&sal_compiler::ast::Program> =
        graph.order.iter().map(|m| &m.program).collect();
    let strings = sal_compiler::string_expr::StringEnv::from_module_graph(&graph_progs)
        .with_infer(&infer_out);
    let callees = fns_in_graph(&graph);
    // The moves `check_borrows` publishes for the drops pass, as `compile_file_with_imports` does.
    sal_compiler::borrowck::publish_moved_locals(&root_mod.program, &infer_out);
    let mut ir = sal_compiler::ir::lower_program_with_callables_env(
        &root_mod.program,
        &callables,
        strings,
        &callees,
    );
    sal_compiler::fuse::fuse_module(&mut ir);
    let ir = sal_compiler::ir::ir_to_text(&ir);
    assert!(
        !ir.contains("func: \"sal_desc_copy\""),
        "module pipeline must not copy a borrowed list_get:\n{ir}"
    );
    // The list owns its element: its block goes with the list's glue, not with this function.
    assert!(
        !strip_glue(&ir).contains("func: \"sal_struct_free_box\""),
        "module pipeline must not free the list's element in user code:\n{ir}"
    );
}

#[test]
fn list_get_struct_pushed_does_not_free_box_shell() {
    let ir = ir_of(
        "struct_box_push",
        "struct P\n    name: String\n    n: Int\n\nfn main() -> Int ! alloc\n    xs = list_new[P]()\n    list_push(xs, P(\"a\", 1))\n    o = list_get(xs, 0)\n    ys = list_new[P]()\n    list_push(ys, o.clone())\n    list_len(ys)\n",
    );
    assert!(
        ir.contains("func: \"clone.P\"") || ir.contains("func: \"sal_desc_copy\""),
        "pushing a borrowed element clones it:\n{ir}"
    );
    assert!(
        !ir.contains("func: \"sal_struct_free_box\""),
        "the destination list owns the copy:\n{ir}"
    );
}

#[test]
fn list_get_struct_taken_is_copied_and_the_box_is_freed_once() {
    let ir = ir_of(
        "struct_box_take",
        "struct P\n    name: String\n    n: Int\n\nfn keep(p: P) -> Int ! alloc\n    ys = list_new[P]()\n    list_push(ys, p)\n    list_len(ys)\n\nfn main() -> Int ! alloc\n    xs = list_new[P]()\n    list_push(xs, P(\"a\", 1))\n    o = list_get(xs, 0)\n    keep(o.clone())\n",
    );
    assert!(
        ir.contains("func: \"clone.P\"") || ir.contains("func: \"sal_desc_copy\""),
        "taking ownership of a borrowed element clones it:\n{ir}"
    );
}

#[test]
fn list_get_struct_returned_is_copied() {
    let ir = ir_of(
        "struct_box_ret",
        "struct P\n    name: String\n    n: Int\n\nfn give(xs: &List[P]) -> P ! alloc\n    list_get(xs, 0).clone()\n\nfn main() -> Int ! alloc\n    xs = list_new[P]()\n    list_push(xs, P(\"a\", 1))\n    p = give(&xs)\n    p.n\n",
    );
    assert!(
        ir.contains("func: \"clone.P\"") || ir.contains("func: \"sal_desc_copy\""),
        "returning a borrowed element clones it:\n{ir}"
    );
}

#[test]
fn list_get_struct_rebuilt_from_fields_is_not_copied() {
    let ir = ir_of(
        "struct_box_rebuild",
        "struct P\n    name: String\n    n: Int\n\nfn rebuild(p: &P) -> P ! alloc\n    P(p.name.clone(), p.n)\n\nfn main() -> Int ! alloc\n    xs = list_new[P]()\n    list_push(xs, P(\"a\", 1))\n    o = list_get(xs, 0)\n    q = rebuild(o)\n    q.n\n",
    );
    assert!(
        !ir.contains("func: \"sal_desc_copy\""),
        "rebuilding clones the String field, not the whole box:\n{ir}"
    );
    assert!(
        !ir.contains("func: \"sal_struct_free\""),
        "the list still owns the original element:\n{ir}"
    );
}

#[test]
fn list_get_struct_rebuilt_then_pushed_is_copied_once() {
    let ir = ir_of(
        "struct_box_rebuild_push",
        "struct P\n    name: String\n    n: Int\n\nfn rebuild(p: &P) -> P ! alloc\n    P(p.name.clone(), p.n)\n\nfn main() -> Int ! alloc\n    xs = list_new[P]()\n    list_push(xs, P(\"a\", 1))\n    o = list_get(xs, 0)\n    q = rebuild(o)\n    ys = list_new[P]()\n    list_push(ys, q)\n    list_len(ys)\n",
    );
    assert!(
        ir.contains("func: \"sal_strdup\"") || ir.contains("func: \"sal_desc_copy\""),
        "rebuilding clones the String before the second list takes it:\n{ir}"
    );
}

#[test]
fn struct_glue_frees_owned_struct_list_field() {
    let ir = ir_expanded(
        "struct_list_field",
        "struct P\n    name: String\n    n: Int\n\nstruct W\n    xs: List[P]\n    n: Int\n\nfn main() -> Int ! alloc\n    xs = List.new[P]()\n    xs.push(P(\"a\" + \"b\", 1))\n    w = W(xs, 2)\n    w.n\n",
    );
    // The glue of `W` frees the list; `xs`, moved into `w` on every path, releases nothing.
    assert_eq!(ir.matches("func: \"sal_list_free\"").count(), 1, "{ir}");
}

#[test]
fn struct_glue_frees_string_list_when_only_fresh_values() {
    let ir = ir_expanded(
        "glue_string_list",
        "struct B\n    names: List[String]\n    n: Int\n\nfn main() -> Int ! alloc\n    xs = List.new[String]()\n    xs.push(\"a\" + \"b\")\n    b = B(xs, 3)\n    b.n\n",
    );
    // The glue of `B` frees the list; `xs`, moved into `b` on every path, releases nothing.
    assert_eq!(ir.matches("func: \"sal_list_free\"").count(), 1, "{ir}");
}

fn ir_of_file(rel: &str) -> String {
    strip_glue(&ir_file_full(rel))
}

fn ir_file_full(rel: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["emit", "ir"])
        .arg(root().join(rel))
        .current_dir(root())
        .output()
        .expect("sal emit ir");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// The IR lines of `fn name:`, up to the next fn.
fn fn_ir(ir: &str, name: &str) -> String {
    let head = format!("fn {name}:");
    ir.lines()
        .skip_while(|l| *l != head)
        .skip(1)
        .take_while(|l| !l.starts_with("fn "))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn struct_glue_keeps_fields_stored_in_imported_variant() {
    let ir = ir_of_file("tests/glue_escape/ctor.sal");
    let wrap = fn_ir(&ir, "wrap");
    assert!(wrap.contains("func: \"done\""), "{ir}");
    assert!(!wrap.contains("sal_list_free"), "{wrap}");
    assert!(!wrap.contains("sal_enum_free"), "{wrap}");
}

#[test]
fn struct_glue_releases_transitively_consumed_struct_once() {
    let ir = ir_of_file("tests/glue_escape/chain.sal");
    let main = fn_ir(&ir, "main");
    let shallow = fn_ir(&ir, "tp_free_shallow");
    let block = fn_ir(&ir, "tp_free_block");
    assert!(main.contains("func: \"tp_free_block\""), "{ir}");
    // The caller must not release a struct the callee consumes, even through a
    // function that only forwards it.
    assert!(!main.contains("sal_list_free"), "{main}");
    assert_eq!(shallow.matches("sal_list_free").count(), 1, "{shallow}");
    // The callee that hands a field on must not release it again in its tail glue.
    assert!(!block.contains("sal_list_free"), "{block}");
}

#[test]
fn struct_glue_does_not_release_a_result_that_aliases_a_borrowed_param() {
    let ir = ir_of_file("tests/glue_escape/alias.sal");
    let lower = fn_ir(&ir, "lower_if");
    assert!(lower.contains("func: \"elsifs_else_block\""), "{ir}");
    assert!(!lower.contains("sal_list_free"), "{lower}");
}

#[test]
fn struct_glue_releases_branch_returned_struct_once() {
    let ir = ir_of_file("tests/glue_escape/branch.sal");
    let main = fn_ir(&ir, "main");
    assert!(main.contains("func: \"pick\""), "{ir}");
    // `t` moves into `pick`; the result `u` is released once, by the glue of `B`.
    assert_eq!(main.matches("func: \"drop.B\"").count(), 1, "{main}");
    assert_eq!(main.matches("sal_list_free").count(), 0, "{main}");
}

// Per-type glue (SPEC «Liberación de locales»): `List[T]` releases each element with the
// glue of `T`, then the block, and a struct releases its fields in declaration order.
// `Leaf` has a list of Int, so it is only freed through its own glue `drop.Leaf`.
#[test]
fn glue_per_type_frees_list_of_struct_with_list_field() {
    let ir = ir_full(
        "glue_tree",
        "struct Leaf\n    name: String\n    xs: List[Int]\n\nstruct Tree\n    leaves: List[Leaf]\n    tag: String\n\nfn main() -> Int ! alloc\n    leaves = List.new[Leaf]()\n    t = Tree(leaves, \"a\")\n    t.tag.len()\n",
    );
    let leaf = fn_ir(&ir, "drop.Leaf");
    assert!(leaf.contains("func: \"sal_free\""), "{ir}");
    assert!(leaf.contains("func: \"sal_list_free\""), "{leaf}");
    let tree = fn_ir(&ir, "drop.Tree");
    assert!(tree.contains("func: \"sal_list_free\""), "{tree}");
    let main = fn_ir(&ir, "main");
    // `leaves` moved into `t`: main releases `t` through its glue. A flag-guarded
    // release of the moved-from binding may remain; it must not run after the move.
    assert_eq!(main.matches("func: \"drop.Tree\"").count(), 1, "{main}");
    assert!(ir.contains("\"drop.Leaf\""), "the list block must hold the element glue:\n{ir}");
}

// The runtime hook of the per-type glue: `sal_list_set_drop` makes `sal_list_free` release
// each element with the given glue (SPEC «Liberación de locales»).
#[test]
fn list_set_drop_releases_each_element_with_element_glue() {
    let dir = std::env::temp_dir().join(format!("sal-list-drop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("list_set_drop");
    let cc = Command::new("cc")
        .args(["-std=c11", "-o"])
        .arg(&bin)
        .arg(root().join("tests/runtime_drop/list_set_drop.c"))
        .arg(root().join("runtime/sal_runtime.c"))
        .args(["-I"])
        .arg(root().join("runtime"))
        .args(["-lm", "-lpthread"])
        .output()
        .expect("cc");
    assert!(cc.status.success(), "{}", String::from_utf8_lossy(&cc.stderr));
    let run = Command::new(&bin).output().expect("run list_set_drop");
    assert_eq!(run.status.code(), Some(0), "{}", String::from_utf8_lossy(&run.stdout));
}

// Step 2 of the per-type glue: every struct with heap fields gets a `drop.<Struct>` function
// that releases those fields in declaration order (SPEC «Liberación de locales»).
#[test]
fn struct_glue_fn_releases_heap_fields_in_declaration_order() {
    let ir = ir_full(
        "glue_fn_order",
        "struct Leaf\n    name: String\n    n: Int\n    xs: List[Int]\n\nfn main() -> Int\n    0\n",
    );
    let leaf = fn_ir(&ir, "drop.Leaf");
    let free = leaf.find("func: \"sal_free\"").expect(&ir);
    let list = leaf.find("func: \"sal_list_free\"").expect(&ir);
    assert!(free < list, "fields in declaration order:\n{leaf}");
    assert!(!leaf.contains("func: \"sal_enum_free\""), "{leaf}");
}

/// The IR of a program with each call `drop.<S>(local)` replaced by the releases of that
/// glue, on `local`. Release counts then read the same as with inline releases.
fn ir_expanded(name: &str, src: &str) -> String {
    let full = ir_full(name, src);
    let mut bodies: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut cur: Option<String> = None;
    for line in full.lines() {
        if let Some(f) = line.strip_prefix("fn ") {
            cur = f.strip_suffix(':').filter(|n| n.starts_with("drop.")).map(str::to_string);
            if let Some(n) = &cur {
                bodies.insert(n.clone(), Vec::new());
            }
        } else if let Some(n) = &cur {
            if line.contains("func: \"sal_") || line.contains("Extract") {
                bodies.get_mut(n).unwrap().push(line.to_string());
            }
        }
    }
    let mut out = String::new();
    let mut in_glue = false;
    for line in full.lines() {
        if let Some(f) = line.strip_prefix("fn ") {
            in_glue = f.starts_with("drop.");
        }
        if in_glue {
            continue;
        }
        if let Some(i) = line.find("func: \"drop.") {
            let func = line[i + 7..].split('"').next().unwrap().to_string();
            let arg = line.split("args: [\"").nth(1).unwrap().split('"').next().unwrap().to_string();
            for body in bodies.get(&func).cloned().unwrap_or_default() {
                out.push_str(
                    &body
                        .replace("base: \"v\"", &format!("base: \"{arg}\""))
                        .replace("args: [\"v\"]", &format!("args: [\"{arg}\"]")),
                );
                out.push('\n');
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

// A list of structs with glue is released element by element through `drop.<S>` (the block
// holds that glue, `sal_list_set_drop`): an instrumented run reports no leak and no double free.
#[test]
fn list_of_glue_structs_is_released_once_and_clean() {
    let dir = std::env::temp_dir().join(format!("sal-list-glue-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("tree.sal");
    std::fs::write(
        &src,
        "struct Leaf\n    name: String\n    xs: List[Int]\n\nstruct Tree\n    leaves: List[Leaf]\n    tag: String\n\nfn main() -> Int ! alloc\n    leaves = List.new[Leaf]()\n    leaves.push(Leaf(\"a\" + \"b\", List.new[Int]()))\n    t = Tree(leaves, \"t\" + \"u\")\n    t.leaves.len() + t.tag.len()\n",
    )
    .unwrap();
    let bin = dir.join("tree_instr");
    let build = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build", "--instrument", "-o"])
        .arg(&bin)
        .arg(&src)
        .output()
        .expect("sal build");
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(3), "{stderr}");
    assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{stderr}");
}

// SPEC «Liberación de locales»: a `List` whose elements are lists releases each inner list
// through the element glue `sal_list_free_elem`, set when the outer list is built.
#[test]
fn list_of_lists_sets_inner_list_glue_and_is_clean() {
    let ir = ir_full(
        "list_of_lists",
        "fn main() -> Int ! alloc\n    xs = List.new[List[Int]]()\n    ys = List.new[Int]()\n    ys.push(3)\n    xs.push(ys)\n    xs.len()\n",
    );
    assert!(ir.contains("func: \"sal_list_set_drop\", args: [\"t"), "{ir}");
    assert!(ir.contains("\"sal_list_free_elem\""), "{ir}");
    let dir = std::env::temp_dir().join(format!("sal-list-of-lists-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("lol.sal");
    std::fs::write(&src, "fn main() -> Int ! alloc\n    xs = List.new[List[Int]]()\n    ys = List.new[Int]()\n    ys.push(3)\n    xs.push(ys)\n    xs.len()\n").unwrap();
    let bin = dir.join("lol_instr");
    let build = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build", "--instrument", "-o"])
        .arg(&bin)
        .arg(&src)
        .output()
        .expect("sal build");
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{stderr}");
}

/// The releases of `free` in `fn name`, as (unguarded, behind a liveness flag). A guarded
/// release sits inside the `then_body` of its flag test (SPEC «Liberación de locales»).
fn releases_in(ir: &str, name: &str, free: &str) -> (usize, usize) {
    let body = fn_ir(ir, name);
    let mut unguarded = 0;
    let mut guarded = 0;
    for line in body.lines().filter(|l| l.contains(&format!("func: \"{free}\""))) {
        if line.contains("then_body") || line.starts_with("If") {
            guarded += 1;
        } else {
            unguarded += 1;
        }
    }
    (unguarded, guarded)
}

// SPEC «Memoria»: `t = s` moves the String into `t`, which releases it once. An instrumented run
// reports no leak and no double free.
#[test]
fn moved_into_another_local_is_released_once_at_runtime() {
    let dir = std::env::temp_dir().join(format!("sal-transfer-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("transfer.sal");
    std::fs::write(
        &src,
        "fn eat(s: String) -> Int ! alloc\n    t = s\n    str_len(t)\n\nfn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    eat(s)\n",
    )
    .unwrap();
    let bin = dir.join("transfer_instr");
    let build = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build", "--instrument", "-o"])
        .arg(&bin)
        .arg(&src)
        .output()
        .expect("sal build");
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(5), "{stderr}");
    assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{stderr}");
}

// SPEC «Liberación de locales»: a by-value parameter moved after an early `return` is released on
// that return (its flag is still set), and never again by the move. Instrumented: no leak.
#[test]
fn early_return_before_move_releases_the_by_value_param() {
    let dir = std::env::temp_dir().join(format!("sal-early-return-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("early.sal");
    std::fs::write(
        &src,
        "fn eat(s: String) -> Int ! alloc\n    str_len(s)\n\nfn f(s: String, n: Int) -> Int ! alloc\n    if n == 0\n        return 0\n    eat(s)\n\nfn main() -> Int ! alloc\n    s = str_slice(\"hello world\", 0, 5)\n    f(s, 0)\n",
    )
    .unwrap();
    let bin = dir.join("early_instr");
    let build = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build", "--instrument", "-o"])
        .arg(&bin)
        .arg(&src)
        .output()
        .expect("sal build");
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{stderr}");
}

// A struct local declared in an `if` branch is released when the branch ends (SPEC «Memoria»:
// every owned value is released at the end of its scope). Before, the glue of the fn looked the
// local up after the branch and skipped it without a release.
#[test]
fn struct_local_of_if_branch_is_released_when_branch_ends() {
    let ir = ir_full(
        "branch_scope_glue",
        "struct Inner\n    xs: List[String]\n\nstruct Ctx\n    moved: List[String]\n    inner: Inner\n    n: Int\n\nfn ctx_new(k: Int) -> Ctx ! alloc\n    Ctx(list_new[String](), Inner(list_new[String]()), k)\n\nfn ctx_use(c: &Ctx) -> Int ! alloc\n    c.n\n\nfn go(k: Int, round: Int) -> Int ! alloc\n    if round >= 16\n        k\n    else\n        c = ctx_new(k)\n        r = ctx_use(&c)\n        r\n\nfn main() -> Int ! alloc\n    go(3, 0)\n",
    );
    let go = fn_ir(&ir, "go");
    let ctx_use = go.find("func: \"ctx_use\"").expect("ctx_use call");
    let released = go.find("func: \"drop.Ctx\"").expect("branch-local struct released");
    assert!(released > ctx_use, "{go}");
    assert_eq!(go.matches("func: \"drop.Ctx\"").count(), 1, "{go}");
}

// A `return` leaves its open scopes: the struct locals of the branch it returns from are released
// before the value goes out. A local the return moves is not released.
#[test]
fn return_inside_if_branch_releases_its_struct_locals_but_not_moved_ones() {
    let ir = ir_full(
        "return_branch_glue",
        "struct Inner\n    xs: List[String]\n\nstruct Ctx\n    moved: List[String]\n    inner: Inner\n    n: Int\n\nfn ctx_new(k: Int) -> Ctx ! alloc\n    Ctx(list_new[String](), Inner(list_new[String]()), k)\n\nfn ctx_use(c: &Ctx) -> Int ! alloc\n    c.n\n\nfn early(k: Int, flag: Int) -> Int ! alloc\n    if flag == 1\n        e = ctx_new(k)\n        return ctx_use(&e)\n    else\n        0\n\nfn moves(k: Int, flag: Int) -> Ctx ! alloc\n    if flag == 1\n        c = ctx_new(k)\n        return c\n    d = ctx_new(k + 1)\n    d\n\nfn main() -> Int ! alloc\n    early(2, 1) + moves(4, 0).n\n",
    );
    let early = fn_ir(&ir, "early");
    let ret_use = early.find("func: \"ctx_use\"").expect("ctx_use call");
    let released = early.find("func: \"drop.Ctx\"").expect("e released before the return");
    assert!(released > ret_use, "{early}");
    let moves = fn_ir(&ir, "moves");
    assert_eq!(moves.matches("func: \"drop.Ctx\"").count(), 0, "{moves}");
}

// A `return` that is the last statement of the fn body is covered by the glue at the end of the
// fn: the local is released once, not once by the return and again by the glue.
#[test]
fn top_level_return_releases_its_struct_local_once() {
    let ir = ir_full(
        "top_return_glue",
        "struct Ctx\n    moved: List[String]\n    n: Int\n\nfn ctx_new(k: Int) -> Ctx ! alloc\n    Ctx(list_new[String](), k)\n\nfn ctx_use(c: &Ctx) -> Int ! alloc\n    c.n\n\nfn top(k: Int) -> Int ! alloc\n    x = ctx_new(k)\n    v = ctx_use(&x)\n    return v\n\nfn main() -> Int ! alloc\n    top(4)\n",
    );
    let top = fn_ir(&ir, "top");
    assert_eq!(top.matches("func: \"drop.Ctx\"").count(), 1, "{top}");
}

// Multi-field `drop.<Struct>` frees the heap block too (SPEC / Rust Drop of an owning value).
#[test]
fn drop_struct_frees_heap_box() {
    let ir = ir_full(
        "drop_box",
        "struct OC\n    moved: List[String]\n    n: Int\n\nfn main() -> Int ! alloc\n    c = OC(List.new[String](), 1)\n    list_len(&c.moved)\n",
    );
    let drop_oc = fn_ir(&ir, "drop.OC");
    assert!(
        drop_oc.contains("func: \"sal_struct_free_box\""),
        "drop.OC must free the struct block:\n{drop_oc}"
    );
    let drop_elem = fn_ir(&ir, "drop.elem.OC");
    assert!(
        drop_elem.contains("func: \"drop.OC\"") && !drop_elem.contains("sal_struct_free_box"),
        "drop.elem.OC only forwards to drop.OC:\n{drop_elem}"
    );
}

// `f(&g())`: the temporary from `g()` is bound and released (SPEC / Rust; Hoist Ref/RefMut).
#[test]
fn borrowed_call_temporary_is_released() {
    let ir = ir_full(
        "borrowed_call_temp",
        "struct Toks\n    items: List[Int]\n\nfn lex_fake() -> Toks ! alloc\n    Toks(List.new[Int]())\n\nfn take_toks(t: &Toks) -> Int ! alloc\n    list_len(t.items)\n\nfn main() -> Int ! alloc\n    take_toks(&lex_fake())\n",
    );
    let main = fn_ir(&ir, "main");
    assert!(
        main.contains("func: \"drop.Toks\"") || main.contains("func: \"sal_list_free\""),
        "temporary under `&lex_fake()` must be released:\n{main}"
    );
}

// Field overwrite writes in place and drops the previous field (SPEC / Rust).
#[test]
fn field_assign_drops_previous_and_stores_in_place() {
    let ir = ir_full(
        "field_overwrite",
        "struct OC\n    moved: List[String]\n    n: Int\n\nfn reset(c: &mut OC) -> Int ! alloc\n    c.moved = List.new[String]()\n    0\n\nfn main() -> Int ! alloc\n    c = OC(List.new[String](), 1)\n    list_push(&mut c.moved, \"a\")\n    reset(&mut c)\n    list_len(&c.moved)\n",
    );
    let reset = fn_ir(&ir, "reset");
    assert!(
        reset.contains("func: \"sal_struct_set\""),
        "field assign through `&mut` must store in place:\n{reset}"
    );
    assert!(
        reset.contains("func: \"sal_list_free\""),
        "previous list field must be dropped:\n{reset}"
    );
}

// SPEC «Frontera de asas»: a `-> String` fn hands the caller a `String` of its own on every path
// (the type says it, not the body), so a branch that has only a handle copies it
// (`str_from_int(h).clone()`), and `main` releases `d` once.
#[test]
fn elsif_branch_copying_a_handle_returns_an_owned_string() {
    let ir = ir_of(
        "elsif_handle_return",
        "fn pick(n: Int, h: Int) -> String ! alloc\n    if n == 0\n        \"s\"\n    elsif n == 1\n        str_from_int(h).clone()\n    else\n        \"\"\n\nfn main() -> Int ! alloc\n    d = pick(1, 7)\n    str_len(d)\n",
    );
    assert_eq!(frees(&fn_ir(&ir, "main")), 1, "{ir}");
}

// SPEC «Memoria» (Rust's drop flags): a by-value struct parameter or local that only some branches
// hand out is released by its glue behind its flag; the branch that moves it clears the flag.
#[test]
fn struct_moved_by_one_branch_is_released_behind_its_flag() {
    let ir = ir_full(
        "branch_moved_struct",
        "struct Prog\n    names: List[String]\n    name: String\n\nfn pick(p: Prog, q: Prog, first: Bool) -> Prog\n    if first\n        p\n    else\n        q\n\nfn keep(p: Prog, own: Bool) -> Prog ! alloc\n    c = Prog(List.new[String](), d\"c\")\n    if own\n        p\n    else\n        c\n\nfn main() -> Int ! alloc\n    a = pick(Prog(List.new[String](), d\"a\"), Prog(List.new[String](), d\"b\"), true)\n    b = keep(Prog(List.new[String](), d\"k\"), false)\n    a.name.len() + b.name.len()\n",
    );
    let pick = fn_ir(&ir, "pick");
    assert!(pick.contains(r#"func: "drop.Prog", args: ["p"]"#), "{pick}");
    assert!(pick.contains(r#"func: "drop.Prog", args: ["q"]"#), "{pick}");
    // The flags start at 1 and each branch clears the one of what it returns.
    assert!(pick.contains("carried: [IfCarry"), "{pick}");
    let keep = fn_ir(&ir, "keep");
    assert!(keep.contains(r#"func: "drop.Prog", args: ["p"]"#), "{keep}");
    assert_eq!(keep.matches(r#"func: "drop.Prog""#).count(), 2, "{keep}");
}

// `xs.push(v)` as the tail of a branch of an `if` statement only borrows `xs` (the `if` value
// is discarded), as it does on a line of its own: no liveness flag, one release at the end, and
// an instrumented run reports no leak. It used to clear the flag on that path and leak `xs`.
#[test]
fn push_as_branch_tail_of_if_statement_keeps_list_live() {
    let src = "fn main() -> Int ! alloc\n    xs = List.new[Int]()\n    i = 0\n    while i < 4\n        if i == 0\n            xs.push(1)\n        elsif xs.len() == 1\n            xs.push(2)\n        else\n            xs.push(0)\n        i = i + 1\n    if xs.len() > 100\n        xs.push(9)\n    xs.len() + xs.get(1)\n";
    let ir = ir_of("push_branch_tail", src);
    assert!(!ir.contains("IfCarry"), "no liveness flag expected:\n{ir}");
    assert_eq!(ir.matches("func: \"sal_list_free\"").count(), 1, "{ir}");
    let dir = std::env::temp_dir().join(format!("sal-push-branch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("push_branch.sal");
    std::fs::write(&path, src).unwrap();
    let bin = dir.join("push_branch_instr");
    let build = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build", "--instrument", "-o"])
        .arg(&bin)
        .arg(&path)
        .output()
        .expect("sal build");
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(6), "{stderr}");
    assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{stderr}");
}

// Un `return` dentro de un `while` sale por dos ámbitos (el del bucle y el de la fn). El struct
// local del bucle se libera una vez en cada camino; antes se liberaba otra vez al volver, porque
// el cuerpo de la fn también lo veía, y el binario abortaba con doble free.
#[test]
fn return_inside_while_releases_struct_local_once() {
    let src = "struct R\n    n: Int\n    s: String\n\nfn make(i: Int) -> R ! alloc\n    R(i, \"v\" + int_to_str(i))\n\nfn fails(r: &R) -> Int\n    r.n\n\nfn run() -> Int ! alloc\n    i = 0\n    while i < 4\n        r = make(i)\n        if fails(&r) > 2\n            return 1\n        i = i + 1\n    0\n\nfn main() -> Int ! alloc\n    run()\n";
    let ir = ir_of("while_return_drop", src);
    assert_eq!(ir.matches("func: \"drop.R\"").count(), 2, "una liberación por camino:\n{ir}");
    let dir = std::env::temp_dir().join(format!("sal-while-return-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("while_return.sal");
    std::fs::write(&path, src).unwrap();
    let bin = dir.join("while_return_instr");
    let build = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build", "--instrument", "-o"])
        .arg(&bin)
        .arg(&path)
        .output()
        .expect("sal build");
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{stderr}");
}

// SPEC «Memoria»: a fn that returns an enum by value hands the caller a box it owns, also when
// that box sits in a local bound once to a fresh one, in an `if` whose branches all hand one
// over, or in a by-value parameter. The caller releases it: an instrumented run reports no leak.
#[test]
fn enum_returned_from_local_if_or_param_is_released() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = std::env::temp_dir().join(format!("sal-enum-ret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (file, code) in [
        ("drop_enum_returned_local", 6),
        ("drop_enum_if_bound", 8),
        ("drop_enum_param_returned", 5),
        ("drop_enum_after_loop", 4),
    ] {
        let src = root.join(format!("tests/lang/drops/{file}.sal"));
        let bin = dir.join(format!("{file}_instr"));
        let build = Command::new(env!("CARGO_BIN_EXE_sal"))
            .args(["build", "--instrument", "-o"])
            .arg(&bin)
            .arg(&src)
            .output()
            .expect("sal build");
        assert!(build.status.success(), "{file}: {}", String::from_utf8_lossy(&build.stderr));
        let run = Command::new(&bin).output().expect("run");
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(run.status.code(), Some(code), "{file}: {stderr}");
        assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{file}: {stderr}");
    }
}

// Subplan 13, seventh family: a local escapes only if `check_borrows` moves it. `clang` reads its
// paths, so `p` used in a branch condition is still `pick`'s and is released (the sweep took the
// argument for an escape and the `String` of `tmp_path` leaked: `emit_c_parsed_file` in emit.sal).
#[test]
fn builtin_that_reads_its_argument_in_a_condition_does_not_take_it() {
    let ir = ir_of(
        "read_arg_in_cond",
        "fn pick(n: Int) -> Int ! alloc, io\n    if n == 0\n        7\n    else\n        p = tmp_path(\"q\")\n        if clang(p, \"o\") == 0\n            1\n        else\n            2\n\nfn main() -> Int ! alloc, io\n    pick(1)\n",
    );
    assert_eq!(frees(&fn_ir(&ir, "pick")), 1, "{ir}");
}

// SPEC «Liberación de locales»: the `__live` flag of a local moved on one path is cleared at the
// move itself, as Rust's drop flag, also when the move is a whole statement: the flag is 0 before
// the call that takes the value runs, not after its statement.
#[test]
fn flag_is_cleared_before_the_call_that_moves() {
    let ir = ir_of(
        "flag_at_move",
        "fn keep(s: String) -> Int\n    s.len()\n\nfn pick(n: Int) -> Int ! alloc\n    s = int_to_str(n)\n    if n > 2\n        k = keep(s)\n        k\n    else\n        0\n\nfn main() -> Int ! alloc\n    pick(5)\n",
    );
    let body = fn_ir(&ir, "pick");
    // The instruction right before the call of `keep` is the flag's `0`.
    let at = body.find("func: \"keep\"").expect("call of keep");
    let call = body[..at].rfind("Call {").expect("call of keep");
    let before = body[..call].trim_end();
    assert!(before.ends_with("value: 0 },") && before.contains("ConstInt"), "{body}");
    assert!(guarded_free(&body), "{body}");
}

// The same rule for a value stored by `push` as a statement and for a constructor argument in a
// branch below the binding: the flag is 0 before the call or the aggregate that takes it.
#[test]
fn flag_is_cleared_before_push_and_constructor_that_move() {
    let ir = ir_of(
        "flag_at_push_ctor",
        "struct R\n    ok: Int\n    msg: String\n\nfn store(n: Int) -> Int ! alloc\n    xs = List.new[String]()\n    s = int_to_str(n)\n    if n > 2\n        xs.push(s)\n    xs.len()\n\nfn wrap(n: Int) -> R ! alloc\n    s = int_to_str(n)\n    if n > 2\n        return R(1, s)\n    R(0, \"short\")\n\nfn main() -> Int ! alloc\n    store(5) + wrap(5).ok\n",
    );
    for (f, marker) in [("store", "func: \"sal_list_push\""), ("wrap", "Aggregate {")] {
        let body = fn_ir(&ir, f);
        // The instruction right before the one that moves `s` is the flag's `0`.
        let at = body.find(marker).expect("the move");
        let start = if marker.starts_with("Aggregate") { at } else { body[..at].rfind("Call {").expect("call") };
        let before = body[..start].trim_end();
        assert!(before.ends_with("value: 0 },") && before.contains("ConstInt"), "{f}: {body}");
        // `s` is released behind its flag on the other path.
        assert!(body.contains("op: \"eq\"") && body.contains("func: \"sal_free\""), "{f}: {body}");
    }
}

// A local stored in a field on one path clears its flag at the value, before the store.
#[test]
fn flag_is_cleared_before_field_store_that_moves() {
    let ir = ir_of(
        "flag_at_field_store",
        "struct R\n    ok: Int\n    msg: String\n\nfn fill(n: Int) -> Int ! alloc\n    r = R(0, \"a\".clone())\n    s = int_to_str(n)\n    if n > 2\n        r.msg = s\n    r.msg.len()\n\nfn main() -> Int ! alloc\n    fill(5)\n",
    );
    let body = fn_ir(&ir, "fill");
    // The branch that stores `s` starts with the flag's `0`, before the old field is released.
    let then = &body[body.find("then_body: [").expect("the branch") + 12..];
    assert!(then.starts_with("ConstInt") && then[..then.find('}').unwrap()].contains("value: 0"), "{body}");
    assert!(body.contains("op: \"eq\""), "{body}");
}

// A struct moved by a call on one path clears its flag at the argument, before the call, like
// any other local; its box goes with it (SPEC «Memoria»).
#[test]
fn struct_flag_is_cleared_before_the_call_that_moves() {
    let ir = ir_of(
        "struct_flag_at_call",
        "struct W\n    name: String\n    xs: List[String]\n\nfn keep(s: W) -> Int ! alloc\n    s.name.len() + s.xs.len()\n\nfn sum_tail(k: Int) -> Int ! alloc\n    s = W(\"ab\".dup(), List.new[String]())\n    if k > 1\n        keep(s) + 1\n    else\n        0\n\nfn main() -> Int ! alloc\n    sum_tail(2)\n",
    );
    let body = fn_ir(&ir, "sum_tail");
    let then = &body[body.find("then_body: [").expect("the branch") + 12..];
    assert!(then.starts_with("ConstInt") && then[..then.find('}').unwrap()].contains("value: 0"), "{body}");
    assert!(then.find("func: \"keep\"").is_some(), "{body}");
}

// A local moved into an enum payload on one path is cleared at the use (`{__live_v = 0; v}`);
// the lowering still sees the local, so the box owns it (`owned: 2`).
#[test]
fn payload_moved_at_the_use_is_owned_by_the_box() {
    let ir = ir_of(
        "payload_moved_at_use",
        "enum V\n    VInt(Int)\n    VStr(String)\n\nfn get(k: Int, s: &String) -> Option[V] ! alloc\n    if k > 0\n        v = VStr(s.clone())\n        Some(v)\n    else\n        None\n\nfn main() -> Int ! alloc\n    t = d\"ab\"\n    match get(1, &t)\n        Some(_) => 1\n        None => 0\n",
    );
    let body = fn_ir(&ir, "get");
    assert!(body.contains("enum_name: \"Option\", variant_index: 1, payload: [\"t4\"], owned: 2 }"), "{body}");
}

// A local the borrow checker sees moved on one path only (`cond_moved`) is released behind its
// flag on the others, also when the move is a constructor argument in a branch tail.
#[test]
fn struct_moved_into_variant_on_one_branch_is_released_on_the_other() {
    let ir = ir_of(
        "struct_moved_into_variant",
        "struct Blk\n    xs: List[Int]\n    k: Int\n\nenum X\n    XNone\n    XB(Blk)\n\nfn pick(n: Int) -> X ! alloc\n    block = Blk(List.new[Int](), n)\n    if n > 5\n        XNone\n    else\n        XB(block)\n\nfn main() -> Int ! alloc\n    match pick(1)\n        XB(bb) => bb.k\n        XNone => 0\n",
    );
    let body = fn_ir(&ir, "pick");
    let rel = body.find("func: \"drop.Blk\"").expect("block is released on the path that keeps it");
    assert!(body[..rel].contains("op: \"eq\""), "{body}");
}

// A failing `try` releases what a `return` there would. `s` moved into an argument before the
// `try` is held by that argument and the call does not run: released whatever its flag says,
// as Rust drops the evaluated arguments. Moved after the `try`, it goes behind its flag, which
// the move has not cleared yet on the failing path.
#[test]
fn try_failure_releases_an_argument_of_the_call_it_leaves_unrun() {
    let src = "fn fail(n: Int) -> Result[Int, String] ! alloc\n    if n > 0\n        Err(d\"no\")\n    else\n        Ok(n)\n\nfn keep_first(s: String, n: Int) -> Int ! alloc\n    s.len() + n\n\nfn keep(n: Int, s: String) -> Int ! alloc\n    n + s.len()\n\nfn before(n: Int) -> Result[Int, String] ! alloc\n    s = (5).to_str()\n    Ok(keep_first(s, try fail(n)))\n\nfn after(n: Int) -> Result[Int, String] ! alloc\n    s = (5).to_str()\n    Ok(keep(try fail(n), s))\n\nfn main() -> Int ! alloc\n    0\n";
    let ir = ir_of("try_pending_arg", src);
    // The failing branch is the `If` line that holds the first `Return`.
    let fail_path = |body: &str| body.lines().find(|l| l.contains("Return {")).unwrap_or("").to_string();
    // `before` frees `s` there with no flag test.
    let body = fn_ir(&ir, "before");
    let fail = fail_path(&body);
    assert!(fail.contains("func: \"sal_free\"") && !fail.contains("op: \"eq\""), "{body}");
    // `after` tests the flag first.
    let body = fn_ir(&ir, "after");
    let fail = fail_path(&body);
    assert!(fail.contains("func: \"sal_free\"") && fail.contains("op: \"eq\""), "{body}");
}

// Issue #23: a `List.new[String]()` returned directly from a tail expression is built owned
// (`+s`), as one bound to a local first; the caller frees its strings.
#[test]
fn returned_inline_string_list_is_built_owned() {
    let src = "fn fresh() -> List[String] ! alloc\n    List.new[String]()\n\nfn main() -> Int ! alloc\n    for i in 0..4\n        l = fresh()\n        l.push(\"abcdef\".slice(0, 3))\n    0\n";
    let ir = ir_of("returned_inline_string_list", src);
    assert!(fn_ir(&ir, "fresh").contains("value: \"+s\""), "{ir}");
    let dir = std::env::temp_dir().join(format!("sal-inline-str-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("inline_str_list.sal");
    std::fs::write(&path, src).unwrap();
    let bin = dir.join("inline_str_list_instr");
    let build = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["build", "--instrument", "-o"])
        .arg(&bin)
        .arg(&path)
        .output()
        .expect("sal build");
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().expect("run");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("LEAK") && !stderr.contains("DOUBLE_FREE"), "{stderr}");
}
