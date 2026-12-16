//! x86-64 Machine IR (`MFunc`, `MBlock`, `MInst`, `PReg`, `VReg`, `MemOp`) and canonical
//! register/memory operand iterators (single source of truth shared by `isel`, `regalloc`, `encode`).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, BitCountKind, FloatIntrinsic, Simd128Op};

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
    /// Move a Bank-1 `XmmOperand` (Float/Vec128/Vec256/Vec512) into physical `xmm`/`ymm`/`zmm`.
    FromXmm { xmm: u8, src: XmmOperand, bytes: u8 },
    /// Load 128-bit, 256-bit, or 512-bit vector from `[rbp - slot_offset]` into `xmm`/`ymm`/`zmm`.
    FromSlot { xmm: u8, slot_offset: i32, bytes: u8 },
}

/// Stack-passed call argument placed at `[rsp + offset]` before `call`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallStackArg {
    /// 8-byte scalar/GPR stack argument at `[rsp + offset]`.
    Gpr { val: Reg, offset: u32 },
    /// 16/32/64-byte naturally aligned Bank-1 vector stack argument at `[rsp + offset]`.
    Vec {
        val: XmmOperand,
        offset: u32,
        bytes: u8,
    },
    /// `PassMode::IndirectOnStack` aggregate copied from `src_ptr` into `[rsp + offset]`.
    ByVal {
        src_ptr: Reg,
        offset: u32,
        bytes: u32,
    },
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

/// A narrow integer memory operand loaded directly into XMM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XmmIntLoad {
    Dword,
    Qword,
    BytesToDwords,
}

impl XmmIntLoad {
    pub(crate) fn bytes(self) -> u8 {
        if self == Self::Qword { 8 } else { 4 }
    }
}

