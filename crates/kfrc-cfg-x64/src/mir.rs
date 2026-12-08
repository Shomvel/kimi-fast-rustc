//! x86-64 Machine IR (`MFunc`, `MBlock`, `MInst`, `PReg`, `VReg`, `MemOp`) and canonical
//! register/memory operand iterators (single source of truth shared by `isel`, `regalloc`, `encode`).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, BitCountKind, CastKind, FloatIntrinsic, Simd128Op};

/// Virtual register before register allocation (`VReg(0..)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VReg(pub u32);

/// Physical x86-64 64-bit GPR encoding (matches Intel/AMD hardware register numbers 0..15).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PReg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl PReg {
    /// SysV AMD64 caller-saved GPRs (clobbered across calls).
    pub const CALLER_SAVED: &'static [Self] = &[
        Self::Rax,
        Self::Rcx,
        Self::Rdx,
        Self::Rsi,
        Self::Rdi,
        Self::R8,
        Self::R9,
        Self::R10,
        Self::R11,
    ];

    /// SysV AMD64 callee-saved GPRs (excluding `Rsp`/`Rbp`).
    pub const CALLEE_SAVED: &'static [Self] = &[
        Self::Rbx,
        Self::R12,
        Self::R13,
        Self::R14,
        Self::R15,
    ];

    /// Bitmask of `CALLER_SAVED` GPRs (`1 << (reg as u8)`).
    pub const CALLER_SAVED_MASK: u16 = (1 << Self::Rax as u8)
        | (1 << Self::Rcx as u8)
        | (1 << Self::Rdx as u8)
        | (1 << Self::Rsi as u8)
        | (1 << Self::Rdi as u8)
        | (1 << Self::R8 as u8)
        | (1 << Self::R9 as u8)
        | (1 << Self::R10 as u8)
        | (1 << Self::R11 as u8);

    pub const fn from_u8(v: u8) -> Self {
        match v & 15 {
            0 => Self::Rax,
            1 => Self::Rcx,
            2 => Self::Rdx,
            3 => Self::Rbx,
            4 => Self::Rsp,
            5 => Self::Rbp,
            6 => Self::Rsi,
            7 => Self::Rdi,
            8 => Self::R8,
            9 => Self::R9,
            10 => Self::R10,
            11 => Self::R11,
            12 => Self::R12,
            13 => Self::R13,
            14 => Self::R14,
            _ => Self::R15,
        }
    }

    pub const fn is_callee_saved(self) -> bool {
        matches!(
            self,
            Self::Rbx | Self::Rbp | Self::R12 | Self::R13 | Self::R14 | Self::R15
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CondCode {
    E,
    Ne,
    L,
    Le,
    G,
    Ge,
    B,
    Be,
    A,
    Ae,
}

impl CondCode {
    pub const fn invert(self) -> Self {
        match self {
            Self::E => Self::Ne,
            Self::Ne => Self::E,
            Self::L => Self::Ge,
            Self::Le => Self::G,
            Self::G => Self::Le,
            Self::Ge => Self::L,
            Self::B => Self::Ae,
            Self::Be => Self::A,
            Self::A => Self::Be,
            Self::Ae => Self::B,
        }
    }
}

/// Physical x86-64 XMM/YMM/ZMM register encoding (0..15), strictly separated from GPR `PReg(0..15)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct XmmReg(pub u8);

impl XmmReg {
    #[inline]
    pub const fn new(idx: u8) -> Self {
        Self(idx & 15)
    }
    #[inline]
    pub const fn index(self) -> u8 {
        self.0 & 15
    }
}

/// Operand of a Bank-1 (float/SIMD) machine instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XmmOperand {
    Virt(VReg),
    Phys(XmmReg),
}

impl XmmOperand {
    #[inline]
    pub const fn phys(idx: u8) -> Self {
        Self::Phys(XmmReg(idx & 15))
    }
    #[inline]
    pub fn to_phys(self) -> XmmReg {
        match self {
            Self::Phys(x) => x,
            Self::Virt(v) => panic!("unallocated Bank-1 virtual register {v:?} reached encoder"),
        }
    }
}

/// Operand of a virtual/machine GPR instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    Virt(VReg),
    Phys(PReg),
}

/// x86-64 memory operand `[base + index * scale + disp]` (or `[rbp - frame_off]` for slots).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemOp {
    pub base: Reg,
    pub index: Option<(Reg, u8)>, // scale in {1, 2, 4, 8}
    pub disp: i32,
}

