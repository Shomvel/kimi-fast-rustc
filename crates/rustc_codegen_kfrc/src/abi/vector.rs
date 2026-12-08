//! Preserve a real vector register chosen by rustc's FnAbi.

use kfrc_body::PassMode;
use rustc_abi::{RegKind, Size};
use rustc_target::callconv::{ArgAttribute, ArgExtension, CastTarget};

pub(super) fn direct(bytes: u64) -> Result<PassMode, String> {
    match bytes {
        16 => Ok(PassMode::Vector { bytes: 16 }),
        32 => Ok(PassMode::Vector { bytes: 32 }),
        64 => Ok(PassMode::Vector { bytes: 64 }),
        _ => Err(format!(
            "direct SIMD ABI has {bytes} bytes (supported: 16, 32, 64)"
        )),
    }
}

pub(super) fn cast(
    size: u64,
    pad_i32: bool,
    cast: &CastTarget,
) -> Result<Option<PassMode>, String> {
    let has_vector = cast
        .prefix
        .iter()
        .flatten()
        .any(|reg| reg.kind == RegKind::Vector)
        || (cast.rest.total != Size::ZERO && cast.rest.unit.kind == RegKind::Vector);
    if !has_vector {
        return Ok(None);
    }
    // SysV can classify a one-field wrapper as SSE/SSEUP and select one
    // vector register through Cast instead of Direct. Preserve rustc's exact
    // 16/32/64-byte vector register ABI so cross-backend LLVM <-> kfrc calls match.
    let mut registers = cast.prefix.iter().flatten().copied().collect::<Vec<_>>();
    if cast.rest.total != Size::ZERO {
        if cast.rest.total != cast.rest.unit.size {
            return Err("SIMD Cast ABI has more than one rest register".to_owned());
        }
        registers.push(cast.rest.unit);
    }
    if pad_i32
        || cast.rest_offset.is_some()
        || cast.attrs.contains(ArgAttribute::InReg)
        || cast.attrs.arg_ext != ArgExtension::None
        || registers.len() != 1
        || registers[0].kind != RegKind::Vector
    {
        return Err("SIMD Cast ABI requires one unextended vector register".to_owned());
    }
    match (size, registers[0].size.bytes()) {
        (16, 16) => Ok(Some(PassMode::Vector { bytes: 16 })),
        (32, 32) => Ok(Some(PassMode::Vector { bytes: 32 })),
        (64, 64) => Ok(Some(PassMode::Vector { bytes: 64 })),
        _ => Err(format!(
            "SIMD Cast ABI has unsupported size {size} / register width {}",
            registers[0].size.bytes()
        )),
    }
}
