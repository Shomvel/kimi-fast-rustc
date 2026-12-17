//! Stable wire layout of CFG values embedded in cross-crate IR.
//! These records belong to the IR. The crate codec handles shared tables,
//! object references and compiler state that must be rebuilt on import.
use super::*;
use crate::alias::{AliasDomain, EscapeState};
use kfrc_body::codec::{BinReader, BinWriter, Wire};
use kfrc_body::{wire_enum, wire_record};

wire_record!(ValueId => 0);
wire_record!(BlockId => 0);
wire_record!(SymbolId => 0);
wire_record!(AliasDomain => 0);
wire_record!(RangeU32 => start, len);
wire_record!(JumpTarget => block, args);
wire_record!(StackSlotDecl => ty, size, align, alias, is_indirect_ret);
wire_record!(InlineAsmDecl => template, operands, options);
wire_record!(InstRec => op, flags, uses, alias, aux, a, b);

wire_enum!(CompileTier, "CompileTier" {
    0 => Tier0Cold, 1 => Tier1Warm, 2 => Tier2Hot,
});
wire_enum!(CallingConv, "CallingConv" {
    0 => SysV,
    1 => DualChannelResult { ok_variant, err_variant },
    2 => ColdPreserveMost,
    3 => WideMultiRegReturn { gprs, xmms },
});
wire_enum!(ValueFact, "ValueFact" {
    0 => Unknown,
    1 => Const(c),
    2 => UnsignedRange { min, max },
    3 => KnownVariant(v),
    4 => NonNull,
});
wire_enum!(ConstData, "ConstData" {
    0 => Scalar(v), 1 => VecZero, 2 => ZeroSized, 3 => SymbolAddress { symbol, addend },
});
wire_enum!(TrapKind, "TrapKind" {
    0 => BoundsCheck, 1 => Overflow, 2 => DivByZero, 3 => AssertFailed, 4 => UnwindAbort,
});
wire_enum!(IrAsmOperand, "IrAsmOperand" {
    0 => In { reg, extra_idx, bytes, is_float, is_slot },
    1 => Out { reg, late, extra_idx: "Out extra_idx tag", bytes, is_float },
    2 => InOut {
        reg, late, in_extra_idx, in_bytes, in_is_float, in_is_slot,
        out_extra_idx: "InOut extra_idx tag", out_bytes, out_is_float
    },
    3 => Const(s), 4 => SymFn(s), 5 => SymStatic(s),
});

impl Wire for Opcode {
    fn encode(&self, w: &mut BinWriter) {
        w.write_u8(*self as u8);
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        let raw = r.read_u8()?;
        Self::from_u8(raw).ok_or_else(|| format!("kfrc-ir codec: bad Opcode {raw}"))
    }
}

// An absent atomic operation and the three operations share one tag byte.
impl Wire for CalleeDecl {
    fn encode(&self, w: &mut BinWriter) {
        self.symbol.encode(w);
        self.abi.encode(w);
        self.calling_conv.encode(w);
        match self.atomic_kind {
            None => w.write_u8(0),
            Some(AtomicCallKind::Fence) => w.write_u8(1),
            Some(AtomicCallKind::Load { bytes, signed }) => {
                w.write_u8(2);
                w.write_u8(bytes);
                w.write_bool(signed);
            }
            Some(AtomicCallKind::Store { bytes, seq_cst }) => {
                w.write_u8(3);
                w.write_u8(bytes);
                w.write_bool(seq_cst);
            }
        }
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        Ok(Self {
            symbol: Wire::decode(r)?,
            abi: Wire::decode(r)?,
            calling_conv: Wire::decode(r)?,
            atomic_kind: match r.read_u8()? {
                0 => None,
                1 => Some(AtomicCallKind::Fence),
                2 => Some(AtomicCallKind::Load {
                    bytes: r.read_u8()?,
                    signed: r.read_bool()?,
                }),
                3 => Some(AtomicCallKind::Store {
                    bytes: r.read_u8()?,
                    seq_cst: r.read_bool()?,
                }),
                t => return Err(format!("kfrc-ir codec: bad AtomicCallKind {t}")),
            },
        })
    }
}

