use sal_compiler::ir::{FixedIntArrayLocal, IrFunction, IrInst, IrModule, ir_to_text};
use sal_compiler::llvm::{emit_llvm, LlvmOptions};

fn render(n: u64, values: Vec<String>, write: bool) -> String {
    let (a, init) = FixedIntArrayLocal::init("array".into(), n, values, i64::MAX as u64).unwrap();
    let mut instructions = vec![init];
    if write { instructions.push(a.replace("index".into(), "42".into())); }
    instructions.push(a.read("value".into(), "index".into()));
    instructions.push(IrInst::Return { value: "value".into() });
    let m = IrModule { functions: vec![IrFunction { name: "array_test".into(),
        params: vec!["index".into()], instructions, regions: vec![], dim_params: vec![], host_literals: vec![] }],
        any_vtables: vec![], extern_fns: vec![] };
    assert!(ir_to_text(&m).contains("$array_i64_get"));
    let opts = LlvmOptions { target: sal_compiler::target::Target::Linux,
        instrument: false, extern_user_fns: Default::default(), emit_entry_main: false,
        struct_defs: Default::default(), agg_structs: Default::default(), fn_sigs: Default::default(),
        program_symbols: vec![] };
    emit_llvm(&m, &opts)
}

#[test]
fn emits_native_contiguous_storage_and_checked_access() {
    let ll = render(3, vec!["1".into(), "2".into(), "3".into()], true);
    assert!(ll.contains("alloca [3 x i64], align 8"));
    assert!(ll.contains("icmp ult i64 %index, 3"));
    assert!(ll.contains("getelementptr inbounds [3 x i64]"));
    assert!(ll.contains("call void @sal_panic(ptr @sal_array_oob)"));
    assert!(ll.contains("store i64 42, ptr %sal_arr_slot_"));
    assert!(ll.contains("load i64, ptr %sal_arr_slot_"));
    assert!(!ll.contains("call i64 @$array_i64_"));
}

#[test]
fn empty_and_invalid_layout() {
    let ll = render(0, vec![], false);
    assert!(!ll.contains("alloca [0 x i64]"));
    assert!(ll.contains("icmp ult i64 %index, 0"));
    assert!(FixedIntArrayLocal::init("a".into(), 2, vec!["1".into()], 100).is_err());
    assert!(FixedIntArrayLocal::init("a".into(), 1, vec!["1".into()], 7).is_err());
}

#[test]
fn nested_init_reserves_slot_in_entry_before_conditional() {
    let (_, init) = FixedIntArrayLocal::init("inner_array".into(), 2,
        vec!["11".into(), "22".into()], i64::MAX as u64).unwrap();
    let instructions = vec![
        IrInst::If {
            cond: "index".into(),
            then_body: vec![init],
            else_body: vec![],
            then_val: "0".into(), else_val: "0".into(),
            dest: "branch".into(), carried: vec![],
        },
        IrInst::Return { value: "branch".into() },
    ];
    let m = IrModule { functions: vec![IrFunction { name: "array_branch".into(),
        params: vec!["index".into()], instructions, regions: vec![], dim_params: vec![], host_literals: vec![] }],
        any_vtables: vec![], extern_fns: vec![] };
    let opts = LlvmOptions { target: sal_compiler::target::Target::Linux,
        instrument: false, extern_user_fns: Default::default(), emit_entry_main: false,
        struct_defs: Default::default(), agg_structs: Default::default(), fn_sigs: Default::default(),
        program_symbols: vec![] };
    let ll = emit_llvm(&m, &opts);
    let slot = ll.find("%sal_arr_storage_inner_array = alloca [2 x i64]").unwrap();
    let branch = ll[slot..].find("br i1").unwrap() + slot;
    let store = ll[slot..].find("store i64 11").unwrap() + slot;
    assert!(slot < branch && branch < store, "{ll}");
    assert_eq!(ll.matches("%sal_arr_storage_inner_array = alloca").count(), 1);
}