impl MemOp {
    pub const fn base_disp(base: Reg, disp: i32) -> Self {
        Self {
            base,
            index: None,
            disp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluOp {
    Add,
    Sub,
    Imul,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Sar,
}

/// XMM/YMM input source for `MInst::InlineAsm`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MAsmXmmIn {
    /// Load 32/64-bit scalar GPR into low lane of `xmm`.
    FromGpr { xmm: u8, src: Reg, is_f32: bool },
    /// Load 128-bit or 256-bit vector from `[rbp - slot_offset]` into `xmm`/`ymm`.
    FromSlot { xmm: u8, slot_offset: i32, bytes: u8 },
}

/// XMM/YMM output target for `MInst::InlineAsm`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MAsmXmmOut {
    pub xmm: u8,
    pub slot_offset: i32,
    pub bytes: u8,
    pub is_f32: bool,
}

/// Machine-level x86-64 inline assembly payload with concrete physical registers assigned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MInlineAsm {
    pub rendered: String,
    pub att_syntax: bool,
    pub preserves_flags: bool,
    pub in_gprs: Vec<(PReg, Reg)>,
    pub in_xmms: Vec<MAsmXmmIn>,
    pub out_gprs: Vec<(PReg, i32, u8)>,
    pub out_xmms: Vec<MAsmXmmOut>,
    pub clobber_mask: u16,
    /// Bitmask of XMM/YMM/ZMM registers clobbered by this inline asm (inputs/outputs/explicit/`clobber_abi("C")`).
    pub xmm_clobber_mask: u16,
}