/// Compact x86-64 virtual/physical machine instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MInst {
    MovImm { dst: Reg, imm: i64 },
    Mov { dst: Reg, src: Reg },
    /// Compact 32-bit zero-extending register move (`movl r32, r32`, 2B vs 3B `movq`).
    Mov32 { dst: Reg, src: Reg },
    /// Hardware sign-extending register move (`movsbq`/`movswq`/`movslq` for `src_bits` in `8|16|32`).
    Movsx { dst: Reg, src: Reg, src_bits: u8 },
    AluRR { op: AluOp, dst: Reg, lhs: Reg, rhs: Reg, is_32: bool },
    AluRI { op: AluOp, dst: Reg, lhs: Reg, imm: i32, is_32: bool },
    UnaryNeg { dst: Reg, src: Reg, is_32: bool },
    UnaryNot { dst: Reg, src: Reg, is_32: bool },
    Div { dst: Reg, lhs: Reg, rhs: Reg, signed: bool, is_rem: bool, is_32: bool },
    /// Combined division + remainder in ONE hardware `div`/`idiv` (`rax` -> `dst_q`, `rdx` -> `dst_r`).
    DivRem { dst_q: Reg, dst_r: Reg, lhs: Reg, rhs: Reg, signed: bool, is_32: bool },
    /// High 64 bits of 64×64→128 multiplication (`mul`/`imul`, clobbers `rax`/`rdx` like `Div`).
    MulHi { dst: Reg, lhs: Reg, rhs: Reg, signed: bool },
    /// Full 64×64→128 multiplication in ONE hardware `mul`/`imul` (`rax` -> `dst_lo`, `rdx` -> `dst_hi`).
    MulWide { dst_lo: Reg, dst_hi: Reg, lhs: Reg, rhs: Reg, signed: bool },
    /// Hardware bit-count (`popcnt` / `bsr` / `bsf`) for `u8/u16/u32/u64`.
    BitOp { kind: BitCountKind, bits: u8, dst: Reg, src: Reg, nonzero: bool },
    /// Double-precision right shift immediate (`shrdq $imm, hi, dst`):
    /// computes `(lo >> imm) | (hi << (64 - imm))` for `1 <= imm <= 63`.
    ShrdImm { dst: Reg, lo: Reg, hi: Reg, imm: u8 },
    /// Double-precision right shift by `%cl` (`shrdq %cl, hi, dst`):
    /// computes `(lo >> (cnt & 63)) | (hi << (64 - (cnt & 63)))` (or `lo` when `cnt & 63 == 0`).
    ShrdCl { dst: Reg, lo: Reg, hi: Reg, cnt: Reg },
    /// 64-bit add capturing unsigned carry (`addq`, never `leaq`):
    /// `dst_lo = lhs + rhs`; if `carry` is `Some(c)`, `c = CF (0/1)`; always sets `CF`.
    AddCarry { dst_lo: Reg, carry: Option<Reg>, lhs: Reg, rhs: Reg },
    /// Add a sign-extended immediate and set CF, even for +/-1 or an untied dst.
    AddCarryImm { dst: Reg, lhs: Reg, imm: i32 },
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
    /// Register BT: CF = lhs[rhs % (is_32 ? 32 : 64)]. Never a memory bit string.
    Bt { lhs: Reg, rhs: Reg, is_32: bool },
    CmpRR { lhs: Reg, rhs: Reg, is_32: bool },
    CmpRI { lhs: Reg, imm: i32, is_32: bool },
    /// Bit-test immediate (`test reg, imm`), fusing `(x & imm) == 0 / != 0` without scratch regs!
    TestRI { lhs: Reg, imm: i32, is_32: bool },
    /// Memory-operand comparison (`cmp [mem], reg` if `mem_is_lhs`, else `cmp reg, [mem]`).
    CmpRM { reg: Reg, mem: MemOp, mem_is_lhs: bool, bytes: u8 },
    /// Direct memory-immediate comparison (`cmp [mem], imm`).
    CmpMI { mem: MemOp, imm: i32, bytes: u8 },
    TestMI { mem: MemOp, imm: i32, bytes: u8 },
    TestRM { reg: Reg, mem: MemOp, bytes: u8 },
    /// Memory-operand ALU (`dst = lhs op [mem]`, for Add/Sub/And/Or/Xor, `TiedDef(1)`).
    AluRM { op: AluOp, dst: Reg, lhs: Reg, mem: MemOp, bytes: u8 },
    /// In-place memory-immediate RMW ALU (`op [mem], imm`, for Add/Sub/And/Or/Xor, `bytes` in `1|2|4|8`).
    AluMI { op: AluOp, mem: MemOp, imm: i32, bytes: u8 },
    /// In-place memory-register RMW ALU (`op [mem], src`, for Add/Sub/And/Or/Xor, `bytes` in `1|2|4|8`).
    AluMR { op: AluOp, mem: MemOp, src: Reg, bytes: u8 },
    SetCc { dst: Reg, cc: CondCode },
    CMov { dst: Reg, cc: CondCode, src: Reg, fallback: Reg, is_32: bool },
    Load { dst: Reg, mem: MemOp, bytes: u8 },
    /// Hardware sign-extending memory load (`movsbq`/`movswq`/`movslq`, `src_bytes` in `1|2|4`).
    LoadSx { dst: Reg, mem: MemOp, src_bytes: u8 },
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
    LeaTable { dst: Reg, align: u8, data: std::sync::Arc<[u8]> },
    LeaSymbol { dst: Reg, symbol: String, addend: i64, is_tls: bool },
    /// Load/store to an explicitly allocated local frame slot offset (`[rbp - offset]`).
    SlotAddr { dst: Reg, slot_offset: i32 },
    CallDirect {
        symbol: String,
        args: Vec<Reg>,
        /// Overflow/stack-passed call arguments placed at `[rsp + offset]` (>6 GPR, >8 XMM/YMM/ZMM, `IndirectOnStack`).
        stack_args: Vec<CallStackArg>,
        ret: Option<Reg>,
        ret2: Option<Reg>,
        /// Bank-1 XMM argument pairs `(phys_xmm_idx, src_operand)` (SysV `xmm0..7` or libm `xmm0..2`).
        xmm_args: Vec<(u8, XmmOperand)>,
        /// Bank-1 XMM return pairs `(phys_xmm_idx, dst_operand)` (`xmm0..1`).
        xmm_rets: Vec<(u8, XmmOperand)>,
        has_wide_vec_arg: bool,
        /// L44: For SysV C variadic calls (`c_variadic == true`), holds the count of
        /// XMM/YMM vector arguments (`0..=8`) to materialize into `%al` before `call`.
        varargs_al: Option<u8>,
        /// Pillar 2 `ColdPreserveMost`: callee preserves all GPRs except `rax`/`r11`.
        preserve_most: bool,
        /// Pillar 2 `WideMultiRegReturn`: extra direct GPR return pairs `(phys_ret_reg, dst)`.
        extra_rets: Vec<(PReg, Reg)>,
    },
    /// Sibling tail call (`jmp symbol`) when caller has zero local frame (`local_frame_bytes == 0`).
    TailCallDirect {
        symbol: String,
        args: Vec<Reg>,
        /// Bank-1 XMM argument pairs `(phys_xmm_idx, src_operand)` (`xmm0..7`).
        xmm_args: Vec<(u8, XmmOperand)>,
        has_wide_vec_arg: bool,
        /// L44: SysV C variadic `%al` vector argument count (`0..=8`), if variadic.
        varargs_al: Option<u8>,
    },
    CallIndirect {
        target: Reg,
        args: Vec<Reg>,
        /// Overflow/stack-passed call arguments placed at `[rsp + offset]` (>6 GPR, >8 XMM/YMM/ZMM, `IndirectOnStack`).
        stack_args: Vec<CallStackArg>,
        ret: Option<Reg>,
        ret2: Option<Reg>,
        /// Bank-1 XMM argument pairs `(phys_xmm_idx, src_operand)` (`xmm0..7`).
        xmm_args: Vec<(u8, XmmOperand)>,
        /// Bank-1 XMM return pairs `(phys_xmm_idx, dst_operand)` (`xmm0..1`).
        xmm_rets: Vec<(u8, XmmOperand)>,
        has_wide_vec_arg: bool,
        /// L44: SysV C variadic `%al` vector argument count (`0..=8`), if variadic.
        varargs_al: Option<u8>,
    },
    /// Parallel copy emitted for GPR CFG block-argument edges before branching.
    ParallelCopy(Vec<(Reg, Reg)>),
    /// Parallel copy emitted for Bank-1 XMM CFG block-argument edges / ABI moves.
    ParallelCopyXmm(Vec<(XmmOperand, XmmOperand)>),
    Jmp { target: u32 },
    Jcc { cc: CondCode, target: u32 },
    /// Dense RIP-relative 32-bit offset jump table (`0 <= idx < targets.len()`, clobbers `tmp` & `R11`).
    JumpTable { idx: Reg, tmp: Reg, targets: Vec<u32> },
    Ret {
        ret_regs: Vec<PReg>,
        ret_xmms: Vec<XmmReg>,
    },
    /// Hardware memory fence (`mfence`, 3 bytes: `0f ae f0`), zero register clobbers!
    MFence,
    /// Explicit `vzeroupper` (`C5 F8 77`) emitted on the exit edge of a CPUID-guarded
    /// AVX2 block returning to baseline x86-64 code (Backend v3 M5 S6).
    VZeroUpper,
    /// Zero a 128-bit XMM register (`pxor dst, dst` / `vpxor dst, dst, dst`).
    ZeroXmm { dst: XmmOperand },
    /// Move 32/64-bit GPR bits into `xmm` (low lane) for float/SIMD/SysV ABI.
    MovToXmm { xmm: XmmOperand, src: Reg, is_f32: bool },
    /// Insert 64-bit GPR bits into high 64-bit lane of `lo`, writing `dst` (`punpcklqdq`).
    /// Uses explicit `EarlyDef` `tmp` (zero implicit `xmm2`/`xmm15` clobber).
    MovHiToXmm {
        dst: XmmOperand,
        lo: XmmOperand,
        src: Reg,
        tmp: XmmOperand,
    },
    /// Extract 32/64-bit low lane of `xmm` into GPR.
    MovFromXmm { dst: Reg, xmm: XmmOperand, is_f32: bool },
    /// Extract high 64-bit lane of `xmm` into GPR (`pshufd tmp, xmm, 0xEE` + `movq dst, tmp`).
    /// Uses explicit `EarlyDef` `tmp` (zero implicit `xmm2`/`xmm15` clobber).
    MovHiFromXmm {
        dst: Reg,
        xmm: XmmOperand,
        tmp: XmmOperand,
    },
    /// Register-to-register 128-bit XMM move (`movdqa dst, src` / `vmovdqa`).
    MovXmm { dst: XmmOperand, src: XmmOperand },
    /// Scalar 32-bit (`movss`/`vmovss`) or 64-bit (`movsd`/`vmovsd`) float memory load into XMM.
    /// Bank-1 `Float` spill slots always use `is_f32: false` (8B `movsd`/`vmovsd`).
    LoadFloat { dst: XmmOperand, mem: MemOp, is_f32: bool },
    /// Scalar 32-bit (`movss`/`vmovss`) or 64-bit (`movsd`/`vmovsd`) float memory store from XMM.
    StoreFloat { src: XmmOperand, mem: MemOp, is_f32: bool },
    /// Direct 128-bit unaligned memory load into XMM (`movdqu xmm, [mem]` / `vmovdqu`).
    LoadXmm128 { xmm: XmmOperand, mem: MemOp },
    LoadXmmInt { xmm: XmmOperand, mem: MemOp, kind: XmmIntLoad },
    /// Direct 128-bit unaligned store from XMM to memory (`movdqu [mem], xmm` / `vmovdqu`).
    StoreXmm128 { mem: MemOp, xmm: XmmOperand },
    /// Scalar SSE2/VEX float binary op `dst = lhs op rhs` (`Add`/`Sub`/`Mul`/`Div`).
    FloatBinOpXmm {
        op: BinaryOp,
        is_f32: bool,
        dst: XmmOperand,
        lhs: XmmOperand,
        rhs: XmmOperand,
    },
    /// Scalar SSE2/VEX IEEE-754 float comparison `lhs cmp rhs` -> boolean `0/1` in GPR `dst`.
    FloatCmpXmm {
        op: BinaryOp,
        is_f32: bool,
        dst: Reg,
        lhs: XmmOperand,
        rhs: XmmOperand,
    },
    /// Scalar SSE2/VEX `f32 <-> f64` conversion (`cvtss2sd` / `cvtsd2ss`).
    FloatToFloatXmm {
        src_is_f32: bool,
        dst_is_f32: bool,
        dst: XmmOperand,
        src: XmmOperand,
    },
    /// Scalar SSE2/VEX integer GPR -> `f32`/`f64` XMM conversion (`cvtsi2ss`/`cvtsi2sd`).
    /// For unsigned 64-bit (`src_bits == 64 && !src_signed`), `tmp_gpr` is an `EarlyDef` GPR scratch
    /// (zero implicit `xmm1`/`xmm2` clobbers!).
    IntToFloatXmm {
        src_bits: u8,
        src_signed: bool,
        dst_is_f32: bool,
        dst: XmmOperand,
        src: Reg,
        tmp_gpr: Option<Reg>,
    },
    /// Scalar SSE2/VEX `f32`/`f64` XMM -> integer GPR conversion (`cvttss2si`/`cvttsd2si`).
    /// For unsigned 64-bit (`dst_bits == 64 && !dst_signed`), `tmp_xmm1`/`tmp_xmm2` are `EarlyDef`
    /// Bank-1 scratch registers (zero implicit `xmm0`/`xmm1` clobbers!).
    FloatToIntXmm {
        src_is_f32: bool,
        dst_bits: u8,
        dst_signed: bool,
        dst: Reg,
        src: XmmOperand,
        tmp_xmm1: Option<XmmOperand>,
        tmp_xmm2: Option<XmmOperand>,
    },
    /// Scalar SSE2/VEX float intrinsic (`Sqrt`, `MinNum`, `MaxNum`, `Minimum`, `Maximum`)
    /// operating on explicit `dst`, `lhs`, and optional `rhs` (zero implicit `xmm0`/`xmm1`!).
    FloatUnaryXmm {
        op: FloatIntrinsic,
        is_f32: bool,
        dst: XmmOperand,
        lhs: XmmOperand,
        rhs: Option<XmmOperand>,
    },
    /// 128-bit integer SIMD op `dst = lhs op rhs` (or `bitmask_dst` GPR for `Bitmask*`).
    /// Explicit `EarlyDef` `tmp1`/`tmp2` eliminate all implicit `xmm1`/`xmm2` scratch clobbers;
    /// `aux_xmm0` holds the 3rd operand (`wk`) for `Sha256Rnds2` (pinned to `xmm0` in `pre_ra`).
    Simd128Xmm {
        op: Simd128Op,
        dst: XmmOperand,
        lhs: XmmOperand,
        rhs: XmmOperand,
        bitmask_dst: Option<Reg>,
        tmp1: Option<XmmOperand>,
        tmp2: Option<XmmOperand>,
        aux_xmm0: Option<XmmOperand>,
    },
    /// Zero a 256-bit (`ymm`) / 512-bit (`zmm`) vector register (`vpxor xmm_dst, xmm_dst, xmm_dst`).
    ZeroVecWide { dst: XmmOperand, is_512: bool },
    /// Native 256-bit (AVX2 `ymm`) / 512-bit (AVX-512 `zmm`) unaligned memory load.
    LoadVecWide {
        reg: XmmOperand,
        mem: MemOp,
        is_512: bool,
    },
    /// Broadcast a 1/2/4/8-byte scalar GPR lane into a 256-bit (`ymm`) or 512-bit (`zmm`) vector.
    BroadcastVecWide {
        dst: XmmOperand,
        src: Reg,
        elem_bytes: u8,
        is_512: bool,
    },
    /// Native 256-bit (AVX2 `ymm`) / 512-bit (AVX-512 `zmm`) unaligned memory store.
    StoreVecWide {
        mem: MemOp,
        reg: XmmOperand,
        is_512: bool,
    },
    /// Native 256-bit / 512-bit vector register-to-register move (`vmovdqa`/`vmovdqa64`).
    MovVecWide {
        dst: XmmOperand,
        src: XmmOperand,
        is_512: bool,
    },
    /// Native 3-operand VEX (256-bit `ymm`) / EVEX (512-bit `zmm`) SIMD operation.
    /// When `rhs_mem` is `Some(mem)`, encodes the reg-mem form (`op dst, lhs, [mem]`),
    /// eliminating an intermediate `LoadVecWide` and freeing a scratch vector register!
    /// Explicit `EarlyDef` `tmp` eliminates implicit `ymm0`/`ymm1` clobbers in `CmpGtU8`/`CmpLtU8`.
    SimdWideXmm {
        op: Simd128Op,
        dst: XmmOperand,
        lhs: XmmOperand,
        rhs: XmmOperand,
        rhs_mem: Option<MemOp>,
        is_512: bool,
        bitmask_dst: Option<Reg>,
        tmp: Option<XmmOperand>,
    },
    /// EVEX 512-bit 3-input bitwise ternary logic (`vpternlogq $imm8, src3/m512, src2, dst`).
    /// `dst` is tied to `src1` (`dst = f(src1, src2, src3/mem)`).
    Vpternlogq512 {
        dst: XmmOperand,
        src1: XmmOperand,
        src2: XmmOperand,
        src3: XmmOperand,
        src3_mem: Option<MemOp>,
        imm8: u8,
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

/// Required flags, ordered by which rewrites preserve them. A narrowed
/// zero-extended comparison preserves ZF and CF, but not signed conditions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FlagDemand {
    Dead,
    Zero,
    Unsigned,
    All,
}

