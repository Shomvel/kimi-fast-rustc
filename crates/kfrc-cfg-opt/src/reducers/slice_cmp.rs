use kfrc_cfg_ir::ir::Function;

use crate::phase::{SliceCmpReducer, run_copying_phase};

/// `slice_cmp`: Inline first-byte fast path before `memcmp`/`bcmp` calls on unknown lengths.
///
/// Delegates to [`SliceCmpReducer`] inside [`run_copying_phase`] (O(1) SSA `val_map` remap,
/// zero global `rewrite_val_everywhere` walks).
pub fn run_slice_cmp(func: &mut Function) -> u32 {
    if !func
        .callees
        .iter()
        .any(|c| c.symbol == "memcmp" || c.symbol == "bcmp")
    {
        return 0;
    }
    let taken = std::mem::replace(
        func,
        Function::new(
            String::new(),
            func.abi.clone(),
            func.return_ty,
            kfrc_body::RecordedTypes::new(),
        ),
    );
    let mut red = SliceCmpReducer::from_input(&taken, true);
    let (out, _) = run_copying_phase(taken, &mut red);
    *func = out;
    red.slice_cmps_inlined
}
