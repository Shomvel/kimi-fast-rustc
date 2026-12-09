use std::sync::Arc;

use kfrc_body::{
    FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeOracle, TypeShape,
};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{ConstData, Function, InstRec, Opcode, Terminator, ValueFact},
    verify::verify_function_strict,
};

fn check_overlay_ids() {
    let mut base = RecordedTypes::new();
    let bool_id = base.intern_shape(TypeShape::Bool);
    let mut owner = RecordedTypes::with_base(Arc::new(base));
    let local = owner.table.intern(TypeShape::Char);
    let global = owner.intern_shape(TypeShape::Char);

    println!(
        "base Bool: id={} owner.shape={:?}",
        bool_id.0,
        owner.shape(bool_id)
    );
    println!(
        "table.intern(Char): id={} table.shape={:?} owner.shape={:?}",
        local.0,
        owner.table.shape(local),
        owner.shape(local)
    );
    println!(
        "owner.intern_shape(Char): id={} owner.shape={:?}",
        global.0,
        owner.shape(global)
    );
    println!(
        "same_numeric_id={} same_owner_shape={}",
        local == global,
        owner.shape(local) == owner.shape(global)
    );
}

fn check_return(bits: u64, value_width: IntegerWidth, return_width: IntegerWidth) {
    let mut types = RecordedTypes::new();
    let mut unsigned = |width: IntegerWidth| {
        let bytes = u64::from(width.bits(64)) / 8;
        types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(SizeAlign {
                size: bytes,
                align: bytes,
            }),
        )
    };
    let value_ty = unsigned(value_width);
    let return_ty = unsigned(return_width);
    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut func = Function::new("return_constant", abi, return_ty, types);
    let entry = func.new_block();
    let constant = func.add_const(ConstData::Scalar(u128::from(bits)));
    let value = func.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, constant.0, 0, 0),
        value_ty,
        ValueFact::Const(bits),
    );
    func.blocks[entry.index()].term = Terminator::Return(Some(value));

    println!(
        "return {}:{} -> {}: verify_function_strict={:?}",
        bits,
        func.types.describe(func.ty(value)),
        func.types.describe(func.return_ty),
        verify_function_strict(&func)
    );
}

fn main() {
    check_overlay_ids();
    check_return(256, IntegerWidth::W64, IntegerWidth::W64);
    check_return(255, IntegerWidth::W8, IntegerWidth::W8);
    check_return(256, IntegerWidth::W64, IntegerWidth::W8);
}
