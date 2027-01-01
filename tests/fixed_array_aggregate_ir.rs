use sal_compiler::{layout::{collect_struct_defs, word_aggregate_layout, WordProjection}, parser::parse_with_array_types, ast::Item, ir::{FixedWordAggregateLocal, IrInst}};

#[test]
fn aggregate_ir_uses_contiguous_words_and_checked_static_projection() {
    let p = parse_with_array_types("struct Pair\n    x: Int\n    y: Int\nstruct Example\n    data: Array[Array[Pair, 2], 3]\n", &[]).unwrap();
    let defs = collect_struct_defs(&p);
    let Item::Struct(ex) = &p.items[1] else { panic!("Example") };
    let layout = word_aggregate_layout(&ex.fields[0].ty, &defs, 96).unwrap();
    let values = (0..12).map(|i| i.to_string()).collect();
    let (a, init) = FixedWordAggregateLocal::init("storage".into(), layout, values, 96).unwrap();
    assert!(matches!(init, IrInst::Call { args, .. } if args[0] == "12" && args.len() == 13));
    use WordProjection::{Index, Field};
    assert!(matches!(a.read("v".into(), &[Index(2), Index(1), Field("y")]),
        Some(IrInst::Call { args, .. }) if args[2] == "11"));
    assert!(matches!(a.replace(&[Index(1), Index(0), Field("x")], "42".into()),
        Some(IrInst::Call { args, .. }) if args[2] == "4" && args[3] == "42"));
    assert!(a.read("v".into(), &[Index(0), Index(2), Field("x")]).is_none());
    assert!(a.read("v".into(), &[Index(0), Index(0)]).is_none());
}
