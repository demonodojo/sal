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

#[test]
fn partial_initialization_reserves_and_stores_before_advancing_prefix() {
    let (a, reserve) = FixedOwnedStringArrayLocal::reserve("partial".into(), 3, 24).unwrap();
    let instructions = vec![
        reserve,
        a.append("p1".into(), "0".into(), "first".into()),
        a.append("p2".into(), "p1".into(), "second".into()),
        a.drop_prefix("p2".into()),
        IrInst::Return { value: "0".into() },
    ];
    let m = IrModule { functions: vec![IrFunction { name: "partial_array_test".into(),
        params: vec!["first".into(), "second".into()], instructions, regions: vec![],
        dim_params: vec![], host_literals: vec![] }], any_vtables: vec![], extern_fns: vec![] };
    let opts = LlvmOptions { target: sal_compiler::target::Target::Linux,
        instrument: false, extern_user_fns: Default::default(), emit_entry_main: false,
        struct_defs: Default::default(), agg_structs: Default::default(), fn_sigs: Default::default(),
        program_symbols: vec![] };
    let ll = emit_llvm(&m, &opts);
    assert_eq!(ll.matches("%sal_arr_storage_partial = alloca [3 x i64]").count(), 1, "{ll}");
    assert!(ll.contains("icmp ult i64 0, 3") && ll.contains("icmp ult i64 %p1, 3"), "{ll}");
    let first = ll.find("store i64 %first, ptr %sal_arr_slot_").unwrap();
    let advance1 = ll.find("%p1 = add i64 0, 1").unwrap();
    let second = ll.find("store i64 %second, ptr %sal_arr_slot_").unwrap();
    let advance2 = ll.find("%p2 = add i64 %p1, 1").unwrap();
    assert!(first < advance1 && advance1 < second && second < advance2, "{ll}");
    assert!(ll.contains("icmp ule i64 %p2, 3"), "{ll}");
    assert!(!ll.contains("sal_arr_old_word_"), "append must not load or release a previous owner: {ll}");
    assert!(FixedOwnedStringArrayLocal::reserve("bad".into(), 2, 15).is_err());
    assert!(FixedOwnedStringArrayLocal::reserve("".into(), 0, 0).is_err());
    assert!(FixedOwnedStringArrayLocal::reserve("empty".into(), 0, 0).is_ok());
}

#[test]
fn owned_take_checks_prefix_and_liveness_before_clearing_slot() {
    let (a, reserve) = FixedOwnedStringArrayLocal::reserve("holes".into(), 3, 24).unwrap();
    let instructions = vec![
        reserve,
        a.append("p1".into(), "0".into(), "first".into()),
        a.append("p2".into(), "p1".into(), "second".into()),
        a.take("taken".into(), "p2".into(), "index".into()),
        // Refill a hole by replacing zero; cleanup must still visit p2 words.
        a.replace("index".into(), "replacement".into()),
        a.drop_prefix("p2".into()),
        IrInst::Return { value: "taken".into() },
    ];
    let m = IrModule { functions: vec![IrFunction { name: "take_array_test".into(),
        params: vec!["first".into(), "second".into(), "index".into(), "replacement".into()],
        instructions, regions: vec![], dim_params: vec![], host_literals: vec![] }],
        any_vtables: vec![], extern_fns: vec![] };
    let ir = ir_to_text(&m);
    assert!(ir.contains("$array_string_take"));
    let opts = LlvmOptions { target: sal_compiler::target::Target::Linux,
        instrument: false, extern_user_fns: Default::default(), emit_entry_main: false,
        struct_defs: Default::default(), agg_structs: Default::default(), fn_sigs: Default::default(),
        program_symbols: vec![] };
    let ll = emit_llvm(&m, &opts);
    let prefix = ll.find("icmp ule i64 %p2, 3").unwrap();
    let index = ll.find("icmp ult i64 %index, %p2").unwrap();
    let load = ll.find(" = load i64, ptr %sal_arr_take_slot_").unwrap();
    let check = ll.find(" = icmp ne i64 %sal_arr_take_word_").unwrap();
    let clear = ll.find("store i64 0, ptr %sal_arr_take_slot_").unwrap();
    let publish = ll.find("%taken = add i64 %sal_arr_take_word_").unwrap();
    let refill = ll.find("store i64 %replacement, ptr %sal_arr_slot_").unwrap();
    let cleanup = ll.rfind("icmp ule i64 %p2, 3").unwrap();
    assert!(prefix < index && index < load && load < check && check < clear
        && clear < publish && publish < refill && refill < cleanup, "{ll}");
    assert!(!ll[prefix..publish].contains("call void @sal_free"), "{ll}");
    assert!(ll.contains("icmp ne i64 %first, 0"));
    assert!(ll.contains("icmp ne i64 %replacement, 0"));
    assert!(ll.contains("call void @sal_panic(ptr @sal_array_dead)"));
    assert!(ll.contains("store i64 0, ptr %sal_arr_drop_slot_"));
    assert_eq!(ll.matches("alloca [3 x i64]").count(), 1);
    assert!(!ll.contains("call i64 @$array_string_take"));
}

