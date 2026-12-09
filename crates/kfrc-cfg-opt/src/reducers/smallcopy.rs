use kfrc_cfg_ir::ir::Function;

use crate::phase::{SmallCopyReducer, run_copying_phase};

/// `smallcopy`: Expand unknown-length byte `CopyBytes` (`elem_size == 1`) with an inline
/// fast path for `len <= 16` using load-before-store overlapping 8/4/1B moves (memmove-safe).
///
/// Delegates to [`SmallCopyReducer`] inside [`run_copying_phase`].
pub fn run_smallcopy(func: &mut Function) -> u32 {
    let mut red = SmallCopyReducer::from_input(func, true);
    if !red.enabled {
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
    let (out, _) = run_copying_phase(taken, &mut red);
    *func = out;
    red.smallcopies_inlined
}