/// Only blocks whose entire instruction stream preserves flags need to
/// propagate liveness from successors. A use before the first definition
/// makes the input live regardless of the block's outgoing edges.
pub(crate) fn flags_live_in<'a>(
    n: usize,
    insts: impl Fn(usize) -> &'a [MInst],
    successor_live: impl Fn(usize, &[bool]) -> bool,
) -> Vec<bool> {
    let mut live = vec![false; n];
    let mut transparent = Vec::new();
    for i in (0..n).rev() {
        let first = insts(i).iter().find_map(|inst| {
            if inst.flags_live_before(false) {
                Some(true)
            } else if !inst.flags_live_before(true) {
                Some(false)
            } else {
                None
            }
        });
        match first {
            Some(value) => live[i] = value,
            None => transparent.push(i),
        }
    }
    loop {
        let old = transparent.len();
        transparent.retain(|&i| {
            live[i] = successor_live(i, &live);
            !live[i]
        });
        if transparent.len() == old || transparent.is_empty() {
            return live;
        }
    }
}

impl CondCode {
    pub(crate) const fn flags(self) -> FlagDemand {
        match self {
            Self::E | Self::Ne => FlagDemand::Zero,
            Self::B | Self::Be | Self::A | Self::Ae => FlagDemand::Unsigned,
            Self::L | Self::Le | Self::G | Self::Ge => FlagDemand::All,
        }
    }
}