/// Compact x86-64 virtual/physical machine instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MInst {
    MovImm { dst: Reg, imm: i64 },
    Mov { dst: Reg, src: Reg },
    /// Compact 32-bit zero-extending register move (`movl r32, r32`, 2B vs 3B `movq`).
    Mov32 { dst: Reg, src: Reg },
    AluRR { op: AluOp, dst: Reg, lhs: Reg, rhs: Reg, is_32: bool },
    AluRI { op: AluOp, dst: Reg, lhs: Reg, imm: i32, is_32: bool },
    UnaryNeg { dst: Reg, src: Reg, is_32: bool },
    UnaryNot { dst: Reg, src: Reg, is_32: bool },
    Div { dst: Reg, lhs: Reg, rhs: Reg, signed: bool, is_rem: bool },
    /// High 64 bits of 64×64→128 multiplication (`mul`/`imul`, clobbers `rax`/`rdx` like `Div`).
    MulHi { dst: Reg, lhs: Reg, rhs: Reg, signed: bool },
    /// Full 64×64→128 multiplication in ONE hardware `mul`/`imul` (`rax` -> `dst_lo`, `rdx` -> `dst_hi`).
    MulWide { dst_lo: Reg, dst_hi: Reg, lhs: Reg, rhs: Reg, signed: bool },
    /// Hardware bit-count (`popcnt` / `bsr` / `bsf`) for `u8/u16/u32/u64`.
    BitOp { kind: BitCountKind, bits: u8, dst: Reg, src: Reg, nonzero: bool },
    /// Double-precision right shift immediate (`shrdq $imm, hi, dst`):
    /// computes `(lo >> imm) | (hi << (64 - imm))` for `1 <= imm <= 63`.
    ShrdImm { dst: Reg, lo: Reg, hi: Reg, imm: u8 },
    /// 64-bit add capturing unsigned carry (`addq`, never `leaq`):
    /// `dst_lo = lhs + rhs`; if `carry` is `Some(c)`, `c = CF (0/1)`; always sets `CF`.
    AddCarry { dst_lo: Reg, carry: Option<Reg>, lhs: Reg, rhs: Reg },
    /// 64-bit add-with-carry register (`adcq rhs, dst`), consuming `CF` from preceding `AddCarry`.
    AdcRR { dst: Reg, lhs: Reg, rhs: Reg },
    /// 64-bit add-with-carry immediate (`adcq $imm, dst`), consuming `CF` from preceding `AddCarry`.
    AdcRI { dst: Reg, lhs: Reg, imm: i32 },
    /// Hardware bit-rotation immediate (`rol`/`ror $imm, dst`) for `8/16/32/64`-bit integers.
    RotateImm { dst: Reg, src: Reg, imm: u8, left: bool, bits: u8 },
    /// Hardware bit-rotation by `%cl` (`rol`/`ror %cl, dst`) for `8/16/32/64`-bit integers.
    RotateCl { dst: Reg, src: Reg, cnt: Reg, left: bool, bits: u8 },
    /// Hardware add/sub capturing `CF` (unsigned) or `OF` (signed) atomically (`add`/`sub` + `setc`/`seto`).
    AluOverflow {
        is_sub: bool,
        signed: bool,
        is_32: bool,
        dst: Reg,
        ovf: Reg,
        lhs: Reg,
        rhs: Reg,
    },
    /// Hardware byte-swap (`rol16` / `bswap32` / `bswap64`).
    Bswap { bits: u8, dst: Reg, src: Reg },
    CmpRR { lhs: Reg, rhs: Reg, is_32: bool },
    CmpRI { lhs: Reg, imm: i32, is_32: bool },
    /// Bit-test immediate (`test reg, imm`), fusing `(x & imm) == 0 / != 0` without scratch regs!
    TestRI { lhs: Reg, imm: i32, is_32: bool },
    /// Memory-operand comparison (`cmp [mem], reg` if `mem_is_lhs`, else `cmp reg, [mem]`).
    CmpRM { reg: Reg, mem: MemOp, mem_is_lhs: bool, is_32: bool },
    /// Direct memory-immediate comparison (`cmp [mem], imm`).
    CmpMI { mem: MemOp, imm: i32, is_32: bool },
    /// Memory-operand ALU (`op dst, [mem]`, for Add/Sub/And/Or/Xor).
    AluRM { op: AluOp, dst: Reg, mem: MemOp, is_32: bool },
    SetCc { dst: Reg, cc: CondCode },
    CMov { dst: Reg, cc: CondCode, src: Reg, fallback: Reg, is_32: bool },
    Load { dst: Reg, mem: MemOp, bytes: u8 },
    /// Atomic TSO load: encodes identically to `Load`, but acts as a hard memory barrier
    /// in post-RA peepholes (never forwarded, cached, merged, or eliminated).
    AtomicLoad { dst: Reg, mem: MemOp, bytes: u8 },
    /// Atomic TSO store: emits `mov` (+ `mfence` when `seq_cst`), acts as a hard memory
    /// barrier in post-RA peepholes (never forwarded, cached, merged, or eliminated).
    AtomicStore { mem: MemOp, src: Reg, bytes: u8, seq_cst: bool },
    Store { mem: MemOp, src: Reg, bytes: u8 },
    /// Direct immediate-to-memory store (`mov [mem], imm32/imm16/imm8`), avoiding scratch regs!
    StoreImm { mem: MemOp, imm: i32, bytes: u8 },
    Lea { dst: Reg, mem: MemOp },
    LeaSymbol { dst: Reg, symbol: String, addend: i64, is_tls: bool },
    /// Load/store to an explicitly allocated local frame slot offset (`[rbp - offset]`).
    SlotAddr { dst: Reg, slot_offset: i32 },
    CallDirect {
        symbol: String,
        args: Vec<Reg>,
        ret: Option<Reg>,
        ret2: Option<Reg>,
        has_wide_vec_arg: bool,
        /// L44: For SysV C variadic calls (`c_variadic == true`), holds the count of
        /// XMM/YMM vector arguments (`0..=8`) to materialize into `%al` before `call`.
        varargs_al: Option<u8>,
    },
    /// Sibling tail call (`jmp symbol`) when caller has zero local frame (`local_frame_bytes == 0`).
    TailCallDirect {
        symbol: String,
        args: Vec<Reg>,
        has_wide_vec_arg: bool,
        /// L44: SysV C variadic `%al` vector argument count (`0..=8`), if variadic.
        varargs_al: Option<u8>,
    },
    CallIndirect {
        target: Reg,
        args: Vec<Reg>,
        ret: Option<Reg>,
        ret2: Option<Reg>,
        has_wide_vec_arg: bool,
        /// L44: SysV C variadic `%al` vector argument count (`0..=8`), if variadic.
        varargs_al: Option<u8>,
    },
    /// Parallel copy emitted for CFG block-argument edges before branching.
    ParallelCopy(Vec<(Reg, Reg)>),
    Jmp { target: u32 },
    Jcc { cc: CondCode, target: u32 },
    /// Dense RIP-relative 32-bit offset jump table (`0 <= idx < targets.len()`, clobbers `tmp` & `R11`).
    JumpTable { idx: Reg, tmp: Reg, targets: Vec<u32> },
    Ret { ret_regs: Vec<PReg> },
    /// Hardware memory fence (`mfence`, 3 bytes: `0f ae f0`), zero register clobbers!
    MFence,
    /// Move 32/64-bit GPR bits into `xmm` (low lane) for float/SIMD/SysV ABI.
    MovToXmm { xmm: u8, src: Reg, is_f32: bool },
    /// Insert 64-bit GPR bits into high 64-bit lane of `xmm` (`punpcklqdq`).
    MovHiToXmm { xmm: u8, src: Reg },
    /// Extract 32/64-bit low lane of `xmm` into GPR.
    MovFromXmm { dst: Reg, xmm: u8, is_f32: bool },
    /// Extract high 64-bit lane of `xmm` into GPR (`movhlps` + `movq`).
    MovHiFromXmm { dst: Reg, xmm: u8 },
    /// Register-to-register 128-bit XMM move (`movdqa dst, src`).
    MovXmm { dst: u8, src: u8 },
    /// Scalar 32-bit (`movss`/`vmovss`) or 64-bit (`movsd`/`vmovsd`) float memory load into XMM.
    /// Bank-1 `Float` spill slots always use `is_f32: false` (8B `movsd`/`vmovsd`).
    LoadFloat { dst: XmmOperand, mem: MemOp, is_f32: bool },
    /// Scalar 32-bit (`movss`/`vmovss`) or 64-bit (`movsd`/`vmovsd`) float memory store from XMM.
    StoreFloat { src: XmmOperand, mem: MemOp, is_f32: bool },
    /// Direct 128-bit unaligned memory load into XMM (`movdqu xmm, [mem]`).
    LoadXmm128 { xmm: u8, mem: MemOp },
    /// Direct 128-bit unaligned store from XMM to memory (`movdqu [mem], xmm`).
    StoreXmm128 { mem: MemOp, xmm: u8 },
    /// Scalar SSE2 float binary op on `dst = dst op rhs` (`Add`/`Sub`/`Mul`/`Div`).
    FloatBinOpXmm {
        op: BinaryOp,
        is_f32: bool,
        dst: u8,
        rhs: u8,
    },
    /// Scalar SSE2 IEEE-754 float comparison `lhs cmp rhs` -> boolean `0/1` in `dst`.
    FloatCmpXmm {
        op: BinaryOp,
        is_f32: bool,
        dst: Reg,
        lhs: u8,
        rhs: u8,
    },
    /// Scalar SSE2 float/int conversion (`IntToFloat`, `FloatToInt`, `FloatToFloat`).
    FloatCastXmm {
        kind: CastKind,
        src_bits: u8,
        src_signed: bool,
        dst_bits: u8,
        dst_signed: bool,
        dst: Reg,
        src: Reg,
    },
    /// Scalar SSE2 float intrinsic on `xmm0[, xmm1] -> xmm0` (`Sqrt`/`MinNum`/`MaxNum`/`Minimum`/`Maximum`).
    FloatUnaryXmm { op: FloatIntrinsic, is_f32: bool },
    /// 128-bit integer SIMD op on `dst[, rhs]` -> `dst` (or `bitmask_dst` GPR for `Bitmask*`).
    Simd128Xmm {
        op: Simd128Op,
        dst: u8,
        rhs: u8,
        bitmask_dst: Option<Reg>,
    },
    /// Native 256-bit (AVX2 `ymm`) / 512-bit (AVX-512 `zmm`) unaligned memory load.
    LoadVecWide { reg: u8, mem: MemOp, is_512: bool },
    /// AVX2 `vmovd xmm_dst, src32; vpbroadcastb ymm_dst, xmm_dst` (zero-STLF 256-bit byte splat).
    BroadcastVec256 { dst: u8, src: Reg },
    /// Native 256-bit (AVX2 `ymm`) / 512-bit (AVX-512 `zmm`) unaligned memory store.
    StoreVecWide { mem: MemOp, reg: u8, is_512: bool },
    /// Native 256-bit / 512-bit vector register-to-register move (`vmovdqa`/`vmovdqa64`).
    MovVecWide { dst: u8, src: u8, is_512: bool },
    /// Native 3-operand VEX (256-bit `ymm`) / EVEX (512-bit `zmm`) SIMD operation.
    /// When `rhs_mem` is `Some(mem)`, encodes the reg-mem form (`op dst, lhs, [mem]`),
    /// eliminating an intermediate `LoadVecWide` and freeing a scratch vector register!
    SimdWideXmm {
        op: Simd128Op,
        dst: u8,
        lhs: u8,
        rhs: u8,
        rhs_mem: Option<MemOp>,
        is_512: bool,
        bitmask_dst: Option<Reg>,
    },
    /// In-place assembled x86-64 inline assembly block (Issue #29 Part 1.2).
    InlineAsm {
        code: Vec<u8>,
        inputs: Vec<(PReg, Reg)>,
        outputs: Vec<(Reg, PReg)>,
        clobbers: Vec<PReg>,
        xmm_clobber_mask: u16,
        relocs: Vec<(u32, kfrc_body::CodeRelocationKind, String, i64)>,
        align: u32,
    },
    /// Rendered x86-64 inline assembly block lowered from `Opcode::InlineAsm`.
    InlineAsmRendered(Box<MInlineAsm>),
    Trap,
}