impl Wire for EscapeState {
    fn encode(&self, w: &mut BinWriter) {
        w.write_bool(*self != Self::EMPTY);
        if *self != Self::EMPTY {
            w.write_u64(self.locals);
            w.write_u64(self.ro_locals);
            w.write_u64(self.uniques);
            w.write_bool(self.local_overflow);
        }
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        match r.read_u8()? {
            0 => Ok(Self::EMPTY),
            1 => Ok(Self {
                locals: r.read_u64()?,
                ro_locals: r.read_u64()?,
                uniques: r.read_u64()?,
                local_overflow: r.read_bool()?,
            }),
            t => Err(format!("kfrc-ir codec: bad EscapeState {t}")),
        }
    }
}

impl Wire for BlockData {
    fn encode(&self, w: &mut BinWriter) {
        self.params.encode(w);
        self.insts.encode(w);
        self.term.encode(w);
        w.write_u16(self.loop_depth);
        w.write_u8(
            u8::from(self.is_cold)
                | (u8::from(self.returns_err) << 1)
                | (u8::from(self.cold_path_hint) << 2)
                | (u8::from(self.is_feature_guard) << 3),
        );
        self.escape_in.encode(w);
        self.escape_out.encode(w);
        w.write_u64(self.required_features);
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        let params = Wire::decode(r)?;
        let insts = Wire::decode(r)?;
        let term = Wire::decode(r)?;
        let loop_depth = r.read_u16()?;
        let flags = r.read_u8()?;
        Ok(Self {
            params,
            insts,
            term,
            loop_depth,
            is_cold: flags & 1 != 0,
            returns_err: flags & 2 != 0,
            cold_path_hint: flags & 4 != 0,
            is_feature_guard: flags & 8 != 0,
            escape_in: Wire::decode(r)?,
            escape_out: Wire::decode(r)?,
            required_features: r.read_u64()?,
        })
    }
}

// Return(None) and Return(Some(_)) use different terminator tags.
impl Wire for Terminator {
    fn encode(&self, w: &mut BinWriter) {
        match self {
            Self::Goto(t) => {
                w.write_u8(0);
                t.encode(w);
            }
            Self::Branch {
                cond,
                then_target,
                else_target,
            } => {
                w.write_u8(1);
                cond.encode(w);
                then_target.encode(w);
                else_target.encode(w);
            }
            Self::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                w.write_u8(2);
                discriminant.encode(w);
                cases.encode(w);
                otherwise.encode(w);
            }
            Self::Return(None) => w.write_u8(3),
            Self::Return(Some(v)) => {
                w.write_u8(4);
                v.encode(w);
            }
            Self::Trap { reason } => {
                w.write_u8(5);
                reason.encode(w);
            }
            Self::Unreachable => w.write_u8(6),
        }
    }

    fn decode(r: &mut BinReader<'_>) -> Result<Self, String> {
        match r.read_u8()? {
            0 => Ok(Self::Goto(Wire::decode(r)?)),
            1 => Ok(Self::branch(
                Wire::decode(r)?,
                Wire::decode(r)?,
                Wire::decode(r)?,
            )),
            2 => Ok(Self::Switch {
                discriminant: Wire::decode(r)?,
                cases: Wire::decode(r)?,
                otherwise: Wire::decode(r)?,
            }),
            3 => Ok(Self::Return(None)),
            4 => Ok(Self::Return(Some(Wire::decode(r)?))),
            5 => Ok(Self::Trap {
                reason: Wire::decode(r)?,
            }),
            6 => Ok(Self::Unreachable),
            t => Err(format!("kfrc-ir codec: bad Terminator {t}")),
        }
    }
}