// The same patterns bind &MemOp or &mut MemOp, depending on the borrow.
// A machine instruction has at most one explicit memory operand. SlotAddr
// and rendered asm carry abstract stack offsets, not MemOps.
macro_rules! memory_operand {
    ($inst:expr) => {
        match $inst {
            Self::Load { mem, .. }
            | Self::LoadSx { mem, .. }
            | Self::AtomicLoad { mem, .. }
            | Self::LoadFloat { mem, .. }
            | Self::StoreFloat { mem, .. }
            | Self::LoadXmm128 { mem, .. } | Self::LoadXmmInt { mem, .. }
            | Self::StoreXmm128 { mem, .. }
            | Self::LoadVecWide { mem, .. }
            | Self::StoreVecWide { mem, .. }
            | Self::Store { mem, .. }
            | Self::AtomicStore { mem, .. }
            | Self::StoreImm { mem, .. }
            | Self::Lea { mem, .. }
            | Self::CmpRM { mem, .. } | Self::TestRM { mem, .. }
            | Self::CmpMI { mem, .. } | Self::TestMI { mem, .. }
            | Self::AluRM { mem, .. }
            | Self::AluMI { mem, .. }
            | Self::AluMR { mem, .. }
            | Self::SimdWideXmm {
                rhs_mem: Some(mem), ..
            }
            | Self::Vpternlogq512 {
                src3_mem: Some(mem),
                ..
            } => Some(mem),
            _ => None,
        }
    };
}