impl MInst {
    /// Visit every `MemOp` operand referenced by this instruction (single source of truth).
    pub fn for_each_mem_op(&self, mut f: impl FnMut(&MemOp)) {
        match self {
            Self::Load { mem, .. }
            | Self::AtomicLoad { mem, .. }
            | Self::LoadFloat { mem, .. }
            | Self::StoreFloat { mem, .. }
            | Self::LoadXmm128 { mem, .. }
            | Self::StoreXmm128 { mem, .. }
            | Self::LoadVecWide { mem, .. }
            | Self::StoreVecWide { mem, .. }
            | Self::Store { mem, .. }
            | Self::AtomicStore { mem, .. }
            | Self::StoreImm { mem, .. }
            | Self::Lea { mem, .. }
            | Self::CmpRM { mem, .. }
            | Self::CmpMI { mem, .. }
            | Self::AluRM { mem, .. }
            | Self::SimdWideXmm {
                rhs_mem: Some(mem), ..
            } => f(mem),
            _ => {}
        }
    }

    /// Visit every GPR `Reg` read by this instruction (single source of truth).
    pub fn for_each_use_reg(&self, mut f: impl FnMut(Reg)) {
        #[inline]
        fn visit_mem(mem: &MemOp, f: &mut impl FnMut(Reg)) {
            f(mem.base);
            if let Some((ir, _)) = mem.index {
                f(ir);
            }
        }
        match self {
            Self::MovImm { .. }
            | Self::SetCc { .. }
            | Self::LeaSymbol { .. }
            | Self::SlotAddr { .. }
            | Self::MovFromXmm { .. }
            | Self::MovHiFromXmm { .. }
            | Self::MovXmm { .. }
            | Self::FloatBinOpXmm { .. }
            | Self::FloatCmpXmm { .. }
            | Self::FloatUnaryXmm { .. }
            | Self::Simd128Xmm { .. }
            | Self::MovVecWide { .. }
            | Self::Jmp { .. }
            | Self::Jcc { .. }
            | Self::Ret { .. }
            | Self::MFence
            | Self::Trap => {}
            Self::Mov { src, .. }
            | Self::Mov32 { src, .. }
            | Self::UnaryNeg { src, .. }
            | Self::UnaryNot { src, .. }
            | Self::MovToXmm { src, .. }
            | Self::MovHiToXmm { src, .. }
            | Self::FloatCastXmm { src, .. }
            | Self::BitOp { src, .. }
            | Self::Bswap { src, .. }
            | Self::RotateImm { src, .. }
            | Self::BroadcastVec256 { src, .. } => f(*src),
            Self::RotateCl { src, cnt, .. } => {
                f(*src);
                f(*cnt);
            }
            Self::AluRR { lhs, rhs, .. }
            | Self::Div { lhs, rhs, .. }
            | Self::MulHi { lhs, rhs, .. }
            | Self::MulWide { lhs, rhs, .. }
            | Self::AddCarry { lhs, rhs, .. }
            | Self::AluOverflow { lhs, rhs, .. }
            | Self::AdcRR { lhs, rhs, .. }
            | Self::CmpRR { lhs, rhs, .. } => {
                f(*lhs);
                f(*rhs);
            }
            Self::ShrdImm { lo, hi, .. } => {
                f(*lo);
                f(*hi);
            }
            Self::AluRI { lhs, .. }
            | Self::AdcRI { lhs, .. }
            | Self::CmpRI { lhs, .. }
            | Self::TestRI { lhs, .. } => f(*lhs),
            Self::JumpTable { idx, .. } => f(*idx),
            Self::CMov { src, fallback, .. } => {
                f(*src);
                f(*fallback);
            }
            Self::Load { mem, .. }
            | Self::AtomicLoad { mem, .. }
            | Self::LoadFloat { mem, .. }
            | Self::StoreFloat { mem, .. }
            | Self::LoadXmm128 { mem, .. }
            | Self::StoreXmm128 { mem, .. }
            | Self::LoadVecWide { mem, .. }
            | Self::StoreVecWide { mem, .. }
            | Self::Lea { mem, .. }
            | Self::StoreImm { mem, .. }
            | Self::CmpMI { mem, .. } => visit_mem(mem, &mut f),
            Self::CmpRM { reg, mem, .. } => {
                f(*reg);
                visit_mem(mem, &mut f);
            }
            Self::AluRM { dst, mem, .. } => {
                f(*dst);
                visit_mem(mem, &mut f);
            }
            Self::Store { mem, src, .. } | Self::AtomicStore { mem, src, .. } => {
                visit_mem(mem, &mut f);
                f(*src);
            }
            Self::CallDirect { args, .. } | Self::TailCallDirect { args, .. } => {
                for &a in args {
                    f(a);
                }
            }
            Self::CallIndirect { target, args, .. } => {
                f(*target);
                for &a in args {
                    f(a);
                }
            }
            Self::InlineAsm { inputs, .. } => {
                for &(_, s) in inputs {
                    f(s);
                }
            }
            Self::ParallelCopy(pairs) => {
                for &(_, s) in pairs {
                    f(s);
                }
            }
            Self::SimdWideXmm { rhs_mem, .. } => {
                if let Some(mem) = rhs_mem {
                    visit_mem(mem, &mut f);
                }
            }
            Self::InlineAsmRendered(asm) => {
                for &(_, src) in &asm.in_gprs {
                    f(src);
                }
                for xmm_in in &asm.in_xmms {
                    if let MAsmXmmIn::FromGpr { src, .. } = *xmm_in {
                        f(src);
                    }
                }
            }
        }
    }

