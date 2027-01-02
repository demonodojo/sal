use sal_compiler::ir::{FixedOwnedStringArrayLocal, IrFunction, IrInst, IrModule, ir_to_text};
use sal_compiler::llvm::{emit_llvm, LlvmOptions};

#[test]
fn dense_owned_cleanup_emits_a_loop_and_checked_replacement() {
    let (a, init) = FixedOwnedStringArrayLocal::init("array".into(), 2,
        vec!["a".into(), "b".into()], 16).unwrap();
    let instructions = vec![init, a.replace("index".into(), "new_owner".into()),
        a.drop_prefix("count".into()), IrInst::Return { value: "0".into() }];
    let m = IrModule { functions: vec![IrFunction { name: "drop_array_test".into(),
        params: vec!["a".into(), "b".into(), "new_owner".into(), "index".into(), "count".into()],
        instructions, regions: vec![], dim_params: vec![], host_literals: vec![] }],
        any_vtables: vec![], extern_fns: vec![] };
    let ir = ir_to_text(&m);
    assert!(ir.contains("$array_string_replace"));
    assert!(ir.contains("$array_string_drop_prefix"));
    let opts = LlvmOptions { target: sal_compiler::target::Target::Linux,
        instrument: false, extern_user_fns: Default::default(), emit_entry_main: false,
        struct_defs: Default::default(), agg_structs: Default::default(), fn_sigs: Default::default(),
        program_symbols: vec![] };
    let ll = emit_llvm(&m, &opts);
    assert!(ll.contains("icmp ult i64 %index, 2"), "{ll}");
    assert!(ll.contains("icmp ule i64 %count, 2"), "{ll}");
    assert!(ll.contains("sal_arr_drop_remaining_") && ll.contains("phi i64"), "{ll}");
    assert!(ll.contains("store i64 0, ptr %sal_arr_drop_slot_"), "{ll}");
    let release = ll.find("call void @sal_free(ptr %sal_arr_old_ptr_").unwrap();
    let replace = ll.find("store i64 %new_owner, ptr %sal_arr_slot_").unwrap();
    assert!(release < replace, "{ll}");
    assert!(ll.contains("call void @sal_free(ptr %sal_arr_drop_ptr_"), "{ll}");
    assert!(!ll.contains("call void @$array_string_"));
}