impl MInst {
    /// Backward EFLAGS transfer shared by peepholes and the encoder.
    pub(crate) fn flags_before(&self, mut live_f: FlagDemand) -> FlagDemand {
        // L32: Only clear `live_f` when the encoded instruction is GUARANTEED to overwrite
        // ALL condition flags (CF, ZF, SF, OF, PF). In particular:
        // - `AluRR`/`AluRI` emitted as `lea`, `inc`/`dec` (preserves CF!), `imul`, or shift-by-0 do NOT overwrite all flags.
        // - `RotateImm`/`RotateCl`/`ShrdImm`/`BitOp`/`MulHi`/`MulWide`/`InlineAsm` may preserve some or all flags!
        match *self {
            MInst::CMov { cc, .. } | MInst::SetCc { cc, .. } | MInst::Jcc { cc, .. } => {
                live_f = live_f.max(cc.flags());
            }
            MInst::InlineAsm { .. } | MInst::InlineAsmRendered(_) => live_f = FlagDemand::All,
            MInst::AdcRR { .. } | MInst::AdcRI { .. } => live_f = FlagDemand::Unsigned,
            MInst::CmpRR { .. }
            | MInst::CmpRI { .. }
            | MInst::TestRI { .. }
            | MInst::CmpRM { .. } | MInst::TestRM { .. }
            | MInst::CmpMI { .. } | MInst::TestMI { .. }
            | MInst::AluRM { .. }
            | MInst::AluMI { .. }
            | MInst::AluMR { .. }
            | MInst::AddCarry { .. }
            | MInst::AddCarryImm { .. }
            | MInst::AluOverflow { .. }
            | MInst::UnaryNeg { .. }
            | MInst::Ret { .. }
            | MInst::CallDirect { .. }
            | MInst::CallIndirect { .. } => {
                live_f = FlagDemand::Dead;
            }
            MInst::AluRR {
                op, dst, lhs, rhs, ..
            } => {
                let uses_lea = op == AluOp::Add
                    && dst != lhs
                    && dst != rhs
                    && lhs != Reg::Phys(PReg::Rsp)
                    && rhs != Reg::Phys(PReg::Rsp);
                if !uses_lea
                    && matches!(
                        op,
                        AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                    )
                {
                    live_f = FlagDemand::Dead;
                }
            }
            MInst::AluRI {
                op, dst, lhs, imm, ..
            } => {
                let uses_lea = (op == AluOp::Add && dst != lhs && imm != 0)
                    || (op == AluOp::Sub && dst != lhs && imm != i32::MIN && imm != 0);
                let uses_inc_dec =
                    matches!(op, AluOp::Add | AluOp::Sub) && (imm == 1 || imm == -1);
                if !uses_lea
                    && !uses_inc_dec
                    && matches!(
                        op,
                        AluOp::Add | AluOp::Sub | AluOp::And | AluOp::Or | AluOp::Xor
                    )
                {
                    live_f = FlagDemand::Dead;
                }
            }
            _ => {}
        }
        live_f
    }

    #[inline]
    pub(crate) fn flags_live_before(&self, live: bool) -> bool {
        let after = if live { FlagDemand::All } else { FlagDemand::Dead };
        self.flags_before(after) != FlagDemand::Dead
    }

    #[inline]
    pub(crate) fn mem_op(&self) -> Option<&MemOp> {
        memory_operand!(self)
    }

    #[inline]
    pub(crate) fn mem_op_mut(&mut self) -> Option<&mut MemOp> {
        memory_operand!(self)
    }