    /// Visit every GPR `Reg` explicitly written by this instruction (single source of truth).
    pub fn for_each_def_reg(&self, mut f: impl FnMut(Reg)) {
        match self {
            Self::MovImm { dst, .. }
            | Self::SetCc { dst, .. }
            | Self::LeaSymbol { dst, .. }
            | Self::SlotAddr { dst, .. }
            | Self::Mov { dst, .. }
            | Self::Mov32 { dst, .. }
            | Self::UnaryNeg { dst, .. }
            | Self::UnaryNot { dst, .. }
            | Self::AluRR { dst, .. }
            | Self::AluRM { dst, .. }
            | Self::Div { dst, .. }
            | Self::MulHi { dst, .. }
            | Self::BitOp { dst, .. }
            | Self::Bswap { dst, .. }
            | Self::RotateImm { dst, .. }
            | Self::RotateCl { dst, .. }
            | Self::ShrdImm { dst, .. }
            | Self::AdcRR { dst, .. }
            | Self::AdcRI { dst, .. }
            | Self::AluRI { dst, .. }
            | Self::CMov { dst, .. }
            | Self::Load { dst, .. }
            | Self::AtomicLoad { dst, .. }
            | Self::Lea { dst, .. }
            | Self::MovFromXmm { dst, .. }
            | Self::MovHiFromXmm { dst, .. }
            | Self::FloatCmpXmm { dst, .. }
            | Self::FloatCastXmm { dst, .. } => f(*dst),
            Self::JumpTable { tmp, .. } => f(*tmp),
            Self::MulWide { dst_lo, dst_hi, .. } => {
                f(*dst_lo);
                f(*dst_hi);
            }
            Self::AddCarry { dst_lo, carry, .. } => {
                f(*dst_lo);
                if let Some(c) = carry {
                    f(*c);
                }
            }
            Self::AluOverflow { dst, ovf, .. } => {
                f(*dst);
                f(*ovf);
            }
            Self::Simd128Xmm { bitmask_dst, .. } | Self::SimdWideXmm { bitmask_dst, .. } => {
                if let Some(d) = bitmask_dst {
                    f(*d);
                }
            }
            Self::CallDirect { ret, ret2, .. } | Self::CallIndirect { ret, ret2, .. } => {
                if let Some(r) = ret {
                    f(*r);
                }
                if let Some(r2) = ret2 {
                    f(*r2);
                }
            }
            Self::InlineAsm { outputs, .. } => {
                for &(d, _) in outputs {
                    f(d);
                }
            }
            Self::ParallelCopy(pairs) => {
                for &(d, _) in pairs {
                    f(d);
                }
            }
            Self::CmpRR { .. }
            | Self::CmpRI { .. }
            | Self::TestRI { .. }
            | Self::CmpRM { .. }
            | Self::CmpMI { .. }
            | Self::Store { .. }
            | Self::AtomicStore { .. }
            | Self::StoreImm { .. }
            | Self::TailCallDirect { .. }
            | Self::Jmp { .. }
            | Self::Jcc { .. }
            | Self::Ret { .. }
            | Self::MFence
            | Self::MovToXmm { .. }
            | Self::MovHiToXmm { .. }
            | Self::MovXmm { .. }
            | Self::LoadFloat { .. }
            | Self::StoreFloat { .. }
            | Self::LoadXmm128 { .. }
            | Self::StoreXmm128 { .. }
            | Self::LoadVecWide { .. }
            | Self::BroadcastVec256 { .. }
            | Self::StoreVecWide { .. }
            | Self::MovVecWide { .. }
            | Self::FloatBinOpXmm { .. }
            | Self::FloatUnaryXmm { .. }
            | Self::InlineAsmRendered(_)
            | Self::Trap => {}
        }
    }
}

