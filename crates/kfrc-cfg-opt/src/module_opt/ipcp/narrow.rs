//! Uniform, producer-described narrow integer arguments. Never peel
//! transmutations: the machine register by itself is not a Rust type.
use super::*;
use kfrc_body::{CastExtension, ScalarAbi};
use kfrc_cfg_ir::eval::mask_or_sext;

#[cfg(test)]
mod tests;

// Static tables may be the only evidence of an indirect caller. Check
// the merged data map as well as objects still owned by an IR body.
pub(super) fn relocated(
    funcs: &FxHashMap<String, Function>,
    data: Option<&FxHashMap<String, DataObject>>,
) -> HashSet<String> {
    data.into_iter()
        .flat_map(|objects| objects.values())
        .chain(funcs.values().flat_map(|f| &f.data_objects))
        .flat_map(|obj| &obj.relocations)
        .filter(|rel| funcs.contains_key(&rel.target))
        .map(|rel| rel.target.clone())
        .collect()
}

fn shape(f: &Function, v: ValueId, abi: ScalarAbi) -> Option<bool> {
    if abi.is_float
        || !abi.is_supported()
        || !matches!(abi.bits, 1 | 8 | 16 | 32)
        || f.types.size_align(f.ty(v))?.size != u64::from(abi.storage_bits() / 8)
    {
        return None;
    }
    match *f.types.shape(f.ty(v)) {
        TypeShape::Bool if abi.bits == 1 => Some(false),
        TypeShape::Int { width, signed }
            if width.bits(64) == abi.bits
                && match abi.extension {
                    CastExtension::None => true,
                    CastExtension::Zero => !signed,
                    CastExtension::Sign => signed,
                } =>
        {
            Some(signed)
        }
        _ => None,
    }
}

pub(super) fn parameter(f: &Function, k: usize, p: ValueId) -> bool {
    matches!(f.abi.args.get(k), Some(PassMode::DirectScalar(abi)) if shape(f, p, *abi).is_some())
}

pub(super) fn literal(
    caller: &Function,
    call: InstRec,
    callee: &Function,
    k: usize,
    arg: ValueId,
) -> Option<u64> {
    let d = &caller.callees[call.aux as usize];
    if d.atomic_kind.is_some()
        || d.abi != callee.abi
        || d.calling_conv != callee.calling_conv
        || d.abi.args.len() != call.b as usize
        || caller.symbol == callee.symbol
    {
        return None;
    }
    let PassMode::DirectScalar(abi) = d.abi.args[k] else {
        return None;
    };
    let signed = shape(callee, callee.param_values[k], abi)?;
    if shape(caller, arg, abi)? != signed {
        return None;
    }
    let value = u64::try_from(caller.scalar_literal(arg)?).ok()?;
    // The S-IR producer sign-extends signed constants. A different
    // encoding (including a noncanonical bool) is not a usable fact.
    (mask_or_sext(value, abi.bits, signed) == value).then_some(value)
}

// Only walk callees of functions with a uniform candidate. Missing
// external bodies cannot call a private non-address-taken function.
// A large graph or any path back to the candidate is not specialized.
pub(super) fn acyclic(funcs: &FxHashMap<String, Function>, target: &str) -> bool {
    let mut visited = HashSet::default();
    let mut todo = vec![&funcs[target]];
    let mut left = 256usize;
    while let Some(f) = todo.pop() {
        if !visited.insert(f.symbol.as_str()) {
            continue;
        }
        for d in &f.callees {
            if left == 0 || d.symbol == target {
                return false;
            }
            left -= 1;
            if let Some(g) = funcs.get(&d.symbol) {
                todo.push(g);
            }
        }
    }
    true
}
