//! Delay combining consecutive inputs until the end of the wide loop.
//! Each YMM contains phases k and k+4 of a batch of eight four-byte inputs.
use super::*;
use crate::loops::vplan::branch_on_avx2;
use crate::reducers::plain_target;
use kfrc_cfg_ir::{PassEnv, TargetFeatureSet, ir::CompileTier};

impl Countdown {
    /// Return the block that starts the SSE2 fallback. The fast path joins
    /// the original four-byte loop with at least one iteration left.
    pub(super) fn phased_prefix(
        &self,
        f: &mut Function,
        tail: BlockId,
        pre: BlockId,
        seeds: &[ValueId],
        zero: ValueId,
    ) -> BlockId {
        let env = PassEnv::get();
        let dispatch = !f.target_features.has_avx2();
        if env.is_disabled("slp_phases")
            || f.blocks[tail.index()].infrequent()
            || f.blocks[tail.index()].required_features != 0
            || f.blocks[pre.index()].required_features != 0
            || f.blocks[pre.index()].is_feature_guard
            || dispatch && (f.compile_tier != CompileTier::Tier2Hot || env.is_disabled("cpuid_mv"))
        {
            return pre;
        }
        // Amortize the setup, capability check and final reduction over
        // at least four batches. A final 4..35 bytes stay in the original loop.
        const MIN_LEN: u64 = (4 * STEP + 4) as u64;
        let len = seeds[self.len];
        if scalar_const_u64(f, len).is_some_and(|n| n < MIN_LEN) {
            return pre;
        }
        let fallback = f.new_block();
        let init = f.new_block();
        let body = f.new_block();
        let end = f.new_block();
        let entry = if dispatch {
            let guard = f.new_block();
            branch_on_avx2(f, guard, plain_target(init), plain_target(fallback));
            for b in [init, body, end] {
                f.blocks[b.index()].required_features = TargetFeatureSet::AVX2;
            }
            guard
        } else {
            init
        };
        let min = emit_scalar_const(f, pre, MIN_LEN, f.ty(len));
        let long = f.append_inst(
            pre,
            InstRec::binop(BinaryOp::Ge, false, len.0, min.0),
            self.flag,
            ValueFact::Unknown,
        );
        f.set_term(
            pre,
            Terminator::Branch {
                cond: long,
                then_target: plain_target(entry),
                else_target: plain_target(fallback),
            },
        );

        let xmm = f.ty(zero);
        let TypeShape::Simd { element, .. } = *f.types.shape(xmm) else {
            unreachable!()
        };
        let ymm = f.intern_simd_ty(element, 8);
        let step = emit_scalar_const(f, init, STEP.into(), f.ty(len));
        let limit = emit_scalar_const(f, init, (STEP + 4).into(), f.ty(len));
        let z = simd(f, init, ymm, S::ZeroExt128To256, zero, None);
        let a = simd(f, init, ymm, S::ZeroExt128To256, seeds[2], None);
        let initial = [seeds[0], seeds[1], a, z, z, z, z, z, z, z];
        let args = f.push_edge_args(&initial);
        f.set_term(init, Terminator::Goto(JumpTarget { block: body, args }));
        let mut next = initial.map(|v| f.add_block_param(body, f.ty(v)));
        let ptr = self.cursor(f, body, next[self.ptr]);
        let n = next[self.len];
        let bytes = f.append_inst(
            body,
            InstRec::new(Opcode::Load, self.alias, 0, ptr.0, 0),
            ymm,
            ValueFact::Unknown,
        );
        for (i, unpack) in [S::UnpackLo8, S::UnpackHi8].into_iter().enumerate() {
            let halves = simd(f, body, ymm, unpack, bytes, Some(z));
            for (j, op) in [S::UnpackLo16, S::UnpackHi16].into_iter().enumerate() {
                let k = 2 * i + j;
                let x = simd(f, body, ymm, op, halves, Some(z));
                next[2 + k] = simd(f, body, ymm, S::Add32, next[2 + k], Some(x));
                next[6 + k] = simd(f, body, ymm, S::Add32, next[6 + k], Some(next[2 + k]));
            }
        }
        next[..2].copy_from_slice(&self.advance(f, body, ptr, n, step));
        let cond = f.append_inst(
            body,
            InstRec::binop(BinaryOp::Ge, false, next[self.len].0, limit.0),
            self.flag,
            ValueFact::Unknown,
        );
        let args = f.push_edge_args(&next);
        f.set_term(
            body,
            Terminator::Branch {
                cond,
                then_target: JumpTarget { block: body, args },
                else_target: plain_target(end),
            },
        );
        let [a, b] = combine(f, end, &next, seeds[3]);
        let args = f.push_edge_args(&[next[0], next[1], a, b]);
        f.set_term(end, Terminator::Goto(JumpTarget { block: tail, args }));
        fallback
    }
}

// Input j in batch t contributes 8*(N-t)-j times. Seeding S0.low
// with A accounts for the initial value in both A and B. The weighted
// correction for the upper half includes an extra four per input.
fn combine(f: &mut Function, b: BlockId, next: &[ValueId; 10], initial_b: ValueId) -> [ValueId; 2] {
    let xmm = f.ty(initial_b);
    let ymm = f.ty(next[2]);
    let [_, _, s0, s1, s2, s3, t0, t1, t2, t3] = *next;
    let mut add = |a, c| simd(f, b, ymm, S::Add32, a, Some(c));
    let s01 = add(s0, s1);
    let s23 = add(s2, s3);
    let d = add(s01, s23);
    let s13 = add(s1, s3);
    let twice = add(s23, s23);
    let weight = add(s13, twice);
    let t01 = add(t0, t1);
    let t23 = add(t2, t3);
    let t = add(t01, t23);
    let scaled = simd(f, b, ymm, S::Shl32Imm(3), t, None);
    let delta = simd(f, b, ymm, S::Sub32, scaled, Some(weight));

    let [lo, hi] = [0, 1].map(|i| simd(f, b, xmm, S::Extract128(i), d, None));
    let [blo, bhi] = [0, 1].map(|i| simd(f, b, xmm, S::Extract128(i), delta, None));
    let a = simd(f, b, xmm, S::Add32, lo, Some(hi));
    let correction = simd(f, b, xmm, S::Shl32Imm(2), hi, None);
    let bias = simd(f, b, xmm, S::Sub32, initial_b, Some(correction));
    let increment = simd(f, b, xmm, S::Add32, blo, Some(bhi));
    [a, simd(f, b, xmm, S::Add32, bias, Some(increment))]
}