#[derive(Clone, Debug)]
pub struct MBlock {
    pub label: u32,
    pub loop_depth: u16,
    pub is_cold: bool,
    /// True if this block terminates by diverging (`Trap`/`Unreachable` or diverging panic call)
    /// and never returns to any hot block — so calls inside it never force hot values to spill!
    pub is_diverging: bool,
    pub insts: Vec<MInst>,
}

/// Machine-level function ready for tiered register allocation and binary encoding.
#[derive(Clone, Debug)]
pub struct MFunc {
    pub symbol: String,
    pub blocks: Vec<MBlock>,
    pub vreg_count: u32,
    /// Constant values associated with VRegs for zero-spill constant rematerialization!
    pub remat_consts: HashMap<VReg, i64>,
    /// Soft physical register hints for copy coalescing (purely advisory — never semantic).
    pub reg_hints: HashMap<VReg, PReg>,
    /// L52: Explicit ABI entry register bindings for entry parameter VRegs (separate from
    /// advisory `reg_hints` so deleting or shuffling `reg_hints` can never alter semantics).
    pub entry_bindings: HashMap<VReg, PReg>,
    /// Total byte size of user local stack slots (before regalloc spill slots).
    pub local_frame_bytes: u32,
    /// Populated by register allocator: callee-saved registers to preserve.
    pub used_callee_saved: Vec<PReg>,
    /// Total final stack frame size (16-byte aligned).
    pub total_frame_bytes: u32,
    /// True if function contains any Call instruction (affects red-zone / stack alignment).
    pub has_calls: bool,
    /// True if register allocator allocated `PReg::Rbp` as a callee-saved GPR (0-frame function).
    pub rbp_as_gpr: bool,
    /// Per-VReg register class (`Int` / `Float` / `Vec128` / `Vec256` / `Vec512`).
    pub vreg_classes: Vec<kfrc_cfg_regalloc::RegClass>,
    /// Effective x86-64 target features for this function (controls VEX/`vzeroupper`/ISA legality).
    pub target_features: kfrc_cfg_ir::TargetFeatureSet,
    /// True iff AVX instructions (128-bit VEX and `vzeroupper`) are legal in this function.
    pub func_allows_avx: bool,
    /// True iff this function returns a 256/512-bit vector in `ymm0`/`zmm0` (suppresses `vzeroupper` before `ret`).
    pub ret_is_wide_vec: bool,
    /// Maximum alignment of any local user `StackSlot` (`> 16` triggers dynamic frame realignment).
    pub max_local_slot_align: u32,
    /// Pre-reserved outgoing stack-argument bytes at `[rsp + 0 ..]` when dynamic frame realignment is active.
    pub dynamic_realign_outgoing_bytes: u32,
}