#[test]
fn shared_and_exclusive_string_slot_have_distinct_nonowning_abi() {
    let (a, reserve) = FixedOwnedStringArrayLocal::reserve("owners".into(), 2, 16).unwrap();
    let instructions = vec![
        reserve,
        a.append("p1".into(), "0".into(), "first".into()),
        a.append("p2".into(), "p1".into(), "second".into()),
        a.at("shared".into(), "p2".into(), "0".into()),
        a.at_mut("exclusive".into(), "p2".into(), "1".into()),
        IrInst::Call { dest: Some("old".into()), func: "sal_cell_get".into(), args: vec!["exclusive".into()] },
        IrInst::Call { dest: None, func: "sal_free".into(), args: vec!["old".into()] },
        IrInst::Call { dest: None, func: "sal_cell_set".into(), args: vec!["exclusive".into(), "replacement".into()] },
        a.drop_prefix("p2".into()),
        IrInst::Return { value: "0".into() },
    ];
    let m = IrModule { functions: vec![IrFunction { name: "borrow_array_test".into(),
        params: vec!["first".into(), "second".into(), "replacement".into()],
        instructions, regions: vec![], dim_params: vec![], host_literals: vec![] }],
        any_vtables: vec![], extern_fns: vec![] };
    let opts = LlvmOptions { target: sal_compiler::target::Target::Linux,
        instrument: false, extern_user_fns: Default::default(), emit_entry_main: false,
        struct_defs: Default::default(), agg_structs: Default::default(), fn_sigs: Default::default(),
        program_symbols: vec![] };
    let ll = emit_llvm(&m, &opts);
    let shared = ll.find("%shared = add i64 %sal_arr_take_word_").unwrap();
    let exclusive = ll.find("%exclusive = ptrtoint ptr %sal_arr_take_slot_").unwrap();
    let cleanup = ll.find("store i64 0, ptr %sal_arr_drop_slot_").unwrap();
    assert!(shared < exclusive && exclusive < cleanup, "{ll}");
    assert_eq!(ll.matches("icmp ule i64 %p2, 2").count(), 3, "{ll}");
    assert_eq!(ll.matches(" = icmp ne i64 %sal_arr_take_word_").count(), 2, "{ll}");
    assert!(!ll.contains("store i64 0, ptr %sal_arr_take_slot_"), "{ll}");
    assert!(!ll.contains("call i64 @sal_cell_new("), "{ll}");
    assert!(!ll.contains("call void @sal_cell_free("), "{ll}");
    assert!(ll.contains("call void @sal_free(ptr %sal_arr_drop_ptr_"), "{ll}");
}