    pub fn for_each_mem_op(&self, mut f: impl FnMut(&MemOp)) {
        if let Some(mem) = self.mem_op() {
            f(mem);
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
            | Self::LeaSymbol { .. } | Self::LeaTable { .. }
            | Self::SlotAddr { .. }
            | Self::ZeroXmm { .. }
            | Self::MovFromXmm { .. }
            | Self::MovHiFromXmm { .. }
            | Self::MovXmm { .. }
            | Self::FloatBinOpXmm { .. }
            | Self::FloatCmpXmm { .. }
            | Self::FloatToFloatXmm { .. }
            | Self::FloatToIntXmm { .. }
            | Self::FloatUnaryXmm { .. }
            | Self::Simd128Xmm { .. }
            | Self::ZeroVecWide { .. }
            | Self::MovVecWide { .. }
            | Self::ParallelCopyXmm(_)
            | Self::Jmp { .. }
            | Self::Jcc { .. }
            | Self::Ret { .. }
            | Self::MFence
            | Self::VZeroUpper
            | Self::Trap => {}
            Self::Mov { src, .. }
            | Self::Mov32 { src, .. }
            | Self::Movsx { src, .. }
            | Self::UnaryNeg { src, .. }
            | Self::UnaryNot { src, .. }
            | Self::MovToXmm { src, .. }
            | Self::MovHiToXmm { src, .. }
            | Self::IntToFloatXmm { src, .. }
            | Self::BitOp { src, .. }
            | Self::Bswap { src, .. }
            | Self::RotateImm { src, .. }
            | Self::BroadcastVecWide { src, .. } => f(*src),
            Self::RotateCl { src, cnt, .. } => {
                f(*src);
                f(*cnt);
            }
            Self::AluRR { lhs, rhs, .. }
            | Self::Div { lhs, rhs, .. }
            | Self::MulHi { lhs, rhs, .. }
            | Self::DivRem { lhs, rhs, .. }
            | Self::MulWide { lhs, rhs, .. }
            | Self::AddCarry { lhs, rhs, .. }
            | Self::AluOverflow { lhs, rhs, .. }
            | Self::AdcRR { lhs, rhs, .. }
            | Self::CmpRR { lhs, rhs, .. } | Self::Bt { lhs, rhs, .. } => {
                f(*lhs);
                f(*rhs);
            }
            Self::ShrdImm { lo, hi, .. } => {
                f(*lo);
                f(*hi);
            }
            Self::ShrdCl { lo, hi, cnt, .. } => {
                f(*lo);
                f(*hi);
                f(*cnt);
            }
            Self::AluRI { lhs, .. }
            | Self::AddCarryImm { lhs, .. }
            | Self::AdcRI { lhs, .. }
            | Self::CmpRI { lhs, .. }
            | Self::TestRI { lhs, .. } => f(*lhs),
            Self::JumpTable { idx, .. } => f(*idx),
            Self::CMov { src, fallback, .. } => {
                f(*src);
                f(*fallback);
            }
            Self::Load { mem, .. }
            | Self::LoadSx { mem, .. }
            | Self::AtomicLoad { mem, .. }
            | Self::LoadFloat { mem, .. }
            | Self::StoreFloat { mem, .. }
            | Self::LoadXmm128 { mem, .. } | Self::LoadXmmInt { mem, .. }
            | Self::StoreXmm128 { mem, .. }
            | Self::LoadVecWide { mem, .. }
            | Self::StoreVecWide { mem, .. }
            | Self::Lea { mem, .. }
            | Self::StoreImm { mem, .. }
            | Self::CmpMI { mem, .. } | Self::TestMI { mem, .. }
            | Self::AluMI { mem, .. } => visit_mem(mem, &mut f),
            Self::CmpRM { reg, mem, .. } | Self::TestRM { reg, mem, .. } => {
                f(*reg);
                visit_mem(mem, &mut f);
            }
            Self::AluRM { lhs, mem, .. } => {
                f(*lhs);
                visit_mem(mem, &mut f);
            }
            Self::Store { mem, src, .. }
            | Self::AtomicStore { mem, src, .. }
            | Self::AluMR { mem, src, .. } => {
                visit_mem(mem, &mut f);
                f(*src);
            }
            Self::CallDirect {
                args, stack_args, ..
            } => {
                for &a in args {
                    f(a);
                }
                for sa in stack_args {
                    match *sa {
                        CallStackArg::Gpr { val, .. } => f(val),
                        CallStackArg::ByVal { src_ptr, .. } => f(src_ptr),
                        CallStackArg::Vec { .. } => {}
                    }
                }
            }
            Self::TailCallDirect { args, .. } => {
                for &a in args {
                    f(a);
                }
            }
            Self::CallIndirect {
                target,
                args,
                stack_args,
                ..
            } => {
                f(*target);
                for &a in args {
                    f(a);
                }
                for sa in stack_args {
                    match *sa {
                        CallStackArg::Gpr { val, .. } => f(val),
                        CallStackArg::ByVal { src_ptr, .. } => f(src_ptr),
                        CallStackArg::Vec { .. } => {}
                    }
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
            Self::Vpternlogq512 { src3_mem, .. } => {
                if let Some(mem) = src3_mem {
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
            | Self::LeaSymbol { dst, .. } | Self::LeaTable { dst, .. }
            | Self::SlotAddr { dst, .. }
            | Self::Mov { dst, .. }
            | Self::Mov32 { dst, .. }
            | Self::Movsx { dst, .. }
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
            | Self::ShrdCl { dst, .. }
            | Self::AdcRR { dst, .. }
            | Self::AddCarryImm { dst, .. }
            | Self::AdcRI { dst, .. }
            | Self::AluRI { dst, .. }
            | Self::CMov { dst, .. }
            | Self::Load { dst, .. }
            | Self::LoadSx { dst, .. }
            | Self::AtomicLoad { dst, .. }
            | Self::Lea { dst, .. }
            | Self::MovFromXmm { dst, .. }
            | Self::MovHiFromXmm { dst, .. }
            | Self::FloatCmpXmm { dst, .. }
            | Self::FloatToIntXmm { dst, .. } => f(*dst),
            Self::IntToFloatXmm { tmp_gpr, .. } => {
                if let Some(t) = tmp_gpr {
                    f(*t);
                }
            }
            Self::JumpTable { tmp, .. } => f(*tmp),
            Self::DivRem { dst_q, dst_r, .. } => {
                f(*dst_q);
                f(*dst_r);
            }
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
            Self::CallDirect {
                ret,
                ret2,
                extra_rets,
                ..
            } => {
                if let Some(r) = ret {
                    f(*r);
                }
                if let Some(r2) = ret2 {
                    f(*r2);
                }
                for &(_, r) in extra_rets {
                    f(r);
                }
            }
            Self::CallIndirect { ret, ret2, .. } => {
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
            Self::Bt { .. }
            | Self::CmpRR { .. }
            | Self::CmpRI { .. }
            | Self::TestRI { .. }
            | Self::CmpRM { .. } | Self::TestRM { .. }
            | Self::CmpMI { .. } | Self::TestMI { .. }
            | Self::Store { .. }
            | Self::AtomicStore { .. }
            | Self::StoreImm { .. }
            | Self::AluMI { .. }
            | Self::AluMR { .. }
            | Self::TailCallDirect { .. }
            | Self::Jmp { .. }
            | Self::Jcc { .. }
            | Self::Ret { .. }
            | Self::MFence
            | Self::VZeroUpper
            | Self::ZeroXmm { .. }
            | Self::MovToXmm { .. }
            | Self::MovHiToXmm { .. }
            | Self::MovXmm { .. }
            | Self::LoadFloat { .. }
            | Self::StoreFloat { .. }
            | Self::LoadXmm128 { .. } | Self::LoadXmmInt { .. }
            | Self::StoreXmm128 { .. }
            | Self::ZeroVecWide { .. }
            | Self::LoadVecWide { .. }
            | Self::BroadcastVecWide { .. }
            | Self::StoreVecWide { .. }
            | Self::MovVecWide { .. }
            | Self::Vpternlogq512 { .. }
            | Self::FloatBinOpXmm { .. }
            | Self::FloatToFloatXmm { .. }
            | Self::FloatUnaryXmm { .. }
            | Self::ParallelCopyXmm(_)
            | Self::InlineAsmRendered(_)
            | Self::Trap => {}
        }
    }

    /// Visit every Bank-1 `XmmOperand` read by this instruction (single source of truth).
    pub fn for_each_use_xmm(&self, mut f: impl FnMut(XmmOperand)) {
        match self {
            Self::MovHiToXmm { lo, .. } => f(*lo),
            Self::MovFromXmm { xmm, .. }
            | Self::MovHiFromXmm { xmm, .. }
            | Self::StoreXmm128 { xmm, .. } => f(*xmm),
            Self::MovXmm { src, .. }
            | Self::StoreFloat { src, .. }
            | Self::FloatToFloatXmm { src, .. }
            | Self::FloatToIntXmm { src, .. } => f(*src),
            Self::FloatBinOpXmm { lhs, rhs, .. } | Self::FloatCmpXmm { lhs, rhs, .. } => {
                f(*lhs);
                f(*rhs);
            }
            Self::FloatUnaryXmm { lhs, rhs, .. } => {
                f(*lhs);
                if let Some(r) = rhs {
                    f(*r);
                }
            }
            Self::Simd128Xmm {
                op,
                lhs,
                rhs,
                aux_xmm0,
                ..
            } => {
                f(*lhs);
                if !op.is_unary() && !op.is_bitmask() {
                    f(*rhs);
                }
                if let Some(a0) = aux_xmm0 {
                    f(*a0);
                }
            }
            Self::StoreVecWide { reg, .. } => f(*reg),
            Self::MovVecWide { src, .. } => f(*src),
            Self::SimdWideXmm {
                op,
                lhs,
                rhs,
                rhs_mem,
                ..
            } => {
                f(*lhs);
                if !op.is_unary() && !op.is_bitmask() && rhs_mem.is_none() {
                    f(*rhs);
                }
            }
            Self::Vpternlogq512 {
                src1,
                src2,
                src3,
                src3_mem,
                ..
            } => {
                f(*src1);
                f(*src2);
                if src3_mem.is_none() {
                    f(*src3);
                }
            }
            Self::CallDirect {
                xmm_args,
                stack_args,
                ..
            }
            | Self::CallIndirect {
                xmm_args,
                stack_args,
                ..
            } => {
                for &(_, x) in xmm_args {
                    f(x);
                }
                for sa in stack_args {
                    if let CallStackArg::Vec { val, .. } = *sa {
                        f(val);
                    }
                }
            }
            Self::TailCallDirect { xmm_args, .. } => {
                for &(_, x) in xmm_args {
                    f(x);
                }
            }
            Self::Ret { ret_xmms, .. } => {
                for &x in ret_xmms {
                    f(XmmOperand::Phys(x));
                }
            }
            Self::ParallelCopyXmm(pairs) => {
                for &(_, s) in pairs {
                    f(s);
                }
            }
            Self::InlineAsmRendered(asm) => {
                for xmm_in in &asm.in_xmms {
                    if let MAsmXmmIn::FromXmm { src, .. } = *xmm_in {
                        f(src);
                    }
                }
            }
            _ => {}
        }
    }

    /// Visit every Bank-1 `XmmOperand` written by this instruction (single source of truth).
    pub fn for_each_def_xmm(&self, mut f: impl FnMut(XmmOperand)) {
        match self {
            Self::ZeroXmm { dst }
            | Self::ZeroVecWide { dst, .. }
            | Self::MovXmm { dst, .. }
            | Self::MovVecWide { dst, .. }
            | Self::BroadcastVecWide { dst, .. }
            | Self::LoadFloat { dst, .. }
            | Self::FloatBinOpXmm { dst, .. }
            | Self::FloatToFloatXmm { dst, .. }
            | Self::IntToFloatXmm { dst, .. }
            | Self::FloatUnaryXmm { dst, .. } => f(*dst),
            Self::MovToXmm { xmm, .. } | Self::LoadXmm128 { xmm, .. } | Self::LoadXmmInt { xmm, .. } => f(*xmm),
            Self::LoadVecWide { reg, .. } => f(*reg),
            Self::MovHiToXmm { dst, tmp, .. } => {
                f(*dst);
                f(*tmp);
            }
            Self::MovHiFromXmm { tmp, .. } => f(*tmp),
            Self::FloatToIntXmm {
                tmp_xmm1,
                tmp_xmm2,
                ..
            } => {
                if let Some(t1) = tmp_xmm1 {
                    f(*t1);
                }
                if let Some(t2) = tmp_xmm2 {
                    f(*t2);
                }
            }
            Self::Simd128Xmm {
                op,
                dst,
                tmp1,
                tmp2,
                ..
            } => {
                if !op.is_bitmask() {
                    f(*dst);
                }
                if let Some(t1) = tmp1 {
                    f(*t1);
                }
                if let Some(t2) = tmp2 {
                    f(*t2);
                }
            }
            Self::SimdWideXmm {
                op, dst, tmp, ..
            } => {
                if !op.is_bitmask() {
                    f(*dst);
                }
                if let Some(t) = tmp {
                    f(*t);
                }
            }
            Self::Vpternlogq512 { dst, .. } => f(*dst),
            Self::CallDirect { xmm_rets, .. } | Self::CallIndirect { xmm_rets, .. } => {
                for &(_, x) in xmm_rets {
                    f(x);
                }
            }
            Self::ParallelCopyXmm(pairs) => {
                for &(d, _) in pairs {
                    f(d);
                }
            }
            _ => {}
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

impl MBlock {
    pub(crate) fn falls_through(&self) -> bool {
        !self.is_diverging
            && !matches!(
                self.insts.last(),
                Some(
                    MInst::Jmp { .. }
                        | MInst::Ret { .. }
                        | MInst::Trap
                        | MInst::TailCallDirect { .. }
                        | MInst::JumpTable { .. }
                )
            )
    }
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
    /// L52: Explicit Bank-1 ABI entry XMM register bindings for float/vector parameter VRegs.
    pub entry_bindings_xmm: HashMap<VReg, XmmReg>,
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
    /// Maximum outgoing stack argument area; starts at `rsp` after the prologue.
    pub outgoing_stack_bytes: u32,
    /// Calling convention of this function (Pillar 2 `ColdPreserveMost` / `WideMultiRegReturn` / `SysV`).
    pub calling_conv: kfrc_cfg_ir::ir::CallingConv,
    /// Pillar 6 `nounwind` guarantee (`true` when panic=abort or MIR unwind-elided).
    pub is_nounwind: bool,
    /// ELF text section placement tier (`.text.hot.<sym>` / `.text.<sym>` / `.text.cold.<sym>`).
    pub section_tier: kfrc_body::CodeSectionTier,
}

impl MFunc {
    /// Allocation and encoding must agree on when 128-bit ops may use VEX.
    pub(crate) fn uses_wide_vectors(&self) -> bool {
        use kfrc_cfg_regalloc::RegClass;
        self.ret_is_wide_vec
            || self.vreg_classes.iter().any(|c| matches!(c, RegClass::Vec256 | RegClass::Vec512))
            || self.blocks.iter().flat_map(|b| &b.insts).any(|inst| match inst {
                MInst::ZeroVecWide { .. }
                | MInst::LoadVecWide { .. }
                | MInst::StoreVecWide { .. }
                | MInst::MovVecWide { .. }
                | MInst::BroadcastVecWide { .. }
                | MInst::SimdWideXmm { .. }
                | MInst::Vpternlogq512 { .. } => true,
                MInst::InlineAsmRendered(asm) => asm.rendered.contains("ymm") || asm.rendered.contains("zmm"),
                _ => false,
            })
    }
}
